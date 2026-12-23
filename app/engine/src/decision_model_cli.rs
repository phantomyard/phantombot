//! `phantombot decision-model` and its deprecated alias `phantombot jev`
//! (`src/cli/jev.ts` + `src/cli/decision-model.ts`, R7): configure the optional
//! decision model (TypeSafe Jev today) that can front the threat judge and/or
//! the brain-swap router.
//!
//! The walkthrough itself is `tui::decision_model_flow` (R8) — provider picker,
//! frictionless reuse of an existing OpenRouter key, consumer picker — and this
//! module is the CLI head it needs: the questions through [`Prompter`] (clack's
//! stand-in, see [`crate::cli_prompt`]), the data/IO half
//! (`DecisionModelFlowDeps`) over the persona's config, vault and the live key
//! probe, and the WRITE path (`applyDecisionModelConfig`): the key into the
//! persona's vault FIRST (nothing is written when the vault refuses) and the
//! rest into `[jev]` in the persona's config.toml, merging so a re-run never
//! resets an operator's `judge.timeout_ms` / `threshold` / `router.timeout_ms`,
//! scrubbing `mode` and any plaintext `api_key` on every write.
//!
//! Recorded divergences:
//! - the questions are plain lines, not clack's boxes/arrow picker
//!   ([`crate::cli_prompt`]);
//! - `maybePromptRestart` is not ported yet: after a save the CLI prints the
//!   saved message and does not offer to restart the service (the TS wizard
//!   re-renders the service unit and offers a restart there);
//! - storing a key needs an existing vault: `identity.json` is never generated
//!   by Rust (see `vault::identity`), so a persona with no vault reports the
//!   store failure and the key stays in config.toml, exactly as TS's `ok:false`
//!   path does.

use std::io::Write;

use crate::cli_prompt::{ChoosePrompt, PromptOption, Prompter, ValuePrompt};
use crate::config::{self, Config, DecisionModel as DecisionModelSettings};
use crate::tui::decision_model_flow::{
    configure_decision_model, ChooseInput, DecisionModelConfigUpdate, DecisionModelFlowDeps,
    DecisionModelFlowResult, DecisionModelQuestions, ReusableDecisionModelKey, ValidateInput,
    ValidateResult, ValueInput,
};
use crate::turn::decision_model::{
    decision_model_decide, DecisionModelDecision, DecisionModelQuestion, DecisionRequest,
    DECISION_MODEL_DEFAULT_KEY_ENV, DECISION_MODEL_DEFAULT_MODEL,
    DECISION_MODEL_OPENROUTER_BASE_URL, DECISION_MODEL_TYPESAFE_BASE_URL,
};

/// The openrouter.ai URL marker the embeddings reuse check matches
/// (`/openrouter\.ai/i`).
const OPENROUTER_HOST_MARKER: &str = "openrouter.ai";

/// The writable side: store a secret and report whether the vault took it.
pub type WriteSecretFn<'a> = dyn FnMut(&Config, &str, &str, &str) -> SetSecretResult + 'a;
/// The read side: a persona-scoped secret (vault first, guarded ambient env).
pub type GetSecretFn<'a> = dyn Fn(&Config, &str, &str) -> Option<String> + 'a;
/// The live key probe.
pub type ValidateFn<'a> = dyn Fn(&ValidateInput) -> ValidateResult + 'a;
/// The provider's model catalogue.
pub type FetchModelsFn<'a> = dyn Fn(&str, &str, Option<&str>) -> Vec<String> + 'a;

/// `SetPersonaSecretResult`: whether the vault took the value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetSecretResult {
    pub ok: bool,
    /// The persona whose vault was written (resolved, never blank on ok).
    pub persona: Option<String>,
    pub error: Option<String>,
}

/// `personaDir(config, persona)`.
fn persona_dir(config: &Config, persona: &str) -> std::path::PathBuf {
    config.personas_dir.join(persona)
}

/// `getPersonaSecretStrict(config, name, persona)`: the persona's OWN vault
/// value and nothing else. Opens an EXISTING vault only (never mints an
/// identity or a vault), and a row counts only when `value !== ""` — a
/// whitespace-only row is the persona's value in TS. Never throws.
fn read_persona_vault_secret(dir: &std::path::Path, name: &str) -> Option<String> {
    if !crate::vault::store::vault_path(dir).is_file() {
        return None;
    }
    let vault = crate::vault::resolve::open(dir)?;
    match vault.get(name) {
        Ok(Some(Ok(value))) if !value.is_empty() => Some(value),
        _ => None,
    }
}

/// `getPersonaSecret(config, name, persona?)` — the persona's own vault first,
/// then the ambient environment behind the vault-injection guard: on a
/// multi-persona host the injected environment belongs to whichever vault was
/// loaded at startup, so reading it raw could offer (and validate) the DEFAULT
/// persona's key for a different target vault. A vault with no row for `name`
/// (or an unopenable vault) still falls through to the guarded environment —
/// that is where a shell export / systemd `Environment=` key lives.
pub fn get_persona_secret(config: &Config, persona: &str, name: &str) -> Option<String> {
    // `persona || config.personaLayer || config.defaultPersona`.
    let target = if persona.is_empty() {
        config
            .persona_layer
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| config.default_persona.clone())
    } else {
        persona.to_string()
    };
    let dir = persona_dir(config, &target);
    if let Some(value) = read_persona_vault_secret(&dir, name) {
        return Some(value);
    }
    // `ambientEnvKeyAllowed`: a key this process injected from ANOTHER
    // persona's vault must not stand in; anything else is host-wide.
    let dir_str = dir.to_string_lossy();
    if crate::vault::tracking::is_vault_injected_env_key(name)
        && !crate::vault::tracking::is_vault_loaded_persona_dir(&dir_str)
    {
        return None;
    }
    std::env::var(name).ok()
}

/// `setPersonaSecret(config, name, value, persona)` — store and verify by
/// reading back through the decrypt path, so a wizard never reports success
/// for a key that did not survive the round trip. Also mirrors the value into
/// this process's environment, as the TS does.
pub fn set_persona_secret(
    config: &Config,
    name: &str,
    value: &str,
    persona: Option<&str>,
) -> SetSecretResult {
    let target = match persona {
        Some(p) if !p.is_empty() => p.to_string(),
        _ => config.default_persona.clone(),
    };
    let dir = persona_dir(config, &target);
    let Some(vault) = crate::vault::resolve::open(&dir) else {
        let message = format!("no vault at {}", dir.join("vault.sqlite").display());
        crate::log::warn(
            "vault: wizard write failed",
            &[
                ("name", serde_json::Value::String(name.to_string())),
                ("error", serde_json::Value::String(message.clone())),
            ],
        );
        return SetSecretResult {
            ok: false,
            persona: Some(target),
            error: Some(message),
        };
    };
    if let Err(e) = vault.set(name, value) {
        let message = e.to_string();
        crate::log::warn(
            "vault: wizard write failed",
            &[
                ("name", serde_json::Value::String(name.to_string())),
                ("error", serde_json::Value::String(message.clone())),
            ],
        );
        return SetSecretResult {
            ok: false,
            persona: Some(target),
            error: Some(message),
        };
    }
    let read_back = vault.get(name).ok().flatten().and_then(|r| r.ok());
    if read_back.as_deref() != Some(value) {
        // Name only — never the value.
        crate::log::warn(
            "vault: read-back mismatch on wizard write",
            &[("name", serde_json::Value::String(name.to_string()))],
        );
        return SetSecretResult {
            ok: false,
            persona: Some(target),
            error: Some("read-back mismatch".to_string()),
        };
    }
    std::env::set_var(name, value);
    SetSecretResult {
        ok: true,
        persona: Some(target),
        error: None,
    }
}

