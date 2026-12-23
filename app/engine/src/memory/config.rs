//! The slice of `loadConfig()` the memory side reads: the embedding provider
//! and its key, `[retrieval.graph_expansion]` and the memory database path,
//! taken from the full loader ([`crate::config::load`]).
//!
//! Two ways in, as in TypeScript: [`resolve`] is `loadConfig()` without a
//! persona (the DEFAULT persona's layer, whatever persona a `memory` command
//! names), and [`SearchConfig::of`] / [`Embeddings::of`] read a config already
//! loaded for the persona whose turn it is.

use super::retrieval::GraphExpansionSettings;
use crate::config::Config;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq)]
pub enum Embeddings {
    None,
    Gemini {
        api_key: String,
        model: String,
        dims: i64,
    },
    OpenAi {
        base_url: String,
        model: String,
        api_key: String,
        dims: i64,
        query_prefix: String,
        document_prefix: String,
        /// `openaiCompatible.maxChunkChars`: character guard for note/KB
        /// embedding requests (`documentChunkChars`, src/config.ts).
        max_chunk_chars: Option<i64>,
    },
}

/// `DEFAULT_GEMINI_MAX_CHUNK_CHARS` and
/// `DEFAULT_OPENAI_COMPATIBLE_MAX_CHUNK_CHARS` (src/config.ts).
pub const DEFAULT_GEMINI_MAX_CHUNK_CHARS: i64 = 18_000;
pub const DEFAULT_OPENAI_COMPATIBLE_MAX_CHUNK_CHARS: i64 = 5_000;

/// `EmbeddingSpace` (src/lib/embeddingSpace.ts) — the document-vector space,
/// excluding query-only encoding choices.
#[derive(Debug, Clone, PartialEq)]
pub struct EmbeddingSpace {
    pub provider: String,
    pub model: String,
    pub dimensions: i64,
    pub document_prefix: String,
    pub fingerprint: String,
}

