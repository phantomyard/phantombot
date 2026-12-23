//! Live health probes for the `/status` command (`src/channels/statusProbes.ts`,
//! R5).
//!
//! `/status` is a troubleshooting tool, so every probe here runs FRESH on each
//! invocation — no cached results. Each probe hits the real subsystem (Telegram
//! getMe, the embedding provider, the voice provider's key-validation endpoint,
//! the local editor-connector registrations) and returns a short one-line
//! summary of "what is it, and is it working right now".
//!
//! Every probe is best-effort and self-contained: a panicking or failing probe,
//! a missing config surface, or a probe that exceeds the shared deadline yields
//! `None` (the line is simply omitted) rather than breaking `/status`. The
//! whole fan-out is bounded by a single wall-clock deadline: the JavaScript
//! runs all probes as promises and races each against one `AbortSignal.timeout`
//! (threaded into the clients that take a signal so the socket is cancelled).
//! Rust runs the clients synchronously, so the hard cap is the race itself:
//! each probe runs on its own thread and `gather_status_probes` stops waiting
//! for it at the deadline (the detached thread finishes or dies with the
//! process; nothing is joined).
//!
//! The concrete probe functions are injected via [`StatusProbeDeps`] so tests
//! exercise the formatting and branch logic without real network calls;
//! production passes [`LiveStatusProbeDeps`].

use std::path::Path;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::acp_auto_install::{EditorConnectorAction, EditorConnectorResult};
use crate::config::Config;
use crate::format::truncate_line;
use crate::js;
use crate::turn::decision_model::{
    decision_model_decide, DecisionModelDecision, DecisionModelQuestion, DecisionRequest,
    DECISION_MODEL_DEFAULT_MODEL,
};
use crate::turn::nightly::{NightlyHealth, NightlyHealthStatus};

/// Cap probe error detail so one bad line can't blow up the `/status` reply.
pub const ERR_MAX: isize = 60;

/// Hard wall-clock cap for the whole live-probe fan-out. `/status` is a
/// troubleshooting command, so a stalled or dead provider must never make it
/// hang.
pub const PROBE_DEADLINE_MS: u64 = 5000;

/// `StatusProbeLines` (`src/channels/statusProbes.ts`): each line is omitted
/// when its subsystem is not configured — same rule as `/status`, so an absent
/// line means "not set up", never "broken".
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StatusProbeLines {
    /// e.g. `"@robbie_bot OK"` or `"ERR (401 Unauthorized)"`.
    pub telegram: Option<String>,
    /// e.g. `"zed ✓, vscode ✓"` or `"no editors detected"`.
    pub acp: Option<String>,
    /// e.g. `"gemini OK"`, `"gemini ERR (429)"`, or `"okf active (local)"`.
    pub memory: Option<String>,
    /// e.g. `"elevenlabs onwK…03F9 OK"` or `"openai nova ERR (…)"`.
    pub voice: Option<String>,
    /// Nightly distillation health, e.g. `"OK (nothing pending)"`,
    /// `"RUNNING (2/5 dates, on 2026-06-02)"` or `"WARN (2 dates pending, …)"`.
    pub dreaming: Option<String>,
    /// e.g. `"openrouter OK (judge on · router off)"` or `"typesafe — no key"`.
    pub jev: Option<String>,
}

/// The injectable live-probe implementations (`StatusProbeDeps` in the TS).
/// Every method is a seam: tests substitute stubs, production uses
/// [`LiveStatusProbeDeps`].
///
/// Each call returns `Result<(), String>` where `Err(text)` carries the
/// backend's one-line error, or the value the probe inspects (`GetMeResult`,
/// the connector list, nightly health, the vault key).
pub trait StatusProbeDeps: Send + Sync {
    /// `telegramGetMe(token, fetch, signal)`.
    fn telegram_get_me(&self, token: &str) -> crate::telegram_api::GetMeResult;
    /// `geminiEmbed(apiKey, text, {model, dims, signal})` — `Ok(())` when a
    /// vector came back.
    fn gemini_embed(&self, api_key: &str, text: &str, model: &str, dims: i64)
        -> Result<(), String>;
    /// `openaiCompatibleEmbed(text, {baseUrl, model, apiKey, dims, signal})`.
    fn openai_compatible_embed(
        &self,
        text: &str,
        base_url: &str,
        model: &str,
        api_key: Option<&str>,
        dims: i64,
    ) -> Result<(), String>;
    /// `validateElevenLabsKey(key, fetch, signal)`.
    fn validate_elevenlabs_key(&self, key: &str) -> Result<(), String>;
    /// `validateOpenAICompatibleKey(key, baseUrl, fetch, signal)`.
    fn validate_openai_compatible_key(&self, key: &str, base_url: &str) -> Result<(), String>;
    /// `reconcileEditorConnectors({binaryPath: process.execPath, repair: false})`.
    fn reconcile_editor_connectors(&self) -> Vec<EditorConnectorResult>;
    /// `isPhantombotBinary()` for the running process.
    fn is_phantombot_binary(&self) -> bool;
    /// `nightlyHealth(personaDir)`.
    fn nightly_health(&self, persona_dir: &Path) -> NightlyHealth;
    /// `validateDecisionModelKey({baseUrl, apiKey, model})`.
    fn validate_decision_model_key(
        &self,
        base_url: &str,
        api_key: &str,
        model: Option<&str>,
    ) -> Result<(), String>;
    /// `process.env[name]` (the `env` dep; tests pass a stub map).
    fn env(&self, name: &str) -> Option<String>;
    /// `voiceApiKey(config)` — the voice provider's key from the persona vault
    /// (never throws: an unopenable vault reads as `None`).
    fn voice_api_key(&self, config: &Config) -> Option<String>;
    /// `deps.deadlineMs ?? PROBE_DEADLINE_MS`.
    fn deadline_ms(&self) -> u64 {
        PROBE_DEADLINE_MS
    }
}

fn short_err(e: &str) -> String {
    truncate_line(e, ERR_MAX)
}

/// `ENV_KEY_FOR_PROVIDER` (`src/lib/voice.ts`): `None` for the retired or off
/// providers.
fn env_key_for_provider(provider: &str) -> Option<&'static str> {
    match provider {
        "elevenlabs" => Some(crate::voice::ELEVENLABS_KEY_ENV),
        "openai-compatible" => Some(crate::voice::OPENAI_COMPATIBLE_KEY_ENV),
        _ => None,
    }
}

