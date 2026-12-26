//! `phantombot embedding` (`src/cli/embedding.ts`, R7): configure the
//! persona's semantic-memory embeddings — Gemini, an OpenAI-compatible
//! endpoint, or none (OKF field-weighted BM25 + link-graph expansion).
//!
//! The walkthrough is `tui::memory_flow` (R8), the same flow the TS terminal
//! path drives through `runStandaloneFlow`; this module is its CLI head: the
//! questions through [`Prompter`] (clack's stand-in, see
//! [`crate::cli_prompt`]), the data/IO half (`MemoryFlowDeps`) over the
//! persona's config, vault, the live one-token embed and the Models API, and
//! the WRITE path ([`apply_embedding_config`], `applyEmbeddingConfig`): the key
//! into the persona's vault, then `[embeddings]` in the persona's config.toml.
//! When the vault refuses, the key is kept in config.toml and the run fails
//! with the vault's reason — exactly the TS order.
//!
//! Recorded divergences:
//! - the questions are plain lines, not screens/clack boxes
//!   ([`crate::cli_prompt`]); the TS non-TTY clack branch asks the same
//!   questions, so both TS branches collapse onto the one flow here.

use std::io::Write;
use std::path::Path;

use serde_json::Value;

use crate::cli_prompt::{ChoosePrompt, PromptOption, Prompter, ValuePrompt};
use crate::cli_restart::maybe_prompt_restart;
use crate::config::openai_compatible_credentials::{
    find_openai_compatible_credential, EmbeddingsEndpointConfig, StoredOpenAICompatibleCredential,
    VoiceEndpointConfig,
};
use crate::config::persona_config::{persona_config_path, set_in, update_config_toml};
use crate::config::Config;
use crate::decision_model_cli::{set_persona_secret, SetSecretResult};
use crate::services::lifecycle::ServiceControl;
use crate::tui::memory_flow::{
    configure_memory, ChooseInput, EmbedResult, EmbeddingConfigUpdate, EmbeddingsConfig,
    EmbeddingsProvider, GeminiSettings, MemoryFlowDeps, MemoryFlowResult, MemoryQuestions,
    OpenAiCompatibleConfigUpdate, OpenAiCompatibleSettings, ValueInput, GEMINI_DIMS, GEMINI_MODEL,
};

/// `DEFAULT_OPENAI_COMPATIBLE_MAX_CHUNK_CHARS` (src/config.ts).
pub const DEFAULT_OPENAI_COMPATIBLE_MAX_CHUNK_CHARS: i64 =
    crate::memory::config::DEFAULT_OPENAI_COMPATIBLE_MAX_CHUNK_CHARS;
pub const GEMINI_KEY_ENV: &str = "PHANTOMBOT_GEMINI_API_KEY";
pub const OPENAI_COMPATIBLE_KEY_ENV: &str = "PHANTOMBOT_OPENAI_COMPATIBLE_API_KEY";

/// The vault/IO seams of [`apply_embedding_config`] and the flow
/// (`writeSecret` / `clearSecret` / `validate*` / `fetchModels` /
/// `findOpenAICredential` in the TS).
pub trait EmbeddingCliDeps {
    fn write_secret(
        &mut self,
        config: &Config,
        name: &str,
        value: &str,
        persona: &str,
    ) -> SetSecretResult;
    fn clear_secret(&mut self, config: &Config, name: &str, persona: &str) -> SetSecretResult;
    fn validate_gemini(&mut self, api_key: &str) -> EmbedResult;
    fn validate_openai(&mut self, settings: &OpenAiCompatibleConfigUpdate) -> EmbedResult;
    /// `None` = use the default Models-API discovery.
    fn fetch_models(&mut self, _base_url: &str, _api_key: &str) -> Option<Vec<String>> {
        None
    }
    /// `findOpenAICompatibleCredential(config, persona, baseUrl)?.value`.
    fn find_openai_credential(
        &mut self,
        config: &Config,
        persona: &str,
        base_url: &str,
    ) -> Option<String>;
}

fn str_at<'a>(v: Option<&'a Value>, key: &str) -> Option<&'a str> {
    v.and_then(|v| v.get(key)).and_then(Value::as_str)
}

fn u64_at(v: Option<&Value>, key: &str) -> Option<u64> {
    let n = v.and_then(|v| v.get(key))?;
    n.as_u64().or_else(|| {
        n.as_f64()
            .filter(|f| f.is_finite() && *f >= 0.0)
            .map(|f| f as u64)
    })
}

