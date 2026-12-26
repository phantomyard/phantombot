//! R1 config loader — `loadConfig` + `loadConfigForPersona` (src/config.ts).
//!
//! Reads the host's global `config.toml`, the persona's own `config.toml`,
//! merges them per key (`applyPersonaLayer`), then applies the env layer and
//! builds the typed `Config`. Mirrors the TypeScript precedence exactly:
//! env > TOML > default everywhere except the harness env layer, where a
//! persona's OWN stated value beats the host's ambient var (phantombot#441).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Map, Value};

use crate::config::harness_bin_path::usable_persisted_bin;
use crate::config::harness_reconcile::{
    decide_legacy_pi, is_pi_engine_type, routing_is_configured, LegacyPiFacts,
};
use crate::config::persona_config::{
    merge_toml, persona_config_path, persona_env_suffix, read_config_toml, read_persona_toml,
    strip_host_only_keys,
};
use crate::config::pi_custom_provider::{PHANTOOPS_DEFAULT_BASE_URL, PHANTOOPS_PROVIDER};
use crate::config::pi_routing::{
    resolve_routing, ENV_CODING_MODEL, ENV_IMAGE_MODEL, ENV_PI_API_KEY, ENV_PI_PROVIDER,
    ENV_PRIMARY_MODEL,
};
use crate::engine_scope::{current_engine_scope, host_location_env};
use crate::js;
use crate::log;
use crate::memory::api::{MemError, Result};
use crate::memory::retrieval::retrieval_from_config;

use super::{
    ClaudeHarness, CodexHarness, Config, DecisionConsumer, DecisionJudge, DecisionModel,
    DurableFacts, FactSourceTier, HarnessInstance, Harnesses, PiHarness, PiRouting, Tick,
    DEFAULT_DURABLE_FACTS, DEFAULT_FACT_TIERS, LEASE_COMMIT_MARGIN_MS,
};

static NULL: Value = Value::Null;

// ─── small JS-ish value helpers ────────────────────────────────────────────

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn at<'a>(v: &'a Value, key: &str) -> &'a Value {
    v.get(key).unwrap_or(&NULL)
}

fn object<'a>(v: &'a Value, key: &str) -> &'a Value {
    let x = at(v, key);
    if x.is_object() {
        x
    } else {
        &NULL
    }
}

fn as_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::to_string)
}

fn str_at(v: &Value, key: &str) -> Option<String> {
    as_str(Some(at(v, key)))
}

/// `asInt` (src/config.ts): Number floor, or floor of a numeric string.
/// `Number("")` is 0 in JS, so an empty string floors to 0.
fn as_int_str(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return Some(0);
    }
    t.parse::<f64>()
        .ok()
        .filter(|n| n.is_finite())
        .map(|n| n.floor() as i64)
}

fn as_int(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n
            .as_f64()
            .filter(|f| f.is_finite())
            .map(|f| f.floor() as i64),
        Value::String(s) => as_int_str(s),
        _ => None,
    }
}

fn int_at(v: &Value, key: &str) -> Option<i64> {
    as_int(Some(at(v, key)))
}

fn as_number(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return Some(0.0);
            }
            t.parse::<f64>().ok().filter(|f| f.is_finite())
        }
        _ => None,
    }
}

fn as_bool(v: Option<&Value>) -> Option<bool> {
    match v? {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim().to_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn as_string_array(v: Option<&Value>) -> Option<Vec<String>> {
    let arr = v?.as_array()?;
    if !arr.iter().all(Value::is_string) {
        return None;
    }
    Some(
        arr.iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
    )
}

fn as_int_array(v: Option<&Value>) -> Option<Vec<i64>> {
    let arr = v?.as_array()?;
    Some(arr.iter().filter_map(|x| as_int(Some(x))).collect())
}

fn env_int(name: &str) -> Option<i64> {
    env(name).as_deref().and_then(as_int_str)
}

fn env_number(name: &str) -> Option<f64> {
    env(name)
        .as_deref()
        .and_then(|s| as_number(Some(&Value::String(s.to_string()))))
}

fn env_bool(name: &str) -> Option<bool> {
    env(name)
        .as_deref()
        .and_then(|s| as_bool(Some(&Value::String(s.to_string()))))
}

/// `routingIsConfigured` over a RAW JSON routing table (snake or camel keys).
fn routing_configured_json(routing: Option<&Value>) -> bool {
    let Some(Value::Object(r)) = routing else {
        return false;
    };
    if r.get("use_local_config").and_then(Value::as_bool) == Some(true)
        || r.get("useLocalConfig").and_then(Value::as_bool) == Some(true)
    {
        return false;
    }
    [
        "provider",
        "primary_model",
        "image_model",
        "coding_model",
        "primaryModel",
        "imageModel",
        "codingModel",
    ]
    .iter()
    .any(|k| {
        r.get(*k)
            .and_then(Value::as_str)
            .is_some_and(|s| !js::trim(s).is_empty())
    })
}

fn positive_int(v: Option<&Value>) -> Option<u64> {
    as_int(v).filter(|n| *n > 0).map(|n| n as u64)
}

fn clamp_int(n: f64, min: f64, max: f64) -> i64 {
    if !n.is_finite() {
        return min as i64;
    }
    n.max(min).min(max).floor() as i64
}

fn platform_name() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    }
}

// ─── XDG paths ─────────────────────────────────────────────────────────────

fn home_dir() -> PathBuf {
    for key in ["HOME", "USERPROFILE"] {
        if let Some(v) = env(key) {
            if !v.is_empty() {
                return PathBuf::from(v);
            }
        }
    }
    PathBuf::from(".")
}

fn xdg_config_home() -> PathBuf {
    if let Some(scope) = current_engine_scope() {
        return PathBuf::from(scope.config_home);
    }
    match env("XDG_CONFIG_HOME") {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => home_dir().join(".config"),
    }
}

fn xdg_data_home() -> PathBuf {
    if let Some(scope) = current_engine_scope() {
        return PathBuf::from(scope.data_home);
    }
    match env("XDG_DATA_HOME") {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => home_dir().join(".local").join("share"),
    }
}

// ─── TOML ⇄ JSON ───────────────────────────────────────────────────────────

fn toml_to_json(v: &toml::Value) -> Value {
    match v {
        toml::Value::String(s) => Value::String(s.clone()),
        toml::Value::Integer(i) => Value::from(*i),
        toml::Value::Float(f) => serde_json::Number::from_f64(*f)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        toml::Value::Boolean(b) => Value::Bool(*b),
        toml::Value::Datetime(d) => Value::String(d.to_string()),
        toml::Value::Array(a) => Value::Array(a.iter().map(toml_to_json).collect()),
        toml::Value::Table(t) => {
            let mut m = Map::new();
            for (k, val) in t {
                m.insert(k.clone(), toml_to_json(val));
            }
            Value::Object(m)
        }
    }
}

fn read_toml_file(path: &Path) -> Result<toml::Table> {
    read_config_toml(path).map_err(|e| MemError(format!("config: {}: {e}", path.display())))
}

