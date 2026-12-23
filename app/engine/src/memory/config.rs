//! The slice of `loadConfig()` that `memory search` reads: the embedding
//! provider and its key, `[retrieval.graph_expansion]`, and the memory
//! database path (src/config.ts `buildEmbeddingsConfig`,
//! `buildGraphExpansionConfig`, `containPlatformSlots`).
//!
//! `loadConfig()` is called without a persona, so the layer is the DEFAULT
//! persona's, merged over the host file, whatever persona is searched. Every
//! value TypeScript would coerce in a way that is not obviously the same here
//! (an env number that is not plain digits, an env boolean that is not one of
//! the four spellings), and every state in which TypeScript would print a
//! warning or rewrite the slots (a persona layer naming a host-only key,
//! embeddings on the PhantomOps endpoint), answers `None`: the command goes to TypeScript.

use crate::vault::resolve::Host;
use crate::vault::store::Undecryptable;
use sha2::{Digest, Sha256};
use std::path::PathBuf;

/// `PHANTOOPS_DEFAULT_BASE_URL` (src/lib/piCustomProvider.ts).
const PHANTOMOPS_BASE_URL: &str = "https://phantomops.app/api/v1";
const PHANTOMOPS_EMBEDDINGS_MODEL: &str = "phantomops/embeddings";

/// `HOST_ONLY_KEYS` (src/lib/personaConfig.ts): stripped, with a warning.
const HOST_ONLY_KEYS: [&str; 6] = [
    "default_persona",
    "autostart_personas",
    "autostart_modes",
    "update_channel",
    "personas_dir",
    "memory_db",
];

const GEMINI_KEY_ENV: &str = "PHANTOMBOT_GEMINI_API_KEY";
const OPENAI_KEY_ENV: &str = "PHANTOMBOT_OPENAI_COMPATIBLE_API_KEY";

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

#[derive(Debug, Clone, PartialEq)]
pub struct GraphExpansion {
    pub enabled: bool,
    pub hops: i64,
    pub max_add: i64,
}

#[derive(Debug)]
pub struct SearchConfig {
    pub embeddings: Embeddings,
    pub graph: GraphExpansion,
    pub memory_db: PathBuf,
}

/// A UTF-8 env value. `Err` = set but not UTF-8 (TypeScript decides).
fn env(name: &str) -> Result<Option<String>, ()> {
    match std::env::var(name) {
        Ok(v) => Ok(Some(v)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(()),
    }
}

/// `mergeToml`: tables recurse, everything else replaces.
fn merge(base: &toml::Table, over: &toml::Table) -> toml::Table {
    let mut out = base.clone();
    for (k, v) in over {
        match (out.get(k), v) {
            (Some(toml::Value::Table(a)), toml::Value::Table(b)) => {
                let m = merge(a, b);
                out.insert(k.clone(), toml::Value::Table(m));
            }
            _ => {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    out
}

/// `(x ?? {}) as Record`: anything but a table reads as empty.
fn table<'a>(t: &'a toml::Table, key: &str) -> Option<&'a toml::Table> {
    match t.get(key) {
        Some(toml::Value::Table(t)) => Some(t),
        _ => None,
    }
}

fn get<'a>(t: Option<&'a toml::Table>, key: &str) -> Option<&'a toml::Value> {
    t.and_then(|t| t.get(key))
}

