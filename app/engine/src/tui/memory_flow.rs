//! The memory row, as a sequence of SCREEN questions
//! (`src/tui/memoryFlow.ts`), R8.
//!
//! `phantombot embedding` asks these with @clack; this module keeps that
//! walkthrough — provider picker, key validation, endpoint checks — and asks
//! on screens instead. The WRITE path stays the CLI's (`applyEmbeddingConfig`
//! via `applyEmbedding` in `actions.ts`), so the two surfaces cannot write
//! different shapes of the same block.
//!
//! No test screen: recall is judged by using the phantom, not by typing into
//! a box here. Setup only, and idempotent — re-running the flow and keeping
//! every answer writes the same bytes (or none at all; see
//! [`embedding_update_equals`]).
//!
//! Every question is injected, so cancelling is a real answer at any step:
//! `None` anywhere means nothing is written.

use crate::embedding_models::{
    discover_embedding_models, embedding_model_picker_options, same_embedding_endpoint,
    EmbeddingEndpoint, OTHER_EMBEDDING_MODEL,
};

/// Kept in step with the clack wizard's Gemini defaults (lib/geminiEmbed.ts).
pub const GEMINI_MODEL: &str = "gemini-embedding-001";
pub const GEMINI_DIMS: u64 = 1536;

// ---------------------------------------------------------------------------
// Config shapes (the `embeddings` block of Config and its update payload)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EmbeddingsProvider {
    #[default]
    None,
    Gemini,
    OpenAiCompatible,
}

impl EmbeddingsProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            EmbeddingsProvider::Gemini => "gemini",
            EmbeddingsProvider::OpenAiCompatible => "openai-compatible",
            EmbeddingsProvider::None => "none",
        }
    }

    /// Unknown strings are `None` — the flow reads a provider it does not
    /// recognise as "not one of the three" (the same fall-through TS's
    /// `if`-chain has).
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "gemini" => Some(EmbeddingsProvider::Gemini),
            "openai-compatible" => Some(EmbeddingsProvider::OpenAiCompatible),
            "none" => Some(EmbeddingsProvider::None),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeminiSettings {
    pub api_key: String,
    pub model: String,
    pub dims: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiCompatibleSettings {
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    pub dims: u64,
    pub query_prefix: String,
    pub document_prefix: String,
    /// Character-based guard for note/KB embedding requests.
    pub max_chunk_chars: Option<u64>,
}

/// Config["embeddings"] — the host's current block, so defaults prefill from
/// reality.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EmbeddingsConfig {
    pub provider: EmbeddingsProvider,
    pub gemini: Option<GeminiSettings>,
    pub openai_compatible: Option<OpenAiCompatibleSettings>,
}

/// `OpenAICompatibleConfigUpdate` — every field optional except the two the
/// flow always has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiCompatibleConfigUpdate {
    pub base_url: String,
    pub model: String,
    pub api_key: Option<String>,
    pub dims: Option<u64>,
    pub query_prefix: Option<String>,
    pub document_prefix: Option<String>,
    pub max_chunk_chars: Option<u64>,
}

/// `EmbeddingConfigUpdate` — what the caller feeds to `applyEmbeddingConfig`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbeddingConfigUpdate {
    None,
    Gemini {
        api_key: Option<String>,
        model: Option<String>,
        dims: Option<u64>,
    },
    OpenAiCompatible(OpenAiCompatibleConfigUpdate),
}

impl EmbeddingConfigUpdate {
    pub fn provider(&self) -> EmbeddingsProvider {
        match self {
            EmbeddingConfigUpdate::None => EmbeddingsProvider::None,
            EmbeddingConfigUpdate::Gemini { .. } => EmbeddingsProvider::Gemini,
            EmbeddingConfigUpdate::OpenAiCompatible(_) => EmbeddingsProvider::OpenAiCompatible,
        }
    }
}

/// `EmbedResult` as the flow reads it: only `dims` on success and the message
/// on failure ever reach the config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbedResult {
    Ok { dims: u64 },
    Err { error: String },
}

// ---------------------------------------------------------------------------
// Questions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChoiceOption {
    pub value: String,
    pub label: String,
    pub hint: Option<String>,
}

impl ChoiceOption {
    pub fn new(value: &str, label: &str, hint: Option<String>) -> Self {
        ChoiceOption {
            value: value.to_string(),
            label: label.to_string(),
            hint,
        }
    }
}

/// The Choose / Search screen's input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChooseInput {
    pub title: String,
    pub description: Option<String>,
    pub initial: Option<String>,
    pub options: Vec<ChoiceOption>,
}

/// The Ask screen's input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueInput {
    pub title: String,
    pub hint: Option<String>,
    pub masked: bool,
    pub initial: Option<String>,
    pub allow_empty: bool,
}

/// Answer to the optional filterable-list question (`search?` in TS).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchAnswer {
    /// This host has no search screen: the flow falls back to `choose`.
    Unsupported,
    /// The user picked a value, or `None` when they backed out.
    Answered(Option<String>),
}

/// The questions the flow needs: the Choose screen (with `initial`, so the
/// cursor starts on the current value), the optional Search screen and the
/// Ask screen.
pub trait MemoryQuestions {
    /// `q.choose` — `None` when the user backed out.
    fn choose(&mut self, input: ChooseInput) -> Option<String>;
    /// `q.value` — `None` when the user backed out.
    fn value(&mut self, input: ValueInput) -> Option<String>;
    /// `q.search` when the host has a filterable list; the default says the
    /// host has none and the flow asks with `choose` instead.
    fn search(&mut self, _input: ChooseInput) -> SearchAnswer {
        SearchAnswer::Unsupported
    }
}

