//! `phantombot harness` (`src/cli/harness.ts`, R7): the harness chain (primary
//! then fallback), the native harness's provider, key and models, and the
//! `--check` detection probe the installer runs.
//!
//! Recorded divergences:
//! - the questions are plain lines through [`Prompter`]
//!   ([`crate::cli_prompt`]). TypeScript opens the brain-onboarding screens on
//!   a terminal and asks these same questions with clack otherwise;
//! - models come from the provider's own API
//!   ([`crate::config::provider_model_catalog`]), not `pi --list-models`, so
//!   nothing is written to pi's auth store (it only made that listing work) and
//!   no provider is marked "already keyed";
//! - a line cannot submit an emptied default, so a typed model that has one is
//!   cleared by answering `none`.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use toml::{Table, Value};

use crate::cli_prompt::{ChoosePrompt, ConfirmPrompt, PromptOption, Prompter, ValuePrompt};
use crate::cli_restart::maybe_prompt_restart;
use crate::config::harness_availability::{harness_bin, resolve_harness_availability};
use crate::config::persona_config::{
    get_in, get_in_mut, read_config_toml, resolve_harness_write_target, set_in, update_config_toml,
    HarnessWriteHost, HarnessWriteTarget, PersonaWriteScope,
};
use crate::config::pi_custom_provider::{
    clear_custom_provider_entry, custom_provider_spec, ensure_custom_provider_entry,
    normalize_base_url, plaintext_key_warning, resolve_custom_provider_base_url,
    stored_base_url_for_provider, uses_auto_routing, EnsureCustomProviderOptions, CUSTOM_PROVIDERS,
    OPENAI_COMPATIBLE_PROVIDER, PHANTOOPS_AUTO_MODEL,
};
use crate::config::pi_models::{model_id, primary_is_multimodal, provider_choices, PiModel};
use crate::config::pi_routing::{
    compute_routing_clears, compute_routing_writes, resolve_pi_api_key_write, PiApiKeyWrite,
    RoutingChoices, RoutingWrites, ENV_PI_API_KEY, MAX_NATIVE_KEY_ATTEMPTS,
    ROUTING_LOCAL_CONFIG_KEY,
};
use crate::config::{Config, PiRouting};
use crate::decision_model_cli::SetSecretResult;
use crate::services::lifecycle::ServiceControl;
use crate::turn::chain::{harness_chain_ids, pi_instance_secret_name};

pub const NATIVE: &str = "native";
const PI_PRIMARY: &str = "pi-primary";
const PI_FALLBACK: &str = "pi-fallback";
const NO_FALLBACK: &str = "none";

/// native is FIRST so it is the default primary: it is built into this binary,
/// so it is the one brain every host can run.
pub const SUPPORTED_HARNESSES: [&str; 4] = [NATIVE, "claude", "codex", "pi-host"];

pub const NO_HOST_HARNESS_NOTE: &str =
    "No host harness (claude, codex, pi) was found on your PATH — that's fine.\n\
The built-in native harness needs nothing installed; it only needs a provider API key.";

/// Harness id to its resolved binary; an id that is absent was not found.
pub type Availability = BTreeMap<&'static str, String>;

/// Native is always offered (built in); host harnesses only when detected.
pub fn offered_harnesses(availability: &Availability) -> Vec<&'static str> {
    SUPPORTED_HARNESSES
        .into_iter()
        .filter(|id| *id == NATIVE || availability.contains_key(id))
        .collect()
}