/// `asString`.
fn as_string(v: Option<&toml::Value>) -> Option<String> {
    match v {
        Some(toml::Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

/// `asInt` on a TOML value: integers as they are, floats floored.
fn as_int(v: Option<&toml::Value>) -> Result<Option<i64>, ()> {
    match v {
        Some(toml::Value::Integer(i)) => Ok(Some(*i)),
        Some(toml::Value::Float(f)) if f.is_finite() => {
            let x = f.floor();
            if x.abs() < 9.0e15 {
                Ok(Some(x as i64))
            } else {
                Err(())
            }
        }
        Some(toml::Value::String(_)) => Err(()),
        _ => Ok(None),
    }
}

/// `asInt` on an env string, for the plain decimal spelling only.
fn env_int(name: &str) -> Result<Option<i64>, ()> {
    match env(name)? {
        None => Ok(None),
        Some(v) if !v.is_empty() && v.len() <= 15 && v.bytes().all(|b| b.is_ascii_digit()) => {
            Ok(Some(v.parse().map_err(|_| ())?))
        }
        Some(_) => Err(()),
    }
}

/// `asBool` on an env string.
fn env_bool(name: &str) -> Result<Option<bool>, ()> {
    match env(name)? {
        None => Ok(None),
        Some(v) => match crate::js::trim(&v).to_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(Some(true)),
            "0" | "false" | "no" | "off" => Ok(Some(false)),
            // Unrecognised falls through to TOML in TypeScript; kept.
            _ => Ok(None),
        },
    }
}

/// `readConfigSecretsFromVault` for the two embedding names: the default
/// persona's own vault, read directly. `None` when TypeScript would warn
/// (an unopenable vault, an undecryptable row).
fn vault_secrets(host: &Host) -> Option<(Option<String>, Option<String>)> {
    let dir = host.personas_dir.join(&host.default_persona);
    if !crate::vault::store::vault_path(&dir).exists() {
        return Some((None, None));
    }
    let vault = crate::vault::resolve::open(&dir)?;
    let read = |name: &str| -> Option<Option<String>> {
        match vault.get(name).ok()? {
            None => Some(None),
            Some(Err(Undecryptable)) => None,
            Some(Ok(v)) if v.is_empty() => Some(None),
            Some(Ok(v)) => Some(Some(v)),
        }
    };
    Some((read(GEMINI_KEY_ENV)?, read(OPENAI_KEY_ENV)?))
}

/// `personaEmbeddingKey`: vault, then the environment, then config.toml.
/// A config.toml key that loses is warned about, once per process.
fn embedding_key(
    env_name: &str,
    from_vault: Option<String>,
    from_toml: Option<String>,
) -> Option<Option<String>> {
    let vault_wins = from_vault.is_some();
    let resolved = match from_vault {
        Some(v) => Some(v),
        None => match env(env_name).ok()? {
            Some(v) if !v.is_empty() => Some(v),
            _ => from_toml.clone(),
        },
    };
    if let Some(t) = &from_toml {
        if !t.is_empty() && resolved.as_ref() != Some(t) {
            crate::config::load::warn_shadowed_embedding_key(env_name, vault_wins);
        }
    }
    Some(resolved)
}

fn norm_url(u: &str) -> &str {
    crate::js::trim(u).trim_end_matches('/')
}

pub fn resolve(host: &Host) -> Option<SearchConfig> {
    if HOST_ONLY_KEYS
        .iter()
        .any(|k| host.default_layer.contains_key(*k))
    {
        return None;
    }
    let toml = merge(&host.global, &host.default_layer);

    // memoryDbPath: hostLocationEnv (set wins), then the HOST file, then the
    // data dir.
    let memory_db = match env("PHANTOMBOT_MEMORY_DB").ok()? {
        Some(v) if v.is_empty() => return None,
        Some(v) => PathBuf::from(v),
        None => match host.global.get("memory_db") {
            Some(toml::Value::String(s)) if s.is_empty() => return None,
            Some(toml::Value::String(s)) => PathBuf::from(s),
            _ => crate::paths::xdg_data_home()
                .join("phantombot")
                .join("memory.sqlite"),
        },
    };

    let emb = table(&toml, "embeddings");
    let gemini = emb.and_then(|e| table(e, "gemini"));
    let openai =
        emb.and_then(|e| table(e, "openai_compatible").or_else(|| table(e, "openai-compatible")));
    // `openai_compatible ?? openai-compatible`: a present non-table under the
    // first name still shadows the second.
    let openai = match emb.and_then(|e| e.get("openai_compatible")) {
        Some(toml::Value::Table(t)) => Some(t),
        Some(_) => None,
        None => openai,
    };

    let (vault_gemini, vault_openai) = vault_secrets(host)?;
    let gemini_key = embedding_key(
        GEMINI_KEY_ENV,
        vault_gemini,
        as_string(get(gemini, "api_key")),
    )?;

    let provider = match as_string(get(emb, "provider")).as_deref() {
        Some(p @ ("gemini" | "openai-compatible" | "none")) => p.to_string(),
        _ if gemini_key.as_deref().is_some_and(|k| !k.is_empty()) => "gemini".into(),
        _ => "none".into(),
    };

    let embeddings = match provider.as_str() {
        "none" => Embeddings::None,
        "openai-compatible" => {
            let s = |env_name: &str, key: &str| -> Option<String> {
                Some(
                    env(env_name)
                        .ok()?
                        .or_else(|| as_string(get(openai, key)))
                        .unwrap_or_default(),
                )
            };
            let base_url = s("PHANTOMBOT_OPENAI_COMPATIBLE_BASE_URL", "base_url")?;
            let model = s("PHANTOMBOT_OPENAI_COMPATIBLE_MODEL", "model")?;
            let api_key = embedding_key(
                OPENAI_KEY_ENV,
                vault_openai,
                as_string(get(openai, "api_key")),
            )?
            .unwrap_or_default();
            let dims = match env_int("PHANTOMBOT_OPENAI_COMPATIBLE_DIMS").ok()? {
                Some(d) => d,
                None => as_int(get(openai, "dims")).ok()?.unwrap_or(0),
            };
            let query_prefix = s("PHANTOMBOT_OPENAI_COMPATIBLE_QUERY_PREFIX", "query_prefix")?;
            let document_prefix = s(
                "PHANTOMBOT_OPENAI_COMPATIBLE_DOCUMENT_PREFIX",
                "document_prefix",
            )?;
            // containPlatformSlots rewrites or turns off embeddings on the
            // PhantomOps endpoint, depending on the brain.
            if model == PHANTOMOPS_EMBEDDINGS_MODEL || norm_url(&base_url) == PHANTOMOPS_BASE_URL {
                return None;
            }
            let max_chunk_chars = as_int(get(openai, "max_chunk_chars")).ok()?;
            Embeddings::OpenAi {
                base_url,
                model,
                api_key,
                dims,
                query_prefix,
                document_prefix,
                max_chunk_chars,
            }
        }
        _ => Embeddings::Gemini {
            api_key: gemini_key.unwrap_or_default(),
            model: as_string(get(gemini, "model")).unwrap_or_else(|| "gemini-embedding-001".into()),
            dims: as_int(get(gemini, "dims")).ok()?.unwrap_or(1536),
        },
    };

    let retrieval = table(&toml, "retrieval");
    let ge = retrieval.and_then(|r| table(r, "graph_expansion"));
    let enabled = match env_bool("PHANTOMBOT_RETRIEVAL_GRAPH_EXPANSION_ENABLED").ok()? {
        Some(b) => b,
        None => match get(ge, "enabled") {
            Some(toml::Value::Boolean(b)) => *b,
            Some(toml::Value::String(_)) => return None,
            _ => true,
        },
    };
    let hops = match env_int("PHANTOMBOT_RETRIEVAL_GRAPH_HOPS").ok()? {
        Some(h) => h,
        None => as_int(get(ge, "hops")).ok()?.unwrap_or(1),
    };
    let max_add = match env_int("PHANTOMBOT_RETRIEVAL_GRAPH_MAX_ADD").ok()? {
        Some(m) => m,
        None => as_int(get(ge, "max_add")).ok()?.unwrap_or(3),
    };
    Some(SearchConfig {
        embeddings,
        graph: GraphExpansion {
            enabled,
            hops: hops.clamp(1, 3),
            max_add: max_add.clamp(0, 20),
        },
        memory_db,
    })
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
    fn merge_is_deep_and_replaces_scalars() {
        let a: toml::Table = "x = 1\n[e]\np = 'a'\nq = 'b'\n".parse().unwrap();
        let b: toml::Table = "[e]\np = 'c'\n".parse().unwrap();
        let m = merge(&a, &b);
        assert_eq!(m["e"]["p"].as_str(), Some("c"));
        assert_eq!(m["e"]["q"].as_str(), Some("b"));
        assert_eq!(m["x"].as_integer(), Some(1));
    }
}