/// JS truthiness for an optional string (`if (!s)`).
fn truthy(s: Option<&str>) -> Option<&str> {
    s.filter(|v| !v.is_empty())
}

fn field<'a>(v: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    v?.get(key)
}

fn str_field<'a>(v: Option<&'a Value>, key: &str) -> Option<&'a str> {
    field(v, key)?.as_str()
}

/// Live Telegram token/handle probe via getMe on the persona's bound token.
fn probe_telegram(
    config: Option<&Config>,
    persona: &str,
    deps: &dyn StatusProbeDeps,
) -> Option<String> {
    let channels = config.map(|c| &c.channels);
    let persona_token = channels
        .and_then(|c| c.get("telegramPersonas"))
        .and_then(|p| p.get(persona))
        .and_then(|a| a.get("token"))
        .and_then(Value::as_str);
    let default_token = channels
        .and_then(|c| c.get("telegram"))
        .and_then(|t| t.get("token"))
        .and_then(Value::as_str);
    // `??`: only nullish falls back — an empty persona token stays empty and
    // is then falsy.
    let token = truthy(persona_token.or(default_token))?;
    match deps.telegram_get_me(token) {
        crate::telegram_api::GetMeResult::Ok(bot) => Some(format!("@{} OK", bot.username)),
        crate::telegram_api::GetMeResult::Err(e) => Some(format!("ERR ({})", short_err(&e))),
    }
}

/// Editor-connector (ACP) registration state — read-only, no writes.
fn probe_acp(deps: &dyn StatusProbeDeps) -> Option<String> {
    // Only meaningful when running as the real phantombot binary: in a dev
    // process there is no registrable path.
    if !deps.is_phantombot_binary() {
        return None;
    }
    let results = deps.reconcile_editor_connectors();
    let detected: Vec<&EditorConnectorResult> = results
        .iter()
        .filter(|r| r.action != EditorConnectorAction::NotDetected)
        .collect();
    if detected.is_empty() {
        return Some("no editors detected".to_string());
    }
    Some(
        detected
            .iter()
            .map(|r| {
                if r.action == EditorConnectorAction::Current {
                    format!("{} ✓", r.editor)
                } else {
                    format!("{} ⚠ {}", r.editor, r.action.as_str())
                }
            })
            .collect::<Vec<_>>()
            .join(", "),
    )
}

/// Which retrieval backend is live: a configured embedding service or
/// OKF/FTS.
fn probe_memory(config: Option<&Config>, deps: &dyn StatusProbeDeps) -> Option<String> {
    let embeddings = config.map(|c| &c.embeddings);
    let provider = truthy(str_field(embeddings, "provider"))?;
    if provider == "none" {
        // "none" = Open Knowledge Format mode: local BM25/FTS keyword search +
        // link-graph expansion. No external service to probe — it's live as
        // long as the process is.
        return Some("okf active (local keyword + link-graph)".to_string());
    }
    if provider == "openai-compatible" {
        let o = field(embeddings, "openaiCompatible");
        let base_url = truthy(str_field(o, "baseUrl"));
        let model = truthy(str_field(o, "model"));
        let (Some(base_url), Some(model)) = (base_url, model) else {
            return Some("openai-compatible embeddings ERR (incomplete config)".to_string());
        };
        let api_key = str_field(o, "apiKey");
        let dims = field(o, "dims")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite())
            .unwrap_or(0.0) as i64;
        return Some(
            match deps.openai_compatible_embed(
                "phantombot status probe",
                base_url,
                model,
                api_key,
                dims,
            ) {
                Ok(()) => "openai-compatible embeddings OK".to_string(),
                Err(e) => format!("openai-compatible embeddings ERR ({})", short_err(&e)),
            },
        );
    }
    // Everything else falls to the Gemini branch, as in TypeScript.
    let g = field(embeddings, "gemini");
    let api_key = truthy(str_field(g, "apiKey"));
    let Some(api_key) = api_key else {
        return Some("gemini embeddings — no key".to_string());
    };
    let model = str_field(g, "model").unwrap_or("gemini-embedding-001");
    let dims = field(g, "dims")
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
        .unwrap_or(1536.0) as i64;
    Some(
        match deps.gemini_embed(api_key, "phantombot status probe", model, dims) {
            Ok(()) => "gemini embeddings OK".to_string(),
            Err(e) => format!("gemini embeddings ERR ({})", short_err(&e)),
        },
    )
}

/// Voice provider + selected voice + live key validation.
fn probe_voice(config: Option<&Config>, deps: &dyn StatusProbeDeps) -> Option<String> {
    let config = config?;
    let v = &config.voice;
    // `if (!v) return undefined` — a null/absent voice object.
    v.as_object()?;
    // `${v.provider}` prints "undefined" for the same JS reason.
    let provider = str_field(Some(v), "provider");
    let provider_label = provider.unwrap_or("undefined");
    if provider == Some("none") {
        return Some("none".to_string());
    }
    if provider == Some("azure_edge") {
        return Some("azure_edge REMOVED — run `phantombot voice` to migrate".to_string());
    }
    let voice_name = if provider == Some("elevenlabs") {
        str_field(field(Some(v), "elevenlabs"), "voiceId").unwrap_or("?")
    } else {
        str_field(field(Some(v), "openaiCompatible"), "voice").unwrap_or("?")
    };
    let env_var: Option<String> = if provider == Some("openai-compatible") {
        str_field(field(Some(v), "openaiCompatible"), "keyEnv")
            .map(str::to_string)
            .or_else(|| provider.and_then(env_key_for_provider).map(str::to_string))
    } else {
        provider.and_then(env_key_for_provider).map(str::to_string)
    };
    // `(await voiceApiKey(config).catch(() => undefined)) ?? deps.env[envVar]`
    let from_vault = deps.voice_api_key(config);
    let from_env = env_var.as_deref().and_then(|n| deps.env(n));
    let Some(key) = from_vault.or(from_env).filter(|k| !k.is_empty()) else {
        return Some(format!("{provider_label} {voice_name} — no key"));
    };
    let result = if provider == Some("elevenlabs") {
        deps.validate_elevenlabs_key(&key)
    } else {
        let base_url = str_field(field(Some(v), "openaiCompatible"), "baseUrl").unwrap_or("");
        deps.validate_openai_compatible_key(&key, base_url)
    };
    Some(match result {
        Ok(()) => format!("{provider_label} {voice_name} OK"),
        Err(e) => format!("{provider_label} {voice_name} ERR ({})", short_err(&e)),
    })
}