/// `config.embeddings` (the loaded, camelCase JSON block) as the flow's
/// typed shape, so defaults prefill from reality.
pub fn embeddings_config_from(embeddings: &Value) -> EmbeddingsConfig {
    let provider = str_at(Some(embeddings), "provider")
        .and_then(EmbeddingsProvider::parse)
        .unwrap_or_default();
    let gemini = embeddings
        .get("gemini")
        .filter(|g| g.is_object())
        .map(|g| GeminiSettings {
            api_key: str_at(Some(g), "apiKey").unwrap_or("").to_string(),
            model: str_at(Some(g), "model").unwrap_or(GEMINI_MODEL).to_string(),
            dims: u64_at(Some(g), "dims").unwrap_or(GEMINI_DIMS),
        });
    let openai_compatible = embeddings
        .get("openaiCompatible")
        .filter(|o| o.is_object())
        .map(|o| OpenAiCompatibleSettings {
            base_url: str_at(Some(o), "baseUrl").unwrap_or("").to_string(),
            model: str_at(Some(o), "model").unwrap_or("").to_string(),
            api_key: str_at(Some(o), "apiKey").unwrap_or("").to_string(),
            dims: u64_at(Some(o), "dims").unwrap_or(0),
            query_prefix: str_at(Some(o), "queryPrefix").unwrap_or("").to_string(),
            document_prefix: str_at(Some(o), "documentPrefix").unwrap_or("").to_string(),
            max_chunk_chars: u64_at(Some(o), "maxChunkChars"),
        });
    EmbeddingsConfig {
        provider,
        gemini,
        openai_compatible,
    }
}

/// `deleteIn(root, path)`: a missing or non-table intermediate is a no-op.
fn delete_in(root: &mut toml::Table, path: &[&str]) {
    let Some((last, prefix)) = path.split_last() else {
        return;
    };
    let mut cur = root;
    for key in prefix {
        cur = match cur.get_mut(*key) {
            Some(toml::Value::Table(t)) => t,
            _ => return,
        };
    }
    cur.remove(*last);
}

/// `getIn(root, path)`.
fn get_in<'a>(root: &'a toml::Table, path: &[&str]) -> Option<&'a toml::Value> {
    let (last, prefix) = path.split_last()?;
    let mut cur = root;
    for key in prefix {
        cur = cur.get(*key)?.as_table()?;
    }
    cur.get(*last)
}

fn int(n: u64) -> toml::Value {
    toml::Value::Integer(i64::try_from(n).unwrap_or(i64::MAX))
}

fn string(s: &str) -> toml::Value {
    toml::Value::String(s.to_string())
}