/// The menu entry a stored chain id came from, when this host offers it. The
/// named instances a native → native chain writes pick "native".
pub fn pickable_id(id: Option<&str>, offered: &[&'static str]) -> Option<&'static str> {
    let mapped = match id? {
        PI_PRIMARY | PI_FALLBACK => NATIVE,
        other => other,
    };
    offered.iter().copied().find(|o| *o == mapped)
}

/// The `state.json harness_bins` shape. native is never persisted (its binary
/// is this executable, which moves on every update); pi-host persists under
/// the `pi` key the config loader reads.
pub fn availability_state_bins(availability: &Availability) -> BTreeMap<String, Option<String>> {
    [("claude", "claude"), ("codex", "codex"), ("pi", "pi-host")]
        .into_iter()
        .map(|(key, id)| (key.to_string(), availability.get(id).cloned()))
        .collect()
}

pub fn format_detected_harnesses(config: &Config, availability: &Availability) -> String {
    SUPPORTED_HARNESSES
        .into_iter()
        .map(|id| match (id, availability.get(id)) {
            (NATIVE, _) => "  [built in]  native: engine inside phantombot".to_string(),
            (_, Some(path)) => format!("  [ok]        {id}: {path}"),
            (_, None) => format!(
                "  [not found] {id}: {}",
                harness_bin(config, id).unwrap_or_default()
            ),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// What the wizard and `init` show as installed: the detector the daemon and
/// `doctor` use, never a weaker one (#450).
pub fn detect_availability(config: &Config, path_env: &str) -> Availability {
    SUPPORTED_HARNESSES
        .into_iter()
        .filter_map(|id| {
            Some((
                id,
                resolve_harness_availability(config, id, path_env)?.resolved?,
            ))
        })
        .collect()
}

fn string(s: &str) -> Value {
    Value::String(s.to_string())
}

/// In persona scope `path` IS the persona's own file, where its chain is the
/// plain `[harnesses].chain`; the legacy per-persona table is dropped on read
/// there (#439).
pub fn apply_harness_chain(
    path: &Path,
    chain: &[&str],
    persona: Option<&str>,
    scope: PersonaWriteScope,
) -> Result<(), String> {
    let value = Value::Array(chain.iter().map(|id| string(id)).collect());
    update_config_toml(path, |toml| match persona {
        Some(p) if scope == PersonaWriteScope::Global => {
            set_in(toml, &["harnesses", "personas", p, "chain"], value)
        }
        _ => set_in(toml, &["harnesses", "chain"], value),
    })
    .map_err(|e| e.to_string())
}

/// The routing table of a harness slot: a named instance's, else the host's.
fn routing_base(instance: Option<&str>) -> Vec<&str> {
    match instance {
        Some(id) => vec!["harnesses", "instances", id, "routing"],
        None => vec!["harnesses", "pi", "routing"],
    }
}

fn mark_native_instance(toml: &mut Table, instance: Option<&str>) {
    if let Some(id) = instance {
        set_in(
            toml,
            &["harnesses", "instances", id, "type"],
            string(NATIVE),
        );
    }
}

/// Persist the routing choices. A value that was not chosen DELETES its key,
/// so a switch never leaves a stale one behind, and configuring models revokes
/// a previous "use Pi's own config" opt-out in the same write.
pub fn apply_routing(
    path: &Path,
    choices: &RoutingChoices,
    instance: Option<&str>,
) -> Result<RoutingWrites, String> {
    let writes = compute_routing_writes(choices);
    let base = routing_base(instance);
    update_config_toml(path, |toml| {
        mark_native_instance(toml, instance);
        let t = &writes.toml;
        for (key, value) in [
            ("primary_model", Some(&t.primary_model)),
            ("provider", t.provider.as_ref()),
            ("image_model", t.image_model.as_ref()),
            ("coding_model", t.coding_model.as_ref()),
            ("base_url", t.base_url.as_ref()),
        ] {
            match value {
                Some(v) => set_in(toml, &[base.as_slice(), &[key]].concat(), string(v)),
                None => remove_routing_key(toml, &base, key),
            }
        }
        remove_routing_key(toml, &base, ROUTING_LOCAL_CONFIG_KEY);
    })
    .map_err(|e| e.to_string())?;
    Ok(writes)
}

fn remove_routing_key(toml: &mut Table, base: &[&str], key: &str) {
    if let Some(Value::Table(routing)) = get_in_mut(toml, base) {
        routing.remove(key);
    }
}

/// Erase every routing value the wizard owns. `tombstone` is for PERSONA
/// scope: a key the persona no longer states falls back to the host's, so
/// "cleared" has to be stated ([`ROUTING_LOCAL_CONFIG_KEY`]).
pub fn clear_pi_routing(
    path: &Path,
    tombstone: bool,
    instance: Option<&str>,
) -> Result<(), String> {
    let base = routing_base(instance);
    update_config_toml(path, |toml| {
        mark_native_instance(toml, instance);
        if tombstone {
            set_in(
                toml,
                &[base.as_slice(), &[ROUTING_LOCAL_CONFIG_KEY]].concat(),
                Value::Boolean(true),
            );
        }
        for key in compute_routing_clears().toml_keys {
            remove_routing_key(toml, &base, key);
        }
    })
    .map_err(|e| e.to_string())
}

/// A slot's routing table exactly as it sits on disk, for a rollback: the
/// brain wizard writes routing during the interview but asks "apply?" last.
pub fn snapshot_pi_routing(path: &Path, instance: Option<&str>) -> Result<Option<Table>, String> {
    let toml = read_config_toml(path).map_err(|e| e.to_string())?;
    Ok(get_in(&toml, &routing_base(instance))
        .and_then(Value::as_table)
        .cloned())
}

/// Put a [`snapshot_pi_routing`] result back. `None` deletes the table: an
/// empty one is itself a state (all overrides cleared).
pub fn restore_pi_routing(
    path: &Path,
    snapshot: Option<Table>,
    instance: Option<&str>,
) -> Result<(), String> {
    let base = routing_base(instance);
    update_config_toml(path, |toml| match snapshot {
        Some(table) => set_in(toml, &base, Value::Table(table)),
        None => {
            if let Some(Value::Table(parent)) = get_in_mut(toml, &base[..base.len() - 1]) {
                parent.remove("routing");
            }
        }
    })
    .map_err(|e| e.to_string())
}

/// What the native step reaches outside config.toml.
pub trait NativeHost {
    fn get_secret(&mut self, config: &Config, name: &str, persona: &str) -> Option<String>;
    fn set_secret(
        &mut self,
        config: &Config,
        name: &str,
        value: &str,
        persona: &str,
    ) -> SetSecretResult;
    fn unset_secret(&mut self, config: &Config, name: &str, persona: &str) -> SetSecretResult;
    /// The provider's own model list; empty when it cannot be fetched.
    fn fetch_models(&mut self, provider: &str, key: &str, base_url: Option<&str>) -> Vec<PiModel>;
    /// The persona's native agent dir, which holds `models.json`.
    fn agent_dir(&self, persona: &str) -> PathBuf;
}

/// The persona vault, the live provider APIs and the real data home.
pub struct LiveNativeHost;

impl NativeHost for LiveNativeHost {
    fn get_secret(&mut self, config: &Config, name: &str, persona: &str) -> Option<String> {
        crate::decision_model_cli::get_persona_secret(config, persona, name)
    }
    fn set_secret(
        &mut self,
        config: &Config,
        name: &str,
        value: &str,
        persona: &str,
    ) -> SetSecretResult {
        crate::decision_model_cli::set_persona_secret(config, name, value, Some(persona))
    }
    fn unset_secret(&mut self, config: &Config, name: &str, persona: &str) -> SetSecretResult {
        crate::embedding_cli::unset_persona_secret(config, name, persona)
    }
    fn fetch_models(&mut self, provider: &str, key: &str, base_url: Option<&str>) -> Vec<PiModel> {
        crate::config::provider_model_catalog::fetch_provider_models(provider, key, base_url)
    }
    fn agent_dir(&self, persona: &str) -> PathBuf {
        use crate::turn::native_agent_dir::{native_agent_dir, resolve_native_data_home};
        native_agent_dir(&resolve_native_data_home(None), Some(persona))
    }
}

pub struct RunHarnessInput<'a> {
    /// Write a persona override. `None` configures the global chain.
    pub persona: Option<&'a str>,
    pub config: &'a Config,
    pub availability: &'a Availability,
    pub state_path: &'a Path,
    pub prompter: &'a mut dyn Prompter,
    pub err: &'a mut dyn Write,
    pub native: &'a mut dyn NativeHost,
    pub service: &'a mut dyn ServiceControl,
}

/// Why the wizard stopped before saving the chain.
enum Stop {
    Cancelled,
    Failed(String),
}

impl From<String> for Stop {
    fn from(message: String) -> Stop {
        Stop::Failed(message)
    }
}

pub fn run_harness(input: RunHarnessInput<'_>) -> i32 {
    let RunHarnessInput {
        persona,
        config,
        availability,
        state_path,
        prompter,
        err,
        native,
        service,
    } = input;
    let persona = persona.map(str::trim).filter(|p| !p.is_empty());
    match configure_chain(config, persona, availability, state_path, prompter, native) {
        Ok(()) => {
            maybe_prompt_restart(service, prompter);
            prompter.outro("done");
            0
        }
        Err(Stop::Cancelled) => {
            prompter.outro("cancelled");
            1
        }
        Err(Stop::Failed(message)) => {
            let _ = writeln!(err, "harness: {message}");
            1
        }
    }
}

fn harness_hint(id: &str) -> &'static str {
    match id {
        NATIVE => "built in — configure provider and model swap settings here",
        "claude" => "uses this host's claude configuration",
        "codex" => "uses this host's codex configuration",
        _ => "uses this host's own pi configuration",
    }
}

fn option(value: &str, label: &str, hint: Option<&str>) -> PromptOption {
    PromptOption {
        value: value.to_string(),
        label: label.to_string(),
        hint: hint.map(str::to_string),
    }
}

fn select(
    prompter: &mut dyn Prompter,
    title: &str,
    options: Vec<PromptOption>,
    initial: &str,
) -> Result<String, Stop> {
    prompter
        .choose(&ChoosePrompt {
            title: title.to_string(),
            description: None,
            initial: Some(initial.to_string()),
            options,
        })
        .ok_or(Stop::Cancelled)
}

fn configure_chain(
    config: &Config,
    persona: Option<&str>,
    availability: &Availability,
    state_path: &Path,
    prompter: &mut dyn Prompter,
    native: &mut dyn NativeHost,
) -> Result<(), Stop> {
    let current = harness_chain_ids(config, persona);
    let host = HarnessWriteHost {
        config_path: &config.config_path,
        personas_dir: &config.personas_dir,
        default_persona: &config.default_persona,
    };
    let target = resolve_harness_write_target(&host, persona).map_err(|e| e.to_string())?;
    crate::state::save_harness_bins_in(state_path, &availability_state_bins(availability))?;

    prompter.intro("Configure the harness chain");
    prompter.note(
        "Detected harnesses",
        &format_detected_harnesses(config, availability),
    );
    let offered = offered_harnesses(availability);
    if offered.len() == 1 {
        prompter.note("Native harness", NO_HOST_HARNESS_NOTE);
    }

    let entry = |id: &&'static str| option(id, id, Some(harness_hint(id)));
    let primary = select(
        prompter,
        "Primary harness",
        offered.iter().map(entry).collect(),
        pickable_id(current.first().map(String::as_str), &offered).unwrap_or(NATIVE),
    )?;
    let mut fallbacks = vec![option(
        NO_FALLBACK,
        "(none)",
        Some("no fallback if primary fails"),
    )];
    // native may back itself up: each occurrence is an independent instance.
    fallbacks.extend(
        offered
            .iter()
            .filter(|id| **id != primary || **id == NATIVE)
            .map(entry),
    );
    let fallback = select(
        prompter,
        "Fallback harness",
        fallbacks,
        pickable_id(current.get(1).map(String::as_str), &offered)
            .filter(|id| *id != primary || *id == NATIVE)
            .unwrap_or(NO_FALLBACK),
    )?;

    let both_native = primary == NATIVE && fallback == NATIVE;
    for (role, pick, instance) in [
        ("primary", &primary, PI_PRIMARY),
        ("fallback", &fallback, PI_FALLBACK),
    ] {
        if pick == NATIVE {
            NativeSlot {
                config,
                role,
                target: &target,
                instance: both_native.then_some(instance),
                prompter: &mut *prompter,
                host: &mut *native,
            }
            .configure()?;
        }
    }

    let chain: Vec<&str> = if both_native {
        vec![PI_PRIMARY, PI_FALLBACK]
    } else if fallback == NO_FALLBACK {
        vec![&primary]
    } else {
        vec![&primary, &fallback]
    };
    apply_harness_chain(&target.path, &chain, persona, target.scope)?;
    let whose = persona.map(|p| format!(" for '{p}'")).unwrap_or_default();
    prompter.note(
        "Saved",
        &format!(
            "harness chain{whose}: {}\nsaved to {}",
            chain.join(" → "),
            target.path.display()
        ),
    );
    Ok(())
}

/// The native harness in the slot it occupies: provider, then its endpoint,
/// key and models.
struct NativeSlot<'a> {
    config: &'a Config,
    role: &'a str,
    target: &'a HarnessWriteTarget,
    /// Set when the chain holds native twice.
    instance: Option<&'a str>,
    prompter: &'a mut dyn Prompter,
    host: &'a mut dyn NativeHost,
}

impl NativeSlot<'_> {
    fn note(&mut self, title: &str, body: &str) {
        self.prompter.note(title, body);
    }

    fn configure(&mut self) -> Result<(), Stop> {
        self.note(
            "Native harness",
            &format!(
                "configuring the {} brain: provider, API key and models",
                self.role
            ),
        );
        // The EFFECTIVE routing: preselecting the host's models for a persona
        // that overrode them would silently reset them.
        let harnesses = &self.config.harnesses;
        let current = match self.instance {
            Some(id) => harnesses
                .instances
                .as_ref()
                .and_then(|m| m.get(id))
                .and_then(|i| i.routing.clone()),
            None => harnesses.pi.routing.clone(),
        }
        .unwrap_or_default();

        let provider = self.pick_provider(current.provider.as_deref())?;
        let base_url = self.endpoint(&provider, &current)?;
        let key = self.api_key(&provider, current.provider.as_deref())?;

        let agent_dir = self.host.agent_dir(&self.target.persona);
        let choices = if uses_auto_routing(Some(&provider)) {
            // PhantomOps routes server-side: a key is the whole setup (#696).
            let auto = PHANTOOPS_AUTO_MODEL.to_string();
            RoutingChoices {
                primary_model: auto.clone(),
                image_model: Some(auto.clone()),
                coding_model: Some(auto),
                provider: Some(provider.clone()),
                base_url: base_url.clone(),
            }
        } else {
            self.pick_models(&provider, base_url.as_deref(), key.as_deref(), &current)?
        };
        let writes = apply_routing(&self.target.path, &choices, self.instance)?;

        // A custom provider exists only through its models.json entry, so the
        // entry follows the picks; any other provider drops a leftover one.
        match (&base_url, custom_provider_spec(Some(&provider))) {
            (Some(base_url), Some(custom)) => {
                let models = [
                    Some(&choices.primary_model),
                    choices.image_model.as_ref(),
                    choices.coding_model.as_ref(),
                ];
                let write = ensure_custom_provider_entry(
                    &agent_dir,
                    custom.id,
                    &EnsureCustomProviderOptions {
                        base_url: base_url.clone(),
                        models: models
                            .into_iter()
                            .flatten()
                            .filter(|m| !m.is_empty())
                            .cloned()
                            .collect(),
                        key_available: Some(key.is_some()),
                        replace_on_move: true,
                    },
                );
                if let Some(error) = write.error {
                    self.note("Custom provider", &error);
                } else if write.changed {
                    self.note(
                        "Custom provider",
                        &format!(
                            "registered {provider} at {base_url} ({})",
                            write.path.display()
                        ),
                    );
                }
            }
            _ => {
                for spec in CUSTOM_PROVIDERS {
                    if let Some(error) = clear_custom_provider_entry(&agent_dir, spec.id).error {
                        self.note("Custom provider", &error);
                    }
                }
            }
        }

        let t = &writes.toml;
        let or = |v: &Option<String>, none: &str| v.clone().unwrap_or_else(|| none.to_string());
        let mut lines = vec![format!(
            "provider: {}",
            or(&t.provider, "(none — Pi's default)")
        )];
        lines.extend(t.base_url.iter().map(|url| format!("endpoint: {url}")));
        lines.push(format!("primary: {}", t.primary_model));
        lines.push(format!(
            "image:   {}",
            or(&t.image_model, "(none — primary is multimodal)")
        ));
        lines.push(format!("coding:  {}", or(&t.coding_model, "(none)")));
        lines.push(format!("\nsaved to {}", self.target.path.display()));
        self.note("Capability routing", &lines.join("\n"));
        Ok(())
    }

    /// Asked first: it says what the key is for and scopes the models. `""`
    /// is an explicit "(none)", which clears a stored provider.
    fn pick_provider(&mut self, current: Option<&str>) -> Result<String, Stop> {
        let providers = provider_choices(&[]);
        let initial = current
            .filter(|c| providers.iter().any(|p| p.id == *c))
            .unwrap_or("");
        let mut options = vec![option("", "(none)", Some("Pi's default provider (google)"))];
        options.extend(
            providers
                .iter()
                .map(|p| option(&p.id, &p.label, Some(&p.id))),
        );
        select(
            self.prompter,
            "Provider (scopes the API key + model list)",
            options,
            initial,
        )
    }

    /// The base URL of a bring-your-own-endpoint provider (#694). A stored one
    /// is reused only for the provider it was stored for: across a switch it
    /// would send the new key to the old server.
    fn endpoint(&mut self, provider: &str, current: &PiRouting) -> Result<Option<String>, Stop> {
        let Some(custom) = custom_provider_spec(Some(provider)) else {
            return Ok(None);
        };
        let stored = stored_base_url_for_provider(
            Some(provider),
            current.provider.as_deref(),
            current.base_url.as_deref(),
        );
        if !custom.needs_base_url {
            let base_url = resolve_custom_provider_base_url(provider, stored.as_deref());
            self.note(
                "Custom provider",
                &format!(
                    "{} runs on {} — the personal token is the only credential it needs.",
                    custom.label,
                    base_url.as_deref().unwrap_or("(no endpoint!)")
                ),
            );
            return Ok(base_url);
        }
        let initial = stored
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(custom.default_base_url)
            .unwrap_or_default();
        loop {
            let answer = self
                .prompter
                .value(&ValuePrompt {
                    title: format!(
                        "{} base URL — the root its /chat/completions and /models live under",
                        custom.label
                    ),
                    hint: Some("e.g. http://localhost:11434/v1".to_string()),
                    masked: false,
                    initial: Some(initial.to_string()).filter(|i| !i.is_empty()),
                    allow_empty: true,
                })
                .ok_or(Stop::Cancelled)?;
            let typed = answer.trim();
            match normalize_base_url(Some(if typed.is_empty() { initial } else { typed })) {
                Ok(url) => {
                    if let Some(warning) = plaintext_key_warning(&url) {
                        self.note("Base URL", &warning);
                    }
                    return Ok(Some(url));
                }
                Err(e) => self.note("Base URL", &format!("{e}. Nothing was saved.")),
            }
        }
    }

    /// Ask for the provider's key and store it; returns the key in effect.
    /// Blank keeps the stored one, but only while the provider is unchanged: a
    /// key belongs to its provider. A native slot has no other credential, so
    /// without a key the wizard asks again rather than save a dead brain.
    fn api_key(&mut self, provider: &str, current: Option<&str>) -> Result<Option<String>, Stop> {
        let label = match custom_provider_spec(Some(provider)) {
            Some(custom) => custom.key_label.to_string(),
            None if provider.is_empty() => "Pi API key".to_string(),
            None => format!("{provider} API key"),
        };
        // A self-hosted OpenAI-compatible server may be unauthenticated.
        let required = !provider.is_empty() && provider != OPENAI_COMPATIBLE_PROVIDER;
        let name = self
            .instance
            .map(pi_instance_secret_name)
            .unwrap_or_else(|| ENV_PI_API_KEY.to_string());
        let persona = self.target.persona.as_str();
        let stored = self
            .host
            .get_secret(self.config, &name, persona)
            .filter(|k| !k.is_empty());

        for _ in 0..MAX_NATIVE_KEY_ATTEMPTS {
            let entered = self
                .prompter
                .value(&ValuePrompt {
                    title: format!("{label} (passed per-turn; blank to keep the stored key)"),
                    hint: None,
                    masked: true,
                    initial: None,
                    allow_empty: true,
                })
                .ok_or(Stop::Cancelled)?;
            let refused = match resolve_pi_api_key_write(Some(&entered), Some(provider), current) {
                PiApiKeyWrite::Set(key) => {
                    let r = self.host.set_secret(self.config, &name, &key, persona);
                    let vault = r.persona.as_deref().unwrap_or(persona);
                    if r.ok {
                        self.note("Pi API key", &format!("saved {name} to the {vault} vault"));
                        return Ok(Some(key));
                    }
                    format!(
                        "could not save {name} to the {vault} vault: {}\nPaste the key again (cancel aborts without changing anything).",
                        r.error.as_deref().unwrap_or("unknown error")
                    )
                }
                PiApiKeyWrite::Keep if stored.is_some() || !required => return Ok(stored),
                PiApiKeyWrite::Clear if !required => {
                    // Nothing stored is nothing to clear.
                    if stored.is_some() {
                        let r = self.host.unset_secret(self.config, &name, persona);
                        let outcome = if r.ok {
                            format!("provider changed and no new key entered — cleared the stale {name}")
                        } else {
                            format!(
                                "provider changed and no new key entered, but the stale {name} could not be cleared: {}",
                                r.error.as_deref().unwrap_or("unknown error")
                            )
                        };
                        self.note("Pi API key", &outcome);
                    }
                    return Ok(None);
                }
                PiApiKeyWrite::Keep | PiApiKeyWrite::Clear => format!(
                    "the {} brain cannot run without a key: native never reads the host's own pi configuration. Paste the {label} (cancel aborts without changing anything).",
                    self.role
                ),
            };
            self.note("API key required", &refused);
        }
        self.note(
            "API key required",
            &format!(
                "no {label} after {MAX_NATIVE_KEY_ATTEMPTS} attempts — the harness chain was not changed. Re-run `phantombot harness` with the key to hand."
            ),
        );
        Err(Stop::Cancelled)
    }

    /// Primary, image and coding model, all from the one chosen provider.
    fn pick_models(
        &mut self,
        provider: &str,
        base_url: Option<&str>,
        key: Option<&str>,
        current: &PiRouting,
    ) -> Result<RoutingChoices, Stop> {
        let models = if provider.is_empty() {
            Vec::new()
        } else {
            self.host
                .fetch_models(provider, key.unwrap_or_default(), base_url)
        };
        if models.is_empty() {
            self.note(
                "Routing",
                "Couldn't list the provider's models — entering model ids by hand.\nUse the bare name the provider gives it (e.g. gpt-5.2).",
            );
        }
        let primary_model = self.pick_model(
            "Primary model (orchestrator) — (none) keeps Pi's default",
            &models,
            current.primary_model.as_deref(),
        )?;
        // The image model is always offered. A vision primary is preselected
        // as its own delegate, so a text-only coding model swapped in for a
        // turn still has one.
        let multimodal = primary_is_multimodal(&models, &primary_model);
        let vision: Vec<PiModel> = models
            .iter()
            .filter(|m| multimodal || m.supports_images)
            .cloned()
            .collect();
        let image_model = self.pick_model(
            "Image model (vision delegate for look_at_image)",
            &vision,
            current
                .image_model
                .as_deref()
                .or(multimodal.then_some(primary_model.as_str())),
        )?;
        let coding_model = self.pick_model(
            "Coding model (coding-brain swap)",
            &models,
            current.coding_model.as_deref(),
        )?;
        Ok(RoutingChoices {
            provider: Some(provider.to_string()),
            base_url: base_url.map(str::to_string),
            primary_model,
            image_model: Some(image_model),
            coding_model: Some(coding_model),
        })
    }

    /// One model from the list, or typed when there is none. `""` is none.
    fn pick_model(
        &mut self,
        title: &str,
        models: &[PiModel],
        current: Option<&str>,
    ) -> Result<String, Stop> {
        let current = current.filter(|c| !c.is_empty());
        if models.is_empty() {
            let (title, hint) = match current {
                Some(_) => (title.to_string(), "answer none to clear it"),
                None => (format!("{title} (blank = none)"), "e.g. gpt-5.2"),
            };
            let typed = self
                .prompter
                .value(&ValuePrompt {
                    title,
                    hint: Some(hint.to_string()),
                    masked: false,
                    initial: current.map(str::to_string),
                    allow_empty: true,
                })
                .ok_or(Stop::Cancelled)?;
            let typed = typed.trim();
            return Ok(if typed.eq_ignore_ascii_case("none") {
                String::new()
            } else {
                typed.to_string()
            });
        }
        let mut options = vec![option("", "(none)", Some("no override"))];
        options.extend(models.iter().map(|m| {
            option(
                model_id(m),
                &format!("{}/{}", m.provider, m.model),
                m.supports_images.then_some("vision"),
            )
        }));
        let initial = current
            .filter(|c| models.iter().any(|m| model_id(m) == *c))
            .unwrap_or("");
        select(self.prompter, title, options, initial)
    }
}

/// `harness --check`: show what is installed and ask whether to go on.
/// Installs nothing; exit 0 is "continue".
pub fn run_harness_check(
    config: &Config,
    availability: &Availability,
    state_path: &Path,
    prompter: &mut dyn Prompter,
    err: &mut dyn Write,
) -> i32 {
    if let Err(e) =
        crate::state::save_harness_bins_in(state_path, &availability_state_bins(availability))
    {
        let _ = writeln!(err, "harness: {e}");
        return 1;
    }
    prompter.note(
        "Detected harnesses",
        &format_detected_harnesses(config, availability),
    );
    if offered_harnesses(availability).len() == 1 {
        prompter.note("Native harness", NO_HOST_HARNESS_NOTE);
    }
    let proceed = prompter.confirm(&ConfirmPrompt {
        title: "Continue to phantombot TUI?".to_string(),
        detail: None,
        initial: Some(true),
    });
    i32::from(proceed != Some(true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel_setup::testing::FakePrompter;
    use crate::cli_restart::testing::FakeService;
    use crate::config::HarnessInstance;
    use crate::embedding_cli::tests::cfg;

    /// A vault and a model catalogue in memory; `models.json` in a temp dir.
    #[derive(Default)]
    struct FakeHost {
        secrets: BTreeMap<String, String>,
        refuse_writes: bool,
        models: Vec<PiModel>,
        fetched: Vec<(String, String, Option<String>)>,
        agent_dir: PathBuf,
    }

    impl NativeHost for FakeHost {
        fn get_secret(&mut self, _c: &Config, name: &str, persona: &str) -> Option<String> {
            self.secrets.get(&format!("{persona}/{name}")).cloned()
        }
        fn set_secret(&mut self, _c: &Config, name: &str, v: &str, p: &str) -> SetSecretResult {
            if !self.refuse_writes {
                self.secrets.insert(format!("{p}/{name}"), v.to_string());
            }
            SetSecretResult {
                ok: !self.refuse_writes,
                persona: Some(p.to_string()),
                error: self.refuse_writes.then(|| "vault locked".to_string()),
            }
        }
        fn unset_secret(&mut self, _c: &Config, name: &str, p: &str) -> SetSecretResult {
            self.secrets.remove(&format!("{p}/{name}"));
            SetSecretResult {
                ok: true,
                persona: Some(p.to_string()),
                error: None,
            }
        }
        fn fetch_models(&mut self, p: &str, key: &str, url: Option<&str>) -> Vec<PiModel> {
            self.fetched
                .push((p.into(), key.into(), url.map(str::to_string)));
            self.models.clone()
        }
        fn agent_dir(&self, persona: &str) -> PathBuf {
            self.agent_dir.join(persona)
        }
    }

    fn model(id: &str, supports_images: bool) -> PiModel {
        PiModel {
            provider: "openrouter".into(),
            model: id.into(),
            supports_images,
        }
    }

    struct Bench {
        dir: tempfile::TempDir,
        config: Config,
        host: FakeHost,
        available: Availability,
    }

    fn bench() -> Bench {
        let dir = tempfile::tempdir().unwrap();
        let mut config = cfg(&dir.path().join("personas"), serde_json::Value::Null);
        config.config_path = dir.path().join("config.toml");
        config.default_persona = "robbie".into();
        config.harnesses.chain = vec!["claude".into()];
        Bench {
            host: FakeHost {
                agent_dir: dir.path().join("agents"),
                ..Default::default()
            },
            config,
            dir,
            available: Availability::from([(NATIVE, "/usr/bin/phantombot".to_string())]),
        }
    }

    impl Bench {
        fn run(&mut self, persona: Option<&str>, answers: &[&str]) -> (i32, FakePrompter) {
            let mut prompter = FakePrompter::new(answers);
            let code = run_harness(RunHarnessInput {
                persona,
                config: &self.config,
                availability: &self.available,
                state_path: &self.dir.path().join("state.json"),
                prompter: &mut prompter,
                err: &mut Vec::new(),
                native: &mut self.host,
                service: &mut FakeService::default(),
            });
            (code, prompter)
        }
        fn toml(&self) -> Table {
            read_config_toml(&self.config.config_path).unwrap()
        }
        fn routing(&self) -> Table {
            routing(&self.config.config_path, None)
        }
    }

    fn routing(path: &Path, instance: Option<&str>) -> Table {
        snapshot_pi_routing(path, instance).unwrap().unwrap()
    }

    fn text<'a>(t: &'a Table, key: &str) -> Option<&'a str> {
        t.get(key).and_then(Value::as_str)
    }

    fn chain(t: &Table) -> Vec<&str> {
        get_in(t, &["harnesses", "chain"])
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect()
    }

    fn choices(provider: Option<&str>, primary: &str) -> RoutingChoices {
        RoutingChoices {
            provider: provider.map(str::to_string),
            primary_model: primary.into(),
            ..Default::default()
        }
    }

    #[test]
    fn native_is_always_offered_first_and_host_harnesses_only_when_detected() {
        assert_eq!(offered_harnesses(&Availability::new()), [NATIVE]);
        let found = Availability::from([("pi-host", "/b/pi".into()), ("claude", "/b/c".into())]);
        assert_eq!(offered_harnesses(&found), [NATIVE, "claude", "pi-host"]);
    }

    #[test]
    fn a_stored_id_picks_its_menu_entry() {
        let offered = [NATIVE, "claude"];
        assert_eq!(pickable_id(Some("pi-primary"), &offered), Some(NATIVE));
        assert_eq!(pickable_id(Some("pi-fallback"), &offered), Some(NATIVE));
        assert_eq!(pickable_id(Some("claude"), &offered), Some("claude"));
        assert_eq!(pickable_id(Some("codex"), &offered), None);
        assert_eq!(pickable_id(None, &offered), None);
    }

    #[test]
    fn state_bins_never_hold_native_and_keep_pi_host_under_pi() {
        let bins = availability_state_bins(&Availability::from([
            (NATIVE, "/b/phantombot".into()),
            ("claude", "/b/claude".into()),
            ("pi-host", "/b/pi".into()),
        ]));
        assert_eq!(
            bins,
            BTreeMap::from([
                ("claude".to_string(), Some("/b/claude".to_string())),
                ("codex".to_string(), None),
                ("pi".to_string(), Some("/b/pi".to_string())),
            ])
        );
    }

    #[cfg(unix)]
    #[test]
    fn detection_survives_a_stale_absolute_bin_and_reports_real_absences() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let claude = t.path().join("claude");
        std::fs::write(&claude, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut c = cfg(t.path(), serde_json::Value::Null);
        c.harnesses.claude.bin = t.path().join("stale").to_string_lossy().into_owned();
        c.harnesses.pi.bin = "definitely-missing-pi".into();
        let found = detect_availability(&c, &t.path().to_string_lossy());
        assert_eq!(
            found.get("claude").map(String::as_str),
            Some(&*claude.to_string_lossy())
        );
        assert!(!found.contains_key("pi-host"));
        assert!(found.contains_key(NATIVE));
    }

    #[test]
    fn the_chain_lands_where_the_reader_looks() {
        let t = tempfile::tempdir().unwrap();
        let global = t.path().join("config.toml");
        let write = |path: &Path, chain: &[&str], persona, scope| {
            apply_harness_chain(path, chain, persona, scope).unwrap()
        };
        write(&global, &["codex", NATIVE], None, PersonaWriteScope::Global);
        write(
            &global,
            &["claude"],
            Some("amanda"),
            PersonaWriteScope::Global,
        );
        let toml = read_config_toml(&global).unwrap();
        assert_eq!(chain(&toml), ["codex", NATIVE]);
        assert!(get_in(&toml, &["harnesses", "personas", "amanda", "chain"]).is_some());
        let own = t.path().join("lena.toml");
        write(&own, &[NATIVE], Some("lena"), PersonaWriteScope::Persona);
        let toml = read_config_toml(&own).unwrap();
        assert_eq!(chain(&toml), [NATIVE]);
        assert!(get_in(&toml, &["harnesses", "personas"]).is_none());
    }

    #[test]
    fn routing_keys_that_were_not_chosen_are_deleted() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("config.toml");
        apply_harness_chain(&path, &["pi", "claude"], None, PersonaWriteScope::Global).unwrap();
        let full = RoutingChoices {
            base_url: Some("https://phantomops.app/api/v1".into()),
            image_model: Some("img".into()),
            coding_model: Some("code".into()),
            ..choices(Some("phantomops"), "phantomops/auto")
        };
        apply_routing(&path, &full, None).unwrap();
        let r = routing(&path, None);
        assert_eq!(text(&r, "base_url"), Some("https://phantomops.app/api/v1"));
        assert_eq!(text(&r, "image_model"), Some("img"));
        // "(none)" provider and models, and a leftover endpoint, all go.
        apply_routing(&path, &choices(Some(""), "gpt-5.2"), None).unwrap();
        let r = routing(&path, None);
        assert_eq!(r.keys().collect::<Vec<_>>(), ["primary_model"]);
        assert_eq!(
            chain(&read_config_toml(&path).unwrap()),
            ["pi", "claude"],
            "unrelated keys survive"
        );
    }

    #[test]
    fn a_persona_clear_is_stated_and_configuring_models_revokes_it() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("config.toml");
        apply_routing(&path, &choices(Some("openrouter"), "a"), None).unwrap();
        clear_pi_routing(&path, false, None).unwrap();
        assert!(
            routing(&path, None).is_empty(),
            "global scope: no tombstone"
        );
        clear_pi_routing(&path, true, None).unwrap();
        let snapshot = snapshot_pi_routing(&path, None).unwrap();
        assert_eq!(
            snapshot.as_ref().unwrap().get(ROUTING_LOCAL_CONFIG_KEY),
            Some(&Value::Boolean(true))
        );
        apply_routing(&path, &choices(None, "b"), None).unwrap();
        assert!(!routing(&path, None).contains_key(ROUTING_LOCAL_CONFIG_KEY));
        // The rollback brings the opt-out back, not just the models.
        restore_pi_routing(&path, snapshot.clone(), None).unwrap();
        assert_eq!(snapshot_pi_routing(&path, None).unwrap(), snapshot);
    }

    #[test]
    fn a_rollback_is_per_slot_and_removes_a_table_that_was_not_there() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("config.toml");
        assert_eq!(snapshot_pi_routing(&path, Some(PI_PRIMARY)).unwrap(), None);
        apply_routing(&path, &choices(Some("groq"), "a"), Some(PI_PRIMARY)).unwrap();
        apply_routing(&path, &choices(Some("openrouter"), "b"), Some(PI_FALLBACK)).unwrap();
        restore_pi_routing(&path, None, Some(PI_PRIMARY)).unwrap();
        assert_eq!(snapshot_pi_routing(&path, Some(PI_PRIMARY)).unwrap(), None);
        assert_eq!(
            text(&routing(&path, Some(PI_FALLBACK)), "provider"),
            Some("openrouter")
        );
    }

    #[test]
    fn native_behind_native_writes_two_named_instances() {
        let mut b = bench();
        // Per slot: provider (none), key, three typed models.
        let slot = ["", "", "", "", ""];
        let answers = [&[NATIVE, NATIVE][..], &slot, &slot].concat();
        let (code, p) = b.run(None, &answers);
        assert_eq!(code, 0);
        assert_eq!(p.outros, ["done"]);
        let toml = b.toml();
        assert_eq!(chain(&toml), [PI_PRIMARY, PI_FALLBACK]);
        for id in [PI_PRIMARY, PI_FALLBACK] {
            assert_eq!(
                get_in(&toml, &["harnesses", "instances", id, "type"]),
                Some(&string(NATIVE))
            );
        }
        assert!(b.host.fetched.is_empty(), "no provider, nothing to list");
    }

    #[test]
    fn host_harnesses_need_no_native_questions_and_backing_out_saves_nothing() {
        let mut b = bench();
        b.available.insert("claude", "/usr/bin/claude".into());
        let (code, p) = b.run(None, &[]);
        assert_eq!(code, 1);
        assert_eq!(p.outros, ["cancelled"]);
        let values = |i: usize, p: &FakePrompter| -> Vec<String> {
            p.chosen[i]
                .options
                .iter()
                .map(|o| o.value.clone())
                .collect()
        };
        assert_eq!(values(0, &p), [NATIVE, "claude"]);
        assert_eq!(
            p.chosen[0].initial.as_deref(),
            Some("claude"),
            "current wins"
        );
        assert!(!b.config.config_path.exists());

        let (code, p) = b.run(None, &["claude", NO_FALLBACK]);
        assert_eq!(code, 0);
        assert_eq!(values(1, &p), [NO_FALLBACK, NATIVE]);
        assert!(p.values.is_empty());
        assert_eq!(chain(&b.toml()), ["claude"]);
    }

    #[test]
    fn phantomops_asks_for_a_key_and_no_models() {
        let mut b = bench();
        let (code, p) = b.run(None, &[NATIVE, NO_FALLBACK, "phantomops", "pok_live_token"]);
        assert_eq!(code, 0);
        assert_eq!(p.chosen.len(), 3);
        assert_eq!(p.values.len(), 1);
        assert!(p.values[0].masked);
        let r = b.routing();
        assert_eq!(text(&r, "base_url"), Some("https://phantomops.app/api/v1"));
        for key in ["primary_model", "image_model", "coding_model"] {
            assert_eq!(text(&r, key), Some(PHANTOOPS_AUTO_MODEL));
        }
        assert_eq!(
            b.host.secrets.get("robbie/PHANTOMBOT_PI_API_KEY"),
            Some(&"pok_live_token".to_string())
        );
        let models = std::fs::read_to_string(b.host.agent_dir.join("robbie/models.json")).unwrap();
        assert!(models.contains("$PHANTOOPS_API_KEY"));
        assert!(!models.contains("pok_live_token"));
        assert!(p.notes.iter().all(|(_, body)| !body.contains("pok_live")));
    }

    #[test]
    fn a_catalog_provider_lists_its_models_and_preselects_a_vision_primary() {
        let mut b = bench();
        b.host.models = vec![model("see", true), model("blind", false)];
        let answers = [
            NATIVE,
            NO_FALLBACK,
            "openrouter",
            "sk",
            "see",
            "see",
            "blind",
        ];
        let (code, p) = b.run(None, &answers);
        assert_eq!(code, 0);
        assert_eq!(b.host.fetched, [("openrouter".into(), "sk".into(), None)]);
        assert_eq!(p.chosen[4].initial.as_deref(), Some("see"));
        let r = b.routing();
        assert_eq!(text(&r, "coding_model"), Some("blind"));
        assert!(!r.contains_key("base_url"));

        // A text-only primary: only vision models are offered as its delegate,
        // and none is preselected.
        let answers = [NATIVE, NO_FALLBACK, "openrouter", "sk", "blind", "", ""];
        let (_, p) = b.run(None, &answers);
        let images: Vec<_> = p.chosen[4]
            .options
            .iter()
            .map(|o| o.value.as_str())
            .collect();
        assert_eq!(images, ["", "see"]);
        assert_eq!(p.chosen[4].initial.as_deref(), Some(""));
        assert!(!b.routing().contains_key("image_model"));
    }

    #[test]
    fn a_blank_key_keeps_the_stored_one_only_for_the_same_provider() {
        let mut b = bench();
        let name = "robbie/PHANTOMBOT_PI_API_KEY";
        b.host.secrets.insert(name.into(), "old".into());
        b.config.harnesses.pi.routing = Some(PiRouting {
            provider: Some("openrouter".into()),
            primary_model: Some("m".into()),
            ..Default::default()
        });
        let (code, p) = b.run(
            None,
            &[NATIVE, NO_FALLBACK, "openrouter", "", "m", "none", ""],
        );
        assert_eq!(code, 0);
        assert_eq!(b.host.fetched[0].1, "old");
        assert_eq!(p.values[1].initial.as_deref(), Some("m"));
        let r = b.routing();
        assert_eq!(text(&r, "primary_model"), Some("m"));
        assert!(!r.contains_key("image_model"), "`none` clears a typed slot");

        // Another provider: blank is refused, then gives up without a change.
        let before = b.toml();
        let (code, p) = b.run(None, &[NATIVE, NO_FALLBACK, "groq", "", "", ""]);
        assert_eq!(code, 1);
        assert_eq!(p.values.len(), MAX_NATIVE_KEY_ATTEMPTS as usize);
        assert_eq!(b.toml(), before);
        assert_eq!(b.host.secrets.get(name), Some(&"old".to_string()));

        // No provider needs no key, and the old provider's is dropped.
        let (code, _) = b.run(None, &[NATIVE, NO_FALLBACK, "", "", "", "", ""]);
        assert_eq!(code, 0);
        assert!(!b.host.secrets.contains_key(name));
    }

    #[test]
    fn a_vault_that_refuses_the_key_never_saves_a_chain() {
        let mut b = bench();
        b.host.refuse_writes = true;
        let (code, p) = b.run(None, &[NATIVE, NO_FALLBACK, "groq", "k", "k", "k"]);
        assert_eq!(code, 1);
        assert!(p.notes.iter().any(|(_, n)| n.contains("vault locked")));
        assert!(!b.config.config_path.exists());
    }

    #[test]
    fn a_self_hosted_endpoint_is_checked_and_may_have_no_key() {
        let mut b = bench();
        let answers = [
            NATIVE,
            NO_FALLBACK,
            OPENAI_COMPATIBLE_PROVIDER,
            "not a url",
            "http://localhost:11434/v1/chat/completions",
            "",
            "llama3",
            "",
            "",
        ];
        let (code, p) = b.run(None, &answers);
        assert_eq!(code, 0);
        assert!(p.notes.iter().any(|(t, _)| t == "Base URL"));
        assert_eq!(
            b.host.fetched[0].2.as_deref(),
            Some("http://localhost:11434/v1")
        );
        assert_eq!(
            text(&b.routing(), "base_url"),
            Some("http://localhost:11434/v1")
        );
        let entry = b.host.agent_dir.join("robbie/models.json");
        assert!(std::fs::read_to_string(&entry).unwrap().contains("llama3"));

        // Moving to a catalog provider drops the entry.
        let (code, _) = b.run(None, &[NATIVE, NO_FALLBACK, "groq", "k", "llama-4", "", ""]);
        assert_eq!(code, 0);
        assert!(!std::fs::read_to_string(&entry).unwrap().contains("llama3"));
    }

    #[test]
    fn another_personas_brain_is_written_to_its_own_file_and_vault() {
        let mut b = bench();
        b.config.harnesses.instances = Some(BTreeMap::from([(
            PI_PRIMARY.to_string(),
            HarnessInstance {
                kind: NATIVE.into(),
                bin: String::new(),
                routing: Some(PiRouting {
                    provider: Some("groq".into()),
                    ..Default::default()
                }),
                max_old_space_mb: None,
            },
        )]));
        let slot = ["groq", "k", "llama-4", "", ""];
        let answers = [&[NATIVE, NATIVE][..], &slot, &slot].concat();
        let (code, p) = b.run(Some(" lena "), &answers);
        assert_eq!(code, 0);
        assert_eq!(p.chosen[2].initial.as_deref(), Some("groq"));
        assert!(!b.config.config_path.exists(), "the host file is untouched");
        let own = b.config.personas_dir.join("lena/config.toml");
        assert_eq!(
            chain(&read_config_toml(&own).unwrap()),
            [PI_PRIMARY, PI_FALLBACK]
        );
        assert_eq!(
            b.host.secrets.keys().collect::<Vec<_>>(),
            [
                "lena/PHANTOMBOT_PI_API_KEY_PI_FALLBACK",
                "lena/PHANTOMBOT_PI_API_KEY_PI_PRIMARY"
            ]
        );
    }

    #[test]
    fn the_check_explains_a_bare_host_installs_nothing_and_exits_on_the_answer() {
        let mut b = bench();
        let state = b.dir.path().join("state.json");
        let check = |available: &Availability, answers: &[&str]| {
            let mut p = FakePrompter::new(answers);
            let code = run_harness_check(&b.config, available, &state, &mut p, &mut Vec::new());
            (code, p)
        };
        let (code, p) = check(&b.available, &["yes"]);
        assert_eq!(code, 0);
        assert!(p.notes[0].1.contains("[built in]  native"));
        assert!(p.notes[0].1.contains("[not found] claude: claude"));
        assert_eq!(p.notes[1].1, NO_HOST_HARNESS_NOTE);
        assert_eq!(p.confirms.len(), 1);
        assert!(!state.exists());

        let mut found = b.available.clone();
        found.insert("claude", "/usr/bin/claude".into());
        for answers in [&["no"][..], &[]] {
            let (code, p) = check(&found, answers);
            assert_eq!(code, 1);
            assert_eq!(p.notes.len(), 1);
        }
        let saved = crate::state::load_state_in(&state).unwrap();
        assert_eq!(saved.harness_bins.unwrap()["claude"], "/usr/bin/claude");
        std::fs::write(&state, "{ torn").unwrap();
        b.available = found;
        let (code, _) = b.run(None, &["claude", NO_FALLBACK]);
        assert_eq!(code, 1, "a torn state file stops the wizard");
    }
}
