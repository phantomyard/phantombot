//! The Brain (harness chain) configuration, as a sequence of SCREEN questions
//! (`src/tui/brainFlow.ts`), R8.
//!
//! The old flow replayed the CLI `runHarness` question sequence verbatim —
//! the wording, defaults and structure were the CLI's, not what a TUI user
//! needs. This module owns the asking; the WRITES go through the same
//! config-writing functions the CLI uses, injected as deps, so the TUI and the
//! CLI cannot write different shapes of the same files.
//!
//! The flow:
//! 1. Primary brain — detected LIVE each time the menu opens:
//!    - "Native — Configure Provider and Model Swap Settings" is always
//!      offered: the pi engine built into this binary, configured here
//!      (provider → API key → primary / vision / coder model slots, each a
//!      searchable windowed list, `SearchListScreen`).
//!    - Claude, Codex and "Pi — Use Host Configuration" appear ONLY when
//!      their binary is installed. A missing harness is not a choice.
//! 2. Fallback brain — optional, `(none)` allowed; native may back itself up.
//!
//! Codex, Claude and host Pi are CHAIN-ONLY choices: agents inherit the host's
//! harness configuration for them (auth, models, everything the host install
//! owns), so this flow never collects a token or a model for either — it writes
//! their chain entry and nothing else.
//!
//! Every question is injected rather than imported, so the flow is testable
//! without a terminal — and cancelling is a real answer at every step:
//! `None` from any question leaves the config untouched.

use std::collections::BTreeMap;

use crate::config::pi_custom_provider::{
    custom_provider_allows_keyless, custom_provider_spec, normalize_base_url,
    plaintext_key_warning, resolve_custom_provider_base_url, stored_base_url_for_provider,
    uses_auto_routing, CUSTOM_PROVIDERS, PHANTOOPS_AUTO_MODEL, PHANTOOPS_PROVIDER,
};
use crate::config::pi_models::{
    merge_models, models_for_provider, primary_is_multimodal, provider_choices, provider_env_var,
    PiModel,
};
use crate::config::pi_routing::{
    resolve_pi_api_key_write, PiApiKeyWrite, RoutingChoices, MAX_NATIVE_KEY_ATTEMPTS,
};
use crate::config::provider_key_probe::{KeyProbeResult, KeyProbeStatus};
use crate::turn::pi_auth_store::PiAuthWriteResult;

pub const NONE: &str = "";

/// `HARNESS_LABELS`: the menu label per harness id.
pub const HARNESS_LABELS: &[(&str, &str)] = &[
    (
        "native",
        "Native — Configure Provider and Model Swap Settings",
    ),
    ("pi-host", "Pi — Use Host Configuration"),
    ("codex", "Codex"),
    ("claude", "Claude"),
];

fn harness_label(id: &str) -> Option<&'static str> {
    HARNESS_LABELS
        .iter()
        .find(|(key, _)| *key == id)
        .map(|(_, label)| *label)
}

/// Menu order. Native first: it is built in, the one brain every host can run.
const BRAIN_ORDER: [&str; 4] = ["native", "pi-host", "codex", "claude"];

/// The brains this host can run right now: native always, the host harnesses
/// only when their binary resolved in this (live) detection.
pub fn offered_brains(availability: &BTreeMap<String, Option<String>>) -> Vec<String> {
    BRAIN_ORDER
        .iter()
        .filter(|id| {
            **id == "native"
                || availability
                    .get(**id)
                    .map(|v| matches!(v, Some(s) if !s.is_empty()))
                    .unwrap_or(false)
        })
        .map(|id| id.to_string())
        .collect()
}

/// Stored chain id → menu entry (the named native instances pick "native").
pub fn brain_menu_id(id: Option<&str>) -> Option<String> {
    match id {
        Some("pi-primary") | Some("pi-fallback") => Some("native".to_string()),
        other => other.map(|s| s.to_string()),
    }
}

/// Per-harness hints. Host harnesses state the inheritance up front — an
/// operator picking Codex must learn HERE that there is nothing to configure,
/// not discover it from an empty wizard.
pub fn harness_hint(id: &str) -> String {
    if id == "native" {
        return "built-in pi engine — pick provider, API key and the primary / vision / coder models here (recommended)".to_string();
    }
    let label = if id == "pi-host" {
        "pi"
    } else {
        harness_label(id).unwrap_or(id)
    };
    format!("uses this host's {label} configuration — nothing to set up here")
}

const PRIMARY_DESCRIPTION: &str =
    "The primary brain answers every turn first — it is the model the phantom thinks with. The fallback, asked next, only steps in when the primary fails.";

const FALLBACK_DESCRIPTION: &str =
    "Used when the primary errors, hangs, or returns an empty reply. Leave it as (none) if you don't want a safety net — everything still works, there is just nothing to fall back to.";