/// `applyEmbeddingConfig`: the key into the persona's vault first (an
/// OpenAI-compatible run with no key CLEARS the stored one), then
/// `[embeddings]` in the persona's config.toml. A vault refusal keeps the key
/// in config.toml and is reported as `Err` AFTER the config write. `none`
/// flips only the provider and leaves the other blocks for re-enabling later.
pub fn apply_embedding_config(
    config: &Config,
    persona: &str,
    update: &EmbeddingConfigUpdate,
    deps: &mut dyn EmbeddingCliDeps,
) -> Result<(), String> {
    let config_path = persona_config_path(&config.personas_dir, persona);
    let mut secret: Option<(&str, SetSecretResult)> = None;

    match update {
        EmbeddingConfigUpdate::Gemini { api_key, .. } => {
            let r = deps.write_secret(
                config,
                GEMINI_KEY_ENV,
                api_key.as_deref().unwrap_or(""),
                persona,
            );
            secret = Some((GEMINI_KEY_ENV, r));
        }
        EmbeddingConfigUpdate::OpenAiCompatible(o) => {
            let key = o.api_key.as_deref().unwrap_or("");
            let r = if key.is_empty() {
                deps.clear_secret(config, OPENAI_COMPATIBLE_KEY_ENV, persona)
            } else {
                deps.write_secret(config, OPENAI_COMPATIBLE_KEY_ENV, key, persona)
            };
            secret = Some((OPENAI_COMPATIBLE_KEY_ENV, r));
        }
        EmbeddingConfigUpdate::None => {}
    }
    let stored = secret.as_ref().is_some_and(|(_, r)| r.ok);

    update_config_toml(&config_path, |toml| {
        set_in(
            toml,
            &["embeddings", "provider"],
            string(update.provider().as_str()),
        );
        match update {
            EmbeddingConfigUpdate::Gemini {
                api_key,
                model,
                dims,
            } => {
                if stored {
                    delete_in(toml, &["embeddings", "gemini", "api_key"]);
                } else {
                    set_in(
                        toml,
                        &["embeddings", "gemini", "api_key"],
                        string(api_key.as_deref().unwrap_or("")),
                    );
                }
                set_in(
                    toml,
                    &["embeddings", "gemini", "model"],
                    string(model.as_deref().unwrap_or(GEMINI_MODEL)),
                );
                set_in(
                    toml,
                    &["embeddings", "gemini", "dims"],
                    int(dims.unwrap_or(GEMINI_DIMS)),
                );
            }
            EmbeddingConfigUpdate::OpenAiCompatible(o) => {
                let base = ["embeddings", "openai_compatible"];
                let at = |k: &'static str| [base[0], base[1], k];
                set_in(toml, &at("base_url"), string(&o.base_url));
                set_in(toml, &at("model"), string(&o.model));
                if stored {
                    delete_in(toml, &at("api_key"));
                } else {
                    set_in(
                        toml,
                        &at("api_key"),
                        string(o.api_key.as_deref().unwrap_or("")),
                    );
                }
                set_in(toml, &at("dims"), int(o.dims.unwrap_or(0)));
                set_in(
                    toml,
                    &at("query_prefix"),
                    string(o.query_prefix.as_deref().unwrap_or("")),
                );
                set_in(
                    toml,
                    &at("document_prefix"),
                    string(o.document_prefix.as_deref().unwrap_or("")),
                );
                // `o.maxChunkChars ?? getIn(toml, …) ?? DEFAULT`.
                let max = match o.max_chunk_chars {
                    Some(n) => int(n),
                    None => get_in(toml, &at("max_chunk_chars")).cloned().unwrap_or(
                        toml::Value::Integer(DEFAULT_OPENAI_COMPATIBLE_MAX_CHUNK_CHARS),
                    ),
                };
                set_in(toml, &at("max_chunk_chars"), max);
            }
            EmbeddingConfigUpdate::None => {}
        }
    })
    .map_err(|e| e.to_string())?;

    if let Some((name, r)) = secret {
        if !r.ok {
            let target = r
                .persona
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| persona.to_string());
            return Err(format!(
                "embedding: could not store {name} in the {target} vault; kept the key in config.toml: {}",
                r.error.unwrap_or_else(|| "unknown error".to_string())
            ));
        }
    }
    Ok(())
}

/// The flow's questions answered through a [`Prompter`].
struct PrompterQuestions<'a> {
    prompter: &'a mut dyn Prompter,
}

impl MemoryQuestions for PrompterQuestions<'_> {
    fn choose(&mut self, input: ChooseInput) -> Option<String> {
        self.prompter.choose(&ChoosePrompt {
            title: input.title,
            description: input.description,
            initial: input.initial,
            options: input
                .options
                .into_iter()
                .map(|o| PromptOption {
                    value: o.value,
                    label: o.label,
                    hint: o.hint,
                })
                .collect(),
        })
    }

    fn value(&mut self, input: ValueInput) -> Option<String> {
        self.prompter.value(&ValuePrompt {
            title: input.title,
            hint: input.hint,
            masked: input.masked,
            initial: input.initial,
            allow_empty: input.allow_empty,
        })
    }
}

struct FlowDeps<'a> {
    config: &'a Config,
    persona: &'a str,
    existing: EmbeddingsConfig,
    deps: &'a mut dyn EmbeddingCliDeps,
}

impl MemoryFlowDeps for FlowDeps<'_> {
    fn existing(&self) -> &EmbeddingsConfig {
        &self.existing
    }
    fn validate_gemini(&mut self, api_key: &str) -> EmbedResult {
        self.deps.validate_gemini(api_key)
    }
    fn validate_openai(&mut self, settings: &OpenAiCompatibleConfigUpdate) -> EmbedResult {
        self.deps.validate_openai(settings)
    }
    fn find_openai_credential(&mut self, base_url: &str) -> Option<String> {
        self.deps
            .find_openai_credential(self.config, self.persona, base_url)
    }
    fn fetch_models(&mut self, base_url: &str, api_key: &str) -> Option<Vec<String>> {
        self.deps.fetch_models(base_url, api_key)
    }
}

/// The result line: `init` keeps its own closing line for the end.
fn close(prompter: &mut dyn Prompter, embedded: bool, message: &str) {
    if embedded {
        prompter.note("Memory search", message);
    } else {
        prompter.outro(message);
    }
}