/// `resolvePersonasDirSync()` (src/config.ts): resolve the personas root from
/// the global config.toml alone — no persona layer, no vault. For sync callers
/// that cannot `load` (CLI `acp install opencode` naming every local persona).
/// A missing or unreadable config.toml means defaults, like the TS.
pub fn resolve_personas_dir_sync() -> String {
    let config_path = host_location_env("PHANTOMBOT_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| xdg_config_home().join("phantombot").join("config.toml"));
    let global_toml = read_toml_file(&config_path).unwrap_or_default();
    personas_dir_from(&global_toml)
        .to_string_lossy()
        .into_owned()
}

fn personas_dir_from(global_toml: &toml::Table) -> PathBuf {
    if let Some(v) = host_location_env("PHANTOMBOT_PERSONAS_DIR") {
        return PathBuf::from(v);
    }
    if let Some(toml::Value::String(s)) = global_toml.get("personas_dir") {
        return PathBuf::from(s);
    }
    xdg_data_home().join("phantombot").join("personas")
}

// ─── deprecation warnings ──────────────────────────────────────────────────

fn toml_has_path(toml: &toml::Table, path: &[&str]) -> bool {
    let mut cur: Option<&toml::Value> = None;
    for (i, key) in path.iter().enumerate() {
        let table = if i == 0 {
            Some(toml)
        } else {
            match cur {
                Some(toml::Value::Table(t)) => Some(t),
                _ => None,
            }
        };
        let Some(table) = table else { return false };
        let Some(next) = table.get(*key) else {
            return false;
        };
        cur = Some(next);
    }
    cur.is_some()
}

/// `warnDeprecatedConfigKeys`: returns the dotted paths it warned about.
pub fn warn_deprecated_config_keys(toml: &toml::Table, config_path: &Path) -> Vec<String> {
    const DEPRECATED: [(&[&str], &str); 2] = [
        (
            &["harnesses", "pi", "max_payload_bytes"],
            "retired and ignored — pi streams its payload via temp files with no size ceiling. Remove it.",
        ),
        (
            &["turn_timeout_s"],
            "deprecated — replace with harness_idle_timeout_s and harness_hard_timeout_s.",
        ),
    ];
    let mut found = Vec::new();
    for (path, advice) in DEPRECATED {
        if !toml_has_path(toml, path) {
            continue;
        }
        let dotted = path.join(".");
        found.push(dotted.clone());
        log::warn(
            &format!(
                "DEPRECATED: {} still sets `{dotted}` — {advice}",
                config_path.display()
            ),
            &[],
        );
    }
    found
}

fn warn_once(flag: &AtomicBool, msg: &str) {
    if !flag.swap(true, Ordering::SeqCst) {
        log::warn(msg, &[]);
    }
}

// ─── applyPersonaLayer ─────────────────────────────────────────────────────

/// `applyPersonaLayer` (src/config.ts): merge the persona's TOML over the
/// host globals with the two corrections a plain deep merge cannot make —
/// the persona's own `[harnesses].chain` beats the legacy
/// `[harnesses.personas.<name>]` entry, and a non-default persona never
/// inherits the global `[channels.telegram]` account (its account is
/// rebuilt from its legacy routing entry + its own file only).
pub fn apply_persona_layer(
    global_toml: &toml::Table,
    persona_toml: &toml::Table,
    persona: &str,
    is_default: bool,
) -> toml::Table {
    let mut merged = merge_toml(global_toml, persona_toml);

    let states_own_chain = persona_toml
        .get("harnesses")
        .and_then(toml::Value::as_table)
        .and_then(|h| h.get("chain"))
        .is_some_and(toml::Value::is_array);
    if states_own_chain {
        if let Some(toml::Value::Table(harnesses)) = merged.get_mut("harnesses") {
            if let Some(toml::Value::Table(personas)) = harnesses.get_mut("personas") {
                personas.remove(persona);
            }
        }
    }

    if !is_default {
        if let Some(toml::Value::Table(channels)) = merged.get_mut("channels") {
            let merged_telegram = channels
                .get("telegram")
                .and_then(toml::Value::as_table)
                .cloned();
            let global_routing = merged_telegram
                .as_ref()
                .and_then(|t| t.get("personas"))
                .and_then(toml::Value::as_table)
                .cloned();
            let legacy_entry = global_routing
                .as_ref()
                .and_then(|r| r.get(persona))
                .and_then(toml::Value::as_table)
                .cloned();
            let own_telegram = persona_toml
                .get("channels")
                .and_then(toml::Value::as_table)
                .and_then(|c| c.get("telegram"))
                .and_then(toml::Value::as_table)
                .cloned();
            let own_routing = own_telegram
                .as_ref()
                .and_then(|t| t.get("personas"))
                .and_then(toml::Value::as_table)
                .cloned();
            let routing = own_routing.or(global_routing);

            let account: Option<toml::Table> = if legacy_entry.is_some() || own_telegram.is_some() {
                let mut acct = toml::Table::new();
                if let Some(l) = &legacy_entry {
                    for (k, v) in l {
                        acct.insert(k.clone(), v.clone());
                    }
                }
                if let Some(o) = &own_telegram {
                    for (k, v) in o {
                        acct.insert(k.clone(), v.clone());
                    }
                }
                acct.remove("personas");
                Some(acct)
            } else {
                None
            };

            match (account, routing) {
                (Some(acct), routing) => {
                    let mut tel = acct;
                    if let Some(r) = routing {
                        tel.insert("personas".into(), toml::Value::Table(r));
                    }
                    channels.insert("telegram".into(), toml::Value::Table(tel));
                }
                (None, Some(r)) => {
                    let mut tel = toml::Table::new();
                    tel.insert("personas".into(), toml::Value::Table(r));
                    channels.insert("telegram".into(), toml::Value::Table(tel));
                }
                (None, None) => {
                    channels.remove("telegram");
                }
            }
        }
    }

    merged
}

// ─── vault secret reads ────────────────────────────────────────────────────

fn read_config_secrets_from_vault(
    persona_dir: &Path,
    names: &[String],
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if !crate::vault::store::vault_path(persona_dir).exists() {
        return out;
    }
    let Some(secret) = crate::vault::identity::read_secret(persona_dir) else {
        return out;
    };
    let vault = match crate::vault::store::Vault::open_existing(persona_dir, &secret) {
        Ok(v) => v,
        Err(e) => {
            log::warn(
                "config: vault secret read failed",
                &[("error", Value::String(e.to_string()))],
            );
            return out;
        }
    };
    let mut seen = BTreeSet::new();
    for name in names {
        if !seen.insert(name.clone()) {
            continue;
        }
        if let Ok(Some(Ok(value))) = vault.get(name) {
            if !value.is_empty() {
                out.insert(name.clone(), value);
            }
        }
    }
    out
}

fn ambient_config_secret(name: &str, persona_dir: &Path) -> Option<String> {
    let value = env(name)?;
    if value.is_empty() {
        return None;
    }
    let dir = persona_dir.to_string_lossy();
    if !crate::vault::tracking::is_vault_injected_env_key(name)
        || crate::vault::tracking::is_vault_loaded_persona_dir(&dir)
    {
        Some(value)
    } else {
        None
    }
}

fn warned_shadowed_embedding_keys() -> &'static Mutex<BTreeSet<String>> {
    static WARNED: OnceLock<Mutex<BTreeSet<String>>> = OnceLock::new();
    WARNED.get_or_init(|| Mutex::new(BTreeSet::new()))
}

pub(crate) fn warn_shadowed_embedding_key(env_name: &str, from_vault: bool) {
    let mut guard = warned_shadowed_embedding_keys()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !guard.insert(env_name.to_string()) {
        return;
    }
    drop(guard);
    log::warn(
        &format!(
            "config: embeddings api_key in config.toml is being overridden; the key in use comes from {} ({env_name}). Update it there, or clear it, to change the key in use.",
            if from_vault {
                "this persona's vault"
            } else {
                "the environment"
            }
        ),
        &[],
    );
}

fn persona_embedding_key(
    env_name: &str,
    from_vault: Option<&str>,
    from_toml: Option<&str>,
    persona_dir: &Path,
) -> Option<String> {
    if let Some(v) = from_vault {
        return Some(v.to_string());
    }
    let from_env = ambient_config_secret(env_name, persona_dir);
    let resolved = from_env.or_else(|| from_toml.map(str::to_string));
    if let Some(t) = from_toml {
        if !t.is_empty() && resolved.as_deref() != Some(t) {
            warn_shadowed_embedding_key(env_name, false);
        }
    }
    resolved
}

// ─── builders ──────────────────────────────────────────────────────────────

const GEMINI_KEY_ENV: &str = "PHANTOMBOT_GEMINI_API_KEY";
const OPENAI_COMPAT_KEY_ENV: &str = "PHANTOMBOT_OPENAI_COMPATIBLE_API_KEY";
const DEFAULT_OPENAI_COMPATIBLE_MAX_CHUNK_CHARS: i64 = 5_000;

fn build_embeddings_config(
    toml_embeddings: &Value,
    toml_gemini: &Value,
    toml_openai: &Value,
    persona_dir: &Path,
    gemini_vault: Option<&str>,
    openai_vault: Option<&str>,
) -> Value {
    let api_key = persona_embedding_key(
        GEMINI_KEY_ENV,
        gemini_vault,
        str_at(toml_gemini, "api_key").as_deref(),
        persona_dir,
    );
    let configured = str_at(toml_embeddings, "provider");
    let provider = match configured.as_deref() {
        Some("gemini") => "gemini",
        Some("openai-compatible") => "openai-compatible",
        Some("none") => "none",
        _ => {
            if api_key.is_some() {
                "gemini"
            } else {
                "none"
            }
        }
    };
    if provider == "none" {
        return json!({ "provider": "none" });
    }
    if provider == "openai-compatible" {
        let oai_key = persona_embedding_key(
            OPENAI_COMPAT_KEY_ENV,
            openai_vault,
            str_at(toml_openai, "api_key").as_deref(),
            persona_dir,
        );
        let dims = env_int("PHANTOMBOT_OPENAI_COMPATIBLE_DIMS")
            .or_else(|| int_at(toml_openai, "dims"))
            .unwrap_or(0);
        return json!({
            "provider": "openai-compatible",
            "openaiCompatible": {
                "baseUrl": env("PHANTOMBOT_OPENAI_COMPATIBLE_BASE_URL")
                    .or_else(|| str_at(toml_openai, "base_url"))
                    .unwrap_or_default(),
                "model": env("PHANTOMBOT_OPENAI_COMPATIBLE_MODEL")
                    .or_else(|| str_at(toml_openai, "model"))
                    .unwrap_or_default(),
                "apiKey": oai_key.unwrap_or_default(),
                "dims": dims,
                "queryPrefix": env("PHANTOMBOT_OPENAI_COMPATIBLE_QUERY_PREFIX")
                    .or_else(|| str_at(toml_openai, "query_prefix"))
                    .unwrap_or_default(),
                "documentPrefix": env("PHANTOMBOT_OPENAI_COMPATIBLE_DOCUMENT_PREFIX")
                    .or_else(|| str_at(toml_openai, "document_prefix"))
                    .unwrap_or_default(),
                "maxChunkChars": int_at(toml_openai, "max_chunk_chars")
                    .unwrap_or(DEFAULT_OPENAI_COMPATIBLE_MAX_CHUNK_CHARS),
            }
        });
    }
    json!({
        "provider": "gemini",
        "gemini": {
            "apiKey": api_key.unwrap_or_default(),
            "model": str_at(toml_gemini, "model").unwrap_or_else(|| "gemini-embedding-001".into()),
            "dims": int_at(toml_gemini, "dims").unwrap_or(1536),
        }
    })
}

fn has_decision_model_env() -> bool {
    std::env::vars().any(|(k, _)| k.starts_with("PHANTOMBOT_JEV_") && k != "PHANTOMBOT_JEV_API_KEY")
}

const DECISION_MODEL_DEFAULT_MODEL: &str = "typesafe/jev-1.13";
const DECISION_MODEL_OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
const DECISION_MODEL_TYPESAFE_BASE_URL: &str = "https://api.typesafe.ai/v1";
const DECISION_MODEL_DEFAULT_KEY_ENV: &str = "PHANTOMBOT_JEV_API_KEY";
const DECISION_MODEL_JUDGE_DEFAULT_THRESHOLD: f64 = 90.0;
const DECISION_MODEL_JUDGE_DEFAULT_TIMEOUT_MS: i64 = 4_000;
const DECISION_MODEL_ROUTER_DEFAULT_TIMEOUT_MS: i64 = 800;