/// Nightly ("dreaming") health, read straight off the ledger + the daily files
/// on disk. No LLM, no network, and it never does any of the nightly's work.
fn probe_dreaming(
    config: Option<&Config>,
    persona: &str,
    deps: &dyn StatusProbeDeps,
) -> Option<String> {
    let config = config?;
    let dir = config.personas_dir.join(persona);
    if !dir.exists() {
        return None;
    }
    let h = deps.nightly_health(&dir);
    Some(match h.status {
        NightlyHealthStatus::Running => format!("RUNNING ({})", h.detail),
        NightlyHealthStatus::Warning => format!("WARN ({})", h.detail),
        NightlyHealthStatus::Error => format!("ERR ({})", h.detail),
        NightlyHealthStatus::Ok => format!("OK ({})", h.detail),
    })
}

/// The optional Jev screener (issue #597): provider + per-consumer state, plus
/// a live forced-tool validation call when a key resolves. A configured block
/// with no resolvable key reads "— no key", never ERR.
fn probe_decision_model(config: Option<&Config>, deps: &dyn StatusProbeDeps) -> Option<String> {
    let config = config?;
    let jev = config.jev.as_ref()?;
    // What the operator WROTE, so an unknown vendor is not reported as the
    // transport it happens to ride on.
    let label = jev
        .stated_provider
        .as_deref()
        .unwrap_or(jev.provider.as_str());
    let consumers = format!(
        "judge {} · router {}",
        if jev.judge.enabled { "on" } else { "off" },
        if jev.router.enabled { "on" } else { "off" }
    );
    // Neither consumer enabled is not a configured screener: the harness judge
    // and the keyword router are deciding, exactly as if no [jev] block existed.
    if !jev.judge.enabled && !jev.router.enabled {
        return Some(format!(
            "off — harness judge · keyword router ({label} configured)"
        ));
    }
    let from_env = deps.env(&jev.key_env).map(|s| js::trim(&s).to_string());
    let key = jev.api_key.clone().or(from_env);
    let Some(key) = key.filter(|k| !k.is_empty()) else {
        return Some(format!("{label} — no key ({consumers})"));
    };
    // `jev.baseUrl === undefined` — an unknown vendor with no base_url has no
    // endpoint to probe, and must never be probed at a transport's default.
    let Some(base_url) = jev.base_url.as_deref() else {
        return Some(format!("{label} — no base_url ({consumers})"));
    };
    Some(
        match deps.validate_decision_model_key(base_url, &key, Some(&jev.model)) {
            Ok(()) => format!("{label} OK ({consumers})"),
            Err(e) => format!(
                "{label} ERR ({}) ({consumers})",
                short_err(if e.is_empty() {
                    "validation failed"
                } else {
                    &e
                })
            ),
        },
    )
}