pub struct RunEmbeddingInput<'a> {
    pub persona: Option<&'a str>,
    /// Injected config (tests); `None` → `load_for_persona`.
    pub config: Option<&'a Config>,
    pub prompter: &'a mut dyn Prompter,
    pub err: &'a mut dyn Write,
    pub deps: &'a mut dyn EmbeddingCliDeps,
    pub service: &'a mut dyn ServiceControl,
    /// Inside `phantombot init`: no opening or closing line of its own, and no
    /// restart question (`init` installs the service afterwards).
    pub embedded: bool,
}

/// `runEmbedding` (src/cli/embedding.ts). Exit codes: 0 for a saved,
/// unchanged, rejected or cancelled run (the TS standalone flow returns its
/// message, not a failure); 1 when the config cannot be loaded or the save
/// fails.
pub fn run_embedding(input: RunEmbeddingInput<'_>) -> i32 {
    let RunEmbeddingInput {
        persona: explicit,
        config: injected,
        prompter,
        err,
        deps,
        service,
        embedded,
    } = input;
    let loaded: Option<Config> = match injected {
        Some(_) => None,
        None => match crate::config::load_for_persona(explicit.unwrap_or("")) {
            Ok(c) => Some(c),
            Err(e) => {
                let _ = writeln!(err, "embedding: {e}");
                return 1;
            }
        },
    };
    let config: &Config = match injected {
        Some(c) => c,
        None => loaded.as_ref().expect("config loaded above"),
    };
    let persona = match injected {
        Some(_) => crate::ask::resolve_persona(explicit, config),
        None => config
            .persona_layer
            .clone()
            .unwrap_or_else(|| config.default_persona.clone()),
    };

    if !embedded {
        prompter.intro("Configure embeddings");
    }
    let result = {
        let mut q = PrompterQuestions {
            prompter: &mut *prompter,
        };
        let mut flow = FlowDeps {
            config,
            persona: &persona,
            existing: embeddings_config_from(&config.embeddings),
            deps: &mut *deps,
        };
        configure_memory(&persona, &mut q, &mut flow)
    };
    let message = match result {
        None => "memory unchanged".to_string(),
        Some(MemoryFlowResult::Rejected { rejected }) => {
            format!("memory unchanged — rejected: {rejected}")
        }
        Some(MemoryFlowResult::Update { update, summary }) => {
            match apply_embedding_config(config, &persona, &update, deps) {
                Ok(()) => {
                    if !embedded {
                        maybe_prompt_restart(service, prompter);
                    }
                    format!("memory saved: {summary}")
                }
                Err(e) => {
                    close(prompter, embedded, &e);
                    let _ = writeln!(err, "{e}");
                    return 1;
                }
            }
        }
    };
    close(prompter, embedded, &message);
    0
}

/// `unsetPersonaSecret(config, name, persona)`: remove the row from the
/// persona's vault and from this process's environment.
pub fn unset_persona_secret(config: &Config, name: &str, persona: &str) -> SetSecretResult {
    let target = if persona.is_empty() {
        config.default_persona.clone()
    } else {
        persona.to_string()
    };
    let dir = config.personas_dir.join(&target);
    let fail = |message: String| {
        crate::log::warn(
            "vault: wizard unset failed",
            &[
                ("name", Value::String(name.to_string())),
                ("error", Value::String(message.clone())),
            ],
        );
        SetSecretResult {
            ok: false,
            persona: Some(target.clone()),
            error: Some(message),
        }
    };
    let Some(vault) = crate::vault::resolve::open(&dir) else {
        return fail(format!(
            "no vault at {}",
            dir.join("vault.sqlite").display()
        ));
    };
    if let Err(e) = vault.unset(name) {
        return fail(e.to_string());
    }
    std::env::remove_var(name);
    SetSecretResult {
        ok: true,
        persona: Some(target),
        error: None,
    }
}

/// `getPersonaSecretStrict`: the persona's own vault value only.
pub(crate) fn persona_vault_secret(dir: &Path, name: &str) -> Option<String> {
    if !crate::vault::store::vault_path(dir).is_file() {
        return None;
    }
    let vault = crate::vault::resolve::open(dir)?;
    match vault.get(name) {
        Ok(Some(Ok(value))) if !value.is_empty() => Some(value),
        _ => None,
    }
}

/// `findOpenAICompatibleCredential(config, persona, baseUrl)?.value`.
pub fn find_stored_openai_credential(
    config: &Config,
    persona: &str,
    base_url: &str,
) -> Option<String> {
    find_stored_openai_compatible(config, persona, base_url).map(|c| c.value)
}