fn build_decision_model_config(
    toml_jev: &Value,
    persona_dir: &Path,
    vault_secrets: &BTreeMap<String, String>,
) -> Result<Option<DecisionModel>> {
    let is_empty = toml_jev.as_object().is_none_or(Map::is_empty);
    if is_empty && !has_decision_model_env() {
        return Ok(None);
    }
    if at(toml_jev, "api_key").is_object() || !at(toml_jev, "api_key").is_null() {
        log::warn(
            &format!(
                "config: [jev] api_key in config.toml is ignored — decision-model keys live in the vault ({DECISION_MODEL_DEFAULT_KEY_ENV} or the configured key_env). Run `phantombot decision-model` to store it properly, and remove it from the file."
            ),
            &[],
        );
    }
    let toml_judge = object(toml_jev, "judge");
    let toml_router = object(toml_jev, "router");
    let judge_enabled = env_bool("PHANTOMBOT_JEV_JUDGE")
        .or_else(|| as_bool(Some(at(toml_judge, "enabled"))))
        .unwrap_or(false);
    let router_enabled = env_bool("PHANTOMBOT_JEV_ROUTER")
        .or_else(|| as_bool(Some(at(toml_router, "enabled"))))
        .unwrap_or(false);

    let stated_provider_raw =
        env("PHANTOMBOT_JEV_PROVIDER").or_else(|| str_at(toml_jev, "provider"));
    let stated_provider = stated_provider_raw
        .as_deref()
        .map(|s| s.trim().to_lowercase());
    let known_transport = matches!(
        stated_provider.as_deref(),
        Some("typesafe") | Some("openrouter")
    );
    let unknown_provider_name = stated_provider_raw
        .as_deref()
        .filter(|_| !known_transport)
        .map(|s| s.trim().to_string());
    let explicit_base_url = env("PHANTOMBOT_JEV_BASE_URL").or_else(|| str_at(toml_jev, "base_url"));
    if let Some(unknown) = &unknown_provider_name {
        if explicit_base_url.is_none() && (judge_enabled || router_enabled) {
            return Err(MemError(format!(
                "config: [jev] provider '{unknown}' is not a known transport (typesafe | openrouter) and no base_url is set — refusing to guess an endpoint for a credential meant for another vendor. Set base_url to that vendor's decisions endpoint (its model id in `model`, its credential name in `key_env`), or use one of the known providers."
            )));
        }
        let platform = unknown.to_lowercase() == PHANTOOPS_PROVIDER && explicit_base_url.is_some();
        if !platform {
            log::warn(
                &format!(
                    "config: [jev] provider '{unknown}' is not a known transport (typesafe | openrouter) — reading it over the OpenRouter-style transport{}. The stated name is kept as written.",
                    match &explicit_base_url {
                        Some(u) => format!(" at the configured base_url {u}. "),
                        None => ", and with both consumers off no call is made. ".to_string(),
                    }
                ),
                &[],
            );
        }
    }
    let provider = if stated_provider.as_deref() == Some("typesafe") {
        "typesafe"
    } else {
        "openrouter"
    };
    let key_env = env("PHANTOMBOT_JEV_KEY_ENV")
        .or_else(|| str_at(toml_jev, "key_env"))
        .unwrap_or_else(|| DECISION_MODEL_DEFAULT_KEY_ENV.to_string());
    let base_url = explicit_base_url.or_else(|| {
        if unknown_provider_name.is_some() {
            None
        } else if provider == "openrouter" {
            Some(DECISION_MODEL_OPENROUTER_BASE_URL.to_string())
        } else {
            Some(DECISION_MODEL_TYPESAFE_BASE_URL.to_string())
        }
    });
    let api_key = vault_secrets
        .get(&key_env)
        .cloned()
        .or_else(|| ambient_config_secret(&key_env, persona_dir));

    let judge_threshold = as_int(Some(at(toml_judge, "threshold")))
        .map(|n| n as f64)
        .unwrap_or(DECISION_MODEL_JUDGE_DEFAULT_THRESHOLD);
    if !(0.0..=100.0).contains(&judge_threshold) {
        return Err(MemError(format!(
            "config: [jev.judge] threshold must be 0..100, got {judge_threshold}"
        )));
    }
    let judge_timeout_ms =
        int_at(toml_judge, "timeout_ms").unwrap_or(DECISION_MODEL_JUDGE_DEFAULT_TIMEOUT_MS);
    if judge_timeout_ms <= 0 || judge_timeout_ms > 30_000 {
        return Err(MemError(format!(
            "config: [jev.judge] timeout_ms must be 1..30000, got {judge_timeout_ms}"
        )));
    }
    let router_timeout_ms =
        int_at(toml_router, "timeout_ms").unwrap_or(DECISION_MODEL_ROUTER_DEFAULT_TIMEOUT_MS);
    if router_timeout_ms <= 0 || router_timeout_ms > 30_000 {
        return Err(MemError(format!(
            "config: [jev.router] timeout_ms must be 1..30000, got {router_timeout_ms}"
        )));
    }

    Ok(Some(DecisionModel {
        provider: provider.to_string(),
        stated_provider: unknown_provider_name,
        model: env("PHANTOMBOT_JEV_MODEL")
            .or_else(|| str_at(toml_jev, "model"))
            .unwrap_or_else(|| DECISION_MODEL_DEFAULT_MODEL.to_string()),
        base_url,
        key_env,
        api_key,
        judge: DecisionJudge {
            enabled: judge_enabled,
            timeout_ms: judge_timeout_ms as u64,
            threshold: judge_threshold,
        },
        router: DecisionConsumer {
            enabled: router_enabled,
            timeout_ms: router_timeout_ms as u64,
        },
    }))
}

// ─── voice ─────────────────────────────────────────────────────────────────

const DEFAULT_STT_TIMEOUT_MS: f64 = 60_000.0;

fn build_legacy_voice_config(toml_voice: &Value) -> Value {
    let provider = str_at(toml_voice, "provider").unwrap_or_else(|| "none".into());
    let stt_timeout_ms =
        as_number(Some(at(toml_voice, "stt_timeout_ms"))).unwrap_or(DEFAULT_STT_TIMEOUT_MS);
    if provider == "elevenlabs" {
        let e = object(toml_voice, "elevenlabs");
        return json!({
            "provider": "elevenlabs",
            "sttTimeoutMs": stt_timeout_ms,
            "elevenlabs": {
                "voiceId": str_at(e, "voice_id").unwrap_or_default(),
                "modelId": str_at(e, "model_id").unwrap_or_else(|| "eleven_turbo_v2_5".into()),
                "stability": as_number(Some(at(e, "stability"))).unwrap_or(1.0),
                "similarityBoost": as_number(Some(at(e, "similarity_boost"))).unwrap_or(0.7),
                "style": as_number(Some(at(e, "style"))).unwrap_or(0.8),
            }
        });
    }
    if provider == "openai-compatible" || provider == "openai" {
        let o = if provider == "openai-compatible" {
            let a = at(toml_voice, "openai_compatible");
            if a.is_object() {
                a
            } else {
                at(toml_voice, "openai-compatible")
            }
        } else {
            at(toml_voice, "openai")
        };
        let settings = if o.is_object() { o } else { &NULL };
        let base_url = str_at(settings, "base_url")
            .unwrap_or_else(|| crate::voice::OPENAI_BASE_URL.to_string());
        let key_env = str_at(settings, "key_env")
            .unwrap_or_else(|| crate::voice::open_ai_compatible_key_env(&base_url).to_string());
        return json!({
            "provider": "openai-compatible",
            "sttTimeoutMs": stt_timeout_ms,
            "openaiCompatible": {
                "baseUrl": base_url,
                "keyEnv": key_env,
                "sttModel": str_at(settings, "stt_model").unwrap_or_else(|| "whisper-1".into()),
                "ttsModel": str_at(settings, "tts_model")
                    .or_else(|| str_at(settings, "model"))
                    .unwrap_or_else(|| "gpt-4o-mini-tts".into()),
                "voice": str_at(settings, "voice").unwrap_or_else(|| "nova".into()),
                "speed": as_number(Some(at(settings, "speed"))).unwrap_or(1.0),
            }
        });
    }
    if provider == "azure_edge" {
        let a = object(toml_voice, "azure_edge");
        return json!({
            "provider": "azure_edge",
            "sttTimeoutMs": stt_timeout_ms,
            "azure_edge": {
                "voice": str_at(a, "voice").unwrap_or_else(|| "en-US-JennyNeural".into()),
                "rate": str_at(a, "rate").unwrap_or_else(|| "+0%".into()),
                "pitch": str_at(a, "pitch").unwrap_or_else(|| "+0Hz".into()),
            }
        });
    }
    json!({ "provider": "none", "sttTimeoutMs": stt_timeout_ms })
}

fn build_voice_config(toml_voice: &Value) -> Value {
    let mut out = build_legacy_voice_config(toml_voice);
    for direction in ["tts", "stt"] {
        if let Some(v) = at(toml_voice, direction).as_object() {
            let mut d = Map::new();
            d.insert(
                "enabled".into(),
                Value::Bool(v.get("enabled").and_then(Value::as_bool) == Some(true)),
            );
            if let Some(s) = v.get("provider").and_then(Value::as_str) {
                d.insert("provider".into(), Value::String(s.to_string()));
            }
            if let Some(s) = v.get("base_url").and_then(Value::as_str) {
                d.insert("baseUrl".into(), Value::String(s.to_string()));
            }
            if let Some(s) = v.get("key_env").and_then(Value::as_str) {
                d.insert("keyEnv".into(), Value::String(s.to_string()));
            }
            if let Some(s) = v.get("model").and_then(Value::as_str) {
                d.insert("model".into(), Value::String(s.to_string()));
            }
            if let Some(s) = v.get("voice").and_then(Value::as_str) {
                d.insert("voice".into(), Value::String(s.to_string()));
            }
            if let Some(n) = as_number(v.get("speed")) {
                d.insert("speed".into(), json!(n));
            }
            out[direction] = Value::Object(d);
        }
    }
    out
}

// ─── telegram ──────────────────────────────────────────────────────────────

fn states_telegram_account(table: Option<&Value>) -> bool {
    let Some(Value::Object(m)) = table else {
        return false;
    };
    m.is_empty() || m.contains_key("token") || m.contains_key("allowed_user_ids")
}

fn parse_group_persona_names(raw: Option<&str>) -> Option<Vec<String>> {
    let raw = raw?;
    let names: Vec<String> = raw
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if names.is_empty() {
        None
    } else {
        Some(names)
    }
}

fn clamp_poll_timeout(s: Option<i64>) -> i64 {
    let s = s.unwrap_or(30) as f64;
    if !s.is_finite() {
        return 30;
    }
    s.clamp(1.0, 50.0).floor() as i64
}