fn spawn_probe<F>(tx: &mpsc::Sender<(&'static str, Option<String>)>, key: &'static str, f: F)
where
    F: FnOnce() -> Option<String> + Send + 'static,
{
    let tx = tx.clone();
    std::thread::spawn(move || {
        // A throwing probe is swallowed and yields undefined — Rust models the
        // throw as a panic caught here.
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(None);
        let _ = tx.send((key, out));
    });
}

/// Run all live probes concurrently and return their one-line summaries. Any
/// probe that fails, panics or has no config surface is omitted (`None`), and
/// any probe that outlives the shared deadline is omitted too.
pub fn gather_status_probes(
    config: Option<&Config>,
    persona: &str,
    deps: &Arc<dyn StatusProbeDeps>,
) -> StatusProbeLines {
    let deadline = Instant::now() + Duration::from_millis(deps.deadline_ms());
    let (tx, rx) = mpsc::channel::<(&'static str, Option<String>)>();

    let c = config.cloned();
    let d = Arc::clone(deps);
    let p = persona.to_string();
    spawn_probe(&tx, "telegram", move || probe_telegram(c.as_ref(), &p, &*d));

    let c = config.cloned();
    let d = Arc::clone(deps);
    spawn_probe(&tx, "memory", move || probe_memory(c.as_ref(), &*d));

    let c = config.cloned();
    let d = Arc::clone(deps);
    spawn_probe(&tx, "voice", move || probe_voice(c.as_ref(), &*d));

    let c = config.cloned();
    let d = Arc::clone(deps);
    let p = persona.to_string();
    spawn_probe(&tx, "dreaming", move || probe_dreaming(c.as_ref(), &p, &*d));

    let c = config.cloned();
    let d = Arc::clone(deps);
    spawn_probe(&tx, "jev", move || probe_decision_model(c.as_ref(), &*d));

    // ACP probe is synchronous local file reads — no need to race it.
    let d = Arc::clone(deps);
    spawn_probe(&tx, "acp", move || probe_acp(&*d));

    drop(tx);

    let mut lines = StatusProbeLines::default();
    let mut remaining = 6usize;
    while remaining > 0 {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        match rx.recv_timeout(deadline - now) {
            Ok((key, value)) => {
                match key {
                    "telegram" => lines.telegram = value,
                    "acp" => lines.acp = value,
                    "memory" => lines.memory = value,
                    "voice" => lines.voice = value,
                    "dreaming" => lines.dreaming = value,
                    "jev" => lines.jev = value,
                    _ => {}
                }
                remaining -= 1;
            }
            Err(_) => break,
        }
    }
    lines
}

// ─── production deps ────────────────────────────────────────────────────────

/// `getPersonaSecretStrict(config, name, persona)` (src/lib/vaultSecrets.ts):
/// the persona's OWN vault value, opening an EXISTING vault only (never mints
/// an identity or a vault).
fn read_persona_vault_secret(persona_dir: &Path, name: &str) -> Option<String> {
    if !crate::vault::store::vault_path(persona_dir).is_file() {
        return None;
    }
    let vault = crate::vault::resolve::open(persona_dir)?;
    match vault.get(name) {
        Ok(Some(Ok(value))) if !value.is_empty() => Some(value),
        _ => None,
    }
}

/// `getPersonaSecret(config, name, persona?)` (src/lib/vaultSecrets.ts): the
/// target persona's vault value, else `process.env[name]` when the ambient
/// name may stand in (never another persona's vault-injected value).
fn get_persona_secret(config: &Config, name: &str) -> Option<String> {
    let target = config
        .persona_layer
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| config.default_persona.clone());
    let dir = config.personas_dir.join(&target);
    if let Some(value) = read_persona_vault_secret(&dir, name) {
        return Some(value);
    }
    let value = std::env::var(name).ok()?;
    if value.is_empty() {
        return None;
    }
    let dir_str = dir.to_string_lossy();
    if !crate::vault::tracking::is_vault_injected_env_key(name)
        || crate::vault::tracking::is_vault_loaded_persona_dir(&dir_str)
    {
        Some(value)
    } else {
        None
    }
}

/// `voiceApiKey(config)` (`src/lib/audio.ts`).
fn voice_api_key(config: &Config) -> Option<String> {
    let provider = config.voice.get("provider").and_then(Value::as_str)?;
    match provider {
        "elevenlabs" => {
            let name = config
                .voice
                .get("keyEnv")
                .and_then(Value::as_str)
                .unwrap_or(crate::voice::ELEVENLABS_KEY_ENV);
            get_persona_secret(config, name)
        }
        "openai-compatible" => {
            let key_env = config
                .voice
                .get("openaiCompatible")
                .and_then(|o| o.get("keyEnv"))
                .and_then(Value::as_str);
            match key_env {
                Some(k) if !k.is_empty() => get_persona_secret(config, k),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Production probe implementations: the real backends.
#[derive(Debug, Default, Clone, Copy)]
pub struct LiveStatusProbeDeps;

impl StatusProbeDeps for LiveStatusProbeDeps {
    fn telegram_get_me(&self, token: &str) -> crate::telegram_api::GetMeResult {
        crate::telegram_api::telegram_get_me(token, &crate::telegram_api::ReqwestGetMeFetch, None)
    }

    fn gemini_embed(
        &self,
        api_key: &str,
        text: &str,
        model: &str,
        dims: i64,
    ) -> Result<(), String> {
        let e = crate::memory::config::Embeddings::Gemini {
            api_key: api_key.to_string(),
            model: model.to_string(),
            dims,
        };
        crate::memory::embed::embed_text(&e, false, text).map(|_| ())
    }

    fn openai_compatible_embed(
        &self,
        text: &str,
        base_url: &str,
        model: &str,
        api_key: Option<&str>,
        dims: i64,
    ) -> Result<(), String> {
        let e = crate::memory::config::Embeddings::OpenAi {
            base_url: base_url.to_string(),
            model: model.to_string(),
            api_key: api_key.unwrap_or("").to_string(),
            dims,
            query_prefix: String::new(),
            document_prefix: String::new(),
            max_chunk_chars: None,
        };
        crate::memory::embed::embed_text(&e, false, text).map(|_| ())
    }

    fn validate_elevenlabs_key(&self, key: &str) -> Result<(), String> {
        let mut http = crate::voice::LiveVoiceHttp;
        match crate::voice::validate_elevenlabs_key(key, &mut http) {
            crate::voice::ElevenLabsKeyCheck::Valid { .. } => Ok(()),
            crate::voice::ElevenLabsKeyCheck::Invalid { error } => Err(error),
        }
    }

    fn validate_openai_compatible_key(&self, key: &str, base_url: &str) -> Result<(), String> {
        let mut http = crate::voice::LiveVoiceHttp;
        match crate::voice::validate_open_ai_compatible_key(key, base_url, &mut http) {
            crate::voice::OpenAiKeyCheck::Valid { .. } => Ok(()),
            crate::voice::OpenAiKeyCheck::Invalid { error } => Err(error),
        }
    }

    fn reconcile_editor_connectors(&self) -> Vec<EditorConnectorResult> {
        let exe = std::env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let editors = crate::acp_auto_install::known_editors();
        crate::acp_auto_install::reconcile_editor_connectors(&exe, false, &editors, None, None)
    }

    fn is_phantombot_binary(&self) -> bool {
        std::env::current_exe()
            .map(|p| crate::binary_identity::is_phantombot_binary(&p.to_string_lossy()))
            .unwrap_or(false)
    }

    fn nightly_health(&self, persona_dir: &Path) -> NightlyHealth {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as f64;
        crate::turn::nightly::nightly_health(persona_dir, now_ms, None, None)
    }

    fn validate_decision_model_key(
        &self,
        base_url: &str,
        api_key: &str,
        model: Option<&str>,
    ) -> Result<(), String> {
        // One trivial choice decision against the configured endpoint. The
        // pong choice carries TWO options — the decisions gateway rejects a
        // single-option choice with HTTP 422.
        let questions = vec![(
            "pong".to_string(),
            DecisionModelQuestion::Choice {
                instructions: "Reply to the ping.".to_string(),
                criteria: vec![
                    ("ok".to_string(), "The ping was received".to_string()),
                    (
                        "unreachable".to_string(),
                        "The ping was not received".to_string(),
                    ),
                ],
            },
        )];
        let req = DecisionRequest {
            base_url,
            api_key,
            model: model.unwrap_or(DECISION_MODEL_DEFAULT_MODEL),
            instructions: "Answer the validation ping.",
            state: "Validation ping.",
            questions,
            timeout_ms: 5000,
            signal: None,
            retry_network_error_once: false,
            fetch: None,
        };
        match decision_model_decide(&req) {
            DecisionModelDecision::Ok { .. } => Ok(()),
            DecisionModelDecision::Err { error, .. } => Err(error),
        }
    }

    fn env(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }

    fn voice_api_key(&self, config: &Config) -> Option<String> {
        voice_api_key(config)
    }
}

/// `gatherStatusProbes(config, persona)` with the production deps.
pub fn gather_status_probes_live(config: &Config, persona: &str) -> StatusProbeLines {
    static LIVE: std::sync::OnceLock<Arc<dyn StatusProbeDeps>> = std::sync::OnceLock::new();
    let deps = LIVE.get_or_init(|| Arc::new(LiveStatusProbeDeps));
    gather_status_probes(Some(config), persona, deps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ClaudeHarness, Harnesses, PiHarness};
    use crate::telegram_api::{GetMeBot, GetMeResult};
    use serde_json::json;
    use std::collections::BTreeMap;

    type TelegramFn = Box<dyn Fn(&str) -> GetMeResult + Send + Sync>;
    type GeminiFn = Box<dyn Fn(&str, &str, &str, i64) -> Result<(), String> + Send + Sync>;
    type OpenAiEmbedFn =
        Box<dyn Fn(&str, &str, &str, Option<&str>, i64) -> Result<(), String> + Send + Sync>;
    type ValidateFn = Box<dyn Fn(&str) -> Result<(), String> + Send + Sync>;
    type ValidateOpenAiFn = Box<dyn Fn(&str, &str) -> Result<(), String> + Send + Sync>;
    type ReconcileFn = Box<dyn Fn() -> Vec<EditorConnectorResult> + Send + Sync>;
    type HealthFn = Box<dyn Fn(&Path) -> NightlyHealth + Send + Sync>;
    type DecisionValidateFn =
        Box<dyn Fn(&str, &str, Option<&str>) -> Result<(), String> + Send + Sync>;
    type VoiceKeyFn = Box<dyn Fn(&Config) -> Option<String> + Send + Sync>;

    /// Test deps: every probe a no-op unless a test overrides one.
    struct TestDeps {
        telegram: TelegramFn,
        gemini: GeminiFn,
        openai_embed: OpenAiEmbedFn,
        validate_elevenlabs: ValidateFn,
        validate_openai: ValidateOpenAiFn,
        reconcile: ReconcileFn,
        is_binary: Box<dyn Fn() -> bool + Send + Sync>,
        nightly: HealthFn,
        validate_decision: DecisionValidateFn,
        env: BTreeMap<String, String>,
        voice_key: VoiceKeyFn,
        deadline_ms: u64,
    }

    fn stub() -> TestDeps {
        TestDeps {
            telegram: Box::new(|_| GetMeResult::Err("stub".to_string())),
            gemini: Box::new(|_, _, _, _| Ok(())),
            openai_embed: Box::new(|_, _, _, _, _| Ok(())),
            validate_elevenlabs: Box::new(|_| Ok(())),
            validate_openai: Box::new(|_, _| Ok(())),
            reconcile: Box::new(Vec::new),
            is_binary: Box::new(|| false),
            nightly: Box::new(|_| NightlyHealth {
                status: NightlyHealthStatus::Ok,
                detail: "nothing pending".to_string(),
                backlog: 0,
                oldest_pending: None,
                last_run: None,
            }),
            validate_decision: Box::new(|_, _, _| Ok(())),
            env: BTreeMap::new(),
            voice_key: Box::new(|_| None),
            deadline_ms: PROBE_DEADLINE_MS,
        }
    }

    impl StatusProbeDeps for TestDeps {
        fn telegram_get_me(&self, token: &str) -> GetMeResult {
            (self.telegram)(token)
        }
        fn gemini_embed(
            &self,
            api_key: &str,
            text: &str,
            model: &str,
            dims: i64,
        ) -> Result<(), String> {
            (self.gemini)(api_key, text, model, dims)
        }
        fn openai_compatible_embed(
            &self,
            text: &str,
            base_url: &str,
            model: &str,
            api_key: Option<&str>,
            dims: i64,
        ) -> Result<(), String> {
            (self.openai_embed)(text, base_url, model, api_key, dims)
        }
        fn validate_elevenlabs_key(&self, key: &str) -> Result<(), String> {
            (self.validate_elevenlabs)(key)
        }
        fn validate_openai_compatible_key(&self, key: &str, base_url: &str) -> Result<(), String> {
            (self.validate_openai)(key, base_url)
        }
        fn reconcile_editor_connectors(&self) -> Vec<EditorConnectorResult> {
            (self.reconcile)()
        }
        fn is_phantombot_binary(&self) -> bool {
            (self.is_binary)()
        }
        fn nightly_health(&self, persona_dir: &Path) -> NightlyHealth {
            (self.nightly)(persona_dir)
        }
        fn validate_decision_model_key(
            &self,
            base_url: &str,
            api_key: &str,
            model: Option<&str>,
        ) -> Result<(), String> {
            (self.validate_decision)(base_url, api_key, model)
        }
        fn env(&self, name: &str) -> Option<String> {
            self.env.get(name).cloned()
        }
        fn voice_api_key(&self, config: &Config) -> Option<String> {
            (self.voice_key)(config)
        }
        fn deadline_ms(&self) -> u64 {
            self.deadline_ms
        }
    }

    fn base_config(personas_dir: &Path) -> Config {
        Config {
            default_persona: "phantom".into(),
            autostart_personas: None,
            autostart_modes: None,
            persona_layer: None,
            harness_idle_timeout_ms: 300_000,
            harness_hard_timeout_ms: 3_600_000,
            harness_soft_timeout_ms: None,
            harness_nudge_cap: None,
            harness_tool_timeout_ms: None,
            harness_thinking_timeout_ms: None,
            harness_startup_timeout_ms: 30_000,
            personas_dir: personas_dir.to_path_buf(),
            memory_db_path: personas_dir.join("m.sqlite"),
            config_path: personas_dir.join("config.toml"),
            harnesses: Harnesses {
                chain: Vec::new(),
                personas: None,
                own_bins: None,
                instances: None,
                claude: ClaudeHarness {
                    bin: "claude".into(),
                    model: "m".into(),
                    fallback_model: "fm".into(),
                },
                pi: PiHarness::default(),
                codex: None,
            },
            channels: json!({}),
            telegram_streaming: None,
            prompt_cache: None,
            tick: None,
            chattiness: None,
            update_channel: None,
            vault_agent_env: None,
            embeddings: json!({ "provider": "none" }),
            retrieval: None,
            durable_facts: None,
            voice: json!({ "provider": "none" }),
            jev: None,
            p2p: None,
        }
    }

    fn cfg() -> Config {
        base_config(&std::env::temp_dir().join("phantombot-probe-absent"))
    }

    fn run(config: &Config, persona: &str, deps: TestDeps) -> StatusProbeLines {
        let deps: Arc<dyn StatusProbeDeps> = Arc::new(deps);
        gather_status_probes(Some(config), persona, &deps)
    }

    fn bot(username: &str) -> GetMeResult {
        GetMeResult::Ok(GetMeBot {
            username: username.to_string(),
            first_name: None,
            id: 1,
        })
    }

    // ─── telegram ───────────────────────────────────────────────────────────

    #[test]
    fn telegram_returns_handle_ok_on_a_valid_token() {
        let mut c = cfg();
        c.channels = json!({ "telegram": { "token": "T" } });
        let mut deps = stub();
        deps.telegram = Box::new(|_| bot("robbie_bot"));
        let r = run(&c, "phantom", deps);
        assert_eq!(r.telegram.as_deref(), Some("@robbie_bot OK"));
    }

    #[test]
    fn telegram_surfaces_the_error_when_get_me_fails() {
        let mut c = cfg();
        c.channels = json!({ "telegram": { "token": "T" } });
        let mut deps = stub();
        deps.telegram = Box::new(|_| GetMeResult::Err("401 Unauthorized".to_string()));
        let r = run(&c, "phantom", deps);
        assert_eq!(r.telegram.as_deref(), Some("ERR (401 Unauthorized)"));
    }

    #[test]
    fn telegram_prefers_the_persona_bound_token_over_the_default() {
        let mut c = cfg();
        c.channels = json!({
            "telegram": { "token": "DEFAULT" },
            "telegramPersonas": { "kai": { "token": "KAI" } }
        });
        let seen = Arc::new(std::sync::Mutex::new(String::new()));
        let seen2 = Arc::clone(&seen);
        let mut deps = stub();
        deps.telegram = Box::new(move |token| {
            *seen2.lock().unwrap() = token.to_string();
            bot("kai_bot")
        });
        let r = run(&c, "kai", deps);
        assert_eq!(*seen.lock().unwrap(), "KAI");
        assert_eq!(r.telegram.as_deref(), Some("@kai_bot OK"));
    }

    #[test]
    fn telegram_is_omitted_when_no_token_is_configured() {
        let r = run(&cfg(), "phantom", stub());
        assert_eq!(r.telegram, None);
    }

    // ─── memory ─────────────────────────────────────────────────────────────

    #[test]
    fn memory_reports_okf_for_the_no_embeddings_mode() {
        let r = run(&cfg(), "phantom", stub());
        assert!(r.memory.as_deref().unwrap().contains("okf active"));
    }

    #[test]
    fn memory_probes_gemini_live_and_reports_ok() {
        let mut c = cfg();
        c.embeddings = json!({
            "provider": "gemini",
            "gemini": { "apiKey": "K", "model": "m", "dims": 1 }
        });
        let r = run(&c, "phantom", stub());
        assert_eq!(r.memory.as_deref(), Some("gemini embeddings OK"));
    }

    #[test]
    fn memory_reports_gemini_error_when_the_probe_fails() {
        let mut c = cfg();
        c.embeddings = json!({
            "provider": "gemini",
            "gemini": { "apiKey": "K", "model": "m", "dims": 1 }
        });
        let mut deps = stub();
        deps.gemini = Box::new(|_, _, _, _| Err("HTTP 429".to_string()));
        let r = run(&c, "phantom", deps);
        assert_eq!(
            r.memory.as_deref(),
            Some("gemini embeddings ERR (HTTP 429)")
        );
    }

    #[test]
    fn memory_flags_a_missing_gemini_key_without_a_network_call() {
        let mut c = cfg();
        c.embeddings = json!({
            "provider": "gemini",
            "gemini": { "apiKey": "", "model": "m", "dims": 1 }
        });
        let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let called2 = Arc::clone(&called);
        let mut deps = stub();
        deps.gemini = Box::new(move |_, _, _, _| {
            called2.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        });
        let r = run(&c, "phantom", deps);
        assert_eq!(r.memory.as_deref(), Some("gemini embeddings — no key"));
        assert!(!called.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn memory_probes_an_openai_compatible_endpoint_and_reports_ok() {
        let mut c = cfg();
        c.embeddings = json!({
            "provider": "openai-compatible",
            "openaiCompatible": {
                "baseUrl": "http://localhost:8082/v1",
                "model": "embed",
                "apiKey": "",
                "dims": 1,
                "queryPrefix": "",
                "documentPrefix": ""
            }
        });
        let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let called2 = Arc::clone(&called);
        let mut deps = stub();
        deps.openai_embed = Box::new(move |_, _, _, _, _| {
            called2.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        });
        let r = run(&c, "phantom", deps);
        assert_eq!(r.memory.as_deref(), Some("openai-compatible embeddings OK"));
        assert!(called.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn memory_reports_an_openai_compatible_endpoint_error() {
        let mut c = cfg();
        c.embeddings = json!({
            "provider": "openai-compatible",
            "openaiCompatible": {
                "baseUrl": "http://localhost:8082/v1",
                "model": "embed",
                "apiKey": "",
                "dims": 1,
                "queryPrefix": "",
                "documentPrefix": ""
            }
        });
        let mut deps = stub();
        deps.openai_embed = Box::new(|_, _, _, _, _| Err("network: refused".to_string()));
        let r = run(&c, "phantom", deps);
        assert_eq!(
            r.memory.as_deref(),
            Some("openai-compatible embeddings ERR (network: refused)")
        );
    }

    #[test]
    fn memory_reports_incomplete_openai_compatible_config() {
        let mut c = cfg();
        c.embeddings = json!({
            "provider": "openai-compatible",
            "openaiCompatible": { "baseUrl": "", "model": "embed" }
        });
        let r = run(&c, "phantom", stub());
        assert_eq!(
            r.memory.as_deref(),
            Some("openai-compatible embeddings ERR (incomplete config)")
        );
    }

    // ─── voice ──────────────────────────────────────────────────────────────

    #[test]
    fn voice_none_when_voice_disabled() {
        let r = run(&cfg(), "phantom", stub());
        assert_eq!(r.voice.as_deref(), Some("none"));
    }

    #[test]
    fn voice_elevenlabs_with_a_valid_key_reports_voice_ok() {
        let mut c = cfg();
        c.voice = json!({
            "provider": "elevenlabs",
            "elevenlabs": {
                "voiceId": "vX", "modelId": "m", "stability": 1,
                "similarityBoost": 0.7, "style": 0.8
            }
        });
        let mut deps = stub();
        deps.env
            .insert("PHANTOMBOT_ELEVENLABS_API_KEY".into(), "K".into());
        let r = run(&c, "phantom", deps);
        assert_eq!(r.voice.as_deref(), Some("elevenlabs vX OK"));
    }

    #[test]
    fn voice_elevenlabs_surfaces_a_validation_error() {
        let mut c = cfg();
        c.voice = json!({
            "provider": "elevenlabs",
            "elevenlabs": { "voiceId": "vX", "modelId": "m" }
        });
        let mut deps = stub();
        deps.env
            .insert("PHANTOMBOT_ELEVENLABS_API_KEY".into(), "K".into());
        deps.validate_elevenlabs = Box::new(|_| Err("401 Unauthorized — wrong key".to_string()));
        let r = run(&c, "phantom", deps);
        assert!(r.voice.as_deref().unwrap().contains("elevenlabs vX ERR"));
    }

    #[test]
    fn voice_flags_a_missing_voice_key_without_a_network_call() {
        let mut c = cfg();
        c.voice = json!({
            "provider": "openai-compatible",
            "openaiCompatible": {
                "baseUrl": "https://api.openai.com/v1",
                "keyEnv": "PHANTOMBOT_OPENAI_API_KEY",
                "sttModel": "whisper-1", "ttsModel": "tts-1",
                "voice": "nova", "speed": 1
            }
        });
        let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let called2 = Arc::clone(&called);
        let mut deps = stub();
        deps.validate_openai = Box::new(move |_, _| {
            called2.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        });
        let r = run(&c, "phantom", deps);
        assert_eq!(r.voice.as_deref(), Some("openai-compatible nova — no key"));
        assert!(!called.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn voice_azure_edge_reports_actionable_removal_guidance() {
        let mut c = cfg();
        c.voice = json!({
            "provider": "azure_edge",
            "azure_edge": { "voice": "en-US-JennyNeural", "rate": "+0%", "pitch": "+0Hz" }
        });
        let r = run(&c, "phantom", stub());
        assert!(r.voice.as_deref().unwrap().contains("azure_edge REMOVED"));
    }

    // ─── jev ────────────────────────────────────────────────────────────────

    fn decision_model_block(over: serde_json::Value) -> crate::config::DecisionModel {
        let base = json!({
            "provider": "openrouter",
            "model": "typesafe/jev-1.13",
            "base_url": "https://openrouter.ai/api/v1",
            "key_env": "PHANTOMBOT_JEV_API_KEY",
            "judge": { "enabled": true, "timeout_ms": 1500, "threshold": 80 },
            "router": { "enabled": false, "timeout_ms": 300 }
        });
        let mut v = base;
        if let (Some(base_obj), Some(over_obj)) = (v.as_object_mut(), over.as_object()) {
            for (k, val) in over_obj {
                base_obj.insert(k.clone(), val.clone());
            }
        }
        crate::config::DecisionModel {
            provider: v["provider"].as_str().unwrap().to_string(),
            stated_provider: v
                .get("stated_provider")
                .and_then(Value::as_str)
                .map(str::to_string),
            model: v["model"].as_str().unwrap().to_string(),
            base_url: v
                .get("base_url")
                .and_then(Value::as_str)
                .map(str::to_string),
            key_env: v["key_env"].as_str().unwrap().to_string(),
            api_key: v.get("api_key").and_then(Value::as_str).map(str::to_string),
            judge: crate::config::DecisionJudge {
                enabled: v["judge"]["enabled"].as_bool().unwrap(),
                timeout_ms: v["judge"]["timeout_ms"].as_u64().unwrap(),
                threshold: v["judge"]["threshold"].as_f64().unwrap(),
            },
            router: crate::config::DecisionConsumer {
                enabled: v["router"]["enabled"].as_bool().unwrap(),
                timeout_ms: v["router"]["timeout_ms"].as_u64().unwrap(),
            },
        }
    }

    #[test]
    fn jev_omitted_when_not_configured() {
        let r = run(&cfg(), "phantom", stub());
        assert_eq!(r.jev, None);
    }

    #[test]
    fn jev_reads_no_key_never_err_when_the_key_does_not_resolve() {
        let mut c = cfg();
        c.jev = Some(decision_model_block(json!({})));
        let r = run(&c, "phantom", stub());
        let line = r.jev.unwrap();
        assert!(line.contains("no key"));
        assert!(line.contains("judge on"));
        assert!(line.contains("router off"));
    }

    #[test]
    fn jev_reports_the_provider_name_as_written() {
        let mut c = cfg();
        c.jev = Some(decision_model_block(json!({
            "stated_provider": "acme",
            "base_url": "https://api.acme.dev/v1"
        })));
        let mut deps = stub();
        deps.env
            .insert("PHANTOMBOT_JEV_API_KEY".into(), "sk-test".into());
        let r = run(&c, "phantom", deps);
        assert_eq!(r.jev.as_deref(), Some("acme OK (judge on · router off)"));
    }

    #[test]
    fn jev_an_unknown_vendor_without_base_url_is_reported_never_probed() {
        let mut c = cfg();
        let mut j = decision_model_block(json!({
            "stated_provider": "acme",
            "key_env": "ACME_API_KEY"
        }));
        j.base_url = None;
        c.jev = Some(j);
        let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let called2 = Arc::clone(&called);
        let mut deps = stub();
        deps.env.insert("ACME_API_KEY".into(), "sk-acme".into());
        deps.validate_decision = Box::new(move |_, _, _| {
            called2.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        });
        let r = run(&c, "phantom", deps);
        assert_eq!(
            r.jev.as_deref(),
            Some("acme — no base_url (judge on · router off)")
        );
        assert!(!called.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn jev_validates_a_resolved_key_live_and_reports_ok_or_err() {
        let mut c = cfg();
        c.jev = Some(decision_model_block(json!({})));
        let mut deps = stub();
        deps.env
            .insert("PHANTOMBOT_JEV_API_KEY".into(), "sk-test".into());
        assert_eq!(
            run(&c, "phantom", deps).jev.as_deref(),
            Some("openrouter OK (judge on · router off)")
        );

        let mut deps = stub();
        deps.env
            .insert("PHANTOMBOT_JEV_API_KEY".into(), "sk-test".into());
        deps.validate_decision = Box::new(|_, _, _| Err("401 Unauthorized".to_string()));
        let r = run(&c, "phantom", deps);
        assert!(r.jev.as_deref().unwrap().contains("ERR (401 Unauthorized)"));
    }

    #[test]
    fn jev_leads_with_off_when_neither_consumer_is_enabled_and_never_probes() {
        let mut c = cfg();
        c.jev = Some(decision_model_block(json!({
            "judge": { "enabled": false, "timeout_ms": 1500, "threshold": 70 },
            "router": { "enabled": false, "timeout_ms": 800 }
        })));
        let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let called2 = Arc::clone(&called);
        let mut deps = stub();
        deps.env
            .insert("PHANTOMBOT_JEV_API_KEY".into(), "sk-test".into());
        deps.validate_decision = Box::new(move |_, _, _| {
            called2.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        });
        let r = run(&c, "phantom", deps);
        let line = r.jev.unwrap();
        assert!(line.starts_with("off"));
        assert!(line.contains("harness judge"));
        assert!(!called.load(std::sync::atomic::Ordering::SeqCst));
    }

    // ─── acp ────────────────────────────────────────────────────────────────

    fn connector(editor: &str, action: EditorConnectorAction) -> EditorConnectorResult {
        EditorConnectorResult {
            editor: editor.to_string(),
            action,
            settings_path: String::new(),
            error: None,
            proposed_api: None,
            proposed_api_error: None,
        }
    }

    #[test]
    fn acp_is_omitted_when_not_running_as_the_phantombot_binary() {
        let r = run(&cfg(), "phantom", stub());
        assert_eq!(r.acp, None);
    }

    #[test]
    fn acp_summarizes_detected_editors_skipping_not_detected() {
        let mut deps = stub();
        deps.is_binary = Box::new(|| true);
        deps.reconcile = Box::new(|| {
            vec![
                connector("zed", EditorConnectorAction::Current),
                connector("vscode", EditorConnectorAction::Stale),
                connector("ghost", EditorConnectorAction::NotDetected),
            ]
        });
        let r = run(&cfg(), "phantom", deps);
        assert_eq!(r.acp.as_deref(), Some("zed ✓, vscode ⚠ stale"));
    }

    #[test]
    fn acp_reports_no_editors_when_none_detected() {
        let mut deps = stub();
        deps.is_binary = Box::new(|| true);
        deps.reconcile = Box::new(|| vec![connector("zed", EditorConnectorAction::NotDetected)]);
        let r = run(&cfg(), "phantom", deps);
        assert_eq!(r.acp.as_deref(), Some("no editors detected"));
    }

    // ─── resilience ─────────────────────────────────────────────────────────

    #[test]
    fn a_panicking_probe_is_swallowed_and_yields_none() {
        let mut c = cfg();
        c.channels = json!({ "telegram": { "token": "T" } });
        let mut deps = stub();
        deps.telegram = Box::new(|_| panic!("boom"));
        let r = run(&c, "phantom", deps);
        assert_eq!(r.telegram, None);
    }

    #[test]
    fn a_probe_that_never_settles_is_capped_by_the_shared_deadline() {
        let mut c = cfg();
        c.channels = json!({ "telegram": { "token": "T" } });
        c.embeddings = json!({
            "provider": "gemini",
            "gemini": { "apiKey": "k", "model": "m", "dims": 1 }
        });
        let started = Instant::now();
        let mut deps = stub();
        deps.deadline_ms = 20;
        deps.gemini = Box::new(|_, _, _, _| {
            std::thread::sleep(Duration::from_millis(1500));
            Ok(())
        });
        deps.telegram = Box::new(|_| bot("robbie_bot"));
        let r = run(&c, "phantom", deps);
        assert_eq!(r.memory, None);
        assert_eq!(r.telegram.as_deref(), Some("@robbie_bot OK"));
        assert!(started.elapsed() < Duration::from_millis(1000));
    }

    #[test]
    fn a_probe_that_settles_before_the_deadline_still_reports_normally() {
        let mut c = cfg();
        c.embeddings = json!({
            "provider": "gemini",
            "gemini": { "apiKey": "k", "model": "m", "dims": 1 }
        });
        let mut deps = stub();
        deps.deadline_ms = 500;
        let r = run(&c, "phantom", deps);
        assert_eq!(r.memory.as_deref(), Some("gemini embeddings OK"));
    }

    // ─── dreaming ───────────────────────────────────────────────────────────

    #[test]
    fn dreaming_renders_each_health_state() {
        let tmp = tempfile::tempdir().unwrap();
        let personas = tmp.path();
        std::fs::create_dir_all(personas.join("phantom").join("memory")).unwrap();
        let cases = [
            (
                NightlyHealthStatus::Ok,
                "nothing pending",
                "OK (nothing pending)",
            ),
            (
                NightlyHealthStatus::Running,
                "2/5 dates, on 2026-06-02",
                "RUNNING (2/5 dates, on 2026-06-02)",
            ),
            (
                NightlyHealthStatus::Warning,
                "2 dates pending, oldest 2026-06-02",
                "WARN (2 dates pending, oldest 2026-06-02)",
            ),
            (
                NightlyHealthStatus::Error,
                "sweep stalled on 2026-06-02",
                "ERR (sweep stalled on 2026-06-02)",
            ),
        ];
        for (status, detail, expected) in cases {
            let c = base_config(personas);
            let mut deps = stub();
            deps.nightly = Box::new(move |_| NightlyHealth {
                status,
                detail: detail.to_string(),
                backlog: 0,
                oldest_pending: None,
                last_run: None,
            });
            let r = run(&c, "phantom", deps);
            assert_eq!(r.dreaming.as_deref(), Some(expected));
        }
    }

    #[test]
    fn dreaming_omits_the_line_when_the_persona_dir_does_not_exist() {
        let tmp = tempfile::tempdir().unwrap();
        let c = base_config(&tmp.path().join("nope"));
        let r = run(&c, "phantom", stub());
        assert_eq!(r.dreaming, None);
    }

    #[test]
    fn a_panicking_health_read_drops_the_line_instead_of_failing_status() {
        let tmp = tempfile::tempdir().unwrap();
        let personas = tmp.path();
        std::fs::create_dir_all(personas.join("phantom").join("memory")).unwrap();
        let mut c = base_config(personas);
        c.channels = json!({ "telegram": { "token": "T" } });
        let mut deps = stub();
        deps.nightly = Box::new(|_| panic!("ledger on fire"));
        deps.telegram = Box::new(|_| bot("robbie_bot"));
        let r = run(&c, "phantom", deps);
        assert_eq!(r.dreaming, None);
        assert!(r.telegram.is_some());
    }
}