/// `findOpenAICompatibleCredential(config, persona, baseUrl)` over the loaded
/// config and the persona's own vault.
pub(crate) fn find_stored_openai_compatible(
    config: &Config,
    persona: &str,
    base_url: &str,
) -> Option<StoredOpenAICompatibleCredential> {
    let voice_o = config.voice.get("openaiCompatible");
    let voice = voice_o.and_then(|o| {
        Some(VoiceEndpointConfig {
            base_url: o.get("baseUrl")?.as_str()?,
            key_env: o.get("keyEnv")?.as_str()?,
        })
    });
    let emb_o = config.embeddings.get("openaiCompatible");
    let embeddings = emb_o.and_then(|o| {
        Some(EmbeddingsEndpointConfig {
            provider: config.embeddings.get("provider").and_then(Value::as_str),
            base_url: o.get("baseUrl")?.as_str()?,
            api_key: o.get("apiKey").and_then(Value::as_str),
        })
    });
    let dir = config.personas_dir.join(persona);
    find_openai_compatible_credential(voice.as_ref(), embeddings.as_ref(), base_url, |name| {
        persona_vault_secret(&dir, name)
    })
}

/// Production seams: the real vault, the live one-token embed, default
/// discovery.
pub struct LiveEmbeddingDeps;

fn embed_dims(e: &crate::memory::config::Embeddings, text: &str) -> EmbedResult {
    match crate::memory::embed::embed_text(e, false, text) {
        Ok(v) => EmbedResult::Ok {
            dims: v.len() as u64,
        },
        Err(error) => EmbedResult::Err { error },
    }
}

impl EmbeddingCliDeps for LiveEmbeddingDeps {
    fn write_secret(
        &mut self,
        config: &Config,
        name: &str,
        value: &str,
        persona: &str,
    ) -> SetSecretResult {
        set_persona_secret(config, name, value, Some(persona))
    }
    fn clear_secret(&mut self, config: &Config, name: &str, persona: &str) -> SetSecretResult {
        unset_persona_secret(config, name, persona)
    }
    fn validate_gemini(&mut self, api_key: &str) -> EmbedResult {
        // TS: geminiEmbed(key, "test", {model: DEFAULT_MODEL, dims: DEFAULT_DIMS}).
        embed_dims(
            &crate::memory::config::Embeddings::Gemini {
                api_key: api_key.to_string(),
                model: GEMINI_MODEL.to_string(),
                dims: GEMINI_DIMS as i64,
            },
            "test",
        )
    }
    fn validate_openai(&mut self, s: &OpenAiCompatibleConfigUpdate) -> EmbedResult {
        // TS: openaiCompatibleEmbed("test", {baseUrl, model, apiKey}) — no
        // dims (detected) and no prefixes.
        embed_dims(
            &crate::memory::config::Embeddings::OpenAi {
                base_url: s.base_url.clone(),
                model: s.model.clone(),
                api_key: s.api_key.clone().unwrap_or_default(),
                dims: 0,
                query_prefix: String::new(),
                document_prefix: String::new(),
                max_chunk_chars: None,
            },
            "test",
        )
    }
    fn find_openai_credential(
        &mut self,
        config: &Config,
        persona: &str,
        base_url: &str,
    ) -> Option<String> {
        find_stored_openai_credential(config, persona, base_url)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::cli_prompt::ConfirmPrompt;
    use serde_json::json;
    use std::collections::VecDeque;

    struct FakePrompter {
        answers: VecDeque<Option<String>>,
        outros: Vec<String>,
        intros: Vec<String>,
        titles: Vec<String>,
    }

    impl FakePrompter {
        fn new(answers: &[Option<&str>]) -> Self {
            FakePrompter {
                answers: answers.iter().map(|a| a.map(str::to_string)).collect(),
                outros: Vec::new(),
                intros: Vec::new(),
                titles: Vec::new(),
            }
        }
    }

    impl Prompter for FakePrompter {
        fn intro(&mut self, t: &str) {
            self.intros.push(t.to_string());
        }
        fn outro(&mut self, m: &str) {
            self.outros.push(m.to_string());
        }
        fn note(&mut self, _t: &str, _b: &str) {}
        fn choose(&mut self, i: &ChoosePrompt) -> Option<String> {
            self.titles.push(i.title.clone());
            self.answers.pop_front().flatten()
        }
        fn value(&mut self, i: &ValuePrompt) -> Option<String> {
            self.titles.push(i.title.clone());
            self.answers.pop_front().flatten()
        }
        fn confirm(&mut self, _i: &ConfirmPrompt) -> Option<bool> {
            None
        }
    }

    #[derive(Default)]
    struct FakeDeps {
        vault_ok: bool,
        writes: Vec<(String, String)>,
        clears: Vec<String>,
        gemini: Option<EmbedResult>,
        openai: Option<EmbedResult>,
        openai_seen: Vec<OpenAiCompatibleConfigUpdate>,
        models: Option<Vec<String>>,
        credential: Option<String>,
    }

    impl EmbeddingCliDeps for FakeDeps {
        fn write_secret(&mut self, _c: &Config, n: &str, v: &str, p: &str) -> SetSecretResult {
            self.writes.push((n.to_string(), v.to_string()));
            SetSecretResult {
                ok: self.vault_ok,
                persona: Some(p.to_string()),
                error: (!self.vault_ok).then(|| "locked".to_string()),
            }
        }
        fn clear_secret(&mut self, _c: &Config, n: &str, p: &str) -> SetSecretResult {
            self.clears.push(n.to_string());
            SetSecretResult {
                ok: self.vault_ok,
                persona: Some(p.to_string()),
                error: (!self.vault_ok).then(|| "locked".to_string()),
            }
        }
        fn validate_gemini(&mut self, _k: &str) -> EmbedResult {
            self.gemini
                .clone()
                .unwrap_or(EmbedResult::Ok { dims: 1536 })
        }
        fn validate_openai(&mut self, s: &OpenAiCompatibleConfigUpdate) -> EmbedResult {
            self.openai_seen.push(s.clone());
            self.openai.clone().unwrap_or(EmbedResult::Ok { dims: 768 })
        }
        fn fetch_models(&mut self, _b: &str, _k: &str) -> Option<Vec<String>> {
            Some(self.models.clone().unwrap_or_default())
        }
        fn find_openai_credential(&mut self, _c: &Config, _p: &str, _b: &str) -> Option<String> {
            self.credential.clone()
        }
    }

    pub(crate) fn cfg(dir: &Path, embeddings: Value) -> Config {
        let mut c = {
            use crate::config::{ClaudeHarness, Harnesses, PiHarness};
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
                personas_dir: dir.to_path_buf(),
                memory_db_path: dir.join("m.sqlite"),
                config_path: dir.join("config.toml"),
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
                channels: serde_json::Value::Null,
                telegram_streaming: None,
                prompt_cache: None,
                tick: None,
                chattiness: None,
                update_channel: None,
                vault_agent_env: None,
                embeddings: serde_json::Value::Null,
                retrieval: None,
                durable_facts: None,
                voice: serde_json::Value::Null,
                jev: None,
                p2p: None,
            }
        };
        c.default_persona = "nova".to_string();
        c.embeddings = embeddings;
        std::fs::create_dir_all(dir.join("nova")).unwrap();
        c
    }