// ---------------------------------------------------------------------------
// Questions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChoiceOption {
    pub value: String,
    pub label: String,
    pub hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChooseInput {
    pub title: String,
    pub description: Option<String>,
    pub options: Vec<ChoiceOption>,
    pub initial: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchInput {
    pub title: String,
    pub banner: Option<String>,
    pub description: Option<String>,
    pub options: Vec<ChoiceOption>,
    pub initial: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueInput {
    pub title: String,
    pub hint: Option<String>,
    pub masked: bool,
    pub allow_empty: bool,
}

/// The questions the flow needs: the Choose screen, the searchable list and
/// the Ask screen, plus the notice-bar note.
pub trait BrainQuestions {
    fn choose(&mut self, input: ChooseInput) -> Option<String>;
    fn search(&mut self, input: SearchInput) -> Option<String>;
    fn value(&mut self, input: ValueInput) -> Option<String>;
    /// A progress fact, shown in the notice bar. Never a question.
    fn note(&mut self, title: &str, body: &str);
}

// ---------------------------------------------------------------------------
// Deps
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BrainRouting {
    pub provider: Option<String>,
    pub primary_model: Option<String>,
    pub image_model: Option<String>,
    pub coding_model: Option<String>,
    /// `[harnesses.pi.routing].base_url` — the endpoint a bring-your-own-endpoint
    /// provider lives at (issue #694). Only meaningful while `provider` is the
    /// one it was stored for.
    pub base_url: Option<String>,
}

/// Existing values for one named Pi slot (used only for a Pi → Pi chain).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PiInstanceDeps {
    pub routing: BrainRouting,
    pub stored_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderEntryInput {
    pub base_url: String,
    pub models: Option<Vec<String>>,
    pub key_available: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderEntryWrite {
    Ok { path: String, changed: bool },
    Err { error: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClearProviderEntryResult {
    Ok {
        path: Option<String>,
        changed: Option<bool>,
    },
    Err {
        error: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetSecretResult {
    pub ok: bool,
    pub persona: Option<String>,
    pub error: Option<String>,
}

/// The data half of `BrainDeps` — what the flow reads, never calls.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BrainDepsData {
    pub persona: Option<String>,
    /// The chain this persona effectively runs with now.
    pub chain: Vec<String>,
    /// native/pi-host/codex/claude → resolved binary path, or None when not
    /// installed.
    pub availability: BTreeMap<String, Option<String>>,
    /// The EFFECTIVE Pi routing now (provider + the three model slots).
    pub routing: BrainRouting,
    /// The stored Pi API key, when one is readable — drives the "keep it" hint.
    pub stored_key: Option<String>,
    /// Existing values for named Pi slots, keyed by role ("primary"/"fallback").
    pub pi_instances: BTreeMap<String, PiInstanceDeps>,
    /// Where the writes land — shown back so the user knows which file moved.
    pub target_path: String,
    /// Persona scope (vs the global fallback file) — decides the tombstone.
    pub persona_scope: bool,
}

/// The write/IO half of `BrainDeps`. Every method is injected so the flow is
/// testable without a terminal, a vault or a network.
pub trait BrainDeps {
    fn data(&self) -> &BrainDepsData;

    /// The embedded engine's `pi --list-models`, with an optional env override
    /// (`{ [envVar]: key }`).
    fn list_models(&mut self, extra_env: Option<(&str, &str)>) -> Vec<PiModel>;

    /// Cheap provider-side key check, run the moment a key is entered.
    fn probe_provider_key(
        &mut self,
        provider_id: &str,
        key: &str,
        base_url: Option<&str>,
    ) -> KeyProbeResult {
        crate::config::provider_key_probe::probe_provider_key(provider_id, key, base_url)
    }

    /// The provider's OWN model list, asked over HTTP.
    fn fetch_provider_models(
        &mut self,
        provider_id: &str,
        key: &str,
        base_url: Option<&str>,
    ) -> Vec<PiModel> {
        crate::config::provider_model_catalog::fetch_provider_models(provider_id, key, base_url)
    }

    /// Register a bring-your-own-endpoint provider in the native engine's
    /// `models.json` (issue #694).
    fn write_provider_entry(
        &mut self,
        provider_id: &str,
        entry: ProviderEntryInput,
    ) -> ProviderEntryWrite;

    /// Whether a `models.json` writer is wired up at all. The TS flow treats a
    /// missing writer as a hard stop; the Rust trait always has the method, so
    /// an implementer that cannot write says so here.
    fn can_write_provider_entry(&self) -> bool {
        true
    }

    /// Drop a custom provider's entry — the "operator switched away" path.
    fn clear_provider_entry(&mut self, provider_id: &str) -> ClearProviderEntryResult;

    fn set_secret(&mut self, value: &str, instance_id: Option<&str>) -> SetSecretResult;

    fn unset_secret(&mut self, instance_id: Option<&str>);

    fn write_auth(&mut self, provider: &str, value: &str) -> PiAuthWriteResult;

    fn apply_chain(&mut self, chain: &[String]);

    fn apply_routing(&mut self, choices: RoutingChoices, instance_id: Option<&str>);
}

// ---------------------------------------------------------------------------
// The flow
// ---------------------------------------------------------------------------

/// Run the flow. Returns the line to show in the notice bar — every exit,
/// including a cancel, names what happened to the config.
pub fn configure_brain(q: &mut dyn BrainQuestions, deps: &mut dyn BrainDeps) -> String {
    let data = deps.data().clone();
    let offered = offered_brains(&data.availability);
    let initial_of = |id: Option<&str>| -> Option<String> {
        let mapped = brain_menu_id(id)?;
        if offered.iter().any(|o| o == &mapped) {
            Some(mapped)
        } else {
            None
        }
    };

    let primary = match q.choose(ChooseInput {
        title: "Primary brain".to_string(),
        description: Some(PRIMARY_DESCRIPTION.to_string()),
        options: offered
            .iter()
            .map(|id| ChoiceOption {
                value: id.clone(),
                label: harness_label(id).unwrap_or(id.as_str()).to_string(),
                hint: Some(harness_hint(id)),
            })
            .collect(),
        initial: Some(
            initial_of(data.chain.first().map(String::as_str))
                .unwrap_or_else(|| "native".to_string()),
        ),
    }) {
        Some(v) => v,
        None => return "brain unchanged".to_string(),
    };

    let fallback = match q.choose(ChooseInput {
        title: "Fallback brain (optional)".to_string(),
        description: Some(FALLBACK_DESCRIPTION.to_string()),
        options: {
            let mut opts = vec![ChoiceOption {
                value: NONE.to_string(),
                label: "(none)".to_string(),
                hint: Some("no fallback if the primary fails".to_string()),
            }];
            for id in offered
                .iter()
                .filter(|id| **id != primary || *id == "native")
            {
                opts.push(ChoiceOption {
                    value: id.clone(),
                    label: harness_label(id).unwrap_or(id.as_str()).to_string(),
                    hint: Some(harness_hint(id)),
                });
            }
            opts
        },
        initial: Some(
            initial_of(data.chain.get(1).map(String::as_str)).unwrap_or_else(|| NONE.to_string()),
        ),
    }) {
        Some(v) => v,
        None => return "brain unchanged".to_string(),
    };

    let both_native = primary == "native" && fallback == "native";
    if primary == "native" {
        let cancelled = configure_native(
            q,
            deps,
            "primary",
            if both_native {
                Some("pi-primary")
            } else {
                None
            },
        );
        if cancelled {
            return "brain unchanged".to_string();
        }
    }
    if fallback == "native" {
        let cancelled = configure_native(
            q,
            deps,
            "fallback",
            if both_native {
                Some("pi-fallback")
            } else {
                None
            },
        );
        if cancelled {
            return "brain unchanged".to_string();
        }
    }

    let chain: Vec<String> = if both_native {
        vec!["pi-primary".to_string(), "pi-fallback".to_string()]
    } else {
        let mut chain = vec![primary.clone()];
        if fallback != NONE {
            chain.push(fallback.clone());
        }
        chain
    };
    deps.apply_chain(&chain);
    let where_ = format!("saved to {}", data.target_path);
    let persona_part = match data.persona.as_deref() {
        Some(p) if !p.is_empty() => format!(" for '{p}'"),
        _ => String::new(),
    };
    q.note(
        "Brain saved",
        &format!("chain{persona_part}: {}\n{where_}", chain.join(" → ")),
    );
    format!("brain saved: {}", chain.join(" → "))
}

/// Configure the native harness for the slot it occupies (`primary` or
/// `fallback` — the provider screen names which). Returns `true` when the
/// operator cancelled, so the caller can abort the whole flow untouched.
///
/// Idempotency contract: a key is written ONLY when the operator types one.
/// Submitting the key box empty keeps what is stored (when the provider is
/// unchanged — `resolve_pi_api_key_write` decides), so re-running the flow and
/// changing nothing rewrites no secret.
pub fn configure_native(
    q: &mut dyn BrainQuestions,
    deps: &mut dyn BrainDeps,
    role: &str,
    instance_id: Option<&str>,
) -> bool {
    let data = deps.data().clone();
    let current: PiInstanceDeps = if instance_id.is_some() {
        data.pi_instances.get(role).cloned().unwrap_or_default()
    } else {
        PiInstanceDeps {
            routing: data.routing.clone(),
            stored_key: data.stored_key.clone(),
        }
    };

    // The catalogue is fetched once and reused by every slot's list. With no
    // catalogue (no key yet) the lists degrade to free-text rows.
    let mut models = deps.list_models(None);
    if let (Some(stored), Some(provider)) = (
        current.stored_key.as_deref(),
        current.routing.provider.as_deref(),
    ) {
        if models.iter().filter(|m| m.provider == provider).count() == 0 {
            if let Some(env_var) = provider_env_var(provider) {
                let refreshed = deps.list_models(Some((env_var, stored)));
                if !refreshed.is_empty() {
                    models = merge_models(&models, &refreshed);
                }
            }
        }
    }

    let choices = provider_choices(&models);
    let provider = match q.search(SearchInput {
        title: format!("Provider for the {role} brain"),
        banner: None,
        description: Some(
            "Scopes the API key and every model list. Type to search — the catalogue is long."
                .to_string(),
        ),
        options: {
            let mut options = vec![ChoiceOption {
                value: NONE.to_string(),
                label: "(none)".to_string(),
                hint: Some("Pi's default provider (google)".to_string()),
            }];
            for p in &choices {
                let hint = if p.has_models {
                    Some(format!("{} — key already configured", p.id))
                } else if p.label.to_lowercase() != p.id.to_lowercase() {
                    Some(p.id.clone())
                } else {
                    None
                };
                options.push(ChoiceOption {
                    value: p.id.clone(),
                    label: p.label.clone(),
                    hint,
                });
            }
            options
        },
        initial: Some(match current.routing.provider.as_deref() {
            Some(p) if choices.iter().any(|c| c.id == p) => p.to_string(),
            _ => NONE.to_string(),
        }),
    }) {
        Some(v) => v,
        None => return true,
    };

    let provider_opt = if provider.is_empty() {
        None
    } else {
        Some(provider.as_str())
    };

    // BRING-YOUR-OWN-ENDPOINT providers (issue #694). Pi only knows
    // `openai-compatible` / `phantomops` through a `models.json` entry that
    // names their endpoint, so the endpoint comes BEFORE the key (there is
    // nothing to probe without it) and before the model slots (nothing to
    // list).
    let custom = custom_provider_spec(provider_opt);
    if let Some(c) = custom {
        if !deps.can_write_provider_entry() {
            q.note(
                "Custom provider",
                &format!(
                    "this flow cannot register {}: no models.json writer is wired up. Nothing was changed.",
                    c.label
                ),
            );
            return true;
        }
    }

    // The STORED endpoint belongs to the stored provider. Reusing it across a
    // provider switch is how selecting PhantomOps after a self-hosted box ended
    // up announcing (and then persisting) the OLD inference URL — sending the
    // new personal token there (review, Kai).
    let stored_base_url = stored_base_url_for_provider(
        provider_opt,
        current.routing.provider.as_deref(),
        current.routing.base_url.as_deref(),
    );
    let mut base_url: Option<String> = None;
    if let Some(c) = custom {
        if c.needs_base_url {
            match ask_base_url(q, c.id, stored_base_url.as_deref()) {
                Some(u) => base_url = Some(u),
                None => return true,
            }
        } else {
            base_url = resolve_custom_provider_base_url(c.id, stored_base_url.as_deref());
            q.note(
                c.label,
                &format!(
                    "{} runs on {} — the personal token is the only credential it needs.",
                    c.label,
                    base_url.as_deref().unwrap_or("(no endpoint!)")
                ),
            );
        }
    }

    let key_label = if let Some(c) = custom {
        c.key_label.to_string()
    } else if let Some(p) = provider_opt {
        format!("{p} API key")
    } else {
        "Pi API key".to_string()
    };
    // A self-hosted OpenAI-compatible server may be unauthenticated; PhantomOps
    // (and every catalogue provider) cannot run without its credential.
    let keyless = custom_provider_allows_keyless(provider_opt);

    let mut key = q.value(ValueInput {
        title: key_label.clone(),
        hint: Some(if current.stored_key.is_some() {
            "a key is already stored — press Enter to keep it".to_string()
        } else {
            "paste the key; stored in the phantom's vault, never displayed. Empty = keep whatever is stored".to_string()
        }),
        masked: true,
        allow_empty: true,
    });
    if key.is_none() {
        return true;
    }

    // Validate BEFORE anything is written: a rejected key must not cost the
    // user their provider pick or the model slots that follow.
    loop {
        let key_write = resolve_pi_api_key_write(
            key.as_deref(),
            provider_opt,
            current.routing.provider.as_deref(),
        );
        let candidate = match &key_write {
            PiApiKeyWrite::Set(v) => Some(v.clone()),
            PiApiKeyWrite::Keep => current.stored_key.clone(),
            PiApiKeyWrite::Clear => None,
        };
        // A keyless endpoint is still CHECKABLE — an empty Authorization is
        // exactly the configuration a self-hosted server gets.
        let probe_keyless = candidate.is_none() && keyless;
        if candidate.is_none() && !probe_keyless {
            break;
        }
        let result = deps.probe_provider_key(
            provider_opt.unwrap_or("google"),
            candidate.as_deref().unwrap_or(""),
            base_url.as_deref(),
        );
        if result.status == KeyProbeStatus::Invalid {
            if probe_keyless {
                q.note(
                    &key_label,
                    &format!(
                        "the endpoint at {} rejected an unauthenticated request ({}). Paste its API key (esc goes back).",
                        base_url.as_deref().unwrap_or(""),
                        result.detail
                    ),
                );
                key = q.value(ValueInput {
                    title: key_label.clone(),
                    hint: Some(
                        "this endpoint requires a key — paste it, or esc to go back".to_string(),
                    ),
                    masked: true,
                    allow_empty: true,
                });
                if key.is_none() {
                    return true;
                }
                continue;
            }
            q.note(
                &key_label,
                &format!(
                    "REJECTED by the provider: {}\nNothing was saved. Enter the key again, or press esc to go back.",
                    result.detail
                ),
            );
            key = q.value(ValueInput {
                title: key_label.clone(),
                hint: Some(
                    "the previous key was rejected — paste a valid one (esc goes back)".to_string(),
                ),
                masked: true,
                allow_empty: true,
            });
            if key.is_none() {
                return true;
            }
            continue;
        }
        if result.status == KeyProbeStatus::Unverified {
            q.note(
                &key_label,
                &format!(
                    "couldn't verify against the provider ({}) — continuing; the live test at the end still catches a bad key",
                    result.detail
                ),
            );
        }
        break;
    }

    // GATE (2026-09-13 Atlas): a native slot with NO resolvable key cannot run —
    // the embedded engine never reads the host ~/.pi and its own store is
    // empty. So "no key" is refused here instead of being saved as a broken
    // brain: the loop re-asks until a key resolves (typed now, or already
    // stored) or the operator aborts. The re-ask is BOUNDED: a prompt source
    // that keeps answering blank must abort cleanly, never spin forever.
    let mut attempt: u32 = 1;
    loop {
        let gate_write = resolve_pi_api_key_write(
            key.as_deref(),
            provider_opt,
            current.routing.provider.as_deref(),
        );
        let gate_candidate = match &gate_write {
            PiApiKeyWrite::Set(v) => Some(v.clone()),
            PiApiKeyWrite::Keep => current.stored_key.clone(),
            PiApiKeyWrite::Clear => None,
        };
        if provider_opt.is_none() || gate_candidate.is_some() || keyless {
            break;
        }
        if attempt > MAX_NATIVE_KEY_ATTEMPTS {
            q.note(
                "API key required",
                &format!(
                    "no {key_label} after {MAX_NATIVE_KEY_ATTEMPTS} attempts — nothing was changed. Re-run Configure → Brain with the key to hand."
                ),
            );
            return true;
        }
        q.note(
            "API key required",
            &format!(
                "the {role} brain cannot run without a key: native never reads the host's own pi configuration. Paste the {key_label} (esc aborts without changing anything)."
            ),
        );
        key = q.value(ValueInput {
            title: key_label.clone(),
            hint: Some("paste the key to continue (esc aborts the whole flow)".to_string()),
            masked: true,
            allow_empty: false,
        });
        if key.is_none() {
            return true;
        }
        attempt += 1;
    }

    let key_write = resolve_pi_api_key_write(
        key.as_deref(),
        provider_opt,
        current.routing.provider.as_deref(),
    );
    match &key_write {
        PiApiKeyWrite::Set(value) => {
            let stored = deps.set_secret(value, instance_id);
            if !stored.ok {
                // A failed save means NO key exists after this flow — refuse
                // rather than save a brain that cannot authenticate.
                q.note(
                    "API key required",
                    &format!(
                        "could not save {key_label} to the {} vault: {}\nNothing was changed — re-run Configure → Brain to retry.",
                        stored.persona.as_deref().unwrap_or("persona"),
                        stored.error.as_deref().unwrap_or("")
                    ),
                );
                return true;
            }
            q.note(
                "Pi API key",
                &format!(
                    "saved to the {} vault",
                    stored.persona.as_deref().unwrap_or("persona")
                ),
            );
            // Key the NATIVE engine's own auth store too (the isolated agent
            // dir the deps wire up — never the host's ~/.pi), so
            // `--list-models` sees the provider. Failure degrades to an
            // env-injected refresh, never a dead end.
            let mut refreshed: Vec<PiModel> = Vec::new();
            if let Some(p) = provider_opt {
                let auth_write = deps.write_auth(p, value);
                if auth_write.ok && auth_write.skipped.is_none() {
                    q.note(
                        "Pi API key",
                        &format!("also keyed Pi's own store ({})", auth_write.path.display()),
                    );
                } else if !auth_write.ok {
                    q.note(
                        "Pi API key",
                        &format!(
                            "couldn't write Pi's auth store: {} — falling back to an env-injected model refresh",
                            auth_write.reason.as_deref().unwrap_or("")
                        ),
                    );
                }
                if auth_write.ok {
                    refreshed = deps.list_models(None);
                }
            }
            if refreshed.is_empty() {
                if let Some(p) = provider_opt {
                    if let Some(env_var) = provider_env_var(p) {
                        refreshed = deps.list_models(Some((env_var, value.as_str())));
                    }
                }
            }
            if !refreshed.is_empty() {
                models = merge_models(&models, &refreshed);
            }
        }
        PiApiKeyWrite::Keep => {
            let effective_key = current.stored_key.clone();
            if let (Some(p), Some(eff)) = (provider_opt, effective_key.as_deref()) {
                let auth_write = deps.write_auth(p, eff);
                let mut refreshed: Vec<PiModel> = Vec::new();
                if auth_write.ok {
                    refreshed = deps.list_models(None);
                }
                if refreshed.is_empty() && models.iter().filter(|m| m.provider == p).count() == 0 {
                    if let Some(env_var) = provider_env_var(p) {
                        refreshed = deps.list_models(Some((env_var, eff)));
                    }
                }
                if !refreshed.is_empty() {
                    models = merge_models(&models, &refreshed);
                }
            }
        }
        PiApiKeyWrite::Clear => {
            // Provider switched and nothing typed: the old key points at the
            // wrong provider now. Clear it rather than fire it at the new
            // `--provider`.
            deps.unset_secret(instance_id);
            q.note(
                "Pi API key",
                "provider changed and no new key entered — cleared the stale key so Pi falls back to its own local store",
            );
        }
    }

    // REGISTER the endpoint before the pickers (issue #694). Pi knows this
    // provider only through `models.json`, so the entry has to exist before
    // `--list-models` (and the pickers) can see it.
    let effective_key: Option<String> = match &key_write {
        PiApiKeyWrite::Set(v) => Some(v.clone()),
        PiApiKeyWrite::Keep => current.stored_key.clone(),
        PiApiKeyWrite::Clear => None,
    };
    if let (Some(c), Some(base)) = (custom, base_url.as_deref()) {
        let mut seeded: Vec<PiModel> = Vec::new();
        if let Some(p) = provider_opt {
            seeded =
                deps.fetch_provider_models(p, effective_key.as_deref().unwrap_or(""), Some(base));
        }
        let write = deps.write_provider_entry(
            c.id,
            ProviderEntryInput {
                base_url: base.to_string(),
                models: Some(seeded.iter().map(|m| m.model.clone()).collect()),
                key_available: Some(effective_key.is_some()),
            },
        );
        match write {
            ProviderEntryWrite::Err { error } => {
                // Without the entry the provider does not exist for pi, so
                // saving a brain on it would be saving a brain that cannot run.
                q.note(
                    "Custom provider",
                    &format!(
                        "couldn't write the provider entry ({error}) — nothing was changed. Fix the agent directory and retry."
                    ),
                );
                return true;
            }
            ProviderEntryWrite::Ok { path, changed } => {
                if changed {
                    q.note(
                        "Custom provider",
                        &format!("registered {} at {base} ({path})", provider),
                    );
                }
            }
        }
        if !seeded.is_empty() {
            models = merge_models(&models, &seeded);
        }
        // A fresh listing now sees the provider, so the pickers fill from it.
        if provider_opt.is_some() {
            let refreshed = deps.list_models(None);
            if !refreshed.is_empty() {
                models = merge_models(&models, &refreshed);
            }
        }
    } else {
        // Switching to a normal provider must DROP the endpoint entries: a
        // leftover one keeps the provider (and its stale models) selectable in
        // `pi --list-models`, i.e. a brain the operator thinks they moved away
        // from.
        for spec in CUSTOM_PROVIDERS {
            let cleared = deps.clear_provider_entry(spec.id);
            if let ClearProviderEntryResult::Err { error } = cleared {
                q.note("Custom provider", &error);
            }
        }
    }

    // Issue #696: PhantomOps gets NO model selector. `phantomops/auto` runs the
    // full phantom server-side and is the reason the provider exists. All
    // three slots resolve to `auto` silently.
    if uses_auto_routing(provider_opt) {
        deps.apply_routing(
            RoutingChoices {
                provider: provider_opt.map(|s| s.to_string()),
                base_url: base_url.clone(),
                primary_model: PHANTOOPS_AUTO_MODEL.to_string(),
                image_model: Some(PHANTOOPS_AUTO_MODEL.to_string()),
                coding_model: Some(PHANTOOPS_AUTO_MODEL.to_string()),
            },
            instance_id,
        );
        // Keep the entry in step with the picks (same rule as the picker
        // path): unioned, never shrunk — buildProviderEntry puts the provider
        // default first, so `auto` is always resolvable at spawn.
        if let Some(base) = base_url.as_deref() {
            let write = deps.write_provider_entry(
                PHANTOOPS_PROVIDER,
                ProviderEntryInput {
                    base_url: base.to_string(),
                    models: Some(vec![PHANTOOPS_AUTO_MODEL.to_string()]),
                    key_available: Some(effective_key.is_some()),
                },
            );
            if let ProviderEntryWrite::Err { error } = write {
                q.note("Custom provider", &error);
            }
        }
        let mut lines = vec![format!("provider: {provider}")];
        if let Some(base) = base_url.as_deref() {
            lines.push(format!("endpoint: {base}"));
        }
        lines.push(format!("primary: {PHANTOOPS_AUTO_MODEL}"));
        lines.push(format!("vision:  {PHANTOOPS_AUTO_MODEL}"));
        lines.push(format!("coder:   {PHANTOOPS_AUTO_MODEL}"));
        lines.push(String::new());
        lines.push(format!("saved to {}", data.target_path));
        q.note("Model routing saved", &lines.join("\n"));
        return false;
    }

    // LAST RESORT before the pickers: if Pi still lists nothing for this
    // provider, ask the provider itself.
    let mut scoped = models_for_provider(provider_opt, &models);
    if scoped.is_empty() {
        if let Some(p) = provider_opt {
            let live = deps.fetch_provider_models(
                p,
                effective_key.as_deref().unwrap_or(""),
                base_url.as_deref(),
            );
            if !live.is_empty() {
                models = merge_models(&models, &live);
                scoped = models_for_provider(Some(p), &models);
                q.note(
                    "Model catalogue",
                    &format!(
                        "Pi listed no models for {p}; fetched {} from the provider's own API.",
                        live.len()
                    ),
                );
            }
        }
    }

    // Slot 1 — PRIMARY. "(none)" leaves Pi on its own default model.
    let primary_model = match pick_model_slot(
        q,
        "primary",
        "the model that answers every turn",
        &scoped,
        current.routing.primary_model.as_deref(),
        true,
    ) {
        Some(m) => m,
        None => return true,
    };

    // Slot 2 — VISION. When the primary sees images itself there is nothing to
    // pick: the primary IS the vision model.
    let multimodal = primary_is_multimodal(&scoped, &primary_model);
    let image_model: Option<String>;
    if multimodal {
        image_model = Some(primary_model.clone());
        q.note(
            "Vision model",
            "the primary model sees images itself — no separate vision model needed",
        );
    } else {
        let vision_models: Vec<PiModel> = scoped
            .iter()
            .filter(|m| m.supports_images)
            .cloned()
            .collect();
        let vision_pick = match pick_model_slot(
            q,
            "vision",
            "the delegate that looks at images when the primary can't",
            &vision_models,
            current.routing.image_model.as_deref(),
            true,
        ) {
            Some(v) => v,
            None => return true,
        };
        image_model = if vision_pick.is_empty() {
            None
        } else {
            Some(vision_pick)
        };
    }

    // Slot 3 — CODER. Defaults to the primary: an explicit pick is optional,
    // a coding-brain swap is not mandatory.
    let coder_initial: Option<String> = current
        .routing
        .coding_model
        .clone()
        .or_else(|| Some(primary_model.clone()))
        .filter(|s| !s.is_empty());
    let coding_pick = match pick_model_slot(
        q,
        "coder",
        "swapped in for coding turns (defaults to the primary model)",
        &scoped,
        coder_initial.as_deref(),
        true,
    ) {
        Some(c) => c,
        None => return true,
    };

    deps.apply_routing(
        RoutingChoices {
            provider: provider_opt.map(|s| s.to_string()),
            // Endpoint for a bring-your-own-endpoint provider;
            // `compute_routing_writes` keeps it only for those and CLEARS it
            // for a catalogue provider.
            base_url: base_url.clone(),
            primary_model: primary_model.clone(),
            image_model: image_model.clone(),
            coding_model: if coding_pick.is_empty() {
                None
            } else {
                Some(coding_pick.clone())
            },
        },
        instance_id,
    );
    // Keep the entry in step with the PICKS: pi lists a custom provider's
    // models FROM that entry, so a model selected here and missing there is
    // selectable in the wizard and unresolvable at spawn.
    if let (Some(c), Some(base), Some(_)) = (custom, base_url.as_deref(), provider_opt) {
        let picked: Vec<String> = [
            Some(primary_model.as_str()),
            image_model.as_deref(),
            Some(coding_pick.as_str()),
        ]
        .into_iter()
        .flatten()
        .filter(|m| !m.is_empty())
        .map(|m| m.to_string())
        .collect();
        let write = deps.write_provider_entry(
            c.id,
            ProviderEntryInput {
                base_url: base.to_string(),
                models: Some(picked),
                key_available: Some(effective_key.is_some()),
            },
        );
        if let ProviderEntryWrite::Err { error } = write {
            q.note("Custom provider", &error);
        }
    }
    let mut lines = vec![format!(
        "provider: {}",
        if provider.is_empty() {
            "(none — Pi's default)"
        } else {
            provider.as_str()
        }
    )];
    if let Some(base) = base_url.as_deref() {
        lines.push(format!("endpoint: {base}"));
    }
    lines.push(format!("primary: {primary_model}"));
    lines.push(format!(
        "vision:  {}",
        image_model
            .as_deref()
            .unwrap_or("(none — primary is multimodal)")
    ));
    lines.push(format!(
        "coder:   {}",
        if coding_pick.is_empty() {
            "(none)"
        } else {
            coding_pick.as_str()
        }
    ));
    lines.push(String::new());
    lines.push(format!("saved to {}", data.target_path));
    q.note("Model routing saved", &lines.join("\n"));
    false
}

/// Ask for a bring-your-own-endpoint provider's base URL (issue #694).
///
/// Returns `None` on a real cancel, and after `MAX_NATIVE_KEY_ATTEMPTS`
/// invalid answers — a prompt source that keeps answering garbage must abort
/// cleanly rather than spin.
fn ask_base_url(
    q: &mut dyn BrainQuestions,
    provider_id: &str,
    current: Option<&str>,
) -> Option<String> {
    let spec = custom_provider_spec(Some(provider_id));
    let initial = current
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty())
        .or_else(|| spec.and_then(|s| s.default_base_url.map(|b| b.to_string())))
        .unwrap_or_default();
    let mut attempt: u32 = 1;
    loop {
        let answer = q.value(ValueInput {
            title: format!(
                "{} base URL",
                spec.map(|s| s.label).unwrap_or(provider_id)
            ),
            hint: Some(
                "the root its /chat/completions and /models live under — e.g. http://localhost:11434/v1"
                    .to_string(),
            ),
            masked: false,
            allow_empty: true,
        });
        let answer = answer?;
        let trimmed = answer.trim();
        let raw = if trimmed.is_empty() {
            initial.clone()
        } else {
            trimmed.to_string()
        };
        match normalize_base_url(Some(&raw)) {
            Ok(value) => {
                // Prompt-copy only (review, Lena): a keyed request to a
                // plain-http, non-loopback host sends the token unencrypted.
                if let Some(warn) = plaintext_key_warning(&value) {
                    q.note("Base URL", &warn);
                }
                return Some(value);
            }
            Err(error) => {
                q.note("Base URL", &format!("{error}. Nothing was saved."));
                if attempt >= MAX_NATIVE_KEY_ATTEMPTS {
                    q.note(
                        "Base URL",
                        &format!(
                            "no usable endpoint after {MAX_NATIVE_KEY_ATTEMPTS} attempts — nothing was changed."
                        ),
                    );
                    return None;
                }
            }
        }
        attempt += 1;
    }
}

/// One model slot as a searchable screen. The banner names the slot so a
/// three-question sequence can never blur together; empty catalogue ⇒ the
/// search screen's free-text row carries the entry by hand.
///
/// `None` = cancelled (the TS `CANCELLED` symbol); `Some("")` = the `(none)`
/// option.
fn pick_model_slot(
    q: &mut dyn BrainQuestions,
    slot: &str,
    what: &str,
    models: &[PiModel],
    initial: Option<&str>,
    allow_none: bool,
) -> Option<String> {
    let slot_label = match slot {
        "primary" => "PRIMARY",
        "vision" => "VISION",
        "coder" => "CODER",
        _ => "",
    };
    let banner = format!("Selecting the {slot_label} model — {what}");
    if models.is_empty() {
        let mut options = Vec::new();
        if allow_none {
            options.push(ChoiceOption {
                value: NONE.to_string(),
                label: "(none)".to_string(),
                hint: Some("no override".to_string()),
            });
        }
        return q.search(SearchInput {
            title: "Pi model".to_string(),
            banner: Some(banner),
            description: Some(
                "No model catalogue available (no key for this provider yet). Type the model id as `pi --list-models` would print it, e.g. gpt-5.2."
                    .to_string(),
            ),
            options,
            initial: initial.map(|s| s.to_string()),
        });
    }
    let mut options = Vec::new();
    if allow_none {
        options.push(ChoiceOption {
            value: NONE.to_string(),
            label: "(none)".to_string(),
            hint: Some("no override".to_string()),
        });
    }
    for m in models {
        options.push(ChoiceOption {
            value: m.model.clone(),
            label: format!("{}/{}", m.provider, m.model),
            hint: if m.supports_images {
                Some("vision".to_string())
            } else {
                None
            },
        });
    }
    q.search(SearchInput {
        title: "Pi model".to_string(),
        banner: Some(banner),
        description: None,
        options,
        initial: initial.map(|s| s.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    const MODELS: [(&str, &str, bool); 3] = [
        ("openrouter", "gpt-5.2", false),
        ("openrouter", "gpt-5.2-vision", true),
        ("google", "gemini-3-pro", true),
    ];

    fn models() -> Vec<PiModel> {
        MODELS
            .iter()
            .map(|(p, m, images)| PiModel {
                provider: p.to_string(),
                model: m.to_string(),
                supports_images: *images,
            })
            .collect()
    }

    fn custom_models() -> Vec<PiModel> {
        vec![
            PiModel {
                provider: "openai-compatible".to_string(),
                model: "llama3.1".to_string(),
                supports_images: false,
            },
            PiModel {
                provider: "phantomops".to_string(),
                model: "phantomops/auto".to_string(),
                supports_images: false,
            },
        ]
    }

    fn availability(pairs: &[(&str, Option<&str>)]) -> BTreeMap<String, Option<String>> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.map(|s| s.to_string())))
            .collect()
    }

    fn default_availability() -> BTreeMap<String, Option<String>> {
        availability(&[
            ("native", Some("/usr/bin/phantombot")),
            ("pi-host", Some("/usr/bin/pi")),
            ("codex", Some("/usr/bin/codex")),
            ("claude", None),
        ])
    }

    /// The TS harness's `"CURRENT"` answer: take the screen's `initial`.
    fn resolve_answer(answer: Option<String>, initial: Option<&str>) -> Option<String> {
        match answer {
            Some(a) if a == "CURRENT" => Some(initial.unwrap_or("").to_string()),
            other => other,
        }
    }

    struct TestQuestions {
        chooses: Vec<ChooseInput>,
        searches: Vec<SearchInput>,
        values: Vec<ValueInput>,
        notes: Vec<(String, String)>,
        choose_answers: VecDeque<Option<String>>,
        search_answers: VecDeque<Option<String>>,
        value_answers: VecDeque<Option<String>>,
    }

    impl TestQuestions {
        fn new() -> Self {
            TestQuestions {
                chooses: Vec::new(),
                searches: Vec::new(),
                values: Vec::new(),
                notes: Vec::new(),
                choose_answers: VecDeque::new(),
                search_answers: VecDeque::new(),
                value_answers: VecDeque::new(),
            }
        }

        fn with_choose(&mut self, answers: &[Option<&str>]) -> &mut Self {
            self.choose_answers = answers.iter().map(|a| a.map(|s| s.to_string())).collect();
            self
        }

        fn with_search(&mut self, answers: &[Option<&str>]) -> &mut Self {
            self.search_answers = answers.iter().map(|a| a.map(|s| s.to_string())).collect();
            self
        }

        fn with_value(&mut self, answers: &[Option<&str>]) -> &mut Self {
            self.value_answers = answers.iter().map(|a| a.map(|s| s.to_string())).collect();
            self
        }
    }

    impl BrainQuestions for TestQuestions {
        fn choose(&mut self, input: ChooseInput) -> Option<String> {
            let answer = self.choose_answers.pop_front().flatten();
            let initial = input.initial.clone();
            self.chooses.push(input);
            resolve_answer(answer, initial.as_deref())
        }

        fn search(&mut self, input: SearchInput) -> Option<String> {
            let answer = self.search_answers.pop_front().flatten();
            let initial = input.initial.clone();
            self.searches.push(input);
            resolve_answer(answer, initial.as_deref())
        }

        fn value(&mut self, input: ValueInput) -> Option<String> {
            let answer = self.value_answers.pop_front().flatten();
            self.values.push(input);
            resolve_answer(answer, Some(""))
        }

        fn note(&mut self, title: &str, body: &str) {
            self.notes.push((title.to_string(), body.to_string()));
        }
    }

    type ListModelsFn = Box<dyn FnMut(Option<(&str, &str)>) -> Vec<PiModel>>;
    type ProbeFn = Box<dyn FnMut(&str, &str) -> KeyProbeResult>;
    type FetchFn = Box<dyn FnMut(&str, &str) -> Vec<PiModel>>;

    struct TestDeps {
        data: BrainDepsData,
        models: Vec<PiModel>,
        list_calls: usize,
        list_models_fn: Option<ListModelsFn>,
        probe: ProbeFn,
        probe_calls: Vec<(String, String)>,
        fetch: FetchFn,
        fetch_calls: Vec<(String, String)>,
        write_entry_result: Option<ProviderEntryWrite>,
        clear_entry_result: Option<ClearProviderEntryResult>,
        can_write: bool,
        chains: Vec<Vec<String>>,
        routings: Vec<(RoutingChoices, Option<String>)>,
        secrets: Vec<String>,
        auth_writes: Vec<(String, String)>,
        entries: Vec<(String, ProviderEntryInput)>,
        cleared: Vec<String>,
    }

    impl TestDeps {
        fn new() -> Self {
            TestDeps {
                data: BrainDepsData {
                    persona: Some("robbie".to_string()),
                    chain: Vec::new(),
                    availability: default_availability(),
                    routing: BrainRouting::default(),
                    stored_key: None,
                    pi_instances: BTreeMap::new(),
                    target_path: "/tmp/personas/robbie/config.toml".to_string(),
                    persona_scope: true,
                },
                models: models(),
                list_calls: 0,
                list_models_fn: None,
                probe: Box::new(|_, _| KeyProbeResult {
                    status: KeyProbeStatus::Verified,
                    detail: String::new(),
                }),
                probe_calls: Vec::new(),
                fetch: Box::new(|_, _| Vec::new()),
                fetch_calls: Vec::new(),
                write_entry_result: None,
                clear_entry_result: None,
                can_write: true,
                chains: Vec::new(),
                routings: Vec::new(),
                secrets: Vec::new(),
                auth_writes: Vec::new(),
                entries: Vec::new(),
                cleared: Vec::new(),
            }
        }
    }

    impl BrainDeps for TestDeps {
        fn data(&self) -> &BrainDepsData {
            &self.data
        }

        fn list_models(&mut self, extra_env: Option<(&str, &str)>) -> Vec<PiModel> {
            self.list_calls += 1;
            if let Some(f) = &mut self.list_models_fn {
                return f(extra_env);
            }
            self.models.clone()
        }

        fn probe_provider_key(
            &mut self,
            provider_id: &str,
            key: &str,
            _base_url: Option<&str>,
        ) -> KeyProbeResult {
            self.probe_calls
                .push((provider_id.to_string(), key.to_string()));
            (self.probe)(provider_id, key)
        }

        fn fetch_provider_models(
            &mut self,
            provider_id: &str,
            key: &str,
            _base_url: Option<&str>,
        ) -> Vec<PiModel> {
            self.fetch_calls
                .push((provider_id.to_string(), key.to_string()));
            (self.fetch)(provider_id, key)
        }

        fn write_provider_entry(
            &mut self,
            provider_id: &str,
            entry: ProviderEntryInput,
        ) -> ProviderEntryWrite {
            self.entries.push((provider_id.to_string(), entry));
            match &self.write_entry_result {
                Some(ProviderEntryWrite::Err { error }) => ProviderEntryWrite::Err {
                    error: error.clone(),
                },
                _ => ProviderEntryWrite::Ok {
                    path: "/tmp/.pi/agent/models.json".to_string(),
                    changed: true,
                },
            }
        }

        fn can_write_provider_entry(&self) -> bool {
            self.can_write
        }

        fn clear_provider_entry(&mut self, provider_id: &str) -> ClearProviderEntryResult {
            self.cleared.push(provider_id.to_string());
            match &self.clear_entry_result {
                Some(ClearProviderEntryResult::Err { error }) => ClearProviderEntryResult::Err {
                    error: error.clone(),
                },
                _ => ClearProviderEntryResult::Ok {
                    path: Some("/tmp/.pi/agent/models.json".to_string()),
                    changed: Some(false),
                },
            }
        }

        fn set_secret(&mut self, value: &str, _instance_id: Option<&str>) -> SetSecretResult {
            self.secrets.push(value.to_string());
            SetSecretResult {
                ok: true,
                persona: Some("robbie".to_string()),
                error: None,
            }
        }

        fn unset_secret(&mut self, _instance_id: Option<&str>) {
            self.secrets.push("CLEARED".to_string());
        }

        fn write_auth(&mut self, provider: &str, value: &str) -> PiAuthWriteResult {
            self.auth_writes
                .push((provider.to_string(), value.to_string()));
            PiAuthWriteResult {
                ok: true,
                path: std::path::PathBuf::from("/tmp/.pi/agent/auth.json"),
                skipped: None,
                reason: None,
            }
        }

        fn apply_chain(&mut self, chain: &[String]) {
            self.chains.push(chain.to_vec());
        }

        fn apply_routing(&mut self, choices: RoutingChoices, instance_id: Option<&str>) {
            self.routings
                .push((choices, instance_id.map(|s| s.to_string())));
        }
    }

    #[test]
    fn offered_brains_always_lists_native_first() {
        assert_eq!(offered_brains(&BTreeMap::new()), vec!["native"]);
        let none = availability(&[("pi-host", None), ("codex", None), ("claude", None)]);
        assert_eq!(offered_brains(&none), vec!["native"]);
    }

    #[test]
    fn offered_brains_lists_host_harnesses_only_when_resolved() {
        let map = availability(&[
            ("pi-host", Some("/usr/bin/pi")),
            ("claude", None),
            ("codex", Some("/bin/codex")),
        ]);
        assert_eq!(offered_brains(&map), vec!["native", "pi-host", "codex"]);
    }

    #[test]
    fn codex_primary_and_no_fallback_is_chain_only() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("codex"), Some("CURRENT")]);
        let mut deps = TestDeps::new();
        let notice = configure_brain(&mut q, &mut deps);
        assert_eq!(notice, "brain saved: codex");
        assert_eq!(deps.chains, vec![vec!["codex".to_string()]]);
        assert!(deps.routings.is_empty());
        assert!(deps.secrets.is_empty());
        assert!(q.searches.is_empty());
    }

    #[test]
    fn pi_host_primary_is_chain_only() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("pi-host"), Some("CURRENT")]);
        let mut deps = TestDeps::new();
        let notice = configure_brain(&mut q, &mut deps);
        assert_eq!(notice, "brain saved: pi-host");
        assert_eq!(deps.chains, vec![vec!["pi-host".to_string()]]);
        assert!(deps.routings.is_empty());
        assert!(deps.secrets.is_empty());
        assert!(deps.auth_writes.is_empty());
        assert!(q.searches.is_empty());
    }

    #[test]
    fn labels_native_configures_here_host_harnesses_say_host_owns_it() {
        let mut q = TestQuestions::new();
        q.with_choose(&[None]);
        let mut deps = TestDeps::new();
        deps.data.availability = availability(&[
            ("native", Some("/usr/bin/phantombot")),
            ("pi-host", Some("/usr/bin/pi")),
            ("codex", Some("/usr/bin/codex")),
            ("claude", Some("/usr/bin/claude")),
        ]);
        configure_brain(&mut q, &mut deps);
        let options = &q.chooses[0].options;
        let values: Vec<&str> = options.iter().map(|o| o.value.as_str()).collect();
        assert_eq!(values, vec!["native", "pi-host", "codex", "claude"]);
        let by = |v: &str| options.iter().find(|o| o.value == v).unwrap();
        assert!(by("native")
            .label
            .contains("Configure Provider and Model Swap Settings"));
        assert_eq!(by("pi-host").label, "Pi — Use Host Configuration");
        assert!(by("pi-host")
            .hint
            .as_deref()
            .unwrap()
            .contains("uses this host's pi configuration"));
        assert!(by("codex")
            .hint
            .as_deref()
            .unwrap()
            .contains("uses this host's Codex configuration"));
        assert!(by("claude")
            .hint
            .as_deref()
            .unwrap()
            .contains("uses this host's Claude configuration"));
    }

    #[test]
    fn uninstalled_host_harness_is_not_offered_and_stale_chain_entry_not_preselected() {
        let mut q = TestQuestions::new();
        q.with_choose(&[None]);
        let mut deps = TestDeps::new();
        deps.data.chain = vec!["claude".to_string()];
        deps.data.availability = availability(&[
            ("native", Some("/usr/bin/phantombot")),
            ("pi-host", None),
            ("codex", None),
            ("claude", None),
        ]);
        configure_brain(&mut q, &mut deps);
        let first = &q.chooses[0];
        let values: Vec<&str> = first.options.iter().map(|o| o.value.as_str()).collect();
        assert_eq!(values, vec!["native"]);
        assert_eq!(first.initial.as_deref(), Some("native"));
    }

    #[test]
    fn native_native_chain_preselects_native_for_both_slots() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("CURRENT"), None]);
        let mut deps = TestDeps::new();
        deps.data.chain = vec!["pi-primary".to_string(), "pi-fallback".to_string()];
        configure_brain(&mut q, &mut deps);
        let initials: Vec<Option<&str>> = q.chooses.iter().map(|c| c.initial.as_deref()).collect();
        assert_eq!(initials, vec![Some("native"), Some("native")]);
    }

    #[test]
    fn esc_at_the_fallback_leaves_the_config_untouched() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), None]);
        let mut deps = TestDeps::new();
        let notice = configure_brain(&mut q, &mut deps);
        assert_eq!(notice, "brain unchanged");
        assert!(deps.chains.is_empty());
        assert!(deps.routings.is_empty());
    }

    #[test]
    fn native_never_asks_configure_vs_host() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("CURRENT")]);
        q.with_search(&[
            Some("openrouter"),
            Some("gpt-5.2"),
            Some("gpt-5.2-vision"),
            Some("gpt-5.2"),
        ]);
        q.with_value(&[Some("sk-new")]);
        let mut deps = TestDeps::new();
        configure_brain(&mut q, &mut deps);
        let titles: Vec<&str> = q.chooses.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(titles, vec!["Primary brain", "Fallback brain (optional)"]);
        assert!(q.searches[0].title.to_lowercase().contains("provider"));
    }

    #[test]
    fn pi_lists_no_models_so_picker_is_filled_from_the_providers_own_api() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("CURRENT")]);
        q.with_search(&[
            Some("openrouter"),
            Some("anthropic/claude-sonnet-4.6"),
            Some(""),
        ]);
        q.with_value(&[Some("sk-or-new")]);
        let mut deps = TestDeps::new();
        deps.models = Vec::new();
        deps.fetch = Box::new(|_, _| {
            vec![
                PiModel {
                    provider: "openrouter".to_string(),
                    model: "anthropic/claude-sonnet-4.6".to_string(),
                    supports_images: true,
                },
                PiModel {
                    provider: "openrouter".to_string(),
                    model: "deepseek/deepseek-v4-pro".to_string(),
                    supports_images: false,
                },
            ]
        });
        let notice = configure_brain(&mut q, &mut deps);
        assert_eq!(notice, "brain saved: native");
        assert_eq!(
            deps.fetch_calls,
            vec![("openrouter".to_string(), "sk-or-new".to_string())]
        );
        let primary = q
            .searches
            .iter()
            .find(|s| s.banner.as_deref().unwrap_or("").contains("PRIMARY"))
            .unwrap();
        let values: Vec<&str> = primary.options.iter().map(|o| o.value.as_str()).collect();
        assert_eq!(
            values,
            vec![
                "",
                "anthropic/claude-sonnet-4.6",
                "deepseek/deepseek-v4-pro"
            ]
        );
        let choices = &deps.routings[0].0;
        assert_eq!(choices.provider.as_deref(), Some("openrouter"));
        assert_eq!(choices.primary_model, "anthropic/claude-sonnet-4.6");
        assert_eq!(
            choices.image_model.as_deref(),
            Some("anthropic/claude-sonnet-4.6")
        );
        assert_eq!(choices.coding_model, None);
    }

    #[test]
    fn live_catalogue_is_not_consulted_when_pi_already_listed_the_provider() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("CURRENT")]);
        q.with_search(&[
            Some("openrouter"),
            Some("gpt-5.2"),
            Some("gpt-5.2-vision"),
            Some("gpt-5.2"),
        ]);
        q.with_value(&[Some("")]);
        let mut deps = TestDeps::new();
        deps.data.stored_key = Some("sk-existing".to_string());
        deps.data.routing.provider = Some("openrouter".to_string());
        configure_brain(&mut q, &mut deps);
        assert_eq!(deps.fetch_calls.len(), 0);
    }

    #[test]
    fn key_kept_when_blank_and_provider_unchanged() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("CURRENT")]);
        q.with_search(&[
            Some("openrouter"),
            Some("gpt-5.2"),
            Some("gpt-5.2-vision"),
            Some("gpt-5.2"),
        ]);
        q.with_value(&[Some("")]);
        let mut deps = TestDeps::new();
        deps.data.stored_key = Some("sk-existing".to_string());
        deps.data.routing.provider = Some("openrouter".to_string());
        let notice = configure_brain(&mut q, &mut deps);
        assert_eq!(notice, "brain saved: native");
        assert!(deps.secrets.is_empty());
        assert_eq!(deps.routings.len(), 1);
        let (choices, instance) = &deps.routings[0];
        assert_eq!(choices.provider.as_deref(), Some("openrouter"));
        assert_eq!(choices.primary_model, "gpt-5.2");
        assert_eq!(choices.image_model.as_deref(), Some("gpt-5.2-vision"));
        assert_eq!(choices.coding_model.as_deref(), Some("gpt-5.2"));
        assert_eq!(*instance, None);
    }

    #[test]
    fn provider_switch_with_blank_key_reasks_instead_of_clearing() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("CURRENT")]);
        q.with_search(&[Some("google"), Some("gemini-3-pro"), Some("gemini-3-pro")]);
        q.with_value(&[Some(""), Some("sk-google")]);
        let mut deps = TestDeps::new();
        deps.data.stored_key = Some("sk-old".to_string());
        deps.data.routing.provider = Some("openrouter".to_string());
        configure_brain(&mut q, &mut deps);
        assert_eq!(deps.secrets, vec!["sk-google".to_string()]);
        assert!(!deps.secrets.contains(&"CLEARED".to_string()));
    }

    #[test]
    fn key_gate_is_bounded_endless_blank_answers_abort() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("CURRENT")]);
        q.with_search(&[Some("google"), Some("gemini-3-pro"), Some("gemini-3-pro")]);
        // Wrap the queue-based questions with an always-blank value source —
        // an INEXHAUSTIBLE blank source, so the loop cannot end via esc.
        struct BlankValues<'a>(&'a mut TestQuestions);
        impl BrainQuestions for BlankValues<'_> {
            fn choose(&mut self, i: ChooseInput) -> Option<String> {
                self.0.choose(i)
            }
            fn search(&mut self, i: SearchInput) -> Option<String> {
                self.0.search(i)
            }
            fn value(&mut self, i: ValueInput) -> Option<String> {
                self.0.values.push(i);
                Some(String::new())
            }
            fn note(&mut self, t: &str, b: &str) {
                self.0.note(t, b)
            }
        }
        let mut deps = TestDeps::new();
        let mut wrapped = BlankValues(&mut q);
        configure_brain(&mut wrapped, &mut deps);
        assert!(deps.secrets.is_empty());
        assert!(deps.routings.is_empty());
        assert!(deps.chains.is_empty());
    }

    #[test]
    fn native_with_no_resolvable_key_aborting_the_gate_changes_nothing() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("CURRENT")]);
        q.with_search(&[Some("google"), Some("gemini-3-pro"), Some("gemini-3-pro")]);
        q.with_value(&[Some(""), None]);
        let mut deps = TestDeps::new();
        deps.data.routing.provider = Some("openrouter".to_string());
        configure_brain(&mut q, &mut deps);
        assert!(deps.secrets.is_empty());
        assert!(deps.routings.is_empty());
        assert!(deps.chains.is_empty());
    }

    #[test]
    fn typed_key_is_set_in_the_vault_and_pis_own_store() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("CURRENT")]);
        q.with_search(&[
            Some("openrouter"),
            Some("gpt-5.2"),
            Some("gpt-5.2-vision"),
            Some("gpt-5.2"),
        ]);
        q.with_value(&[Some("sk-new")]);
        let mut deps = TestDeps::new();
        configure_brain(&mut q, &mut deps);
        assert_eq!(deps.secrets, vec!["sk-new".to_string()]);
        assert_eq!(
            deps.auth_writes,
            vec![("openrouter".to_string(), "sk-new".to_string())]
        );
        assert_eq!(deps.routings[0].0.provider.as_deref(), Some("openrouter"));
    }

    #[test]
    fn rejected_key_is_reasked_and_saved_only_once_valid() {
        let mut calls = 0;
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("CURRENT")]);
        q.with_search(&[
            Some("openai"),
            Some("gpt-5.2"),
            Some("gpt-5.2-vision"),
            Some("gpt-5.2"),
        ]);
        q.with_value(&[Some("sk-bad"), Some("sk-good")]);
        let mut deps = TestDeps::new();
        deps.probe = Box::new(move |_, _| {
            calls += 1;
            if calls == 1 {
                KeyProbeResult {
                    status: KeyProbeStatus::Invalid,
                    detail: "rejected (HTTP 401)".to_string(),
                }
            } else {
                KeyProbeResult {
                    status: KeyProbeStatus::Verified,
                    detail: "ok".to_string(),
                }
            }
        });
        configure_brain(&mut q, &mut deps);
        assert_eq!(deps.secrets, vec!["sk-good".to_string()]);
        assert_eq!(deps.probe_calls.len(), 2);
    }

    #[test]
    fn unverifiable_key_warns_but_does_not_block() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("CURRENT")]);
        q.with_search(&[
            Some("zai"),
            Some("gpt-5.2"),
            Some("gpt-5.2-vision"),
            Some("gpt-5.2"),
        ]);
        q.with_value(&[Some("sk-mystery")]);
        let mut deps = TestDeps::new();
        deps.probe = Box::new(|_, _| KeyProbeResult {
            status: KeyProbeStatus::Unverified,
            detail: "no known check for provider 'zai'".to_string(),
        });
        configure_brain(&mut q, &mut deps);
        assert_eq!(deps.secrets, vec!["sk-mystery".to_string()]);
        assert_eq!(deps.routings[0].0.provider.as_deref(), Some("zai"));
    }

    #[test]
    fn a_kept_stored_key_is_validated_too() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("CURRENT")]);
        q.with_search(&[
            Some("openai"),
            Some("gpt-5.2"),
            Some("gpt-5.2-vision"),
            Some("gpt-5.2"),
        ]);
        q.with_value(&[Some("")]);
        let mut deps = TestDeps::new();
        deps.data.routing.provider = Some("openai".to_string());
        deps.data.stored_key = Some("sk-stored".to_string());
        configure_brain(&mut q, &mut deps);
        assert_eq!(deps.probe_calls[0].1, "sk-stored");
        assert!(deps.secrets.is_empty());
        assert_eq!(deps.routings[0].0.provider.as_deref(), Some("openai"));
    }

    #[test]
    fn a_vision_capable_primary_skips_the_vision_slot() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("CURRENT")]);
        q.with_search(&[Some("google"), Some("gemini-3-pro"), Some("gemini-3-pro")]);
        q.with_value(&[Some("sk-test")]);
        let mut deps = TestDeps::new();
        configure_brain(&mut q, &mut deps);
        let banners: Vec<&str> = q
            .searches
            .iter()
            .map(|s| s.banner.as_deref().unwrap_or(""))
            .collect();
        assert_eq!(banners.iter().filter(|b| b.contains("PRIMARY")).count(), 1);
        assert_eq!(banners.iter().filter(|b| b.contains("VISION")).count(), 0);
        assert_eq!(banners.iter().filter(|b| b.contains("CODER")).count(), 1);
    }

    #[test]
    fn a_text_only_primary_asks_for_vision_narrowed_to_vision_capable() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("CURRENT")]);
        q.with_search(&[
            Some("openrouter"),
            Some("gpt-5.2"),
            Some("gpt-5.2-vision"),
            Some("gpt-5.2"),
        ]);
        q.with_value(&[Some("sk-test")]);
        let mut deps = TestDeps::new();
        configure_brain(&mut q, &mut deps);
        let vision = q
            .searches
            .iter()
            .find(|s| s.banner.as_deref().unwrap_or("").contains("VISION"))
            .unwrap();
        let labels: Vec<&str> = vision.options.iter().map(|o| o.label.as_str()).collect();
        assert!(labels.contains(&"openrouter/gpt-5.2-vision"));
        assert!(!labels.contains(&"openrouter/gpt-5.2"));
        assert_eq!(vision.options.len(), 2);
    }

    #[test]
    fn coder_slot_initial_defaults_to_the_primary_model() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("CURRENT")]);
        q.with_search(&[Some("google"), Some("gemini-3-pro"), Some("gemini-3-pro")]);
        q.with_value(&[Some("sk-test")]);
        let mut deps = TestDeps::new();
        configure_brain(&mut q, &mut deps);
        let coder = q
            .searches
            .iter()
            .find(|s| s.banner.as_deref().unwrap_or("").contains("CODER"))
            .unwrap();
        assert_eq!(coder.initial.as_deref(), Some("gemini-3-pro"));
    }

    #[test]
    fn every_native_question_names_its_slot_and_the_provider_list_searches() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("CURRENT")]);
        q.with_search(&[
            Some("openrouter"),
            Some("gpt-5.2"),
            Some("gpt-5.2"),
            Some("gpt-5.2"),
        ]);
        q.with_value(&[Some("sk-new")]);
        let mut deps = TestDeps::new();
        configure_brain(&mut q, &mut deps);
        assert!(q.searches[0].title.to_lowercase().contains("provider"));
        assert!(q.searches[0].title.contains("primary"));
        assert!(q.searches[1].banner.as_deref().unwrap().contains("PRIMARY"));
        assert!(q.searches[2].banner.as_deref().unwrap().contains("VISION"));
        assert!(q.searches[3].banner.as_deref().unwrap().contains("CODER"));
    }

    #[test]
    fn empty_catalogue_still_completes_via_free_text_model_entry() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("CURRENT")]);
        q.with_search(&[Some("openrouter"), Some("gpt-5.2"), Some(""), Some("")]);
        q.with_value(&[Some("sk-new")]);
        let mut deps = TestDeps::new();
        deps.models = Vec::new();
        let notice = configure_brain(&mut q, &mut deps);
        assert_eq!(notice, "brain saved: native");
        assert_eq!(deps.routings[0].0.provider.as_deref(), Some("openrouter"));
        assert_eq!(deps.routings[0].0.primary_model, "gpt-5.2");
    }

    #[test]
    fn keeping_a_stored_key_refreshes_models_if_initially_empty() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("CURRENT")]);
        q.with_search(&[
            Some("openrouter"),
            Some("gpt-5.2"),
            Some("gpt-5.2-vision"),
            Some("gpt-5.2"),
        ]);
        q.with_value(&[Some("")]);
        let mut deps = TestDeps::new();
        deps.data.stored_key = Some("sk-stored".to_string());
        deps.data.routing.provider = Some("openrouter".to_string());
        deps.models = Vec::new();
        deps.list_models_fn = Some(Box::new(|env| match env {
            Some(("OPENROUTER_API_KEY", "sk-stored")) => models(),
            _ => Vec::new(),
        }));
        let notice = configure_brain(&mut q, &mut deps);
        assert_eq!(notice, "brain saved: native");
        assert!(deps.list_calls >= 2);
        assert_eq!(deps.routings[0].0.provider.as_deref(), Some("openrouter"));
        assert_eq!(deps.routings[0].0.primary_model, "gpt-5.2");
    }

    #[test]
    fn cancelling_at_the_provider_does_not_mutate_the_shared_auth_store() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("CURRENT")]);
        q.with_search(&[None]);
        let mut deps = TestDeps::new();
        deps.data.stored_key = Some("sk-instance-key".to_string());
        deps.data.routing.provider = Some("openrouter".to_string());
        deps.models = Vec::new();
        let notice = configure_brain(&mut q, &mut deps);
        assert_eq!(notice, "brain unchanged");
        assert!(deps.auth_writes.is_empty());
    }

    #[test]
    fn native_primary_and_native_fallback_are_named_instances() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("native")]);
        q.with_search(&[
            Some("openrouter"),
            Some("gpt-5.2"),
            Some("gpt-5.2-vision"),
            Some("gpt-5.2"),
            Some("google"),
            Some("gemini-3-pro"),
            Some("gemini-3-pro"),
        ]);
        q.with_value(&[Some("sk-primary"), Some("sk-fallback")]);
        let mut deps = TestDeps::new();
        let notice = configure_brain(&mut q, &mut deps);
        assert_eq!(notice, "brain saved: pi-primary → pi-fallback");
        assert_eq!(
            deps.chains,
            vec![vec!["pi-primary".to_string(), "pi-fallback".to_string()]]
        );
        let ids: Vec<Option<&str>> = deps.routings.iter().map(|(_, id)| id.as_deref()).collect();
        assert_eq!(ids, vec![Some("pi-primary"), Some("pi-fallback")]);
        assert_eq!(deps.routings[1].0.provider.as_deref(), Some("google"));
        assert_eq!(
            deps.secrets,
            vec!["sk-primary".to_string(), "sk-fallback".to_string()]
        );
    }

    #[test]
    fn named_instances_use_each_slots_own_instance_key() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("native")]);
        q.with_search(&[
            Some("openrouter"),
            Some("gpt-5.2"),
            Some("gpt-5.2-vision"),
            Some("gpt-5.2"),
            Some("openrouter"),
            Some("gpt-5.2"),
            Some("gpt-5.2-vision"),
            Some("gpt-5.2"),
        ]);
        q.with_value(&[Some(""), Some("")]);
        let mut deps = TestDeps::new();
        deps.data.stored_key = Some("sk-global-wrong-key".to_string());
        deps.data.pi_instances.insert(
            "primary".to_string(),
            PiInstanceDeps {
                routing: BrainRouting {
                    provider: Some("openrouter".to_string()),
                    ..Default::default()
                },
                stored_key: Some("sk-primary-instance-key".to_string()),
            },
        );
        deps.data.pi_instances.insert(
            "fallback".to_string(),
            PiInstanceDeps {
                routing: BrainRouting {
                    provider: Some("openrouter".to_string()),
                    ..Default::default()
                },
                stored_key: Some("sk-fallback-instance-key".to_string()),
            },
        );
        deps.models = Vec::new();
        // Each slot's own key is what refreshes its catalogue.
        deps.list_models_fn = Some(Box::new(|env| match env {
            Some(("OPENROUTER_API_KEY", "sk-primary-instance-key"))
            | Some(("OPENROUTER_API_KEY", "sk-fallback-instance-key")) => models(),
            _ => Vec::new(),
        }));
        let notice = configure_brain(&mut q, &mut deps);
        assert_eq!(notice, "brain saved: pi-primary → pi-fallback");
        assert_eq!(
            deps.auth_writes,
            vec![
                (
                    "openrouter".to_string(),
                    "sk-primary-instance-key".to_string()
                ),
                (
                    "openrouter".to_string(),
                    "sk-fallback-instance-key".to_string()
                )
            ]
        );
        assert!(deps.list_calls >= 2);
    }

    // -----------------------------------------------------------------------
    // native custom providers (openai-compatible / phantomops)
    // -----------------------------------------------------------------------

    #[test]
    fn openai_compatible_asks_for_endpoint_accepts_no_key_and_registers_the_provider() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("")]);
        q.with_search(&[
            Some("openai-compatible"),
            Some("llama3.1"),
            Some(""),
            Some(""),
        ]);
        q.with_value(&[Some("http://localhost:11434/v1"), Some("")]);
        let mut deps = TestDeps::new();
        deps.models = custom_models();
        let notice = configure_brain(&mut q, &mut deps);
        assert_eq!(notice, "brain saved: native");
        assert!(q.values[0].title.contains("base URL"));
        let secrets: Vec<&String> = deps.secrets.iter().filter(|s| *s != "CLEARED").collect();
        assert!(secrets.is_empty());
        assert!(!deps.entries.is_empty());
        for (id, entry) in &deps.entries {
            assert_eq!(id, "openai-compatible");
            assert_eq!(entry.base_url, "http://localhost:11434/v1");
            assert_eq!(entry.key_available, Some(false));
        }
        let last = &deps.entries.last().unwrap().1;
        assert!(last
            .models
            .as_ref()
            .unwrap()
            .contains(&"llama3.1".to_string()));
        assert_eq!(deps.routings.len(), 1);
        let (choices, _) = &deps.routings[0];
        assert_eq!(choices.provider.as_deref(), Some("openai-compatible"));
        assert_eq!(
            choices.base_url.as_deref(),
            Some("http://localhost:11434/v1")
        );
        assert_eq!(choices.primary_model, "llama3.1");
    }

    #[test]
    fn plain_http_beyond_loopback_warns_the_key_travels_unencrypted() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("")]);
        q.with_search(&[
            Some("openai-compatible"),
            Some("llama3.1"),
            Some(""),
            Some(""),
        ]);
        q.with_value(&[Some("http://10.0.0.5:8000/v1"), Some("sk-local")]);
        let mut deps = TestDeps::new();
        deps.models = custom_models();
        configure_brain(&mut q, &mut deps);
        assert!(q.notes.iter().any(|(_, body)| body.contains("unencrypted")));

        // …and loopback stays quiet: plain http to localhost is the NORMAL case.
        let mut q2 = TestQuestions::new();
        q2.with_choose(&[Some("native"), Some("")]);
        q2.with_search(&[
            Some("openai-compatible"),
            Some("llama3.1"),
            Some(""),
            Some(""),
        ]);
        q2.with_value(&[Some("http://localhost:11434/v1"), Some("")]);
        let mut deps2 = TestDeps::new();
        deps2.models = custom_models();
        configure_brain(&mut q2, &mut deps2);
        assert!(!q2
            .notes
            .iter()
            .any(|(_, body)| body.contains("unencrypted")));
    }

    #[test]
    fn switching_to_phantomops_does_not_inherit_the_previous_endpoint() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("")]);
        q.with_search(&[
            Some("phantomops"),
            Some("phantomops/auto"),
            Some(""),
            Some(""),
        ]);
        q.with_value(&[Some("pok_live_token")]);
        let mut deps = TestDeps::new();
        deps.models = custom_models();
        deps.data.routing = BrainRouting {
            provider: Some("openai-compatible".to_string()),
            base_url: Some("http://old-inference.example/v1".to_string()),
            primary_model: Some("llama3.1".to_string()),
            ..Default::default()
        };
        configure_brain(&mut q, &mut deps);
        assert_eq!(deps.routings[0].0.provider.as_deref(), Some("phantomops"));
        assert_eq!(
            deps.routings[0].0.base_url.as_deref(),
            Some("https://phantomops.app/api/v1")
        );
        assert_eq!(deps.entries[0].0, "phantomops");
        assert_eq!(deps.entries[0].1.base_url, "https://phantomops.app/api/v1");
        assert_eq!(deps.entries[0].1.key_available, Some(true));
    }

    #[test]
    fn switching_to_phantomops_with_no_stored_endpoint_resolves_the_gateway_default() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("")]);
        q.with_search(&[
            Some("phantomops"),
            Some("phantomops/auto"),
            Some(""),
            Some(""),
        ]);
        q.with_value(&[Some("pok_live_token")]);
        let mut deps = TestDeps::new();
        deps.models = custom_models();
        deps.data.routing.provider = Some("openrouter".to_string());
        configure_brain(&mut q, &mut deps);
        assert_eq!(
            deps.routings[0].0.base_url.as_deref(),
            Some("https://phantomops.app/api/v1")
        );
    }

    #[test]
    fn an_unwritable_provider_entry_aborts_instead_of_saving_an_unusable_brain() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("")]);
        q.with_search(&[Some("openai-compatible")]);
        q.with_value(&[Some("http://localhost:11434/v1"), Some("")]);
        let mut deps = TestDeps::new();
        deps.models = custom_models();
        deps.write_entry_result = Some(ProviderEntryWrite::Err {
            error: "agent dir is read-only".to_string(),
        });
        let notice = configure_brain(&mut q, &mut deps);
        assert_eq!(notice, "brain unchanged");
        assert!(deps.routings.is_empty());
        assert!(deps.chains.is_empty());
    }

    #[test]
    fn phantomops_has_no_model_selector_all_three_slots_are_auto() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("")]);
        q.with_search(&[Some("phantomops")]);
        q.with_value(&[Some("pok_live_token")]);
        let mut deps = TestDeps::new();
        deps.models = custom_models();
        let notice = configure_brain(&mut q, &mut deps);
        assert_eq!(notice, "brain saved: native");
        assert_eq!(q.searches.len(), 1);
        assert_eq!(q.searches[0].banner, None);
        let titles: Vec<&str> = q.values.iter().map(|v| v.title.as_str()).collect();
        assert_eq!(titles, vec!["PhantomOps personal API token (pok_…)"]);
        assert_eq!(deps.routings.len(), 1);
        let (choices, _) = &deps.routings[0];
        assert_eq!(choices.provider.as_deref(), Some("phantomops"));
        assert_eq!(
            choices.base_url.as_deref(),
            Some("https://phantomops.app/api/v1")
        );
        assert_eq!(choices.primary_model, "phantomops/auto");
        assert_eq!(choices.image_model.as_deref(), Some("phantomops/auto"));
        assert_eq!(choices.coding_model.as_deref(), Some("phantomops/auto"));
        let last = &deps.entries.last().unwrap().1;
        assert_eq!(last.base_url, "https://phantomops.app/api/v1");
        assert_eq!(last.key_available, Some(true));
        assert!(last
            .models
            .as_ref()
            .unwrap()
            .contains(&"phantomops/auto".to_string()));
    }

    #[test]
    fn switching_to_a_catalogue_provider_drops_the_endpoint_entries() {
        let mut q = TestQuestions::new();
        q.with_choose(&[Some("native"), Some("")]);
        q.with_search(&[
            Some("openrouter"),
            Some("gpt-5.2"),
            Some("gpt-5.2-vision"),
            Some("gpt-5.2"),
        ]);
        q.with_value(&[Some("sk-or")]);
        let mut deps = TestDeps::new();
        deps.data.routing = BrainRouting {
            provider: Some("openai-compatible".to_string()),
            base_url: Some("http://old:1234/v1".to_string()),
            ..Default::default()
        };
        configure_brain(&mut q, &mut deps);
        assert_eq!(
            deps.cleared,
            vec!["openai-compatible".to_string(), "phantomops".to_string()]
        );
        assert!(deps.entries.is_empty());
        assert_eq!(deps.routings[0].0.provider.as_deref(), Some("openrouter"));
        assert_eq!(deps.routings[0].0.base_url, None);
    }
}