/// `effectiveBaseUrl(update)`: the stated one, else the transport's default —
/// except for an unknown vendor, which has no default to fall back to.
pub fn effective_base_url(update: &DecisionModelConfigUpdate) -> Option<String> {
    if let Some(base_url) = &update.base_url {
        return Some(base_url.clone());
    }
    if update.stated_provider.is_some() {
        return None;
    }
    Some(
        if update.provider == "openrouter" {
            DECISION_MODEL_OPENROUTER_BASE_URL
        } else {
            DECISION_MODEL_TYPESAFE_BASE_URL
        }
        .to_string(),
    )
}

/// `decisionModelUpdateEquals`: true when the update would write what is
/// already on disk. A NEW typed key always counts as a change.
pub fn decision_model_update_equals(
    existing: Option<&DecisionModelSettings>,
    update: &DecisionModelConfigUpdate,
) -> bool {
    let Some(existing) = existing else {
        return false;
    };
    if update.api_key.is_some() {
        return false;
    }
    let expect_base_url = effective_base_url(update);
    let existing_provider = existing
        .stated_provider
        .clone()
        .unwrap_or_else(|| existing.provider.clone());
    let update_provider = update
        .stated_provider
        .clone()
        .unwrap_or_else(|| update.provider.clone());
    existing_provider == update_provider
        && existing.model
            == update
                .model
                .clone()
                .unwrap_or_else(|| DECISION_MODEL_DEFAULT_MODEL.to_string())
        && existing.base_url == expect_base_url
        && existing.key_env == update.key_env
        && existing.judge.enabled == update.judge.enabled
        && existing.router.enabled == update.router.enabled
}

/// `deleteIn(root, path)`: remove a nested key; a missing or non-table
/// intermediate is a no-op.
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

/// `applyDecisionModelConfig`: the key into the persona's vault FIRST (abort
/// before touching config.toml when the vault refuses — an enabled `[jev]`
/// block whose key never landed would leave Jev configured with a missing or
/// stale credential while the operator was told the save failed), then `[jev]`
/// in the persona's config.toml.
pub fn apply_decision_model_config(
    config: &Config,
    persona: &str,
    update: &DecisionModelConfigUpdate,
    write_secret: &mut WriteSecretFn<'_>,
) -> Result<(), String> {
    let config_path =
        crate::config::persona_config::persona_config_path(&config.personas_dir, persona);

    if let Some(api_key) = update.api_key.as_deref() {
        let result = write_secret(config, &update.key_env, api_key, persona);
        if !result.ok {
            let persona_name = result
                .persona
                .clone()
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| persona.to_string());
            return Err(format!(
                "jev: could not store {} in the {persona_name} vault: {}",
                update.key_env,
                result.error.unwrap_or_else(|| "unknown error".to_string())
            ));
        }
    }

    crate::config::persona_config::update_config_toml(&config_path, |toml| {
        crate::config::persona_config::set_in(
            toml,
            &["jev", "provider"],
            toml::Value::String(
                update
                    .stated_provider
                    .clone()
                    .unwrap_or_else(|| update.provider.clone()),
            ),
        );
        crate::config::persona_config::set_in(
            toml,
            &["jev", "model"],
            toml::Value::String(
                update
                    .model
                    .clone()
                    .unwrap_or_else(|| DECISION_MODEL_DEFAULT_MODEL.to_string()),
            ),
        );
        if let Some(base_url) = effective_base_url(update) {
            crate::config::persona_config::set_in(
                toml,
                &["jev", "base_url"],
                toml::Value::String(base_url),
            );
        }
        crate::config::persona_config::set_in(
            toml,
            &["jev", "key_env"],
            toml::Value::String(update.key_env.clone()),
        );
        crate::config::persona_config::set_in(
            toml,
            &["jev", "judge", "enabled"],
            toml::Value::Boolean(update.judge.enabled),
        );
        crate::config::persona_config::set_in(
            toml,
            &["jev", "router", "enabled"],
            toml::Value::Boolean(update.router.enabled),
        );
        // `mode` was a pre-merge draft key (shadow/active). An enabled consumer
        // always decides, so a stale copy left in the file would read as a
        // live setting that nothing honours — scrub it on every write.
        delete_in(toml, &["jev", "judge", "mode"]);
        delete_in(toml, &["jev", "router", "mode"]);
        // A key in the plaintext file is never right, whatever it came from.
        delete_in(toml, &["jev", "api_key"]);
    })
    .map_err(|e| e.to_string())
}