    fn read_toml(dir: &Path) -> toml::Table {
        let text = std::fs::read_to_string(persona_config_path(dir, "nova")).unwrap();
        text.parse().unwrap()
    }

    fn run(c: &Config, p: &mut FakePrompter, d: &mut FakeDeps) -> (i32, String) {
        let mut err = Vec::new();
        let code = run_embedding(RunEmbeddingInput {
            persona: Some("nova"),
            config: Some(c),
            prompter: p,
            err: &mut err,
            deps: d,
            service: &mut crate::cli_restart::testing::FakeService::default(),
            embedded: false,
        });
        (code, String::from_utf8(err).unwrap())
    }

    #[test]
    fn embeddings_config_reads_the_loaded_camel_case_block() {
        let e = embeddings_config_from(&json!({
            "provider": "openai-compatible",
            "gemini": {"apiKey": "g", "model": "m", "dims": 3072},
            "openaiCompatible": {"baseUrl": "http://h/v1", "model": "e", "apiKey": "",
                "dims": 768.0, "queryPrefix": "q: ", "documentPrefix": "d: ", "maxChunkChars": 4000}
        }));
        assert_eq!(e.provider, EmbeddingsProvider::OpenAiCompatible);
        assert_eq!(e.gemini.as_ref().unwrap().dims, 3072);
        let o = e.openai_compatible.unwrap();
        assert_eq!(o.dims, 768);
        assert_eq!(o.query_prefix, "q: ");
        assert_eq!(o.max_chunk_chars, Some(4000));
        assert_eq!(
            embeddings_config_from(&json!({"provider": "weird"})).provider,
            EmbeddingsProvider::None
        );
    }