fn allowed_ids_from_env(name: &str) -> Option<Vec<i64>> {
    let raw = env(name)?;
    Some(
        raw.split(',')
            .filter_map(|s| {
                let t = s.trim();
                let n = if t.is_empty() {
                    0.0
                } else {
                    t.parse::<f64>().ok()?
                };
                if n.is_finite() && n.fract() == 0.0 {
                    Some(n as i64)
                } else {
                    None
                }
            })
            .collect(),
    )
}

fn build_telegram_config(
    toml_telegram: &Value,
    env_suffix: Option<&str>,
    secret: &dyn Fn(&str) -> Option<String>,
) -> Option<Value> {
    let sfx = match env_suffix {
        Some(s) => format!("_{s}"),
        None => String::new(),
    };
    let token =
        secret(&format!("TELEGRAM_BOT_TOKEN{sfx}")).or_else(|| str_at(toml_telegram, "token"))?;

    let poll_timeout_s = clamp_poll_timeout(
        env_int(&format!("PHANTOMBOT_TELEGRAM_POLL_S{sfx}"))
            .or_else(|| int_at(toml_telegram, "poll_timeout_s")),
    );
    let allowed_user_ids = allowed_ids_from_env(&format!("PHANTOMBOT_TELEGRAM_ALLOWED_USERS{sfx}"))
        .or_else(|| as_int_array(Some(at(toml_telegram, "allowed_user_ids"))))
        .unwrap_or_default();
    let group_persona_names = parse_group_persona_names(
        env(&format!("PHANTOMBOT_TELEGRAM_GROUP_PERSONAS{sfx}")).as_deref(),
    )
    .or_else(|| as_string_array(Some(at(toml_telegram, "group_persona_names"))))
    .unwrap_or_default();

    Some(json!({
        "token": token,
        "pollTimeoutS": poll_timeout_s,
        "allowedUserIds": allowed_user_ids,
        "groupPersonaNames": group_persona_names,
    }))
}