// ---------------------------------------------------------------------------
// Deps
// ---------------------------------------------------------------------------

pub trait MemoryFlowDeps {
    /// The host's current embeddings block, so defaults prefill from reality.
    fn existing(&self) -> &EmbeddingsConfig;
    /// One live one-token embed — a key that fails never reaches the config.
    fn validate_gemini(&mut self, api_key: &str) -> EmbedResult;
    /// Same check for an OpenAI-compatible endpoint.
    fn validate_openai(&mut self, settings: &OpenAiCompatibleConfigUpdate) -> EmbedResult;
    /// Matching credential from this persona only; the value is never
    /// rendered. `None` = no stored credential.
    fn find_openai_credential(&mut self, _base_url: &str) -> Option<String> {
        None
    }
    /// The endpoint's embedding-capable models, for the picker. `None` means
    /// "use the default discovery"; `Some(vec![])` means "nothing
    /// recognisable" and the flow falls back to the typed prompt.
    fn fetch_models(&mut self, _base_url: &str, _api_key: &str) -> Option<Vec<String>> {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryFlowResult {
    /// A key or endpoint failed its live check and nothing was written.
    Rejected { rejected: String },
    Update {
        update: EmbeddingConfigUpdate,
        summary: String,
    },
}

// ---------------------------------------------------------------------------
// The flow
// ---------------------------------------------------------------------------

/// Ask everything the clack wizard asks. `None` means the user backed out;
/// `Rejected` means a key or endpoint failed its live check and nothing was
/// written.
pub fn configure_memory(
    persona: &str,
    q: &mut dyn MemoryQuestions,
    deps: &mut dyn MemoryFlowDeps,
) -> Option<MemoryFlowResult> {
    let existing = deps.existing().clone();
    let current = existing.provider.as_str();

    let hint_for = |provider: EmbeddingsProvider, current_hint: &str, plain_hint: &str| {
        if existing.provider == provider {
            Some(current_hint.to_string())
        } else {
            Some(plain_hint.to_string())
        }
    };

    let provider = q.choose(ChooseInput {
        title: format!("Embeddings for {persona}"),
        description: Some(
            "embeddings add semantic retrieval to long-term memory — lexical search stays on regardless, and threat screening is unaffected"
                .to_string(),
        ),
        options: vec![
            ChoiceOption {
                value: "gemini".to_string(),
                label: format!("Gemini ({GEMINI_MODEL}, {GEMINI_DIMS} dims)"),
                hint: hint_for(
                    EmbeddingsProvider::Gemini,
                    "current · semantic search · free tier 1500 req/day",
                    "semantic search · free tier 1500 req/day",
                ),
            },
            ChoiceOption {
                value: "openai-compatible".to_string(),
                label: "OpenAI Compatible (local or remote /embeddings)".to_string(),
                hint: hint_for(
                    EmbeddingsProvider::OpenAiCompatible,
                    "current · llama-server and other standard-compatible endpoints",
                    "llama-server and other standard-compatible endpoints",
                ),
            },
            ChoiceOption {
                value: "none".to_string(),
                label: "None — OKF field-weighted BM25 + link-graph expansion".to_string(),
                hint: hint_for(
                    EmbeddingsProvider::None,
                    "current · no API key · lexical only",
                    "no API key · lexical only",
                ),
            },
        ],
        initial: Some(current.to_string()),
    })?;

    if provider == "none" {
        return Some(MemoryFlowResult::Update {
            update: EmbeddingConfigUpdate::None,
            summary: "lexical only (embeddings off)".to_string(),
        });
    }

    if provider == "gemini" {
        return gemini_flow(persona, q, deps, &existing);
    }

    openai_flow(q, deps, &existing)
}

fn openai_flow(
    q: &mut dyn MemoryQuestions,
    deps: &mut dyn MemoryFlowDeps,
    existing: &EmbeddingsConfig,
) -> Option<MemoryFlowResult> {
    let cur = existing.openai_compatible.clone();
    let base_url = q.value(ValueInput {
        title: "OpenAI Compatible base URL (the /v1 part, without /embeddings)".to_string(),
        hint: Some(
            "https://api.openai.com/v1 · https://openrouter.ai/api/v1 · http://localhost:11434/v1 (Ollama)"
                .to_string(),
        ),
        masked: false,
        initial: Some(
            cur.as_ref()
                .map(|c| c.base_url.clone())
                .unwrap_or_default(),
        ),
        allow_empty: false,
    })?;
    if crate::js::trim(&base_url).is_empty() {
        return Some(MemoryFlowResult::Rejected {
            rejected: "base URL is required".to_string(),
        });
    }

    let stored = deps.find_openai_credential(crate::js::trim(&base_url));
    let mut api_key = stored;
    if api_key.is_some() {
        let use_ = q.choose(ChooseInput {
            title: "Use stored key for this endpoint?".to_string(),
            description: None,
            initial: Some("keep".to_string()),
            options: vec![
                ChoiceOption::new("keep", "Use the stored key", None),
                ChoiceOption::new("replace", "Enter another key", None),
            ],
        })?;
        if use_ == "replace" {
            api_key = None;
        }
    }
    if api_key.is_none() {
        let typed = q.value(ValueInput {
            title: "API key (optional)".to_string(),
            hint: Some("leave empty for a local llama-server or Ollama".to_string()),
            masked: true,
            initial: None,
            allow_empty: true,
        })?;
        api_key = Some(typed);
    }

    // The model is asked AFTER the key: the list comes from the endpoint's
    // Models API, which needs the credential the user just confirmed.
    let trimmed_base = crate::js::trim(&base_url).to_string();
    let trimmed_key = crate::js::trim(api_key.as_deref().unwrap_or("")).to_string();
    let endpoint = EmbeddingEndpoint {
        base_url: &trimmed_base,
        api_key: &trimmed_key,
    };
    let live: Vec<String> = match deps.fetch_models(endpoint.base_url, endpoint.api_key) {
        Some(models) => models,
        None => discover_embedding_models(endpoint),
    };
    let current_model = cur
        .as_ref()
        .filter(|c| same_embedding_endpoint(Some(c.base_url.as_str()), &base_url))
        .map(|c| c.model.clone());
    let model = ask_embedding_model(q, &live, current_model.as_deref())?;
    if model.is_empty() {
        return Some(MemoryFlowResult::Rejected {
            rejected: "model is required".to_string(),
        });
    }

    let query_prefix = q.value(ValueInput {
        title: "Query prefix (optional)".to_string(),
        hint: None,
        masked: false,
        initial: Some(
            cur.as_ref()
                .map(|c| c.query_prefix.clone())
                .unwrap_or_default(),
        ),
        allow_empty: true,
    })?;

    let document_prefix = q.value(ValueInput {
        title: "Document prefix (optional)".to_string(),
        hint: None,
        masked: false,
        initial: Some(
            cur.as_ref()
                .map(|c| c.document_prefix.clone())
                .unwrap_or_default(),
        ),
        allow_empty: true,
    })?;

    let settings = OpenAiCompatibleConfigUpdate {
        base_url: trimmed_base,
        model,
        api_key: Some(trimmed_key),
        dims: None,
        query_prefix: Some(crate::js::trim(&query_prefix).to_string()),
        document_prefix: Some(crate::js::trim(&document_prefix).to_string()),
        max_chunk_chars: cur.as_ref().and_then(|c| c.max_chunk_chars),
    };
    let dims = match deps.validate_openai(&settings) {
        EmbedResult::Ok { dims } => dims,
        EmbedResult::Err { error } => return Some(MemoryFlowResult::Rejected { rejected: error }),
    };

    let summary = format!("openai-compatible · {}", settings.model);
    let mut update_settings = settings;
    update_settings.dims = Some(dims);
    Some(MemoryFlowResult::Update {
        update: EmbeddingConfigUpdate::OpenAiCompatible(update_settings),
        summary,
    })
}

/// The model question: a list when the endpoint could be asked, the typed
/// prompt when it could not (or when the user picks "Other"). Returns the
/// trimmed id, `Some("")` for an empty answer, `None` for a cancel.
fn ask_embedding_model(
    q: &mut dyn MemoryQuestions,
    live: &[String],
    current: Option<&str>,
) -> Option<String> {
    let title = "Embedding model";
    if let Some(picker) = embedding_model_picker_options(live, current) {
        let input = ChooseInput {
            title: title.to_string(),
            description: Some(
                "Embedding-capable models this endpoint offers — pick one, or choose Other to type an ID."
                    .to_string(),
            ),
            initial: Some(picker.initial),
            options: picker
                .options
                .into_iter()
                .map(|o| ChoiceOption {
                    value: o.value,
                    label: o.label,
                    hint: o.hint,
                })
                .collect(),
        };
        let picked = match q.search(input.clone()) {
            SearchAnswer::Answered(answer) => answer,
            SearchAnswer::Unsupported => q.choose(input),
        };
        let picked = picked?;
        if picked != OTHER_EMBEDDING_MODEL {
            return Some(crate::js::trim(&picked).to_string());
        }
    }
    let typed = q.value(ValueInput {
        title: title.to_string(),
        hint: None,
        masked: false,
        initial: Some(current.unwrap_or("").to_string()),
        allow_empty: false,
    })?;
    Some(crate::js::trim(&typed).to_string())
}

fn gemini_flow(
    persona: &str,
    q: &mut dyn MemoryQuestions,
    deps: &mut dyn MemoryFlowDeps,
    existing: &EmbeddingsConfig,
) -> Option<MemoryFlowResult> {
    // An existing key is offered back rather than re-asked: retyping a
    // working key to revisit the flow is the fastest way to end up with a
    // typo where a working credential was. Keeping it passes the stored key
    // through, so the write stays idempotent (applyEmbeddingConfig writes the
    // key it is given).
    let mut api_key: Option<String> = None;
    if let Some(stored) = existing
        .gemini
        .as_ref()
        .map(|g| g.api_key.as_str())
        .filter(|k| !k.is_empty())
    {
        let action = q.choose(ChooseInput {
            title: format!("Gemini API key for {persona}"),
            description: None,
            initial: Some("keep".to_string()),
            options: vec![
                ChoiceOption::new("keep", "Keep the stored key", None),
                ChoiceOption::new("replace", "Replace it", None),
            ],
        })?;
        api_key = if action == "keep" {
            Some(stored.to_string())
        } else {
            None
        };
    }
    if api_key.is_none() {
        let typed = q.value(ValueInput {
            title: format!("Gemini API key for {persona}"),
            hint: Some("aistudio.google.com/app/apikey — checked before it is stored".to_string()),
            masked: true,
            initial: None,
            allow_empty: false,
        })?;
        if crate::js::trim(&typed).is_empty() {
            return Some(MemoryFlowResult::Rejected {
                rejected: "key is required".to_string(),
            });
        }
        api_key = Some(crate::js::trim(&typed).to_string());
    }

    let api_key = api_key.unwrap_or_default();
    if let EmbedResult::Err { error } = deps.validate_gemini(&api_key) {
        return Some(MemoryFlowResult::Rejected { rejected: error });
    }

    Some(MemoryFlowResult::Update {
        update: EmbeddingConfigUpdate::Gemini {
            api_key: Some(api_key),
            model: Some(GEMINI_MODEL.to_string()),
            dims: Some(GEMINI_DIMS),
        },
        summary: format!("gemini · {GEMINI_MODEL} · {GEMINI_DIMS} dims"),
    })
}

/// True when the update would write what is already on disk — the flow's
/// idempotence check. The caller uses it to skip the confirm and the write
/// entirely ("memory unchanged — already set").
pub fn embedding_update_equals(
    existing: &EmbeddingsConfig,
    update: &EmbeddingConfigUpdate,
) -> bool {
    match update {
        EmbeddingConfigUpdate::None => existing.provider == EmbeddingsProvider::None,
        EmbeddingConfigUpdate::Gemini {
            api_key,
            model,
            dims,
        } => {
            existing.provider == EmbeddingsProvider::Gemini
                && existing.gemini.as_ref().is_some_and(|g| {
                    Some(g.api_key.as_str()) == api_key.as_deref()
                        && g.model == model.as_deref().unwrap_or(GEMINI_MODEL)
                        && g.dims == dims.unwrap_or(GEMINI_DIMS)
                })
        }
        EmbeddingConfigUpdate::OpenAiCompatible(o) => {
            let Some(cur) = existing.openai_compatible.as_ref() else {
                return false;
            };
            existing.provider == EmbeddingsProvider::OpenAiCompatible
                && cur.base_url == o.base_url
                && cur.model == o.model
                && cur.api_key == o.api_key.clone().unwrap_or_default()
                && cur.query_prefix == o.query_prefix.clone().unwrap_or_default()
                && cur.document_prefix == o.document_prefix.clone().unwrap_or_default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    const URL_TITLE: &str = "OpenAI Compatible base URL (the /v1 part, without /embeddings)";
    const PROVIDER_TITLE: &str = "Embeddings for phantom";
    const MODEL_TITLE: &str = "Embedding model";
    const KEY_TITLE: &str = "API key (optional)";

    const LIVE: [&str; 3] = [
        "baai/bge-m3",
        "openai/text-embedding-3-large",
        "openai/text-embedding-3-small",
    ];

    #[derive(Debug, Clone)]
    struct RecordedList {
        options: Vec<ChoiceOption>,
        initial: Option<String>,
        via: &'static str,
    }

    /// Scripted questions: answers keyed by title, default = `initial` (or
    /// the first option) exactly like the TS harness.
    struct StubQuestions {
        picks: Vec<(String, Option<String>)>,
        values: Vec<(String, Option<String>)>,
        has_search: bool,
        asked: Vec<String>,
        lists: BTreeMap<String, RecordedList>,
    }

    impl StubQuestions {
        fn new() -> Self {
            StubQuestions {
                picks: Vec::new(),
                values: Vec::new(),
                has_search: true,
                asked: Vec::new(),
                lists: BTreeMap::new(),
            }
        }

        fn pick(mut self, title: &str, value: Option<&str>) -> Self {
            self.picks
                .push((title.to_string(), value.map(str::to_string)));
            self
        }

        fn value_answer(mut self, title: &str, value: Option<&str>) -> Self {
            self.values
                .push((title.to_string(), value.map(str::to_string)));
            self
        }

        fn without_search(mut self) -> Self {
            self.has_search = false;
            self
        }

        fn answer(&mut self, input: ChooseInput, via: &'static str) -> Option<String> {
            self.asked.push(input.title.clone());
            self.lists.insert(
                input.title.clone(),
                RecordedList {
                    options: input.options.clone(),
                    initial: input.initial.clone(),
                    via,
                },
            );
            if let Some((_, value)) = self.picks.iter().find(|(t, _)| *t == input.title) {
                value.clone()
            } else {
                Some(input.initial.clone().unwrap_or_else(|| {
                    input
                        .options
                        .first()
                        .map(|o| o.value.clone())
                        .unwrap_or_default()
                }))
            }
        }
    }

    impl MemoryQuestions for StubQuestions {
        fn choose(&mut self, input: ChooseInput) -> Option<String> {
            self.answer(input, "choose")
        }

        fn value(&mut self, input: ValueInput) -> Option<String> {
            self.asked.push(input.title.clone());
            if let Some((_, value)) = self.values.iter().find(|(t, _)| *t == input.title) {
                value.clone()
            } else {
                Some(input.initial.clone().unwrap_or_default())
            }
        }

        fn search(&mut self, input: ChooseInput) -> SearchAnswer {
            if !self.has_search {
                return SearchAnswer::Unsupported;
            }
            SearchAnswer::Answered(self.answer(input, "search"))
        }
    }

    enum FetchStub {
        /// The default: no seam, live discovery runs.
        Live,
        Models(Vec<String>),
    }

    struct StubDeps {
        existing: EmbeddingsConfig,
        gemini_result: EmbedResult,
        openai_result: EmbedResult,
        credential: Option<String>,
        fetched: Vec<String>,
        validated_gemini: Vec<String>,
        validated_models: Vec<String>,
        fetch_stub: FetchStub,
    }

    impl StubDeps {
        fn new() -> Self {
            StubDeps {
                existing: EmbeddingsConfig::default(),
                gemini_result: EmbedResult::Ok { dims: GEMINI_DIMS },
                openai_result: EmbedResult::Ok { dims: 1536 },
                credential: None,
                fetched: Vec::new(),
                validated_gemini: Vec::new(),
                validated_models: Vec::new(),
                fetch_stub: FetchStub::Models(Vec::new()),
            }
        }

        fn with_existing(mut self, existing: EmbeddingsConfig) -> Self {
            self.existing = existing;
            self
        }

        fn models(mut self, models: &[&str]) -> Self {
            self.fetch_stub = FetchStub::Models(models.iter().map(|m| m.to_string()).collect());
            self
        }

        fn live(mut self) -> Self {
            self.fetch_stub = FetchStub::Live;
            self
        }

        fn credential(mut self, value: &str) -> Self {
            self.credential = Some(value.to_string());
            self
        }

        fn openai_result(mut self, result: EmbedResult) -> Self {
            self.openai_result = result;
            self
        }
    }

    impl MemoryFlowDeps for StubDeps {
        fn existing(&self) -> &EmbeddingsConfig {
            &self.existing
        }

        fn validate_gemini(&mut self, api_key: &str) -> EmbedResult {
            self.validated_gemini.push(api_key.to_string());
            self.gemini_result.clone()
        }

        fn validate_openai(&mut self, settings: &OpenAiCompatibleConfigUpdate) -> EmbedResult {
            self.validated_models.push(settings.model.clone());
            self.openai_result.clone()
        }

        fn find_openai_credential(&mut self, _base_url: &str) -> Option<String> {
            self.credential.clone()
        }

        fn fetch_models(&mut self, base_url: &str, api_key: &str) -> Option<Vec<String>> {
            match &self.fetch_stub {
                FetchStub::Live => None,
                FetchStub::Models(models) => {
                    self.fetched.push(format!("{base_url}|{api_key}"));
                    Some(models.clone())
                }
            }
        }
    }

    fn openai_existing(over: Option<OpenAiCompatibleSettings>) -> EmbeddingsConfig {
        match over {
            Some(openai) => EmbeddingsConfig {
                provider: EmbeddingsProvider::OpenAiCompatible,
                gemini: None,
                openai_compatible: Some(openai),
            },
            None => EmbeddingsConfig::default(),
        }
    }

    fn default_openai() -> OpenAiCompatibleSettings {
        OpenAiCompatibleSettings {
            base_url: "https://openrouter.ai/api/v1".to_string(),
            model: "openai/text-embedding-3-small".to_string(),
            api_key: "stored-key".to_string(),
            dims: 1536,
            query_prefix: String::new(),
            document_prefix: String::new(),
            max_chunk_chars: None,
        }
    }

    fn update_model(result: &Option<MemoryFlowResult>) -> Option<String> {
        match result {
            Some(MemoryFlowResult::Update {
                update: EmbeddingConfigUpdate::OpenAiCompatible(o),
                ..
            }) => Some(o.model.clone()),
            _ => None,
        }
    }

    fn update_payload(result: &Option<MemoryFlowResult>) -> Option<&OpenAiCompatibleConfigUpdate> {
        match result {
            Some(MemoryFlowResult::Update {
                update: EmbeddingConfigUpdate::OpenAiCompatible(o),
                ..
            }) => Some(o),
            _ => None,
        }
    }

    fn summary(result: &Option<MemoryFlowResult>) -> Option<&str> {
        match result {
            Some(MemoryFlowResult::Update { summary, .. }) => Some(summary.as_str()),
            _ => None,
        }
    }

    // -- the picker walkthrough (mirrors tests/tui-memoryFlow.test.ts) -------

    #[test]
    fn offers_endpoints_models_as_a_list_fetched_with_the_key_the_user_just_gave() {
        let mut q = StubQuestions::new()
            .pick(PROVIDER_TITLE, Some("openai-compatible"))
            .pick(MODEL_TITLE, Some("baai/bge-m3"))
            .value_answer(URL_TITLE, Some("https://openrouter.ai/api/v1/"))
            .value_answer(KEY_TITLE, Some(" or-key "));
        let mut deps = StubDeps::new().models(&LIVE);

        let result = configure_memory("phantom", &mut q, &mut deps);

        assert_eq!(deps.fetched, vec!["https://openrouter.ai/api/v1/|or-key"]);
        // Key before model: the list needs the credential.
        let key_at = q.asked.iter().position(|t| t == KEY_TITLE).unwrap();
        let model_at = q.asked.iter().position(|t| t == MODEL_TITLE).unwrap();
        assert!(key_at < model_at);
        let list = &q.lists[MODEL_TITLE];
        assert_eq!(list.via, "search");
        let mut expected: Vec<String> = LIVE.iter().map(|m| m.to_string()).collect();
        expected.push(OTHER_EMBEDDING_MODEL.to_string());
        assert_eq!(
            list.options
                .iter()
                .map(|o| o.value.clone())
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(update_model(&result), Some("baai/bge-m3".to_string()));
        assert_eq!(summary(&result), Some("openai-compatible · baai/bge-m3"));
    }

    #[test]
    fn with_no_fetch_models_seam_the_default_discovery_asks_the_url_with_the_key_as_bearer() {
        // A one-shot local HTTP server stands in for the endpoint.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local listener");
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 4096];
            let mut req = Vec::new();
            loop {
                let n = stream.read(&mut buf).expect("read request");
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&buf[..n]);
                if req.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let body = serde_json::json!({
                "data": LIVE
                    .iter()
                    .map(|id| serde_json::json!({
                        "id": id,
                        "architecture": { "output_modalities": ["embeddings"] },
                    }))
                    .collect::<Vec<_>>(),
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream
                .write_all(response.as_bytes())
                .expect("write response");
            String::from_utf8_lossy(&req).to_string()
        });

        let mut q = StubQuestions::new()
            .pick(PROVIDER_TITLE, Some("openai-compatible"))
            .value_answer(URL_TITLE, Some(&format!("http://127.0.0.1:{port}/v1")))
            .value_answer(KEY_TITLE, Some("or-key"));
        let mut deps = StubDeps::new().live();

        let _ = configure_memory("phantom", &mut q, &mut deps);
        let request = server.join().expect("server thread");

        let request_line = request.lines().next().unwrap_or_default().to_string();
        assert_eq!(
            request_line,
            "GET /v1/models?output_modalities=embeddings HTTP/1.1"
        );
        let auth = request
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
            .map(|l| l["authorization:".len()..].trim().to_string());
        assert_eq!(auth, Some("Bearer or-key".to_string()));
        let mut expected: Vec<String> = LIVE.iter().map(|m| m.to_string()).collect();
        expected.push(OTHER_EMBEDDING_MODEL.to_string());
        assert_eq!(
            q.lists[MODEL_TITLE]
                .options
                .iter()
                .map(|o| o.value.clone())
                .collect::<Vec<_>>(),
            expected
        );
    }

    #[test]
    fn falls_back_to_the_plain_choose_screen_when_the_host_has_no_search_screen() {
        let mut q = StubQuestions::new()
            .pick(PROVIDER_TITLE, Some("openai-compatible"))
            .value_answer(URL_TITLE, Some("https://openrouter.ai/api/v1"))
            .without_search();
        let mut deps = StubDeps::new().models(&LIVE);

        let result = configure_memory("phantom", &mut q, &mut deps);

        assert_eq!(q.lists[MODEL_TITLE].via, "choose");
        assert_eq!(update_model(&result), Some(LIVE[0].to_string()));
    }

    #[test]
    fn other_opens_the_typed_prompt_and_the_typed_id_is_what_gets_validated_and_saved() {
        let mut q = StubQuestions::new()
            .pick(PROVIDER_TITLE, Some("openai-compatible"))
            .pick(MODEL_TITLE, Some(OTHER_EMBEDDING_MODEL))
            .value_answer(URL_TITLE, Some("https://openrouter.ai/api/v1"))
            .value_answer(MODEL_TITLE, Some("  acme/odd-v2 "));
        let mut deps = StubDeps::new()
            .models(&LIVE)
            .openai_result(EmbedResult::Ok { dims: 768 });

        let result = configure_memory("phantom", &mut q, &mut deps);

        assert_eq!(deps.validated_models, vec!["acme/odd-v2"]);
        assert_eq!(update_model(&result), Some("acme/odd-v2".to_string()));
        assert_eq!(update_payload(&result).unwrap().dims, Some(768));
    }

    #[test]
    fn no_discoverable_models_keeps_the_typed_prompt_and_never_shows_a_list() {
        let mut q = StubQuestions::new()
            .pick(PROVIDER_TITLE, Some("openai-compatible"))
            .value_answer(URL_TITLE, Some("http://127.0.0.1:8082/v1"))
            .value_answer(MODEL_TITLE, Some("my-gguf"));
        let mut deps = StubDeps::new();

        let result = configure_memory("phantom", &mut q, &mut deps);

        assert!(!q.lists.contains_key(MODEL_TITLE));
        assert_eq!(update_model(&result), Some("my-gguf".to_string()));
    }

    #[test]
    fn an_empty_typed_model_is_rejected_not_saved() {
        let mut q = StubQuestions::new()
            .pick(PROVIDER_TITLE, Some("openai-compatible"))
            .value_answer(URL_TITLE, Some("http://127.0.0.1:8082/v1"))
            .value_answer(MODEL_TITLE, Some("  "));
        let mut deps = StubDeps::new();

        assert_eq!(
            configure_memory("phantom", &mut q, &mut deps),
            Some(MemoryFlowResult::Rejected {
                rejected: "model is required".to_string()
            })
        );
    }

    #[test]
    fn cancelling_the_picker_writes_nothing() {
        let mut q = StubQuestions::new()
            .pick(PROVIDER_TITLE, Some("openai-compatible"))
            .pick(MODEL_TITLE, None)
            .value_answer(URL_TITLE, Some("https://openrouter.ai/api/v1"));
        let mut deps = StubDeps::new().models(&LIVE);

        assert_eq!(configure_memory("phantom", &mut q, &mut deps), None);
    }

    #[test]
    fn rerunning_and_keeping_every_default_is_idempotent_the_current_model_is_preselected() {
        let cfg = openai_existing(Some(default_openai()));
        let mut q = StubQuestions::new().pick("Use stored key for this endpoint?", Some("keep"));
        let mut deps = StubDeps::new()
            .with_existing(cfg.clone())
            .credential("stored-key")
            .models(&LIVE);

        let result = configure_memory("phantom", &mut q, &mut deps);

        assert_eq!(
            q.lists[MODEL_TITLE].initial.as_deref(),
            Some("openai/text-embedding-3-small")
        );
        let Some(MemoryFlowResult::Update { update, .. }) = &result else {
            panic!("expected an update, got {result:?}");
        };
        assert!(embedding_update_equals(&cfg, update));
    }

    #[test]
    fn a_configured_model_the_endpoint_does_not_list_is_still_the_default() {
        let mut existing = default_openai();
        existing.model = "acme/odd-v2".to_string();
        let cfg = openai_existing(Some(existing));
        let mut q = StubQuestions::new().pick("Use stored key for this endpoint?", Some("keep"));
        let mut deps = StubDeps::new()
            .with_existing(cfg.clone())
            .credential("stored-key")
            .models(&LIVE);

        let result = configure_memory("phantom", &mut q, &mut deps);

        assert_eq!(q.lists[MODEL_TITLE].options[0].value, "acme/odd-v2");
        let Some(MemoryFlowResult::Update { update, .. }) = &result else {
            panic!("expected an update, got {result:?}");
        };
        assert!(embedding_update_equals(&cfg, update));
    }

    #[test]
    fn switching_endpoint_does_not_carry_the_old_endpoints_model_into_the_new_list() {
        let mut q = StubQuestions::new()
            .value_answer(URL_TITLE, Some("https://api.openai.com/v1"))
            .value_answer(KEY_TITLE, Some("sk"));
        let mut deps = StubDeps::new()
            .with_existing(openai_existing(Some(default_openai())))
            .models(&["text-embedding-3-large", "text-embedding-3-small"]);

        let result = configure_memory("phantom", &mut q, &mut deps);

        assert_eq!(
            q.lists[MODEL_TITLE]
                .options
                .iter()
                .map(|o| o.value.clone())
                .collect::<Vec<_>>(),
            vec![
                "text-embedding-3-large".to_string(),
                "text-embedding-3-small".to_string(),
                OTHER_EMBEDDING_MODEL.to_string()
            ]
        );
        assert_eq!(
            update_model(&result),
            Some("text-embedding-3-large".to_string())
        );
    }

    #[test]
    fn a_stored_credential_can_be_replaced_and_the_new_key_reaches_discovery() {
        let mut q = StubQuestions::new()
            .pick(PROVIDER_TITLE, Some("openai-compatible"))
            .pick("Use stored key for this endpoint?", Some("replace"))
            .value_answer(URL_TITLE, Some("https://openrouter.ai/api/v1"))
            .value_answer(KEY_TITLE, Some(" new-key "));
        let mut deps = StubDeps::new().credential("stored-key").models(&LIVE);

        let _ = configure_memory("phantom", &mut q, &mut deps);

        assert_eq!(deps.fetched, vec!["https://openrouter.ai/api/v1|new-key"]);
    }

    #[test]
    fn an_empty_base_url_is_rejected() {
        let mut q = StubQuestions::new()
            .pick(PROVIDER_TITLE, Some("openai-compatible"))
            .value_answer(URL_TITLE, Some("  "));
        let mut deps = StubDeps::new();

        assert_eq!(
            configure_memory("phantom", &mut q, &mut deps),
            Some(MemoryFlowResult::Rejected {
                rejected: "base URL is required".to_string()
            })
        );
    }

    #[test]
    fn a_failed_endpoint_validation_is_returned_as_rejected() {
        let mut q = StubQuestions::new()
            .pick(PROVIDER_TITLE, Some("openai-compatible"))
            .value_answer(URL_TITLE, Some("http://127.0.0.1:8082/v1"))
            .value_answer(MODEL_TITLE, Some("my-gguf"));
        let mut deps = StubDeps::new().openai_result(EmbedResult::Err {
            error: "embed failed: 404".to_string(),
        });

        assert_eq!(
            configure_memory("phantom", &mut q, &mut deps),
            Some(MemoryFlowResult::Rejected {
                rejected: "embed failed: 404".to_string()
            })
        );
    }

    // -- the other providers -------------------------------------------------

    #[test]
    fn choosing_none_returns_the_lexical_only_update() {
        let mut q = StubQuestions::new().pick(PROVIDER_TITLE, Some("none"));
        let mut deps = StubDeps::new();

        let result = configure_memory("phantom", &mut q, &mut deps);

        assert_eq!(
            result,
            Some(MemoryFlowResult::Update {
                update: EmbeddingConfigUpdate::None,
                summary: "lexical only (embeddings off)".to_string(),
            })
        );
    }

    #[test]
    fn cancelling_the_provider_picker_returns_none() {
        let mut q = StubQuestions::new().pick(PROVIDER_TITLE, None);
        let mut deps = StubDeps::new();

        assert_eq!(configure_memory("phantom", &mut q, &mut deps), None);
    }

    #[test]
    fn gemini_keep_reuses_the_stored_key_and_returns_the_defaults() {
        let cfg = EmbeddingsConfig {
            provider: EmbeddingsProvider::Gemini,
            gemini: Some(GeminiSettings {
                api_key: "stored".to_string(),
                model: GEMINI_MODEL.to_string(),
                dims: GEMINI_DIMS,
            }),
            openai_compatible: None,
        };
        let mut q = StubQuestions::new().pick("Gemini API key for phantom", Some("keep"));
        let mut deps = StubDeps::new().with_existing(cfg);

        let result = configure_memory("phantom", &mut q, &mut deps);

        assert_eq!(deps.validated_gemini, vec!["stored"]);
        assert_eq!(
            result,
            Some(MemoryFlowResult::Update {
                update: EmbeddingConfigUpdate::Gemini {
                    api_key: Some("stored".to_string()),
                    model: Some(GEMINI_MODEL.to_string()),
                    dims: Some(GEMINI_DIMS),
                },
                summary: "gemini · gemini-embedding-001 · 1536 dims".to_string(),
            })
        );
    }

    #[test]
    fn gemini_typed_key_is_trimmed_and_an_empty_key_is_rejected() {
        let mut q = StubQuestions::new()
            .pick(PROVIDER_TITLE, Some("gemini"))
            .value_answer("Gemini API key for phantom", Some("  key  "));
        let mut deps = StubDeps::new();
        let result = configure_memory("phantom", &mut q, &mut deps);
        assert_eq!(deps.validated_gemini, vec!["key"]);
        assert!(matches!(
            result,
            Some(MemoryFlowResult::Update {
                update: EmbeddingConfigUpdate::Gemini { .. },
                ..
            })
        ));

        let mut q = StubQuestions::new()
            .pick(PROVIDER_TITLE, Some("gemini"))
            .value_answer("Gemini API key for phantom", Some("   "));
        let mut deps = StubDeps::new();
        assert_eq!(
            configure_memory("phantom", &mut q, &mut deps),
            Some(MemoryFlowResult::Rejected {
                rejected: "key is required".to_string()
            })
        );
    }

    #[test]
    fn js_trim_semantics_on_bom_and_nel() {
        // U+FEFF is whitespace to JS: a BOM-only base URL is empty.
        let mut q = StubQuestions::new()
            .pick(PROVIDER_TITLE, Some("openai-compatible"))
            .value_answer(URL_TITLE, Some("\u{FEFF}"));
        let mut deps = StubDeps::new();
        assert_eq!(
            configure_memory("phantom", &mut q, &mut deps),
            Some(MemoryFlowResult::Rejected {
                rejected: "base URL is required".to_string()
            })
        );

        // U+0085 is not whitespace to JS: a NEL-only base URL is kept.
        let mut q = StubQuestions::new()
            .pick(PROVIDER_TITLE, Some("openai-compatible"))
            .pick(MODEL_TITLE, Some(LIVE[0]))
            .value_answer(URL_TITLE, Some("\u{85}"))
            .value_answer(KEY_TITLE, Some("k"));
        let mut deps = StubDeps::new().models(&LIVE);
        let _ = configure_memory("phantom", &mut q, &mut deps);
        assert_eq!(deps.fetched, vec!["\u{85}|k"]);

        // Gemini typed key: BOM-only is rejected, NEL is kept.
        let mut q = StubQuestions::new()
            .pick(PROVIDER_TITLE, Some("gemini"))
            .value_answer("Gemini API key for phantom", Some("\u{FEFF}"));
        let mut deps = StubDeps::new();
        assert_eq!(
            configure_memory("phantom", &mut q, &mut deps),
            Some(MemoryFlowResult::Rejected {
                rejected: "key is required".to_string()
            })
        );
        let mut q = StubQuestions::new()
            .pick(PROVIDER_TITLE, Some("gemini"))
            .value_answer("Gemini API key for phantom", Some("k\u{85}"));
        let mut deps = StubDeps::new();
        let _ = configure_memory("phantom", &mut q, &mut deps);
        assert_eq!(deps.validated_gemini, vec!["k\u{85}"]);
    }

    #[test]
    fn gemini_validation_failure_is_returned_as_rejected() {
        let mut q = StubQuestions::new()
            .pick(PROVIDER_TITLE, Some("gemini"))
            .value_answer("Gemini API key for phantom", Some("bad"));
        let mut deps = StubDeps::new();
        deps.gemini_result = EmbedResult::Err {
            error: "invalid api key".to_string(),
        };

        assert_eq!(
            configure_memory("phantom", &mut q, &mut deps),
            Some(MemoryFlowResult::Rejected {
                rejected: "invalid api key".to_string()
            })
        );
    }

    // -- embedding_update_equals --------------------------------------------

    #[test]
    fn update_equals_compares_the_block_that_would_be_written() {
        let none = EmbeddingsConfig::default();
        assert!(embedding_update_equals(&none, &EmbeddingConfigUpdate::None));

        let openai = openai_existing(Some(default_openai()));
        assert!(!embedding_update_equals(
            &openai,
            &EmbeddingConfigUpdate::None
        ));

        let gemini = EmbeddingsConfig {
            provider: EmbeddingsProvider::Gemini,
            gemini: Some(GeminiSettings {
                api_key: "k".to_string(),
                model: GEMINI_MODEL.to_string(),
                dims: GEMINI_DIMS,
            }),
            openai_compatible: None,
        };
        assert!(embedding_update_equals(
            &gemini,
            &EmbeddingConfigUpdate::Gemini {
                api_key: Some("k".to_string()),
                model: None,
                dims: None,
            }
        ));
        assert!(!embedding_update_equals(
            &gemini,
            &EmbeddingConfigUpdate::Gemini {
                api_key: Some("other".to_string()),
                model: None,
                dims: None,
            }
        ));
        assert!(!embedding_update_equals(
            &gemini,
            &EmbeddingConfigUpdate::Gemini {
                api_key: None,
                model: None,
                dims: None,
            }
        ));

        let update = EmbeddingConfigUpdate::OpenAiCompatible(OpenAiCompatibleConfigUpdate {
            base_url: "https://openrouter.ai/api/v1".to_string(),
            model: "openai/text-embedding-3-small".to_string(),
            api_key: None,
            dims: Some(1536),
            query_prefix: None,
            document_prefix: None,
            max_chunk_chars: None,
        });
        let mut same_but_no_key = openai_existing(Some(default_openai()));
        same_but_no_key.openai_compatible.as_mut().unwrap().api_key = String::new();
        assert!(embedding_update_equals(&same_but_no_key, &update));
        assert!(!embedding_update_equals(&openai, &update));
    }
}