    #[test]
    fn none_flips_only_the_provider_and_keeps_the_gemini_block() {
        let dir = tempfile::tempdir().unwrap();
        let c = cfg(dir.path(), json!({"provider": "gemini"}));
        std::fs::write(
            persona_config_path(dir.path(), "nova"),
            "[embeddings]\nprovider = \"gemini\"\n[embeddings.gemini]\nmodel = \"x\"\n",
        )
        .unwrap();
        let mut p = FakePrompter::new(&[Some("none")]);
        let mut d = FakeDeps {
            vault_ok: true,
            ..Default::default()
        };
        let (code, _) = run(&c, &mut p, &mut d);
        assert_eq!(code, 0);
        assert_eq!(p.intros, vec!["Configure embeddings"]);
        assert_eq!(
            p.outros,
            vec!["memory saved: lexical only (embeddings off)"]
        );
        let t = read_toml(dir.path());
        assert_eq!(
            get_in(&t, &["embeddings", "provider"]).unwrap().as_str(),
            Some("none")
        );
        assert_eq!(
            get_in(&t, &["embeddings", "gemini", "model"])
                .unwrap()
                .as_str(),
            Some("x")
        );
        assert!(d.writes.is_empty() && d.clears.is_empty());
    }

    #[test]
    fn gemini_stores_the_key_in_the_vault_and_never_in_config() {
        let dir = tempfile::tempdir().unwrap();
        let c = cfg(dir.path(), json!({"provider": "none"}));
        std::fs::write(
            persona_config_path(dir.path(), "nova"),
            "[embeddings.gemini]\napi_key = \"old-plaintext\"\n",
        )
        .unwrap();
        let mut p = FakePrompter::new(&[Some("gemini"), Some("  AIza-new  ")]);
        let mut d = FakeDeps {
            vault_ok: true,
            ..Default::default()
        };
        let (code, _) = run(&c, &mut p, &mut d);
        assert_eq!(code, 0);
        assert_eq!(
            d.writes,
            vec![(GEMINI_KEY_ENV.to_string(), "AIza-new".to_string())]
        );
        let t = read_toml(dir.path());
        assert_eq!(
            get_in(&t, &["embeddings", "provider"]).unwrap().as_str(),
            Some("gemini")
        );
        assert!(get_in(&t, &["embeddings", "gemini", "api_key"]).is_none());
        assert_eq!(
            get_in(&t, &["embeddings", "gemini", "model"])
                .unwrap()
                .as_str(),
            Some(GEMINI_MODEL)
        );
        assert_eq!(
            get_in(&t, &["embeddings", "gemini", "dims"])
                .unwrap()
                .as_integer(),
            Some(1536)
        );
        assert_eq!(
            p.outros,
            vec![format!("memory saved: gemini · {GEMINI_MODEL} · 1536 dims")]
        );
    }

    #[test]
    fn a_vault_refusal_keeps_the_key_in_config_and_fails_after_writing() {
        let dir = tempfile::tempdir().unwrap();
        let c = cfg(dir.path(), json!({"provider": "none"}));
        let mut p = FakePrompter::new(&[Some("gemini"), Some("k1")]);
        let mut d = FakeDeps::default();
        let (code, err) = run(&c, &mut p, &mut d);
        assert_eq!(code, 1);
        assert_eq!(
            err.trim(),
            "embedding: could not store PHANTOMBOT_GEMINI_API_KEY in the nova vault; kept the key in config.toml: locked"
        );
        let t = read_toml(dir.path());
        assert_eq!(
            get_in(&t, &["embeddings", "gemini", "api_key"])
                .unwrap()
                .as_str(),
            Some("k1")
        );
    }

    #[test]
    fn a_rejected_key_writes_nothing_and_exits_zero() {
        let dir = tempfile::tempdir().unwrap();
        let c = cfg(dir.path(), json!({"provider": "none"}));
        let mut p = FakePrompter::new(&[Some("gemini"), Some("bad")]);
        let mut d = FakeDeps {
            vault_ok: true,
            gemini: Some(EmbedResult::Err {
                error: "HTTP 400".to_string(),
            }),
            ..Default::default()
        };
        let (code, _) = run(&c, &mut p, &mut d);
        assert_eq!(code, 0);
        assert_eq!(p.outros, vec!["memory unchanged — rejected: HTTP 400"]);
        assert!(d.writes.is_empty());
        assert!(!persona_config_path(dir.path(), "nova").exists());
    }