/// `findReusableDecisionModelKeys`: credentials an OpenRouter- or
/// TypeSafe-backed Jev setup can reuse with ZERO new secrets — the Jev key
/// itself if one is already stored, the embeddings OpenAI-compatible key when
/// its endpoint IS OpenRouter, and a generic `OPENROUTER_API_KEY` export.
/// Persona-scoped (via [`get_persona_secret`]), deduped, and never throws.
pub fn find_reusable_decision_model_keys(
    config: &Config,
    persona: &str,
    provider: Option<&str>,
    get_secret: &GetSecretFn<'_>,
) -> Vec<ReusableDecisionModelKey> {
    let mut out: Vec<ReusableDecisionModelKey> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut add = |env: &str, label: &str| {
        if seen.iter().any(|s| s == env) {
            return;
        }
        let value = get_secret(config, persona, env);
        if value.is_none_or(|v| v.trim().is_empty()) {
            return;
        }
        seen.push(env.to_string());
        out.push(ReusableDecisionModelKey {
            env: env.to_string(),
            label: label.to_string(),
        });
    };

    let openrouter = provider.is_none() || provider == Some("openrouter");
    if openrouter {
        // Current decision-model key if configured.
        match config.jev.as_ref() {
            Some(jev) if jev.provider == "openrouter" && !jev.key_env.is_empty() => add(
                &jev.key_env.clone(),
                "the decision-model key already in the vault",
            ),
            _ => add(
                DECISION_MODEL_DEFAULT_KEY_ENV,
                "the decision-model key already in the vault",
            ),
        }

        // OpenRouter key used for brain/pi routing.
        let pi_provider = config
            .harnesses
            .pi
            .routing
            .as_ref()
            .and_then(|r| r.provider.as_deref());
        if pi_provider == Some("openrouter") {
            add(
                "OPENROUTER_API_KEY",
                "the OpenRouter key already used for brain routing",
            );
        } else {
            add(
                "OPENROUTER_API_KEY",
                "an OpenRouter key already stored for this persona",
            );
        }

        // OpenRouter key used for embeddings.
        let embeddings_url = config
            .embeddings
            .get("openaiCompatible")
            .and_then(|o| o.get("baseUrl"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let lower = embeddings_url.to_ascii_lowercase();
        if lower.contains(OPENROUTER_HOST_MARKER) {
            add(
                "PHANTOMBOT_OPENAI_COMPATIBLE_API_KEY",
                "the OpenRouter key already used for embeddings",
            );
        }
    }

    if provider.is_none() || provider == Some("typesafe") {
        add(
            "TYPESAFE_API_KEY",
            "the TypeSafe API key already in the vault",
        );
        match config.jev.as_ref() {
            Some(jev) if jev.provider == "typesafe" && !jev.key_env.is_empty() => add(
                &jev.key_env.clone(),
                "the decision-model key already in the vault",
            ),
            _ if provider == Some("typesafe") => add(
                DECISION_MODEL_DEFAULT_KEY_ENV,
                "the decision-model key already in the vault",
            ),
            _ => {}
        }
    }

    out
}

/// `validateDecisionModelKey`: one trivial choice decision against the
/// configured endpoint — a key that does not work is caught at configure time,
/// not at the first held message. The pong choice carries TWO options: the
/// decisions gateway rejects a single-option choice with HTTP 422.
pub fn validate_decision_model_key(settings: &ValidateInput) -> ValidateResult {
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
        base_url: &settings.base_url,
        api_key: &settings.api_key,
        model: settings
            .model
            .as_deref()
            .unwrap_or(DECISION_MODEL_DEFAULT_MODEL),
        instructions: "Answer the validation ping.",
        state: "Validation ping.",
        questions,
        timeout_ms: 5000,
        signal: None,
        retry_network_error_once: false,
        fetch: None,
    };
    match decision_model_decide(&req) {
        DecisionModelDecision::Ok { .. } => ValidateResult {
            ok: true,
            error: None,
        },
        DecisionModelDecision::Err { error, .. } => ValidateResult {
            ok: false,
            error: Some(error),
        },
    }
}

/// The one GET `fetchDecisionModels` makes: the URL, the headers it sends and
/// the 5000 ms budget.
pub trait DecisionModelsFetch {
    fn get_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        timeout_ms: u64,
    ) -> Result<(u16, String), String>;
}

/// `fetchDecisionModels(provider, apiKey, baseUrl, fetchImpl)`: the provider's
/// model list with the default model always first. Network, timeout or parse
/// failure falls back to just the default.
pub fn fetch_decision_models_with(
    provider: &str,
    api_key: &str,
    base_url: Option<&str>,
    fetch: &dyn DecisionModelsFetch,
) -> Vec<String> {
    let mut models: Vec<String> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let add = |id: &str, models: &mut Vec<String>, seen: &mut Vec<String>| {
        let trimmed = id.trim();
        if !trimmed.is_empty() && !seen.iter().any(|s| s == trimmed) {
            seen.push(trimmed.to_string());
            models.push(trimmed.to_string());
        }
    };

    add(DECISION_MODEL_DEFAULT_MODEL, &mut models, &mut seen);

    let mut headers: Vec<(String, String)> =
        vec![("User-Agent".to_string(), "phantombot".to_string())];
    if !api_key.is_empty() {
        headers.push(("Authorization".to_string(), format!("Bearer {api_key}")));
    }

    let openrouter = provider.eq_ignore_ascii_case("openrouter");
    let url = if openrouter {
        "https://openrouter.ai/api/v1/models?output_modalities=decisions".to_string()
    } else {
        let base = base_url
            .unwrap_or(DECISION_MODEL_TYPESAFE_BASE_URL)
            .trim_end_matches('/');
        format!("{base}/models")
    };

    let Ok((status, body)) = fetch.get_json(&url, &headers, 5000) else {
        return models;
    };
    if !(200..300).contains(&status) {
        return models;
    }
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&body) else {
        return models;
    };
    let Some(data) = parsed.get("data").and_then(|d| d.as_array()) else {
        return models;
    };
    if openrouter {
        // Sorted for determinism — the wire order is not a contract.
        let mut ids: Vec<String> = data
            .iter()
            .filter_map(|item| item.get("id").and_then(|id| id.as_str()))
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
            .collect();
        ids.sort();
        for id in ids {
            add(&id, &mut models, &mut seen);
        }
    } else {
        for item in data {
            if let Some(id) = item.get("id").and_then(|id| id.as_str()) {
                add(id, &mut models, &mut seen);
            }
        }
    }
    models
}

/// The real model-list fetcher: reqwest on a current-thread runtime, the same
/// TLS stack the rest of the engine uses.
pub struct LiveDecisionModelsFetch;

impl DecisionModelsFetch for LiveDecisionModelsFetch {
    fn get_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        timeout_ms: u64,
    ) -> Result<(u16, String), String> {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let budget = std::time::Duration::from_millis(timeout_ms);
        rt.block_on(async {
            let client = reqwest::Client::builder()
                .timeout(budget)
                .build()
                .map_err(|e| e.to_string())?;
            let mut req = client.get(url);
            for (name, value) in headers {
                req = req.header(name.as_str(), value.as_str());
            }
            let res = req.send().await.map_err(|e| e.to_string())?;
            let status = res.status().as_u16();
            let body = res.text().await.map_err(|e| e.to_string())?;
            Ok((status, body))
        })
    }
}

/// The questions answered through a [`Prompter`] (the CLI's clack stand-in).
struct PrompterQuestions<'a> {
    prompter: &'a mut dyn Prompter,
}

impl DecisionModelQuestions for PrompterQuestions<'_> {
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

/// The data/IO half of the flow, over the persona's config, vault, the live
/// key probe and the model catalogue.
struct CliDeps<'a> {
    config: &'a Config,
    persona: &'a str,
    existing: Option<&'a DecisionModelSettings>,
    reusable: Vec<ReusableDecisionModelKey>,
    get_secret: &'a GetSecretFn<'a>,
    validate: &'a ValidateFn<'a>,
    fetch_models: &'a FetchModelsFn<'a>,
}

impl DecisionModelFlowDeps for CliDeps<'_> {
    fn existing(&self) -> Option<&DecisionModelSettings> {
        self.existing
    }

    fn reusable_keys(&self) -> &[ReusableDecisionModelKey] {
        &self.reusable
    }

    fn get_secret(&mut self, key_env: &str) -> Option<String> {
        (self.get_secret)(self.config, self.persona, key_env)
    }

    fn fetch_models(
        &mut self,
        provider: &str,
        api_key: &str,
        base_url: Option<&str>,
    ) -> Vec<String> {
        (self.fetch_models)(provider, api_key, base_url)
    }

    fn validate(&mut self, settings: &ValidateInput) -> ValidateResult {
        (self.validate)(settings)
    }
}

/// Everything `runDecisionModel` reads from the outside world, injected so the
/// flow, the write path and the exit codes are testable without a terminal, a
/// vault or the network.
pub struct RunDecisionModelInput<'a> {
    pub persona: Option<&'a str>,
    /// True when invoked through the deprecated `phantombot jev` alias.
    pub deprecated: bool,
    /// Injected config (seams/tests); `None` → `load_for_persona`.
    pub config: Option<&'a Config>,
    pub prompter: &'a mut dyn Prompter,
    pub err: &'a mut dyn Write,
    pub write_secret: &'a mut WriteSecretFn<'a>,
    pub get_secret: &'a GetSecretFn<'a>,
    pub validate: &'a ValidateFn<'a>,
    pub fetch_models: &'a FetchModelsFn<'a>,
}