fn build_telegram_personas_config(
    toml_telegram: &Value,
    secret: &dyn Fn(&str) -> Option<String>,
) -> Option<Value> {
    let personas = at(toml_telegram, "personas").as_object()?;
    let mut out = Map::new();
    for (persona_name, raw) in personas {
        let Some(entry) = raw.as_object() else {
            continue;
        };
        let Ok(suffix) = persona_env_suffix(persona_name) else {
            continue;
        };
        let token = secret(&format!("TELEGRAM_BOT_TOKEN_{suffix}")).or_else(|| {
            entry
                .get("token")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
        let Some(token) = token else {
            log::warn(
                &format!(
                    "config: channels.telegram.personas.{persona_name} has no token — skipping (set TELEGRAM_BOT_TOKEN_{suffix} or token = \"...\")"
                ),
                &[],
            );
            continue;
        };
        let poll_timeout_s = clamp_poll_timeout(
            env_int(&format!("PHANTOMBOT_TELEGRAM_POLL_S_{suffix}"))
                .or_else(|| as_int(entry.get("poll_timeout_s"))),
        );
        let allowed_user_ids =
            allowed_ids_from_env(&format!("PHANTOMBOT_TELEGRAM_ALLOWED_USERS_{suffix}"))
                .or_else(|| as_int_array(entry.get("allowed_user_ids")))
                .unwrap_or_default();
        let group_persona_names = parse_group_persona_names(
            env(&format!("PHANTOMBOT_TELEGRAM_GROUP_PERSONAS_{suffix}")).as_deref(),
        )
        .or_else(|| as_string_array(entry.get("group_persona_names")))
        .unwrap_or_default();
        out.insert(
            persona_name.clone(),
            json!({
                "token": token,
                "pollTimeoutS": poll_timeout_s,
                "allowedUserIds": allowed_user_ids,
                "groupPersonaNames": group_persona_names,
            }),
        );
    }
    if out.is_empty() {
        None
    } else {
        Some(Value::Object(out))
    }
}

// ─── misc small builders ───────────────────────────────────────────────────

fn build_p2p_config(toml_p2p: &Value) -> Value {
    let enabled = env_bool("PHANTOMBOT_P2P_ENABLED")
        .or_else(|| as_bool(Some(at(toml_p2p, "enabled"))))
        .unwrap_or(true);
    let stun_servers: Vec<String> = match env("PHANTOMBOT_P2P_STUN") {
        Some(raw) => raw
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        None => as_string_array(Some(at(toml_p2p, "stun_servers"))).unwrap_or_else(|| {
            vec![
                "stun:stun.l.google.com:19302".to_string(),
                "stun:stun1.l.google.com:19302".to_string(),
            ]
        }),
    };
    json!({ "enabled": enabled, "stunServers": stun_servers })
}

fn build_telegram_streaming_config(toml_telegram: &Value) -> Value {
    let s = object(toml_telegram, "streaming");
    let t = |v: Option<i64>, d: i64| v.unwrap_or(d) as f64;
    json!({
        "narrationFlushMs": clamp_int(t(env_int("PHANTOMBOT_TELEGRAM_NARRATION_FLUSH_MS")
            .or_else(|| int_at(s, "narration_flush_ms")), 4500), 500.0, 30_000.0),
        "bubbleMaxSentences": clamp_int(t(env_int("PHANTOMBOT_TELEGRAM_BUBBLE_MAX_SENTENCES")
            .or_else(|| int_at(s, "bubble_max_sentences")), 4), 1.0, 20.0),
        "bubbleMaxChars": clamp_int(t(env_int("PHANTOMBOT_TELEGRAM_BUBBLE_MAX_CHARS")
            .or_else(|| int_at(s, "bubble_max_chars")), 700), 100.0, 3500.0),
        "bubbleDelayMs": clamp_int(t(env_int("PHANTOMBOT_TELEGRAM_BUBBLE_DELAY_MS")
            .or_else(|| int_at(s, "bubble_delay_ms")), 800), 0.0, 10_000.0),
    })
}

fn build_prompt_cache_config(toml_prompt_cache: &Value) -> Value {
    let configured_max = env_int("PHANTOMBOT_PROMPT_CACHE_MAX_EPOCH_BYTES")
        .or_else(|| int_at(toml_prompt_cache, "max_epoch_bytes"));
    let max_epoch_bytes = match configured_max {
        Some(n) if n > 0 => n,
        _ => super::DEFAULT_PROMPT_CACHE.max_epoch_bytes as i64,
    };
    json!({
        "enabled": env_bool("PHANTOMBOT_PROMPT_CACHE_ENABLED")
            .or_else(|| as_bool(Some(at(toml_prompt_cache, "enabled"))))
            .unwrap_or(super::DEFAULT_PROMPT_CACHE.enabled),
        "maxEpochBytes": max_epoch_bytes,
    })
}

fn parse_autostart_personas(global_toml: &Value) -> Vec<String> {
    let raw: Vec<String> = match env("PHANTOMBOT_AUTOSTART_PERSONAS") {
        Some(v) => v.split(',').map(|s| s.to_string()).collect(),
        None => match at(global_toml, "autostart_personas") {
            Value::Array(a) => a
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
            other => {
                if !other.is_null() {
                    log::warn(
                        "config: autostart_personas must be an array of persona names — ignoring",
                        &[],
                    );
                }
                return Vec::new();
            }
        },
    };
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for entry in raw {
        let name = entry.trim().to_string();
        if name.is_empty() || !seen.insert(name.clone()) {
            continue;
        }
        out.push(name);
    }
    out
}

fn parse_autostart_modes(global_toml: &Value) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(m) = at(global_toml, "autostart_modes").as_object() {
        for (name, mode) in m {
            match mode.as_str() {
                Some("login") | Some("boot") => {
                    out.insert(name.clone(), mode.as_str().unwrap().to_string());
                }
                Some(_) => log::warn(
                    &format!(
                        "config: autostart_modes.{name} must be \"login\" or \"boot\" — ignoring"
                    ),
                    &[],
                ),
                None => {
                    if !mode.is_null() {
                        log::warn(
                            &format!("config: autostart_modes.{name} must be \"login\" or \"boot\" — ignoring"),
                            &[],
                        );
                    }
                }
            }
        }
    }
    out
}

fn build_durable_facts_config(toml_df: &Value, harness_hard_timeout_ms: u64) -> DurableFacts {
    let d = DEFAULT_DURABLE_FACTS;
    let enabled = env_bool("PHANTOMBOT_DURABLE_FACTS_ENABLED")
        .or_else(|| as_bool(Some(at(toml_df, "enabled"))))
        .unwrap_or(d.enabled);
    let max_injected = env_int("PHANTOMBOT_DURABLE_FACTS_MAX_INJECTED")
        .or_else(|| int_at(toml_df, "max_injected"))
        .unwrap_or(d.max_injected as i64);
    let min_confidence = env_number("PHANTOMBOT_DURABLE_FACTS_MIN_CONFIDENCE")
        .or_else(|| as_number(Some(at(toml_df, "min_confidence"))))
        .unwrap_or(d.min_confidence);
    let max_extract_per_turn = env_int("PHANTOMBOT_DURABLE_FACTS_MAX_EXTRACT_PER_TURN")
        .or_else(|| int_at(toml_df, "max_extract_per_turn"))
        .unwrap_or(d.max_extract_per_turn as i64);
    let lease_ms = env_int("PHANTOMBOT_DURABLE_FACTS_LEASE_MS")
        .or_else(|| int_at(toml_df, "lease_ms"))
        .unwrap_or(d.lease_ms as i64);
    let inject_floor = env_number("PHANTOMBOT_DURABLE_FACTS_INJECT_FLOOR")
        .or_else(|| as_number(Some(at(toml_df, "inject_floor"))))
        .unwrap_or(d.inject_floor);
    let debug = env_bool("PHANTOMBOT_DURABLE_FACTS_DEBUG")
        .or_else(|| as_bool(Some(at(toml_df, "debug"))))
        .unwrap_or(d.debug);

    let mut tiers = DEFAULT_FACT_TIERS;
    let tiers_toml = object(toml_df, "tiers");
    for source in ["principal", "self_observed", "other", "unverified"] {
        let base: FactSourceTier = match source {
            "principal" => tiers.principal,
            "self_observed" => tiers.self_observed,
            "other" => tiers.other,
            _ => tiers.unverified,
        };
        let o = object(tiers_toml, source);
        let weight = as_number(Some(at(o, "weight"))).unwrap_or(base.weight);
        let half_life_days =
            as_number(Some(at(o, "half_life_days"))).unwrap_or(base.half_life_days);
        let max_age_days = as_number(Some(at(o, "max_age_days"))).unwrap_or(base.max_age_days);
        let tier = FactSourceTier {
            weight: weight.clamp(0.0, 1.0),
            half_life_days: half_life_days.max(1.0),
            max_age_days: max_age_days.max(1.0),
        };
        match source {
            "principal" => tiers.principal = tier,
            "self_observed" => tiers.self_observed = tier,
            "other" => tiers.other = tier,
            _ => tiers.unverified = tier,
        }
    }

    DurableFacts {
        enabled,
        tiers,
        inject_floor: inject_floor.clamp(0.0, 1.0),
        debug,
        max_injected: max_injected.clamp(0, 100) as usize,
        min_confidence: min_confidence.clamp(0.0, 1.0),
        max_extract_per_turn: max_extract_per_turn.clamp(1, 100) as usize,
        lease_ms: (1000u64)
            .max(harness_hard_timeout_ms + LEASE_COMMIT_MARGIN_MS)
            .max(lease_ms.max(0) as u64),
    }
}

fn build_turn_indexing_json(raw_retrieval: &Value) -> Value {
    let ti = object(raw_retrieval, "turn_indexing");
    let d_enabled = true;
    let enabled = env_bool("PHANTOMBOT_RETRIEVAL_TURN_INDEXING_ENABLED")
        .or_else(|| as_bool(Some(at(ti, "enabled"))))
        .unwrap_or(d_enabled);
    let interval = env_int("PHANTOMBOT_RETRIEVAL_TURN_INDEXING_INTERVAL")
        .or_else(|| int_at(ti, "interval"))
        .unwrap_or(3)
        .clamp(1, 10_000);
    let batch_size = env_int("PHANTOMBOT_RETRIEVAL_TURN_INDEXING_BATCH_SIZE")
        .or_else(|| int_at(ti, "batch_size"))
        .unwrap_or(200)
        .clamp(1, 5_000);
    let flush_after_hours = env_number("PHANTOMBOT_RETRIEVAL_TURN_INDEXING_FLUSH_AFTER_HOURS")
        .or_else(|| as_number(Some(at(ti, "flush_after_hours"))))
        .unwrap_or(0.5)
        .clamp(0.0, 8_760.0);
    let repair_batch_size = env_int("PHANTOMBOT_RETRIEVAL_TURN_INDEXING_REPAIR_BATCH_SIZE")
        .or_else(|| int_at(ti, "repair_batch_size"))
        .unwrap_or(32)
        .clamp(0, 1_000);
    json!({
        "enabled": enabled,
        "interval": interval,
        "batchSize": batch_size,
        "flushAfterHours": flush_after_hours,
        "repairBatchSize": repair_batch_size,
    })
}

fn build_retrieval_json(raw_retrieval: Option<&Value>) -> Value {
    let raw = raw_retrieval.unwrap_or(&NULL);
    let s = retrieval_from_config(raw_retrieval, &|name| env(name));
    json!({
        "enabled": s.enabled,
        "limit": s.limit,
        "maxTokens": s.max_tokens,
        "minScore": s.min_score,
        "turnIndexing": build_turn_indexing_json(raw),
        "graphExpansion": {
            "enabled": s.graph_expansion.enabled,
            "hops": s.graph_expansion.hops,
            "maxAdd": s.graph_expansion.max_add,
        },
        "decay": {
            "enabled": s.decay.enabled,
            "halfLifeDays": s.decay.half_life_days,
            "floor": s.decay.floor,
        },
        "crossConversation": {
            "enabled": s.cross_conversation.enabled,
            "limit": s.cross_conversation.limit,
            "minScore": s.cross_conversation.min_score,
            "minVecScore": s.cross_conversation.min_vec_score,
            "exclude": s.cross_conversation.exclude,
        }
    })
}

fn resolve_update_channel(toml_value: &Value) -> String {
    use crate::update::releases::{as_update_channel, DEFAULT_UPDATE_CHANNEL};
    let default = DEFAULT_UPDATE_CHANNEL.as_str().to_string();
    if let Some(from_env) = env("PHANTOMBOT_UPDATE_CHANNEL") {
        if !from_env.is_empty() {
            if let Some(c) = as_update_channel(&Value::String(from_env.clone())) {
                return c.as_str().to_string();
            }
            log::warn(
                "config: ignoring unrecognized PHANTOMBOT_UPDATE_CHANNEL",
                &[
                    ("value", Value::String(from_env)),
                    ("using", Value::String(default.clone())),
                ],
            );
            return default;
        }
    }
    if !toml_value.is_null() {
        if let Some(c) = as_update_channel(toml_value) {
            return c.as_str().to_string();
        }
        log::warn(
            "config: ignoring unrecognized update_channel in config.toml",
            &[
                ("value", Value::String(js::to_string(Some(toml_value)))),
                ("using", Value::String(default.clone())),
            ],
        );
    }
    default
}

fn vault_agent_env_from_toml(toml_vault: &Value) -> Option<Vec<String>> {
    let vault = toml_vault.as_object()?;
    let raw = vault.get("agent_env")?;
    let Some(arr) = raw.as_array() else {
        log::warn(
            "config: ignoring [vault] agent_env — expected an array of secret names",
            &[],
        );
        return None;
    };
    if !arr.iter().all(Value::is_string) {
        log::warn(
            "config: ignoring [vault] agent_env — expected an array of secret names",
            &[],
        );
        return None;
    }
    Some(
        arr.iter()
            .filter_map(Value::as_str)
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .collect(),
    )
}

fn norm_url(u: &str) -> String {
    u.trim().trim_end_matches('/').to_string()
}

fn contain_platform_slots(
    cfg: &mut Config,
    routing: Option<&PiRouting>,
    platform_key: Option<&str>,
) {
    let is_phantomops = routing
        .and_then(|r| r.provider.as_deref())
        .is_some_and(|p| p.trim().to_lowercase() == PHANTOOPS_PROVIDER);
    if is_phantomops {
        let Some(routing) = routing else { return };
        let oc = cfg.embeddings.get("openaiCompatible");
        let norm_default = norm_url(PHANTOOPS_DEFAULT_BASE_URL);
        let same_url = oc.is_some_and(|o| {
            let base = o.get("baseUrl").and_then(Value::as_str).unwrap_or("");
            norm_url(base) == norm_url(routing.base_url.as_deref().unwrap_or(&norm_default))
        });
        if cfg.embeddings.get("provider").and_then(Value::as_str) == Some("openai-compatible")
            && oc.is_some()
            && platform_key.is_some()
            && oc.and_then(|o| o.get("model")).and_then(Value::as_str)
                == Some("phantomops/embeddings")
            && same_url
        {
            if let Some(oc_obj) = cfg
                .embeddings
                .get_mut("openaiCompatible")
                .and_then(Value::as_object_mut)
            {
                oc_obj.insert(
                    "apiKey".into(),
                    Value::String(platform_key.unwrap_or_default().to_string()),
                );
            }
        }
        return;
    }
    let mut off: Vec<String> = Vec::new();
    for direction in ["tts", "stt"] {
        let mut turn_off = None;
        if let Some(d) = cfg.voice.get(direction).and_then(Value::as_object) {
            if d.get("enabled").and_then(Value::as_bool) == Some(true)
                && d.get("keyEnv").and_then(Value::as_str) == Some(ENV_PI_API_KEY)
            {
                turn_off = Some(());
            }
        }
        if turn_off.is_some() {
            if let Some(d) = cfg.voice.get_mut(direction).and_then(Value::as_object_mut) {
                d.insert("enabled".into(), Value::Bool(false));
            }
            off.push(format!("voice.{direction}"));
        }
    }
    if let Some(jev) = cfg.jev.as_mut() {
        let consumers_on = jev.judge.enabled || jev.router.enabled;
        let phantomops_provider = jev
            .stated_provider
            .as_deref()
            .is_some_and(|p| p.to_lowercase() == PHANTOOPS_PROVIDER);
        if consumers_on && (jev.key_env == ENV_PI_API_KEY || phantomops_provider) {
            jev.api_key = None;
            jev.judge.enabled = false;
            jev.router.enabled = false;
            off.push("jev".to_string());
        }
    }
    if let Some(oc) = cfg.embeddings.get("openaiCompatible") {
        let model = oc.get("model").and_then(Value::as_str);
        let base = oc.get("baseUrl").and_then(Value::as_str).unwrap_or("");
        if cfg.embeddings.get("provider").and_then(Value::as_str) == Some("openai-compatible")
            && (model == Some("phantomops/embeddings")
                || norm_url(base) == norm_url(PHANTOOPS_DEFAULT_BASE_URL))
        {
            if let Some(emb) = cfg.embeddings.as_object_mut() {
                emb.insert("provider".into(), Value::String("none".into()));
            }
            off.push("embeddings".to_string());
        }
    }
    if !off.is_empty() {
        log::warn(
            &format!(
                "config: {} inherit PhantomOps but the brain is not PhantomOps; turned off",
                off.join(", ")
            ),
            &[],
        );
    }
}

// ─── the loader ────────────────────────────────────────────────────────────

/// `loadConfig(persona?)` (src/config.ts).
pub fn load(persona: Option<&str>) -> Result<Config> {
    let config_path = host_location_env("PHANTOMBOT_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| xdg_config_home().join("phantombot").join("config.toml"));
    let global_toml = read_toml_file(&config_path)?;
    warn_deprecated_config_keys(&global_toml, &config_path);
    let state = crate::state::load_state().unwrap_or_default();
    let data_dir = xdg_data_home().join("phantombot");
    let personas_dir = personas_dir_from(&global_toml);

    let default_persona = host_location_env("PHANTOMBOT_DEFAULT_PERSONA")
        .or_else(|| state.default_persona.clone())
        .or_else(|| match global_toml.get("default_persona") {
            Some(toml::Value::String(s)) => Some(s.clone()),
            _ => None,
        })
        .unwrap_or_else(|| "phantom".to_string());
    let persona_layer = match persona {
        Some(p) => p.to_string(),
        None => default_persona.clone(),
    };
    let persona_dir = personas_dir.join(&persona_layer);

    let raw_persona_toml = read_persona_toml(&personas_dir, &persona_layer).map_err(|e| {
        MemError(format!(
            "config: {}: {e}",
            persona_config_path(&personas_dir, &persona_layer).display()
        ))
    })?;
    warn_deprecated_config_keys(
        &raw_persona_toml,
        &persona_config_path(&personas_dir, &persona_layer),
    );
    let persona_toml = strip_host_only_keys(raw_persona_toml);
    let is_default_persona = persona_layer == default_persona;
    let toml = apply_persona_layer(
        &global_toml,
        &persona_toml,
        &persona_layer,
        is_default_persona,
    );

    let toml_value = toml::Value::Table(toml);
    let global_value = toml::Value::Table(global_toml);
    let persona_value = toml::Value::Table(persona_toml);
    let toml_v = toml_to_json(&toml_value);
    let global_v = toml_to_json(&global_value);
    let persona_v = toml_to_json(&persona_value);

    let toml_harnesses = object(&toml_v, "harnesses");
    let toml_claude = object(toml_harnesses, "claude");
    let toml_pi = object(toml_harnesses, "pi");
    let toml_codex = object(toml_harnesses, "codex");
    let toml_harness_personas = object(toml_harnesses, "personas");

    if env("PHANTOMBOT_PI_MAX_PAYLOAD").is_some() || !at(toml_pi, "max_payload_bytes").is_null() {
        static WARNED: AtomicBool = AtomicBool::new(false);
        warn_once(
            &WARNED,
            "config: pi max_payload_bytes / PHANTOMBOT_PI_MAX_PAYLOAD is deprecated and ignored — pi now streams its payload via temp files with no size ceiling, so the fallback never refuses a turn for size. Remove the setting; it has no effect.",
        );
    }

    // ── harness env layer (per persona, phantombot#441) ──
    let persona_harness_json = if is_default_persona {
        Value::Object(Map::new())
    } else {
        at(&persona_v, "harnesses").clone()
    };
    let harness_env_suffix: Option<String> = if is_default_persona {
        None
    } else {
        persona_env_suffix(&persona_layer).ok()
    };
    let persona_states_harness = |path: &[&str]| -> bool {
        let mut node: &Value = &persona_harness_json;
        for key in path {
            match node.as_object().and_then(|m| m.get(*key)) {
                Some(v) => node = v,
                None => return false,
            }
        }
        true
    };
    let harness_env = |name: &str, path: &[&str]| -> Option<String> {
        if let Some(sfx) = &harness_env_suffix {
            if let Some(own) = env(&format!("{name}_{sfx}")) {
                if !js::trim(&own).is_empty() {
                    return Some(own);
                }
            }
            if persona_states_harness(path) {
                return None;
            }
        }
        env(name)
    };

    let persona_own_bins: Vec<String> = ["claude", "pi", "codex"]
        .iter()
        .filter(|id| {
            if !persona_states_harness(&[id, "bin"]) {
                return false;
            }
            let own = str_at(object(&persona_harness_json, id), "bin");
            let host = str_at(object(object(&global_v, "harnesses"), id), "bin");
            own.is_some() && own != host
        })
        .map(|s| s.to_string())
        .collect();

    let toml_channels = object(&toml_v, "channels");
    let toml_telegram = object(toml_channels, "telegram");
    let toml_p2p = object(&toml_v, "p2p");
    let toml_embeddings = object(&toml_v, "embeddings");
    let toml_gemini = object(toml_embeddings, "gemini");
    let toml_openai = {
        let a = object(toml_embeddings, "openai_compatible");
        if a.is_object() {
            a
        } else {
            object(toml_embeddings, "openai-compatible")
        }
    };
    let toml_durable_facts = object(&toml_v, "durable_facts");
    let toml_voice = object(&toml_v, "voice");
    let toml_prompt_cache = object(&toml_v, "prompt_cache");
    let toml_tick = object(&toml_v, "tick");
    let toml_decision_model = object(&toml_v, "jev");

    // ── the config-resolved secrets, read from THIS persona's vault ──
    let mut config_secret_names: Vec<String> = vec![
        GEMINI_KEY_ENV.to_string(),
        OPENAI_COMPAT_KEY_ENV.to_string(),
        ENV_PI_API_KEY.to_string(),
    ];
    if !toml_decision_model.as_object().is_none_or(Map::is_empty) || has_decision_model_env() {
        let key_env = env("PHANTOMBOT_JEV_KEY_ENV")
            .or_else(|| str_at(toml_decision_model, "key_env"))
            .unwrap_or_else(|| DECISION_MODEL_DEFAULT_KEY_ENV.to_string());
        config_secret_names.push(key_env);
        config_secret_names.push(DECISION_MODEL_DEFAULT_KEY_ENV.to_string());
    }
    let own_telegram_token_env = if is_default_persona {
        "TELEGRAM_BOT_TOKEN".to_string()
    } else {
        format!(
            "TELEGRAM_BOT_TOKEN_{}",
            persona_env_suffix(&persona_layer).unwrap_or_default()
        )
    };
    config_secret_names.push(own_telegram_token_env);
    if let Some(personas) = at(toml_telegram, "personas").as_object() {
        for name in personas.keys() {
            if let Ok(sfx) = persona_env_suffix(name) {
                config_secret_names.push(format!("TELEGRAM_BOT_TOKEN_{sfx}"));
            }
        }
    }
    let vault_secrets = read_config_secrets_from_vault(&persona_dir, &config_secret_names);
    let telegram_secret = |name: &str| -> Option<String> {
        vault_secrets
            .get(name)
            .cloned()
            .or_else(|| ambient_config_secret(name, &persona_dir))
    };
    let vault_gemini = vault_secrets.get(GEMINI_KEY_ENV).cloned();
    let vault_openai = vault_secrets.get(OPENAI_COMPAT_KEY_ENV).cloned();

    // ── harness chain ──
    let configured_chain: Vec<String> = match harness_env("PHANTOMBOT_HARNESS_CHAIN", &["chain"]) {
        Some(raw) => raw
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        None => as_string_array(Some(at(toml_harnesses, "chain")))
            .unwrap_or_else(|| vec!["claude".to_string()]),
    };
    let migrated_chain: Vec<String> = configured_chain
        .iter()
        .filter(|id| id.as_str() != "gemini")
        .cloned()
        .collect();
    if migrated_chain.len() != configured_chain.len() {
        log::warn(
            "warning: the Gemini CLI harness was removed; it was dropped from harnesses.chain. Run `phantombot harness` to choose a replacement.",
            &[],
        );
    }
    let migrated_chain = if migrated_chain.is_empty() {
        vec!["claude".to_string()]
    } else {
        migrated_chain
    };

    // ── timeouts ──
    let legacy_turn_timeout_ms = || -> Option<u64> {
        static LEGACY_ENV: AtomicBool = AtomicBool::new(false);
        static LEGACY_TOML: AtomicBool = AtomicBool::new(false);
        if let Some(ms) = env_int("PHANTOMBOT_TURN_TIMEOUT_MS") {
            warn_once(
                &LEGACY_ENV,
                "config: PHANTOMBOT_TURN_TIMEOUT_MS is deprecated; set PHANTOMBOT_HARNESS_IDLE_TIMEOUT_MS and PHANTOMBOT_HARNESS_HARD_TIMEOUT_MS instead",
            );
            return Some(ms.max(0) as u64);
        }
        if let Some(s) = int_at(&toml_v, "turn_timeout_s") {
            warn_once(
                &LEGACY_TOML,
                "config: turn_timeout_s is deprecated; replace with harness_idle_timeout_s and harness_hard_timeout_s in config.toml (currently aliased to both for back-compat)",
            );
            return Some((s * 1000).max(0) as u64);
        }
        None
    };

    let harness_hard_timeout_ms = env_int("PHANTOMBOT_HARNESS_HARD_TIMEOUT_MS")
        .map(|n| n.max(0) as u64)
        .or_else(|| int_at(&toml_v, "harness_hard_timeout_s").map(|s| (s * 1000).max(0) as u64))
        .or_else(legacy_turn_timeout_ms)
        .unwrap_or(3_600_000);
    let harness_soft_timeout_ms = env_int("PHANTOMBOT_HARNESS_SOFT_TIMEOUT_MS")
        .map(|n| n.max(0) as u64)
        .or_else(|| int_at(&toml_v, "harness_soft_timeout_s").map(|s| (s * 1000).max(0) as u64))
        .unwrap_or(3_000_000);
    let configured_wake_timeout_ms = env_int("PHANTOMBOT_TICK_WAKE_TIMEOUT_MS")
        .map(|n| n.max(0) as u64)
        .or_else(|| int_at(toml_tick, "wake_timeout_s").map(|s| (s * 1000).max(0) as u64));
    let wake_timeout_ms = configured_wake_timeout_ms.filter(|n| *n > 0);
    let harness_nudge_cap = env_int("PHANTOMBOT_HARNESS_NUDGE_CAP")
        .or_else(|| int_at(&toml_v, "harness_nudge_cap"))
        .unwrap_or(2);
    let configured_harness_tool_timeout_ms = env_int("PHANTOMBOT_HARNESS_TOOL_TIMEOUT_MS")
        .map(|n| n.max(0) as u64)
        .or_else(|| int_at(&toml_v, "harness_tool_timeout_s").map(|s| (s * 1000).max(0) as u64))
        .unwrap_or(1_200_000);

    // ── telegram ──
    let env_suffix_owned = if is_default_persona {
        None
    } else {
        persona_env_suffix(&persona_layer).ok()
    };
    let telegram =
        build_telegram_config(toml_telegram, env_suffix_owned.as_deref(), &telegram_secret);

    // ── harness instances ──
    let mut instances: BTreeMap<String, HarnessInstance> = BTreeMap::new();
    if let Some(map) = at(toml_harnesses, "instances").as_object() {
        for (name, raw) in map {
            let Some(raw_obj) = raw.as_object() else {
                continue;
            };
            let raw_type = raw_obj.get("type").and_then(Value::as_str);
            let Some(raw_type) = raw_type else { continue };
            if !is_pi_engine_type(raw_type) {
                continue;
            }
            let routing_val = raw_obj.get("routing").filter(|v| v.is_object());
            let kind = if raw_type == "pi" {
                decide_legacy_pi(&LegacyPiFacts {
                    routing_configured: routing_configured_json(routing_val),
                    host_pi_installed: None,
                    native_key_resolvable: None,
                })
                .id()
                .to_string()
            } else {
                raw_type.to_string()
            };
            let routing = {
                let empty = Map::new();
                let t = routing_val.and_then(Value::as_object).unwrap_or(&empty);
                resolve_routing(Some(t), &BTreeMap::new())
            };
            let persisted_pi = state
                .harness_bins
                .as_ref()
                .and_then(|b| b.get("pi"))
                .and_then(|b| usable_persisted_bin(Some(b.as_str()), platform_name()));
            let bin = raw_obj
                .get("bin")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| str_at(toml_pi, "bin"))
                .or(persisted_pi)
                .unwrap_or_else(|| "pi".to_string());
            instances.insert(
                name.clone(),
                HarnessInstance {
                    kind,
                    bin,
                    routing: Some(routing),
                    max_old_space_mb: positive_int(raw_obj.get("max_old_space_mb")),
                },
            );
        }
    }

    let mut telegram_personas = build_telegram_personas_config(toml_telegram, &telegram_secret);
    let global_channels = object(&global_v, "channels");
    let global_telegram = object(global_channels, "telegram");
    let persona_channels = object(&persona_v, "channels");
    let own_telegram = object(persona_channels, "telegram");
    let global_routing = object(global_telegram, "personas");
    let legacy_entry = at(global_routing, &persona_layer);
    let legacy_entry = if legacy_entry.is_object() {
        Some(legacy_entry)
    } else {
        None
    };
    let telegram_stated = if is_default_persona {
        states_telegram_account(Some(global_telegram))
            || states_telegram_account(Some(own_telegram))
    } else {
        states_telegram_account(Some(own_telegram)) || legacy_entry.is_some()
    };
    let mut stated_routing: Vec<String> = at(toml_telegram, "personas")
        .as_object()
        .map(|m| {
            m.iter()
                .filter(|(_, v)| v.is_object())
                .map(|(k, _)| k.clone())
                .collect()
        })
        .unwrap_or_default();

    if is_default_persona {
        if let (Some(tg), Some(tg_personas)) = (&telegram, telegram_personas.as_ref()) {
            if let Some(entry) = at(tg_personas, &persona_layer).as_object() {
                let own_token = str_at(own_telegram, "token");
                let legacy_token = legacy_entry
                    .and_then(|e| e.get("token"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let tg_token = tg.get("token").and_then(Value::as_str);
                if own_telegram.is_object()
                    && own_token.is_some()
                    && own_token == legacy_token
                    && entry.get("token").and_then(Value::as_str) == tg_token
                {
                    if let Some(m) = telegram_personas.as_mut().and_then(Value::as_object_mut) {
                        m.remove(&persona_layer);
                        if m.is_empty() {
                            telegram_personas = None;
                        }
                    }
                    stated_routing.retain(|n| n != &persona_layer);
                }
            }
        }
    }

    // ── pi routing ──
    let pi_routing_env: BTreeMap<String, String> = [
        (
            ENV_PI_PROVIDER,
            harness_env(ENV_PI_PROVIDER, &["pi", "routing", "provider"]),
        ),
        (
            ENV_PRIMARY_MODEL,
            harness_env(ENV_PRIMARY_MODEL, &["pi", "routing", "primary_model"]),
        ),
        (
            ENV_IMAGE_MODEL,
            harness_env(ENV_IMAGE_MODEL, &["pi", "routing", "image_model"]),
        ),
        (
            ENV_CODING_MODEL,
            harness_env(ENV_CODING_MODEL, &["pi", "routing", "coding_model"]),
        ),
    ]
    .into_iter()
    .filter_map(|(k, v)| v.map(|v| (k.to_string(), v)))
    .collect();
    let pi_routing: Option<PiRouting> = {
        let empty = Map::new();
        let routing_toml = at(toml_pi, "routing").as_object().unwrap_or(&empty);
        let resolved = resolve_routing(Some(routing_toml), &pi_routing_env);
        if resolved.use_local_config == Some(true) {
            Some(resolved)
        } else if resolved.provider.is_none()
            && resolved.primary_model.is_none()
            && resolved.image_model.is_none()
            && resolved.coding_model.is_none()
        {
            None
        } else {
            Some(resolved)
        }
    };
    let legacy_pi_facts = LegacyPiFacts {
        routing_configured: routing_is_configured(pi_routing.as_ref()),
        host_pi_installed: None,
        native_key_resolvable: None,
    };

    let platform_key: Option<String> = if pi_routing
        .as_ref()
        .and_then(|r| r.provider.as_deref())
        .is_some_and(|p| p.trim().to_lowercase() == PHANTOOPS_PROVIDER)
    {
        vault_secrets
            .get(ENV_PI_API_KEY)
            .cloned()
            .or_else(|| ambient_config_secret(ENV_PI_API_KEY, &persona_dir))
    } else {
        None
    };

    // ── harness personas map ──
    let mut harness_personas: Option<BTreeMap<String, Vec<String>>> = None;
    if let Some(map) = toml_harness_personas.as_object() {
        let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (name, raw) in map {
            let Some(chain) = as_string_array(raw.get("chain")) else {
                continue;
            };
            let chain: Vec<String> = chain.into_iter().filter(|id| id != "gemini").collect();
            if !chain.is_empty() {
                out.insert(name.clone(), chain);
            }
        }
        if !out.is_empty() {
            harness_personas = Some(out);
        }
    }
    let harness_personas = harness_personas.map(|m| {
        m.into_iter()
            .map(|(name, chain)| {
                (
                    name,
                    crate::config::harness_reconcile::map_legacy_chain(&chain, &legacy_pi_facts),
                )
            })
            .collect()
    });

    let persisted_bin = |id: &str| {
        state
            .harness_bins
            .as_ref()
            .and_then(|b| b.get(id))
            .and_then(|b| usable_persisted_bin(Some(b.as_str()), platform_name()))
    };

    // ── channels, embeddings, voice, jev, p2p ──
    let channels = {
        let mut m = Map::new();
        if let Some(t) = &telegram {
            m.insert("telegram".into(), t.clone());
        }
        m.insert("telegramStated".into(), Value::Bool(telegram_stated));
        if let Some(p) = &telegram_personas {
            m.insert("telegramPersonas".into(), p.clone());
        }
        m.insert("telegramPersonasStated".into(), json!(stated_routing));
        Value::Object(m)
    };
    let embeddings = build_embeddings_config(
        toml_embeddings,
        toml_gemini,
        toml_openai,
        &persona_dir,
        vault_gemini.as_deref(),
        vault_openai.as_deref(),
    );
    let voice = build_voice_config(toml_voice);
    let jev = build_decision_model_config(toml_decision_model, &persona_dir, &vault_secrets)?;
    let p2p = build_p2p_config(toml_p2p);
    let retrieval = build_retrieval_json(toml_v.get("retrieval"));
    let durable_facts = build_durable_facts_config(toml_durable_facts, harness_hard_timeout_ms);

    let config = Config {
        default_persona: default_persona.clone(),
        autostart_personas: {
            let p = parse_autostart_personas(&global_v);
            if p.is_empty() {
                None
            } else {
                Some(p)
            }
        },
        autostart_modes: {
            let m = parse_autostart_modes(&global_v);
            if m.is_empty() {
                None
            } else {
                Some(m)
            }
        },
        persona_layer: Some(persona_layer.clone()),
        harness_idle_timeout_ms: env_int("PHANTOMBOT_HARNESS_IDLE_TIMEOUT_MS")
            .map(|n| n.max(0) as u64)
            .or_else(|| int_at(&toml_v, "harness_idle_timeout_s").map(|s| (s * 1000).max(0) as u64))
            .or_else(legacy_turn_timeout_ms)
            .unwrap_or(300_000),
        harness_hard_timeout_ms,
        harness_soft_timeout_ms: Some(harness_soft_timeout_ms),
        harness_nudge_cap: Some(harness_nudge_cap.max(0) as u32),
        harness_tool_timeout_ms: Some(
            harness_hard_timeout_ms.min(configured_harness_tool_timeout_ms),
        ),
        harness_thinking_timeout_ms: Some(
            env_int("PHANTOMBOT_HARNESS_THINKING_TIMEOUT_MS")
                .map(|n| n.max(0) as u64)
                .or_else(|| {
                    int_at(&toml_v, "harness_thinking_timeout_s").map(|s| (s * 1000).max(0) as u64)
                })
                .unwrap_or(600_000),
        ),
        harness_startup_timeout_ms: env_int("PHANTOMBOT_HARNESS_STARTUP_TIMEOUT_MS")
            .map(|n| n.max(0) as u64)
            .or_else(|| {
                int_at(&toml_v, "harness_startup_timeout_s").map(|s| (s * 1000).max(0) as u64)
            })
            .unwrap_or(60_000),
        personas_dir: personas_dir.clone(),
        memory_db_path: host_location_env("PHANTOMBOT_MEMORY_DB")
            .map(PathBuf::from)
            .or_else(|| match global_v.get("memory_db") {
                Some(Value::String(s)) => Some(PathBuf::from(s)),
                _ => None,
            })
            .unwrap_or_else(|| data_dir.join("memory.sqlite")),
        config_path: config_path.clone(),
        harnesses: Harnesses {
            chain: crate::config::harness_reconcile::map_legacy_chain(
                &migrated_chain,
                &legacy_pi_facts,
            ),
            personas: harness_personas,
            instances: if instances.is_empty() {
                None
            } else {
                Some(instances)
            },
            own_bins: Some(persona_own_bins),
            claude: ClaudeHarness {
                bin: harness_env("PHANTOMBOT_CLAUDE_BIN", &["claude", "bin"])
                    .or_else(|| str_at(toml_claude, "bin"))
                    .or_else(|| persisted_bin("claude"))
                    .unwrap_or_else(|| "claude".to_string()),
                model: harness_env("PHANTOMBOT_CLAUDE_MODEL", &["claude", "model"])
                    .or_else(|| str_at(toml_claude, "model"))
                    .unwrap_or_else(|| "opus".to_string()),
                fallback_model: harness_env(
                    "PHANTOMBOT_CLAUDE_FALLBACK_MODEL",
                    &["claude", "fallback_model"],
                )
                .or_else(|| str_at(toml_claude, "fallback_model"))
                .unwrap_or_else(|| "sonnet".to_string()),
            },
            pi: PiHarness {
                bin: harness_env("PHANTOMBOT_PI_BIN", &["pi", "bin"])
                    .or_else(|| str_at(toml_pi, "bin"))
                    .or_else(|| persisted_bin("pi"))
                    .unwrap_or_else(|| "pi".to_string()),
                routing: pi_routing.clone(),
                max_payload_bytes: None,
                max_old_space_mb: positive_int(
                    harness_env(
                        "PHANTOMBOT_PI_MAX_OLD_SPACE_MB",
                        &["pi", "max_old_space_mb"],
                    )
                    .map(Value::String)
                    .as_ref(),
                )
                .or_else(|| positive_int(Some(at(toml_pi, "max_old_space_mb")))),
            },
            codex: Some(CodexHarness {
                bin: harness_env("PHANTOMBOT_CODEX_BIN", &["codex", "bin"])
                    .or_else(|| str_at(toml_codex, "bin"))
                    .or_else(|| persisted_bin("codex"))
                    .unwrap_or_else(|| "codex".to_string()),
                model: harness_env("PHANTOMBOT_CODEX_MODEL", &["codex", "model"])
                    .or_else(|| str_at(toml_codex, "model"))
                    .unwrap_or_default(),
            }),
        },
        channels,
        telegram_streaming: Some(build_telegram_streaming_config(toml_telegram)),
        prompt_cache: Some(build_prompt_cache_config(toml_prompt_cache)),
        tick: Some(Tick {
            max_concurrent_wakes: Some(
                int_at(toml_tick, "max_concurrent_wakes")
                    .unwrap_or(1)
                    .max(1) as usize,
            ),
            wake_timeout_ms,
        }),
        chattiness: Some(
            env_bool("PHANTOMBOT_CHATTINESS")
                .or_else(|| as_bool(Some(at(&toml_v, "chattiness"))))
                .unwrap_or(true),
        ),
        update_channel: Some(resolve_update_channel(at(&global_v, "update_channel"))),
        vault_agent_env: vault_agent_env_from_toml(object(&toml_v, "vault")),
        embeddings,
        retrieval: Some(retrieval),
        durable_facts: Some(durable_facts),
        voice,
        jev,
        p2p: Some(p2p),
    };
    let mut config = config;
    contain_platform_slots(&mut config, pi_routing.as_ref(), platform_key.as_deref());
    Ok(config)
}

/// `loadConfigForPersona(persona)`: the host config with the persona layer
/// applied, keeping the host's probed harness bins unless the persona pinned
/// its own (`withHostHarnessBins`).
pub fn load_for_persona(persona: &str) -> Result<Config> {
    let host = load(None)?;
    let target = if persona.is_empty() {
        env("PHANTOMBOT_PERSONA")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| host.default_persona.clone())
    } else {
        persona.to_string()
    };
    let host_layer = host
        .persona_layer
        .clone()
        .unwrap_or_else(|| host.default_persona.clone());
    if target == host_layer {
        return Ok(host);
    }
    let layered = load(Some(&target))?;
    Ok(super::with_host_harness_bins(layered, &host))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine_scope::{run_in_engine_scope, EngineScope};

    fn toml(src: &str) -> toml::Table {
        src.parse::<toml::Table>().expect("toml")
    }

    #[test]
    fn non_default_persona_never_inherits_the_global_telegram_account() {
        let global = toml("[channels.telegram]\ntoken = \"HOST\"\nallowed_user_ids = [1]\n");
        let persona = toml("[channels.telegram]\nallowed_user_ids = [2]\n");
        let merged = apply_persona_layer(&global, &persona, "lena", false);
        let tg = merged
            .get("channels")
            .and_then(toml::Value::as_table)
            .and_then(|c| c.get("telegram"))
            .and_then(toml::Value::as_table)
            .expect("telegram rebuilt");
        assert!(tg.get("token").is_none(), "host token must not leak");
        assert!(tg.get("allowed_user_ids").is_some());
    }

    #[test]
    fn non_default_persona_rebuilds_from_legacy_routing_entry_only() {
        let global = toml(
            "[channels.telegram]\ntoken = \"HOST\"\n[channels.telegram.personas.lena]\ntoken = \"LENA\"\nallowed_user_ids = [7]\n",
        );
        let persona = toml("");
        let merged = apply_persona_layer(&global, &persona, "lena", false);
        let tg = merged
            .get("channels")
            .and_then(toml::Value::as_table)
            .and_then(|c| c.get("telegram"))
            .and_then(toml::Value::as_table)
            .expect("telegram from legacy entry");
        assert_eq!(tg.get("token").and_then(toml::Value::as_str), Some("LENA"));
        assert!(tg.get("personas").is_some(), "routing table stays visible");
    }

    #[test]
    fn default_persona_keeps_the_global_telegram_account() {
        let global = toml("[channels.telegram]\ntoken = \"HOST\"\n");
        let merged = apply_persona_layer(&global, &toml(""), "phantom", true);
        let tg = merged
            .get("channels")
            .and_then(toml::Value::as_table)
            .and_then(|c| c.get("telegram"))
            .and_then(toml::Value::as_table)
            .expect("telegram");
        assert_eq!(tg.get("token").and_then(toml::Value::as_str), Some("HOST"));
    }

    #[test]
    fn persona_own_chain_beats_the_legacy_personas_entry() {
        let global = toml(
            "[harnesses]\nchain = [\"claude\"]\n[harnesses.personas.lena]\nchain = [\"codex\"]\n",
        );
        let persona = toml("[harnesses]\nchain = [\"phantomyard-native\"]\n");
        let merged = apply_persona_layer(&global, &persona, "lena", false);
        let personas = merged
            .get("harnesses")
            .and_then(toml::Value::as_table)
            .and_then(|h| h.get("personas"))
            .and_then(toml::Value::as_table)
            .expect("personas table");
        assert!(!personas.contains_key("lena"));
        let chain = merged
            .get("harnesses")
            .and_then(toml::Value::as_table)
            .and_then(|h| h.get("chain"))
            .and_then(toml::Value::as_array)
            .expect("chain");
        assert_eq!(chain.len(), 1);
    }

    fn scope(tag: &str) -> (EngineScope, PathBuf) {
        let base = std::env::temp_dir().join(format!(
            "pbcfg-{tag}-{}-{}",
            std::process::id(),
            crate::js::now_ms() as i64
        ));
        let scope = EngineScope {
            config_home: base.join("cfg").to_string_lossy().to_string(),
            data_home: base.join("data").to_string_lossy().to_string(),
            state_home: base.join("state").to_string_lossy().to_string(),
            log_sink: None,
            persona: None,
        };
        (scope, base)
    }

    #[test]
    fn load_reads_host_toml_and_applies_defaults() {
        let (s, base) = scope("host");
        let cfg_dir = base.join("cfg").join("phantombot");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(
            cfg_dir.join("config.toml"),
            "default_persona = \"omar\"\n[harnesses]\nchain = [\"claude\"]\n[harnesses.claude]\nmodel = \"sonnet\"\n",
        )
        .unwrap();
        let cfg = run_in_engine_scope(s, || load(None)).expect("load");
        assert_eq!(cfg.default_persona, "omar");
        assert_eq!(
            cfg.personas_dir,
            base.join("data").join("phantombot").join("personas")
        );
        assert_eq!(cfg.harnesses.claude.model, "sonnet");
        assert_eq!(cfg.harnesses.chain, vec!["claude".to_string()]);
        assert_eq!(cfg.harness_hard_timeout_ms, 3_600_000);
        assert_eq!(cfg.harness_idle_timeout_ms, 300_000);
        assert!(cfg.harness_soft_timeout_ms.is_some());
        assert_eq!(cfg.update_channel.as_deref(), Some("stable"));
        assert_eq!(cfg.chattiness, Some(true));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn load_merges_the_persona_layer_and_rebuilds_telegram() {
        let (s, base) = scope("persona");
        let cfg_dir = base.join("cfg").join("phantombot");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(
            cfg_dir.join("config.toml"),
            "default_persona = \"omar\"\n[channels.telegram]\ntoken = \"HOST\"\n",
        )
        .unwrap();
        let personas_dir = base.join("data").join("phantombot").join("personas");
        std::fs::create_dir_all(personas_dir.join("lena")).unwrap();
        std::fs::write(
            personas_dir.join("lena").join("config.toml"),
            "[harnesses]\nchain = [\"codex\"]\n",
        )
        .unwrap();
        let cfg = run_in_engine_scope(s, || load(Some("lena"))).expect("load");
        assert_eq!(cfg.persona_layer.as_deref(), Some("lena"));
        assert_eq!(cfg.harnesses.chain, vec!["codex".to_string()]);
        // No telegram account for a non-default persona with no own account.
        assert!(cfg.channels.get("telegram").is_none());
        assert_eq!(
            cfg.channels.get("telegramStated").and_then(Value::as_bool),
            Some(false)
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn turn_indexing_interval_defaults_to_three() {
        // TS parity: DEFAULT_TURN_INDEXING.interval = 3 (config.ts), so an
        // omitted [retrieval.turn_indexing].interval indexes every 3 turns.
        let v = build_turn_indexing_json(&Value::Null);
        assert_eq!(v["interval"], 3);
        assert_eq!(v["enabled"], true);
        assert_eq!(v["batchSize"], 200);
    }

    #[test]
    fn legacy_azure_edge_voice_keeps_the_ts_key_spelling() {
        let raw = json!({ "provider": "azure_edge" });
        let v = build_legacy_voice_config(&raw);
        assert_eq!(v["provider"], "azure_edge");
        assert!(v.get("azure_edge").is_some());
        assert!(v.get("azureEdge").is_none());
    }
}