/// `makeEmbeddingSpace(input)`: the canonical document-vector space identity.
/// `None` when there is no usable space (empty model / non-positive dims).
pub fn make_embedding_space(
    provider: &str,
    model: &str,
    dimensions: i64,
    document_prefix: &str,
) -> Option<EmbeddingSpace> {
    if model.is_empty() || dimensions <= 0 {
        return None;
    }
    // JSON.stringify of the canonical object, keys in this order.
    let canonical = format!(
        "{{\"dimensions\":{dimensions},\"documentPrefix\":{},\"model\":{},\"provider\":{},\"version\":1}}",
        serde_json::to_string(document_prefix).ok()?,
        serde_json::to_string(model).ok()?,
        serde_json::to_string(provider).ok()?,
    );
    let digest = Sha256::digest(canonical.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    Some(EmbeddingSpace {
        provider: provider.to_string(),
        model: model.to_string(),
        dimensions,
        document_prefix: document_prefix.to_string(),
        fingerprint: format!("v1:{hex}"),
    })
}

/// A JSON integer (`Number.isInteger`): an integral number.
fn json_integer(v: Option<&serde_json::Value>) -> Option<i64> {
    let n = v?.as_f64()?;
    if n.is_finite() && n.fract() == 0.0 {
        Some(n as i64)
    } else {
        None
    }
}

/// `embeddingSpaceForConfig` over a loaded `Config.embeddings`: the configured
/// document space, or `None` until provider/model/dims are usable.
pub fn embedding_space_for_config(embeddings: &serde_json::Value) -> Option<EmbeddingSpace> {
    let provider = embeddings.get("provider")?.as_str()?;
    match provider {
        "gemini" => {
            let g = embeddings.get("gemini")?;
            let model = g.get("model").and_then(serde_json::Value::as_str)?;
            let dimensions = json_integer(g.get("dims"))?;
            make_embedding_space("gemini", model, dimensions, "")
        }
        "openai-compatible" => {
            let o = embeddings.get("openaiCompatible")?;
            let model = o.get("model").and_then(serde_json::Value::as_str)?;
            let dimensions = json_integer(o.get("dims"))?;
            let document_prefix = o
                .get("documentPrefix")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            make_embedding_space("openai-compatible", model, dimensions, document_prefix)
        }
        _ => None,
    }
}

/// `Space` — the search-side reduction of an embedding space.
#[derive(Debug, Clone, PartialEq)]
pub struct Space {
    pub fingerprint: String,
    /// `acceptsLegacyGeminiRows`: untagged rows count as this space.
    pub legacy_gemini: bool,
}

impl Embeddings {
    /// `config.embeddings` (the loaded, camelCase block).
    pub fn of(config: &Config) -> Self {
        let block = &config.embeddings;
        let at = |provider: &str, key: &str| block.get(provider).and_then(|p| p.get(key));
        let text = |provider: &str, key: &str| -> String {
            at(provider, key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .into()
        };
        let int = |provider: &str, key: &str| -> i64 {
            at(provider, key)
                .and_then(Value::as_f64)
                .map_or(0, |n| n as i64)
        };
        match block.get("provider").and_then(Value::as_str) {
            Some("gemini") => Embeddings::Gemini {
                api_key: text("gemini", "apiKey"),
                model: text("gemini", "model"),
                dims: int("gemini", "dims"),
            },
            Some("openai-compatible") => {
                let o = "openaiCompatible";
                Embeddings::OpenAi {
                    base_url: text(o, "baseUrl"),
                    model: text(o, "model"),
                    api_key: text(o, "apiKey"),
                    dims: int(o, "dims"),
                    query_prefix: text(o, "queryPrefix"),
                    document_prefix: text(o, "documentPrefix"),
                    max_chunk_chars: Some(int(o, "maxChunkChars")).filter(|n| *n > 0),
                }
            }
            _ => Embeddings::None,
        }
    }

    /// `embeddingSpaceForConfig` over the resolved [`Embeddings`].
    pub fn space(&self) -> Option<Space> {
        let (provider, model, dims, prefix) = match self {
            Embeddings::None => return None,
            Embeddings::Gemini { model, dims, .. } => ("gemini", model, *dims, ""),
            Embeddings::OpenAi {
                model,
                dims,
                document_prefix,
                ..
            } => ("openai-compatible", model, *dims, document_prefix.as_str()),
        };
        let space = make_embedding_space(provider, model, dims, prefix)?;
        Some(Space {
            fingerprint: space.fingerprint,
            legacy_gemini: provider == "gemini" && model == "gemini-embedding-001" && dims == 1536,
        })
    }

    /// `documentChunkChars`: the character guard for note/KB embedding
    /// requests, `None` when the provider is `none`.
    pub fn document_chunk_chars(&self) -> Option<i64> {
        match self {
            Embeddings::None => None,
            Embeddings::Gemini { .. } => Some(DEFAULT_GEMINI_MAX_CHUNK_CHARS),
            Embeddings::OpenAi {
                max_chunk_chars, ..
            } => Some(match max_chunk_chars {
                Some(v) if *v > 0 => *v,
                _ => DEFAULT_OPENAI_COMPATIBLE_MAX_CHUNK_CHARS,
            }),
        }
    }

    /// True when `resolveEmbedders` gives a query embedder.
    pub fn has_query_embedder(&self) -> bool {
        self.space().is_some()
            && match self {
                Embeddings::None => false,
                Embeddings::Gemini { api_key, .. } => !api_key.is_empty(),
                Embeddings::OpenAi {
                    base_url, model, ..
                } => !base_url.is_empty() && !model.is_empty(),
            }
    }
}

#[derive(Debug)]
pub struct SearchConfig {
    pub embeddings: Embeddings,
    pub graph: GraphExpansionSettings,
    pub memory_db: PathBuf,
}

impl SearchConfig {
    pub fn of(config: &Config) -> Self {
        SearchConfig {
            embeddings: Embeddings::of(config),
            graph: super::retrieval::retrieval_settings_from_config(config.retrieval.as_ref())
                .graph_expansion,
            memory_db: config.memory_db_path.clone(),
        }
    }
}

/// `loadConfig()`; `None` when it cannot be read, with the error recorded.
pub fn resolve() -> Option<SearchConfig> {
    match crate::config::load(None) {
        Ok(config) => Some(SearchConfig::of(&config)),
        Err(e) => {
            crate::vault::resolve::fail(e.to_string());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn space_fingerprint_matches_typescript() {
        // makeEmbeddingSpace({provider:"gemini",model:"gemini-embedding-001",dimensions:1536})
        let e = Embeddings::Gemini {
            api_key: "k".into(),
            model: "gemini-embedding-001".into(),
            dims: 1536,
        };
        let s = e.space().unwrap();
        assert!(s.legacy_gemini);
        let canonical = r#"{"dimensions":1536,"documentPrefix":"","model":"gemini-embedding-001","provider":"gemini","version":1}"#;
        let hex: String = Sha256::digest(canonical.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(s.fingerprint, format!("v1:{hex}"));
        let o = Embeddings::OpenAi {
            base_url: "http://x".into(),
            model: "m".into(),
            api_key: String::new(),
            dims: 0,
            query_prefix: String::new(),
            document_prefix: String::new(),
            max_chunk_chars: None,
        };
        assert!(o.space().is_none(), "dims 0 has no space");
        assert!(!o.has_query_embedder());
    }

    #[test]
    fn embedding_space_for_config_matches_typescript() {
        let emb = serde_json::json!({
            "provider": "gemini",
            "gemini": { "model": "gemini-embedding-001", "dims": 1536 }
        });
        let s = embedding_space_for_config(&emb).unwrap();
        assert_eq!(s.provider, "gemini");
        assert_eq!(s.model, "gemini-embedding-001");
        assert_eq!(s.dimensions, 1536);
        assert_eq!(s.document_prefix, "");
        let canonical = r#"{"dimensions":1536,"documentPrefix":"","model":"gemini-embedding-001","provider":"gemini","version":1}"#;
        let hex: String = Sha256::digest(canonical.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(s.fingerprint, format!("v1:{hex}"));

        // openai-compatible keeps its documentPrefix in the canonical object.
        let o = serde_json::json!({
            "provider": "openai-compatible",
            "openaiCompatible": { "model": "text-embedding-3-small", "dims": 1536, "documentPrefix": "doc:" }
        });
        let os = embedding_space_for_config(&o).unwrap();
        assert_eq!(os.provider, "openai-compatible");
        assert_eq!(os.document_prefix, "doc:");
        let canonical = r#"{"dimensions":1536,"documentPrefix":"doc:","model":"text-embedding-3-small","provider":"openai-compatible","version":1}"#;
        let hex: String = Sha256::digest(canonical.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(os.fingerprint, format!("v1:{hex}"));

        // missing documentPrefix defaults to ""; dims 0, fractional dims and
        // an unknown provider have no space.
        let no_prefix = serde_json::json!({
            "provider": "openai-compatible",
            "openaiCompatible": { "model": "m", "dims": 8 }
        });
        assert_eq!(
            embedding_space_for_config(&no_prefix)
                .unwrap()
                .document_prefix,
            ""
        );
        let zero = serde_json::json!({
            "provider": "gemini",
            "gemini": { "model": "m", "dims": 0 }
        });
        assert!(embedding_space_for_config(&zero).is_none());
        let frac = serde_json::json!({
            "provider": "gemini",
            "gemini": { "model": "m", "dims": 1.5 }
        });
        assert!(embedding_space_for_config(&frac).is_none());
        let none = serde_json::json!({ "provider": "none" });
        assert!(embedding_space_for_config(&none).is_none());
        let no_model = serde_json::json!({
            "provider": "openai-compatible",
            "openaiCompatible": { "model": "", "dims": 8 }
        });
        assert!(embedding_space_for_config(&no_model).is_none());
    }

    #[test]
    fn a_turn_reads_its_own_personas_embeddings_and_a_memory_command_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let config_home = dir.path().join("config");
        let data_home = dir.path().join("data");
        let write = |path: PathBuf, model: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let text = format!(
                "[embeddings]\nprovider = 'gemini'\n[embeddings.gemini]\nmodel = '{model}'\n"
            );
            std::fs::write(path, text).unwrap();
        };
        let personas = data_home.join("phantombot").join("personas");
        write(personas.join("phantom").join("config.toml"), "first");
        write(personas.join("lena").join("config.toml"), "second");
        let scope = crate::engine_scope::EngineScope {
            config_home: config_home.display().to_string(),
            data_home: data_home.display().to_string(),
            state_home: dir.path().join("state").display().to_string(),
            log_sink: None,
            persona: None,
        };
        let model = |e: Embeddings| match e {
            Embeddings::Gemini { model, .. } => model,
            other => panic!("expected gemini, got {other:?}"),
        };
        crate::engine_scope::run_in_engine_scope(scope, || {
            let lena = crate::config::load::load_for_persona("lena").unwrap();
            assert_eq!(model(Embeddings::of(&lena)), "second");
            assert_eq!(model(resolve().unwrap().embeddings), "first");
        });
    }
}