/// `runDecisionModel` (src/cli/jev.ts): the CLI head of the walkthrough.
/// Exit codes: 0 for a saved, unchanged or cancelled run; 1 when the config
/// could not be loaded or the save failed; 2 when the persona is missing.
pub fn run_decision_model(input: RunDecisionModelInput<'_>) -> i32 {
    let RunDecisionModelInput {
        persona: explicit_persona,
        deprecated,
        config: injected_config,
        prompter,
        err,
        write_secret,
        get_secret,
        validate,
        fetch_models,
    } = input;

    if deprecated {
        let _ = writeln!(
            err,
            "note: `phantombot jev` is deprecated — use `phantombot decision-model`. Forwarding to the same flow."
        );
    }

    let loaded: Option<Config> = match injected_config {
        Some(_) => None,
        None => match config::load_for_persona(explicit_persona.unwrap_or("")) {
            Ok(c) => Some(c),
            Err(e) => {
                let _ = writeln!(err, "decision-model: {e}");
                return 1;
            }
        },
    };
    let config: &Config = match injected_config {
        Some(c) => c,
        None => loaded.as_ref().expect("config loaded above"),
    };
    let persona: String = match injected_config {
        // TS: resolvePersona(input.persona, input.config).
        Some(_) => crate::ask::resolve_persona(explicit_persona, config),
        // TS: loadConfigForPersona already resolved the target persona.
        None => config
            .persona_layer
            .clone()
            .unwrap_or_else(|| config.default_persona.clone()),
    };

    let dir = persona_dir(config, &persona);
    if !dir.exists() {
        let _ = writeln!(err, "no persona '{persona}' at {}", dir.display());
        return 2;
    }

    let reusable = find_reusable_decision_model_keys(config, &persona, None, get_secret);

    prompter.intro("Configure the decision model");

    let chosen = {
        let mut questions = PrompterQuestions { prompter };
        let mut deps = CliDeps {
            config,
            persona: &persona,
            existing: config.jev.as_ref(),
            reusable,
            get_secret,
            validate,
            fetch_models,
        };
        configure_decision_model(&persona, &mut questions, &mut deps)
    };

    let message = match chosen {
        None => "decision model unchanged".to_string(),
        Some(DecisionModelFlowResult::Rejected(reason)) => {
            format!("decision model unchanged — rejected: {reason}")
        }
        Some(DecisionModelFlowResult::Update { update, summary }) => {
            if decision_model_update_equals(config.jev.as_ref(), &update) {
                "decision model unchanged — already set".to_string()
            } else {
                match apply_decision_model_config(config, &persona, &update, write_secret) {
                    Ok(()) => format!("decision model saved: {summary}"),
                    Err(e) => {
                        prompter.outro(&e);
                        let _ = writeln!(err, "decision-model: {e}");
                        return 1;
                    }
                }
            }
        }
    };

    prompter.outro(&message);
    0
}

/// The production closures [`run_decision_model`] needs, ready to pass in.
pub struct LiveDecisionModelDeps;

impl LiveDecisionModelDeps {
    pub fn write_secret(
        config: &Config,
        name: &str,
        value: &str,
        persona: &str,
    ) -> SetSecretResult {
        set_persona_secret(config, name, value, Some(persona))
    }

    pub fn validate(settings: &ValidateInput) -> ValidateResult {
        validate_decision_model_key(settings)
    }