    #[test]
    fn cancelling_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let c = cfg(dir.path(), json!({"provider": "none"}));
        let mut p = FakePrompter::new(&[None]);
        let mut d = FakeDeps::default();
        assert_eq!(run(&c, &mut p, &mut d).0, 0);
        assert_eq!(p.outros, vec!["memory unchanged"]);
        assert!(!persona_config_path(dir.path(), "nova").exists());
    }

    #[test]
    fn openai_compatible_keyless_endpoint_clears_the_vault_key_and_keeps_max_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let c = cfg(dir.path(), json!({"provider": "none"}));
        std::fs::write(
            persona_config_path(dir.path(), "nova"),
            "[embeddings.openai_compatible]\nmax_chunk_chars = 4321\n",
        )
        .unwrap();
        // base URL, empty key, typed model (no live list), query, doc prefix.
        let mut p = FakePrompter::new(&[
            Some("openai-compatible"),
            Some(" http://127.0.0.1:8082/v1 "),
            Some(""),
            Some("nomic-embed"),
            Some("search_query: "),
            Some(""),
        ]);
        let mut d = FakeDeps {
            vault_ok: true,
            ..Default::default()
        };
        let (code, err) = run(&c, &mut p, &mut d);
        assert_eq!(code, 0, "{err}");
        assert_eq!(d.clears, vec![OPENAI_COMPATIBLE_KEY_ENV.to_string()]);
        assert!(d.writes.is_empty());
        let t = read_toml(dir.path());
        let o = |k: &str| get_in(&t, &["embeddings", "openai_compatible", k]).cloned();
        assert_eq!(
            o("base_url").unwrap().as_str(),
            Some("http://127.0.0.1:8082/v1")
        );
        assert_eq!(o("model").unwrap().as_str(), Some("nomic-embed"));
        assert_eq!(o("dims").unwrap().as_integer(), Some(768));
        assert_eq!(o("query_prefix").unwrap().as_str(), Some("search_query:"));
        assert_eq!(o("max_chunk_chars").unwrap().as_integer(), Some(4321));
        assert!(o("api_key").is_none());
        assert_eq!(
            get_in(&t, &["embeddings", "provider"]).unwrap().as_str(),
            Some("openai-compatible")
        );
    }

    #[test]
    fn openai_compatible_with_a_key_and_no_existing_chunk_uses_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let c = cfg(dir.path(), json!({"provider": "none"}));
        let mut p = FakePrompter::new(&[
            Some("openai-compatible"),
            Some("https://openrouter.ai/api/v1"),
            Some("sk-or-1"),
            Some("openai/text-embedding-3-small"),
            Some(""),
            Some(""),
        ]);
        let mut d = FakeDeps {
            vault_ok: true,
            ..Default::default()
        };
        assert_eq!(run(&c, &mut p, &mut d).0, 0);
        assert_eq!(
            d.writes,
            vec![(OPENAI_COMPATIBLE_KEY_ENV.to_string(), "sk-or-1".to_string())]
        );
        let t = read_toml(dir.path());
        assert_eq!(
            get_in(&t, &["embeddings", "openai_compatible", "max_chunk_chars"])
                .unwrap()
                .as_integer(),
            Some(DEFAULT_OPENAI_COMPATIBLE_MAX_CHUNK_CHARS)
        );
    }

    #[test]
    fn a_stored_endpoint_credential_is_offered_and_reused() {
        let dir = tempfile::tempdir().unwrap();
        let c = cfg(dir.path(), json!({"provider": "none"}));
        let mut p = FakePrompter::new(&[
            Some("openai-compatible"),
            Some("https://api.openai.com/v1"),
            Some("keep"),
            Some("text-embedding-3-small"),
            Some(""),
            Some(""),
        ]);
        let mut d = FakeDeps {
            vault_ok: true,
            credential: Some("sk-stored".to_string()),
            ..Default::default()
        };
        assert_eq!(run(&c, &mut p, &mut d).0, 0);
        assert!(p
            .titles
            .iter()
            .any(|t| t == "Use stored key for this endpoint?"));
        assert_eq!(d.openai_seen[0].api_key.as_deref(), Some("sk-stored"));
        assert_eq!(
            d.writes,
            vec![(
                OPENAI_COMPATIBLE_KEY_ENV.to_string(),
                "sk-stored".to_string()
            )]
        );
    }

    #[test]
    fn stored_credential_lookup_prefers_the_embeddings_key_for_its_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let c = cfg(
            dir.path(),
            json!({"provider": "openai-compatible",
                   "openaiCompatible": {"baseUrl": "https://llm.internal/v1/", "apiKey": "plain"}}),
        );
        // No vault: the configured plaintext key for the SAME endpoint is the
        // `needsWrite` fallback.
        assert_eq!(
            find_stored_openai_credential(&c, "nova", "https://llm.internal/v1").as_deref(),
            Some("plain")
        );
        assert_eq!(
            find_stored_openai_credential(&c, "nova", "https://other/v1"),
            None
        );
    }
}