    pub fn fetch_models(provider: &str, api_key: &str, base_url: Option<&str>) -> Vec<String> {
        fetch_decision_models_with(provider, api_key, base_url, &LiveDecisionModelsFetch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DecisionConsumer, DecisionJudge};
    use crate::tui::decision_model_flow::ConsumerUpdate;
    use std::path::Path;

    // ---------------------------------------------------------------------
    // Fixtures
    // ---------------------------------------------------------------------

    struct FakePrompter {
        answers: std::collections::VecDeque<Option<String>>,
        confirms: std::collections::VecDeque<bool>,
        intros: Vec<String>,
        outros: Vec<String>,
        notes: Vec<(String, String)>,
        asked_choices: Vec<ChoosePrompt>,
        asked_values: Vec<ValuePrompt>,
    }

    impl FakePrompter {
        fn new() -> FakePrompter {
            FakePrompter {
                answers: std::collections::VecDeque::new(),
                confirms: std::collections::VecDeque::new(),
                intros: Vec::new(),
                outros: Vec::new(),
                notes: Vec::new(),
                asked_choices: Vec::new(),
                asked_values: Vec::new(),
            }
        }

        fn answers(mut self, answers: &[Option<&str>]) -> FakePrompter {
            for a in answers {
                self.answers.push_back(a.map(str::to_string));
            }
            self
        }
    }

    impl Prompter for FakePrompter {
        fn intro(&mut self, title: &str) {
            self.intros.push(title.to_string());
        }
        fn outro(&mut self, message: &str) {
            self.outros.push(message.to_string());
        }
        fn note(&mut self, title: &str, body: &str) {
            self.notes.push((title.to_string(), body.to_string()));
        }
        fn choose(&mut self, input: &ChoosePrompt) -> Option<String> {
            self.asked_choices.push(input.clone());
            match self.answers.pop_front() {
                // An empty submit takes the default, as LinePrompter does.
                Some(Some(answer)) if answer.is_empty() => input.initial.clone(),
                Some(answer) => answer,
                None => None,
            }
        }
        fn value(&mut self, input: &ValuePrompt) -> Option<String> {
            self.asked_values.push(input.clone());
            match self.answers.pop_front() {
                Some(Some(answer)) if answer.is_empty() => {
                    input.initial.clone().or_else(|| Some(String::new()))
                }
                Some(answer) => answer,
                None => None,
            }
        }
        fn confirm(&mut self, _input: &crate::cli_prompt::ConfirmPrompt) -> Option<bool> {
            self.confirms.pop_front()
        }
    }

    fn base_config(personas_dir: &Path) -> Config {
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
    }

    fn jev_settings() -> DecisionModelSettings {
        DecisionModelSettings {
            provider: "typesafe".into(),
            stated_provider: None,
            model: DECISION_MODEL_DEFAULT_MODEL.into(),
            base_url: Some(DECISION_MODEL_TYPESAFE_BASE_URL.into()),
            key_env: DECISION_MODEL_DEFAULT_KEY_ENV.into(),
            api_key: None,
            judge: DecisionJudge {
                enabled: true,
                timeout_ms: 1500,
                threshold: 0.5,
            },
            router: DecisionConsumer {
                enabled: false,
                timeout_ms: 3000,
            },
        }
    }

    fn update(provider: &str, key_env: &str) -> DecisionModelConfigUpdate {
        DecisionModelConfigUpdate {
            provider: provider.into(),
            stated_provider: None,
            model: Some(DECISION_MODEL_DEFAULT_MODEL.into()),
            base_url: None,
            key_env: key_env.into(),
            api_key: None,
            judge: ConsumerUpdate { enabled: true },
            router: ConsumerUpdate { enabled: false },
        }
    }

    // ---------------------------------------------------------------------
    // Write path
    // ---------------------------------------------------------------------

    #[test]
    fn apply_writes_the_jev_block_and_keeps_the_tuning_fields() {
        let root = std::env::temp_dir().join(format!("dmcli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let personas = root.join("personas");
        std::fs::create_dir_all(personas.join("phantom")).unwrap();
        // An operator's tuning and a stale draft `mode` + plaintext key.
        std::fs::write(
            personas.join("phantom").join("config.toml"),
            "[jev]\nprovider = \"openrouter\"\napi_key = \"sk-leak\"\n\n[jev.judge]\nenabled = true\ntimeout_ms = 2500\nthreshold = 0.7\nmode = \"shadow\"\n\n[jev.router]\nenabled = false\ntimeout_ms = 4000\n",
        )
        .unwrap();
        let config = base_config(&personas);

        let mut write = |_: &Config, _: &str, _: &str, _: &str| SetSecretResult {
            ok: true,
            persona: Some("phantom".into()),
            error: None,
        };
        apply_decision_model_config(
            &config,
            "phantom",
            &update("typesafe", "TYPESAFE_API_KEY"),
            &mut write,
        )
        .unwrap();

        let toml: toml::Table =
            std::fs::read_to_string(personas.join("phantom").join("config.toml"))
                .unwrap()
                .parse()
                .unwrap();
        let jev = toml.get("jev").unwrap().as_table().unwrap();
        assert_eq!(jev.get("provider").unwrap().as_str(), Some("typesafe"));
        assert_eq!(
            jev.get("model").unwrap().as_str(),
            Some(DECISION_MODEL_DEFAULT_MODEL)
        );
        assert_eq!(
            jev.get("base_url").unwrap().as_str(),
            Some(DECISION_MODEL_TYPESAFE_BASE_URL)
        );
        assert_eq!(
            jev.get("key_env").unwrap().as_str(),
            Some("TYPESAFE_API_KEY")
        );
        assert!(jev.get("api_key").is_none(), "plaintext key scrubbed");
        let judge = jev.get("judge").unwrap().as_table().unwrap();
        assert_eq!(judge.get("enabled").unwrap().as_bool(), Some(true));
        assert_eq!(judge.get("timeout_ms").unwrap().as_integer(), Some(2500));
        assert_eq!(judge.get("threshold").unwrap().as_float(), Some(0.7));
        assert!(judge.get("mode").is_none(), "draft mode scrubbed");
        let router = jev.get("router").unwrap().as_table().unwrap();
        assert_eq!(router.get("enabled").unwrap().as_bool(), Some(false));
        assert_eq!(router.get("timeout_ms").unwrap().as_integer(), Some(4000));
        assert!(router.get("mode").is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_new_key_goes_to_the_vault_before_config_and_a_vault_failure_writes_nothing() {
        let root = std::env::temp_dir().join(format!("dmcli2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let personas = root.join("personas");
        std::fs::create_dir_all(personas.join("phantom")).unwrap();
        let config = base_config(&personas);

        let mut calls: Vec<(String, String, String)> = Vec::new();
        let mut failing = |_: &Config, name: &str, value: &str, persona: &str| {
            calls.push((name.into(), value.into(), persona.into()));
            SetSecretResult {
                ok: false,
                persona: Some("phantom".into()),
                error: Some("disk full".into()),
            }
        };
        let mut with_key = update("openrouter", "PHANTOMBOT_JEV_API_KEY");
        with_key.api_key = Some("sk-new".into());
        let err =
            apply_decision_model_config(&config, "phantom", &with_key, &mut failing).unwrap_err();
        assert_eq!(
            err,
            "jev: could not store PHANTOMBOT_JEV_API_KEY in the phantom vault: disk full"
        );
        assert_eq!(
            calls,
            vec![(
                "PHANTOMBOT_JEV_API_KEY".into(),
                "sk-new".into(),
                "phantom".into()
            )]
        );
        // Aborted before config.toml: the file is not even created.
        assert!(!personas.join("phantom").join("config.toml").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_reused_key_writes_no_secret_and_a_vault_ok_key_is_not_left_in_toml() {
        let root = std::env::temp_dir().join(format!("dmcli3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let personas = root.join("personas");
        std::fs::create_dir_all(personas.join("phantom")).unwrap();
        let config = base_config(&personas);

        let writes = std::cell::Cell::new(0);
        let mut ok = |_: &Config, _: &str, _: &str, _: &str| {
            writes.set(writes.get() + 1);
            SetSecretResult {
                ok: true,
                persona: Some("phantom".into()),
                error: None,
            }
        };
        // Reused key: api_key is None, so the vault is never touched.
        apply_decision_model_config(
            &config,
            "phantom",
            &update("typesafe", "TYPESAFE_API_KEY"),
            &mut ok,
        )
        .unwrap();
        assert_eq!(writes.get(), 0);

        // New key + vault ok: the key lives only in the vault.
        let mut with_key = update("openrouter", "PHANTOMBOT_JEV_API_KEY");
        with_key.api_key = Some("sk-new".into());
        apply_decision_model_config(&config, "phantom", &with_key, &mut ok).unwrap();
        assert_eq!(writes.get(), 1);
        let toml: toml::Table =
            std::fs::read_to_string(personas.join("phantom").join("config.toml"))
                .unwrap()
                .parse()
                .unwrap();
        let jev = toml.get("jev").unwrap().as_table().unwrap();
        assert!(jev.get("api_key").is_none());
        assert_eq!(
            jev.get("key_env").unwrap().as_str(),
            Some("PHANTOMBOT_JEV_API_KEY")
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unknown_vendor_keeps_the_base_url_and_its_stated_name() {
        let root = std::env::temp_dir().join(format!("dmcli4-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let personas = root.join("personas");
        std::fs::create_dir_all(personas.join("phantom")).unwrap();
        std::fs::write(
            personas.join("phantom").join("config.toml"),
            "[jev]\nprovider = \"acme\"\nmodel = \"acme/decision-v2\"\nbase_url = \"https://acme.example/v1\"\nkey_env = \"ACME_API_KEY\"\n",
        )
        .unwrap();
        let config = base_config(&personas);
        let mut keep = update("typesafe", "ACME_API_KEY");
        keep.stated_provider = Some("acme".into());
        keep.model = Some("acme/decision-v2".into());
        keep.base_url = None;
        let mut write = |_: &Config, _: &str, _: &str, _: &str| SetSecretResult {
            ok: true,
            persona: Some("phantom".into()),
            error: None,
        };
        apply_decision_model_config(&config, "phantom", &keep, &mut write).unwrap();
        let toml: toml::Table =
            std::fs::read_to_string(personas.join("phantom").join("config.toml"))
                .unwrap()
                .parse()
                .unwrap();
        let jev = toml.get("jev").unwrap().as_table().unwrap();
        assert_eq!(jev.get("provider").unwrap().as_str(), Some("acme"));
        assert_eq!(
            jev.get("base_url").unwrap().as_str(),
            Some("https://acme.example/v1"),
            "a stated vendor with no base_url in the update keeps the file's"
        );
        assert!(effective_base_url(&keep).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    // ---------------------------------------------------------------------
    // Update equality (the idempotence gate)
    // ---------------------------------------------------------------------

    #[test]
    fn keeping_every_default_writes_nothing_and_a_new_key_always_counts() {
        let existing = jev_settings();
        assert!(decision_model_update_equals(
            Some(&existing),
            &update("typesafe", DECISION_MODEL_DEFAULT_KEY_ENV)
        ));
        assert!(!decision_model_update_equals(
            None,
            &update("typesafe", DECISION_MODEL_DEFAULT_KEY_ENV)
        ));
        // A different consumer or key name is a change.
        let mut other = update("typesafe", DECISION_MODEL_DEFAULT_KEY_ENV);
        other.router = ConsumerUpdate { enabled: true };
        assert!(!decision_model_update_equals(Some(&existing), &other));
        let mut renamed = update("typesafe", "TYPESAFE_API_KEY");
        renamed.api_key = None;
        assert!(!decision_model_update_equals(Some(&existing), &renamed));
        // A NEW typed key always writes, even with identical settings.
        let mut with_key = update("typesafe", DECISION_MODEL_DEFAULT_KEY_ENV);
        with_key.api_key = Some("sk-new".into());
        assert!(!decision_model_update_equals(Some(&existing), &with_key));
        // A stated unknown vendor compares by its stated name.
        let mut stated = existing.clone();
        stated.provider = "typesafe".into();
        stated.stated_provider = Some("acme".into());
        stated.base_url = Some("https://acme.example/v1".into());
        let mut keep = update("typesafe", DECISION_MODEL_DEFAULT_KEY_ENV);
        keep.stated_provider = Some("acme".into());
        keep.base_url = Some("https://acme.example/v1".into());
        assert!(decision_model_update_equals(Some(&stated), &keep));
        // A transport switch to the default endpoint is a change of base_url.
        let mut switched = update("openrouter", DECISION_MODEL_DEFAULT_KEY_ENV);
        switched.base_url = None;
        assert!(!decision_model_update_equals(Some(&existing), &switched));
    }

    // ---------------------------------------------------------------------
    // Reusable keys
    // ---------------------------------------------------------------------

    #[test]
    fn reusable_keys_are_persona_scoped_labelled_deduped_and_never_empty() {
        let personas = std::env::temp_dir().join(format!("dmcli5-{}", std::process::id()));
        let mut config = base_config(&personas);
        config.jev = Some(DecisionModelSettings {
            provider: "openrouter".into(),
            stated_provider: None,
            model: "typesafe/jev-1.13".into(),
            base_url: Some(DECISION_MODEL_OPENROUTER_BASE_URL.into()),
            key_env: "MY_OPENROUTER_KEY".into(),
            api_key: None,
            judge: DecisionJudge {
                enabled: true,
                timeout_ms: 1500,
                threshold: 0.5,
            },
            router: DecisionConsumer {
                enabled: false,
                timeout_ms: 3000,
            },
        });
        config.embeddings = serde_json::json!({
            "openaiCompatible": {"baseUrl": "https://OpenRouter.ai/api/v1"}
        });
        config.harnesses.pi.routing = Some(crate::config::PiRouting {
            provider: Some("openrouter".into()),
            base_url: None,
            primary_model: None,
            image_model: None,
            coding_model: None,
            use_local_config: None,
        });

        let secrets: Vec<(&str, &str)> = vec![
            ("MY_OPENROUTER_KEY", "sk-one"),
            ("OPENROUTER_API_KEY", "sk-two"),
            ("PHANTOMBOT_OPENAI_COMPATIBLE_API_KEY", "sk-three"),
            ("TYPESAFE_API_KEY", "  "),
            ("PHANTOMBOT_JEV_API_KEY", "sk-four"),
        ];
        let get = |_: &Config, _: &str, name: &str| -> Option<String> {
            secrets
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.to_string())
        };
        let keys = find_reusable_decision_model_keys(&config, "phantom", None, &get);
        let envs: Vec<&str> = keys.iter().map(|k| k.env.as_str()).collect();
        assert_eq!(
            envs,
            vec![
                "MY_OPENROUTER_KEY",
                "OPENROUTER_API_KEY",
                "PHANTOMBOT_OPENAI_COMPATIBLE_API_KEY",
            ],
            "the blank TYPESAFE_API_KEY is not offered"
        );
        assert_eq!(keys[0].label, "the decision-model key already in the vault");
        assert_eq!(
            keys[1].label,
            "the OpenRouter key already used for brain routing"
        );
        // A TypeSafe-only provider list offers the TypeSafe names only — the
        // default key env resolves, the OpenRouter ones are not asked at all.
        let ts = find_reusable_decision_model_keys(&config, "phantom", Some("typesafe"), &get);
        let ts_envs: Vec<&str> = ts.iter().map(|k| k.env.as_str()).collect();
        assert_eq!(ts_envs, vec![DECISION_MODEL_DEFAULT_KEY_ENV]);
        let ts2 =
            find_reusable_decision_model_keys(&config, "phantom", Some("typesafe"), &|_, _, n| {
                (n == "TYPESAFE_API_KEY").then(|| "ts-key".to_string())
            });
        assert_eq!(ts2.len(), 1);
        assert_eq!(ts2[0].env, "TYPESAFE_API_KEY");
    }

    #[test]
    fn the_configured_typesafe_key_env_is_not_offered_twice() {
        let personas = std::env::temp_dir().join("dmcli6");
        let mut config = base_config(&personas);
        config.jev = Some(DecisionModelSettings {
            provider: "typesafe".into(),
            stated_provider: None,
            model: "typesafe/jev-1.13".into(),
            base_url: Some(DECISION_MODEL_TYPESAFE_BASE_URL.into()),
            key_env: "TYPESAFE_API_KEY".into(),
            api_key: None,
            judge: DecisionJudge {
                enabled: true,
                timeout_ms: 1500,
                threshold: 0.5,
            },
            router: DecisionConsumer {
                enabled: false,
                timeout_ms: 3000,
            },
        });
        let keys =
            find_reusable_decision_model_keys(&config, "phantom", Some("typesafe"), &|_, _, n| {
                (n == "TYPESAFE_API_KEY").then(|| "ts-key".to_string())
            });
        assert_eq!(keys.len(), 1, "deduped by env name");
        assert_eq!(keys[0].env, "TYPESAFE_API_KEY");
    }

    /// A persona dir with a real identity.json + vault.sqlite (the schema
    /// `openVaultWithSecret` leaves behind).
    fn make_existing_vault(dir: &std::path::Path) -> crate::vault::store::Vault {
        std::fs::create_dir_all(dir).unwrap();
        let key = [9u8; 32];
        let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
        std::fs::write(
            dir.join(crate::vault::identity::IDENTITY_FILE),
            format!(r#"{{"nsec":"{hex}"}}"#),
        )
        .unwrap();
        std::fs::write(crate::vault::store::vault_path(dir), b"").unwrap();
        crate::vault::store::Vault::open_existing(dir, &key).unwrap()
    }

    #[test]
    fn a_missing_vault_row_falls_through_to_the_guarded_environment() {
        let root = std::env::temp_dir().join(format!("dmcli-fallthrough-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("phantom");
        let vault = make_existing_vault(&dir);
        let config = base_config(&root);

        // A provisioned persona (vault exists) with NO row for the name still
        // falls through to the environment, the way `getPersonaSecret` does.
        let name = "PHANTOMBOT_DMCLI_FALLTHROUGH_KEY";
        std::env::set_var(name, "exported-key");
        assert_eq!(
            get_persona_secret(&config, "phantom", name).as_deref(),
            Some("exported-key"),
            "a shell-exported key is offered when the vault has no row"
        );

        // A vault row wins over the environment.
        vault.set(name, "vault-key").unwrap();
        assert_eq!(
            get_persona_secret(&config, "phantom", name).as_deref(),
            Some("vault-key")
        );

        // A whitespace-only row is the persona's own value (`value !== ""`),
        // never a reason to substitute a different ambient key.
        vault.set(name, "   ").unwrap();
        assert_eq!(
            get_persona_secret(&config, "phantom", name).as_deref(),
            Some("   ")
        );

        // A key this process injected from ANOTHER persona's vault is refused
        // (`ambientEnvKeyAllowed`): no row, tracked, loaded persona elsewhere.
        vault.unset(name).unwrap();
        crate::vault::tracking::track_vault_key(name);
        assert_eq!(get_persona_secret(&config, "phantom", name), None);
        crate::vault::tracking::forget_vault_key(name);

        std::env::remove_var(name);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_empty_persona_resolves_like_get_persona_secret() {
        let root = std::env::temp_dir().join(format!("dmcli-persona-{}", std::process::id()));
        let mut config = base_config(&root);
        // Persona layer wins over the default persona.
        config.persona_layer = Some("omar".into());
        let omar = root.join("omar");
        let vault = make_existing_vault(&omar);
        vault.set("PHANTOMBOT_DMCLI_LAYER_KEY", "omar-key").unwrap();
        assert_eq!(
            get_persona_secret(&config, "", "PHANTOMBOT_DMCLI_LAYER_KEY").as_deref(),
            Some("omar-key")
        );
        // No layer: the default persona.
        config.persona_layer = None;
        let phantom = root.join("phantom");
        let vault = make_existing_vault(&phantom);
        vault
            .set("PHANTOMBOT_DMCLI_LAYER_KEY", "phantom-key")
            .unwrap();
        assert_eq!(
            get_persona_secret(&config, "", "PHANTOMBOT_DMCLI_LAYER_KEY").as_deref(),
            Some("phantom-key")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // ---------------------------------------------------------------------
    // Model catalogue
    // ---------------------------------------------------------------------

    struct FakeFetch {
        status: u16,
        body: String,
        url_seen: std::cell::RefCell<Vec<String>>,
        headers_seen: std::cell::RefCell<Vec<Vec<(String, String)>>>,
    }

    impl FakeFetch {
        fn new(status: u16, body: &str) -> FakeFetch {
            FakeFetch {
                status,
                body: body.to_string(),
                url_seen: std::cell::RefCell::new(Vec::new()),
                headers_seen: std::cell::RefCell::new(Vec::new()),
            }
        }
    }

    impl DecisionModelsFetch for FakeFetch {
        fn get_json(
            &self,
            url: &str,
            headers: &[(String, String)],
            _timeout_ms: u64,
        ) -> Result<(u16, String), String> {
            self.url_seen.borrow_mut().push(url.to_string());
            self.headers_seen.borrow_mut().push(headers.to_vec());
            Ok((self.status, self.body.clone()))
        }
    }

    #[test]
    fn openrouter_asks_the_decisions_filter_sorts_and_keeps_the_default_first() {
        let fetch = FakeFetch::new(
            200,
            r#"{"data":[{"id":"z/model"},{"id":"a/model"},{"id":"  a/model  "},{"id":""}]}"#,
        );
        let models = fetch_decision_models_with("OpenRouter", "sk-key", None, &fetch);
        assert_eq!(
            models,
            vec![
                DECISION_MODEL_DEFAULT_MODEL.to_string(),
                "a/model".to_string(),
                "z/model".to_string()
            ]
        );
        assert_eq!(
            fetch.url_seen.borrow()[0],
            "https://openrouter.ai/api/v1/models?output_modalities=decisions"
        );
        let headers = fetch.headers_seen.borrow()[0].clone();
        assert!(headers.contains(&("User-Agent".into(), "phantombot".into())));
        assert!(headers.contains(&("Authorization".into(), "Bearer sk-key".into())));
    }

    #[test]
    fn a_transport_uses_its_base_url_models_path_and_keeps_wire_order() {
        let fetch = FakeFetch::new(200, r#"{"data":[{"id":"b/model"},{"id":"a/model"}]}"#);
        let models =
            fetch_decision_models_with("typesafe", "", Some("https://api.acme.test/v1/"), &fetch);
        assert_eq!(
            models,
            vec![
                DECISION_MODEL_DEFAULT_MODEL.to_string(),
                "b/model".to_string(),
                "a/model".to_string()
            ]
        );
        assert_eq!(
            fetch.url_seen.borrow()[0],
            "https://api.acme.test/v1/models"
        );
        // No key: no Authorization header.
        assert_eq!(
            fetch.headers_seen.borrow()[0],
            vec![("User-Agent".to_string(), "phantombot".to_string())]
        );
    }

    #[test]
    fn a_failed_or_malformed_listing_falls_back_to_the_default_model_alone() {
        let forbidden = FakeFetch::new(401, "{}");
        assert_eq!(
            fetch_decision_models_with("typesafe", "k", None, &forbidden),
            vec![DECISION_MODEL_DEFAULT_MODEL.to_string()]
        );
        let garbage = FakeFetch::new(200, "not json");
        assert_eq!(
            fetch_decision_models_with("typesafe", "k", None, &garbage),
            vec![DECISION_MODEL_DEFAULT_MODEL.to_string()]
        );
    }

    // ---------------------------------------------------------------------
    // The CLI run, end to end through the flow
    // ---------------------------------------------------------------------

    struct Fixture {
        root: std::path::PathBuf,
        config: Config,
    }

    impl Fixture {
        fn new(tag: &str) -> Fixture {
            let root = std::env::temp_dir().join(format!("dmcli-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let personas = root.join("personas");
            std::fs::create_dir_all(personas.join("phantom")).unwrap();
            let config = base_config(&personas);
            Fixture { root, config }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn run_fixture(
        fixture: &Fixture,
        prompter: &mut FakePrompter,
        answers_ok: bool,
        writes: &mut Vec<(String, String)>,
    ) -> (i32, String) {
        run_fixture_full(fixture, Some("phantom"), &[], prompter, answers_ok, writes)
    }

    fn run_fixture_full(
        fixture: &Fixture,
        persona: Option<&str>,
        secrets: &[(&str, &str)],
        prompter: &mut FakePrompter,
        answers_ok: bool,
        writes: &mut Vec<(String, String)>,
    ) -> (i32, String) {
        let mut err: Vec<u8> = Vec::new();
        let mut write_secret = |_: &Config, name: &str, value: &str, _: &str| {
            writes.push((name.to_string(), value.to_string()));
            SetSecretResult {
                ok: true,
                persona: Some("phantom".into()),
                error: None,
            }
        };
        let get_secret = |_: &Config, _: &str, name: &str| -> Option<String> {
            secrets
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.to_string())
        };
        let validate = |_: &ValidateInput| ValidateResult {
            ok: answers_ok,
            error: if answers_ok {
                None
            } else {
                Some("HTTP 401".into())
            },
        };
        let fetch_models =
            |_: &str, _: &str, _: Option<&str>| vec![DECISION_MODEL_DEFAULT_MODEL.to_string()];
        let code = run_decision_model(RunDecisionModelInput {
            persona,
            deprecated: false,
            config: Some(&fixture.config),
            prompter,
            err: &mut err,
            write_secret: &mut write_secret,
            get_secret: &get_secret,
            validate: &validate,
            fetch_models: &fetch_models,
        });
        (code, String::from_utf8(err).unwrap())
    }

    #[test]
    fn a_missing_persona_exits_2_before_asking_anything() {
        let mut fixture = Fixture::new("missing");
        fixture.config.default_persona = "nobody".into();
        let mut prompter = FakePrompter::new();
        let mut writes = Vec::new();
        let (code, err) = run_fixture_full(
            &fixture,
            Some("nobody"),
            &[],
            &mut prompter,
            true,
            &mut writes,
        );
        assert_eq!(code, 2);
        assert!(err.contains("no persona 'nobody' at"), "{err}");
        assert!(
            prompter.outros.is_empty(),
            "nothing is outro'd on a usage error"
        );
    }

    #[test]
    fn the_deprecated_alias_prints_its_notice_on_stderr() {
        let fixture = Fixture::new("deprecated");
        let mut prompter = FakePrompter::new().answers(&[None]);
        let mut err: Vec<u8> = Vec::new();
        let mut write_secret = |_: &Config, _: &str, _: &str, _: &str| SetSecretResult {
            ok: true,
            persona: Some("phantom".into()),
            error: None,
        };
        let get_secret = |_: &Config, _: &str, _: &str| None;
        let validate = |_: &ValidateInput| ValidateResult {
            ok: true,
            error: None,
        };
        let fetch_models =
            |_: &str, _: &str, _: Option<&str>| vec![DECISION_MODEL_DEFAULT_MODEL.to_string()];
        let code = run_decision_model(RunDecisionModelInput {
            persona: Some("phantom"),
            deprecated: true,
            config: Some(&fixture.config),
            prompter: &mut prompter,
            err: &mut err,
            write_secret: &mut write_secret,
            get_secret: &get_secret,
            validate: &validate,
            fetch_models: &fetch_models,
        });
        assert_eq!(code, 0);
        let err = String::from_utf8(err).unwrap();
        assert!(err.contains("`phantombot jev` is deprecated"), "{err}");
    }

    #[test]
    fn cancelling_the_flow_writes_nothing_and_says_unchanged() {
        let fixture = Fixture::new("cancel");
        let mut prompter = FakePrompter::new().answers(&[None]);
        let mut writes = Vec::new();
        let (code, _) = run_fixture(&fixture, &mut prompter, true, &mut writes);
        assert_eq!(code, 0);
        assert_eq!(
            prompter.intros,
            vec!["Configure the decision model".to_string()]
        );
        assert_eq!(
            prompter.outros,
            vec!["decision model unchanged".to_string()]
        );
        assert!(writes.is_empty());
        assert!(!fixture
            .config
            .personas_dir
            .join("phantom")
            .join("config.toml")
            .exists());
    }

    #[test]
    fn choosing_the_same_settings_again_writes_nothing() {
        let mut fixture = Fixture::new("idempotent");
        fixture.config.jev = Some(jev_settings());
        // Provider = typesafe (matches), reuse the vault key, keep the model,
        // keep the consumers (judge only), test (validate ok).
        let mut prompter = FakePrompter::new().answers(&[
            Some("typesafe"),
            Some(""),
            Some(""),
            Some(""),
            Some(""),
            Some(""),
        ]);
        let mut writes = Vec::new();
        let (code, _) = run_fixture_full(
            &fixture,
            Some("phantom"),
            &[(DECISION_MODEL_DEFAULT_KEY_ENV, "sk-stored")],
            &mut prompter,
            true,
            &mut writes,
        );
        assert_eq!(code, 0, "asked: {:?}", prompter.asked_values);
        assert!(writes.is_empty(), "no secret written: {:?}", writes);
        assert!(
            prompter
                .outros
                .iter()
                .any(|o| o == "decision model unchanged — already set"),
            "{:?}",
            prompter.outros
        );
        assert!(!fixture
            .config
            .personas_dir
            .join("phantom")
            .join("config.toml")
            .exists());
    }

    #[test]
    fn a_saved_config_reaches_disk_and_the_note_names_the_summary() {
        let fixture = Fixture::new("saved");
        // Provider = typesafe, paste a key, need to pick something for the rest.
        let mut prompter = FakePrompter::new().answers(&[
            Some("typesafe"),
            Some(""), // accept the default base URL
            Some("ts-key-123"),
            Some(""), // default model
            Some(""), // default consumers (both)
            Some(""), // test now (non-interactive: validate directly)
        ]);
        let mut writes = Vec::new();
        let (code, _) = run_fixture(&fixture, &mut prompter, true, &mut writes);
        assert_eq!(code, 0, "asked: {:?}", prompter.asked_values);
        let provider_pick: Vec<&str> = prompter.asked_choices[0]
            .options
            .iter()
            .map(|o| o.value.as_str())
            .collect();
        assert_eq!(provider_pick, vec!["openrouter", "typesafe", "off"]);
        assert_eq!(writes.len(), 1, "{:?}", writes);
        assert_eq!(writes[0].1, "ts-key-123");
        let toml_path = fixture
            .config
            .personas_dir
            .join("phantom")
            .join("config.toml");
        assert!(toml_path.exists(), "config.toml written");
        let text = std::fs::read_to_string(&toml_path).unwrap();
        assert!(!text.contains("ts-key-123"), "key never in config.toml");
        assert!(text.contains("[jev]"), "{text}");
        assert!(
            prompter
                .outros
                .iter()
                .any(|o| o.starts_with("decision model saved")),
            "{:?}",
            prompter.outros
        );
    }

    #[test]
    fn a_failed_key_probe_is_rejected_and_writes_nothing() {
        let fixture = Fixture::new("rejected");
        let mut prompter = FakePrompter::new().answers(&[
            Some("typesafe"),
            Some(""),
            Some("bad-key"),
            Some(""),
            Some(""),
            Some(""),
        ]);
        let mut writes = Vec::new();
        let (code, _) = run_fixture(&fixture, &mut prompter, false, &mut writes);
        assert_eq!(code, 0);
        assert!(writes.is_empty(), "{:?}", writes);
        assert!(
            prompter
                .outros
                .iter()
                .any(|o| o.contains("rejected") && o.contains("unchanged")),
            "{:?}",
            prompter.outros
        );
    }
}
