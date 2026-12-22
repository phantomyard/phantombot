//! The Decision Model row, as a sequence of SCREEN questions
//! (`src/tui/decisionModelFlow.ts`), R8.
//!
//! `phantombot decision-model` asks these through the standalone flow; the
//! PersonaDetail Jev row asks them in-app. The WRITE path stays the CLI's
//! (`applyDecisionModelConfig`), so the two surfaces cannot drift — the same
//! rule the memory and voice flows follow.
//!
//! The flow's headline property is FRICTIONLESS SETUP when an OpenRouter or
//! TypeSafe key already exists: provider choice first; a reusable key from the
//! CURRENT persona's vault is offered as the DEFAULT with no token prompt at
//! all; a token is only ever asked for when there is nothing to reuse.
//! Choosing a reusable key stores nothing new — the `[jev]` block just points
//! key_env at the existing vault name.
//!
//! Idempotent: re-running the flow and keeping every offered default writes
//! nothing (the caller checks `decisionModelUpdateEquals`). Esc at any step
//! cancels the whole flow — `None` anywhere means nothing is written.
//!
//! Two rules keep a PROVIDER SWITCH from reaching into the previous
//! provider's state (PR #605 review). The existing credential NAME and the
//! existing MODEL are carried over only while the flow stays on the same
//! actual provider (`same_provider`): a custom vendor's `ACME_API_KEY` must
//! not become the vault slot a freshly typed TypeSafe token is stored into
//! (that overwrites the Acme secret under the guise of a switch), and its
//! `acme/decision-v2` must not be what a Direct-TypeSafe pick validates and
//! persists. A switch always lands on the default name and the default
//! model. And a custom vendor is only ever validated at an endpoint the
//! operator STATED — a block with no `base_url` is asked for one here, never
//! probed at a transport's default.

use crate::config::DecisionModel as DecisionModelSettings;
use crate::js::trim;
use crate::turn::decision_model::{
    DECISION_MODEL_DEFAULT_KEY_ENV, DECISION_MODEL_DEFAULT_MODEL,
    DECISION_MODEL_OPENROUTER_BASE_URL, DECISION_MODEL_TYPESAFE_BASE_URL,
};

/// The reusable-credential env the TypeSafe picker recognises by name.
pub const TYPESAFE_API_KEY_ENV: &str = "TYPESAFE_API_KEY";

// ---------------------------------------------------------------------------
// Config shapes (the `[jev]` block and its update payload)
// ---------------------------------------------------------------------------

/// A credential the wizard can offer to reuse, with a human label
/// (`ReusableDecisionModelKey`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReusableDecisionModelKey {
    pub env: String,
    pub label: String,
}

/// One consumer's wizard outcome (`DecisionModelConsumerUpdate`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConsumerUpdate {
    pub enabled: bool,
}

/// `DecisionModelConfigUpdate` — what the caller feeds to
/// `applyDecisionModelConfig`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionModelConfigUpdate {
    /// "typesafe" | "openrouter" (the TRANSPORT).
    pub provider: String,
    /// An unknown vendor name carried over verbatim from the existing block
    /// by the wizard's keep paths.
    pub stated_provider: Option<String>,
    /// Undefined with a transport provider means that transport's default;
    /// undefined with `stated_provider` set means the file's `base_url` stays
    /// as it is.
    pub model: Option<String>,
    pub base_url: Option<String>,
    /// The vault/env NAME the key is read from.
    pub key_env: String,
    /// A NEW key to store in the vault. None = reuse `key_env` as-is.
    pub api_key: Option<String>,
    pub judge: ConsumerUpdate,
    pub router: ConsumerUpdate,
}

/// `DecisionModelFlowResult`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecisionModelFlowResult {
    Rejected(String),
    Update {
        update: DecisionModelConfigUpdate,
        summary: String,
    },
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChooseInput {
    pub title: String,
    pub description: Option<String>,
    pub initial: Option<String>,
    pub options: Vec<ChoiceOption>,
}

/// The optional filterable-list question (`q.search`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchInput {
    pub title: String,
    pub banner: Option<String>,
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

/// Answer to the optional search question: this host has no search screen
/// (fall back to `choose`), or the user picked/backed out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchAnswer {
    Unsupported,
    Answered(Option<String>),
}

/// What the Brain test screen is asked to run (`BrainTestRequest`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestBrainRequest {
    pub persona: String,
    pub harness: String,
    pub frame_title: Vec<String>,
    pub description: String,
}

/// The probe's answer inside the test screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestProbeResult {
    pub ok: bool,
    pub detail: String,
}

/// `BrainTestResult`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TestBrainOutcome {
    Ok { apply: bool, detail: String },
    Fail { retry: bool, detail: String },
}

/// The questions the flow needs: the Choose screen, the optional Search
/// screen, the Ask screen and the optional live-test screen.
pub trait DecisionModelQuestions {
    /// `q.choose` — `None` when the user backed out.
    fn choose(&mut self, input: ChooseInput) -> Option<String>;
    /// `q.value` — `None` when the user backed out.
    fn value(&mut self, input: ValueInput) -> Option<String>;
    /// `q.search` when the host has a filterable list; the default says the
    /// host has none and the flow asks with `choose` instead.
    fn search(&mut self, _input: SearchInput) -> SearchAnswer {
        SearchAnswer::Unsupported
    }
    /// `q.testBrain` when the host has the Brain test screen; `None` means
    /// the host has none and the flow runs `validate` directly. The screen
    /// calls `probe()` (it draws the spinner and the pong/error detail).
    fn test_brain(
        &mut self,
        _request: TestBrainRequest,
        _probe: &mut dyn FnMut() -> TestProbeResult,
    ) -> Option<TestBrainOutcome> {
        None
    }
}

// ---------------------------------------------------------------------------
// Deps
// ---------------------------------------------------------------------------

/// The settings the live `validate` call receives (`{ baseUrl, apiKey, model? }`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidateInput {
    pub base_url: String,
    pub api_key: String,
    pub model: Option<String>,
}

/// `{ ok: boolean; error?: string }` from the live decision probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidateResult {
    pub ok: bool,
    pub error: Option<String>,
}

/// The data/IO half of `DecisionModelFlowDeps`. Every method is injected so
/// the flow is testable without a terminal, a vault or a network.
pub trait DecisionModelFlowDeps {
    /// The host's current `[jev]` block, so defaults prefill from reality.
    fn existing(&self) -> Option<&DecisionModelSettings>;
    /// Credentials the path can reuse, pre-discovered by the caller for this
    /// persona.
    fn reusable_keys(&self) -> &[ReusableDecisionModelKey];
    /// Vault-first secret reader supplied by the caller for THIS persona.
    fn get_secret(&mut self, _key_env: &str) -> Option<String> {
        None
    }
    /// The provider's model list (TS default: `fetchDecisionModels`). The
    /// flow falls back to the default model when this returns empty.
    fn fetch_models(
        &mut self,
        provider: &str,
        api_key: &str,
        base_url: Option<&str>,
    ) -> Vec<String>;
    /// One live forced-tool decision — a key that fails never reaches the
    /// config.
    fn validate(&mut self, settings: &ValidateInput) -> ValidateResult;
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// `existing.provider === provider && existing.statedProvider === undefined`.
fn same_provider(existing: Option<&DecisionModelSettings>, provider: &str) -> bool {
    existing.is_some_and(|e| e.provider == provider && e.stated_provider.is_none())
}

/// `existing.statedProvider` when it is a truthy string.
fn stated_present(existing: Option<&DecisionModelSettings>) -> Option<String> {
    existing
        .and_then(|e| e.stated_provider.as_deref())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// `currentConsumers(existing)`.
fn current_consumers(existing: Option<&DecisionModelSettings>) -> Option<&'static str> {
    let e = existing?;
    match (e.judge.enabled, e.router.enabled) {
        (true, true) => Some("both"),
        (true, false) => Some("judge"),
        (false, true) => Some("router"),
        (false, false) => Some("neither"),
    }
}

/// JS `String.prototype.slice(start)` (UTF-16 code units) for the ASCII
/// `reuse:` prefix.
fn js_slice_from(s: &str, start: usize) -> String {
    if let Some(rest) = s.get(start..) {
        return rest.to_string();
    }
    s.chars().skip(start).collect()
}

/// `(await deps.getSecret?.(name))?.trim() ?? (existing?.keyEnv === name ?
/// existing.apiKey?.trim() : undefined)`.
fn resolve_secret(
    deps: &mut dyn DecisionModelFlowDeps,
    existing: Option<&DecisionModelSettings>,
    name: &str,
) -> Option<String> {
    if let Some(value) = deps.get_secret(name) {
        return Some(trim(&value).to_string());
    }
    match existing {
        Some(e) if e.key_env == name => e.api_key.as_deref().map(|v| trim(v).to_string()),
        _ => None,
    }
}

/// `q.choose` with the TS falsy check (`if (!answer) return undefined`).
fn choose_answer(q: &mut dyn DecisionModelQuestions, input: ChooseInput) -> Option<Option<String>> {
    match q.choose(input) {
        None => Some(None),
        Some(answer) if answer.is_empty() => Some(None),
        Some(answer) => Some(Some(answer)),
    }
}

// ---------------------------------------------------------------------------
// The flow
// ---------------------------------------------------------------------------

/// `configureDecisionModel`. `None` = cancelled (esc) — nothing is written.
pub fn configure_decision_model(
    persona: &str,
    q: &mut dyn DecisionModelQuestions,
    deps: &mut dyn DecisionModelFlowDeps,
) -> Option<DecisionModelFlowResult> {
    let existing: Option<DecisionModelSettings> = deps.existing().cloned();
    let reusable_keys: Vec<ReusableDecisionModelKey> = deps.reusable_keys().to_vec();
    let any_enabled = existing
        .as_ref()
        .is_some_and(|e| e.judge.enabled || e.router.enabled);

    // 1. PROVIDER FIRST (the frictionless rule): the provider decides which
    //    credential conversation follows. "Off" is always offered — disabling
    //    keeps the block so re-enabling later is one choice.
    let mut options = vec![
        ChoiceOption {
            value: "openrouter".into(),
            label: "OpenRouter".into(),
            hint: Some(
                if existing.as_ref().is_some_and(|e| {
                    e.provider == "openrouter" && stated_present(existing.as_ref()).is_none()
                }) {
                    "recommended · current · reuses an existing OpenRouter key".into()
                } else {
                    "recommended · reuses an existing OpenRouter key".into()
                },
            ),
        },
        ChoiceOption {
            value: "typesafe".into(),
            label: "Direct (TypeSafe)".into(),
            hint: Some(
                if existing.as_ref().is_some_and(|e| e.provider == "typesafe") {
                    "current · a native TypeSafe API token".into()
                } else {
                    "a native TypeSafe API token".into()
                },
            ),
        },
        ChoiceOption {
            value: "off".into(),
            label: "Off — the harness judge and keyword router decide".into(),
            hint: Some(if !any_enabled {
                "current".into()
            } else {
                "keeps settings for re-enabling".into()
            }),
        },
    ];
    if let Some(stated) = stated_present(existing.as_ref()) {
        let e = existing.as_ref()?;
        options.push(ChoiceOption {
            value: "custom".into(),
            label: format!("Keep {stated} (custom endpoint)"),
            hint: Some(format!(
                "current · {} · key {}",
                e.base_url.as_deref().unwrap_or("no base_url set"),
                e.key_env
            )),
        });
    }
    let initial = if stated_present(existing.as_ref()).is_some() {
        "custom".to_string()
    } else {
        existing
            .as_ref()
            .map(|e| e.provider.clone())
            .unwrap_or_else(|| "openrouter".into())
    };
    let provider = choose_answer(
        q,
        ChooseInput {
            title: format!("Decision model for {persona}"),
            description: Some(
                "A typed-decision model for the threat judge and/or the brain-swap router — cheap, fast, independent of the harness chain."
                    .into(),
            ),
            initial: Some(initial),
            options,
        },
    )??;

    if provider == "off" {
        let keep_provider = existing
            .as_ref()
            .map(|e| e.provider.clone())
            .unwrap_or_else(|| "openrouter".into());
        return Some(DecisionModelFlowResult::Update {
            update: DecisionModelConfigUpdate {
                provider: keep_provider,
                stated_provider: stated_present(existing.as_ref()),
                model: existing.as_ref().map(|e| e.model.clone()),
                base_url: existing.as_ref().and_then(|e| e.base_url.clone()),
                key_env: existing
                    .as_ref()
                    .map(|e| e.key_env.clone())
                    .unwrap_or_else(|| DECISION_MODEL_DEFAULT_KEY_ENV.into()),
                api_key: None,
                judge: ConsumerUpdate { enabled: false },
                router: ConsumerUpdate { enabled: false },
            },
            summary: "off (settings kept)".into(),
        });
    }

    // 2. CREDENTIAL. OpenRouter: reuse wins by default — a token prompt only
    //    appears when there is nothing to reuse. TypeSafe direct: keep or
    //    replace the stored token, plus the endpoint (the direct API base is
    //    the operator's to confirm).
    let key_env: String;
    let mut api_key: Option<String> = None;
    let mut resolved_key: Option<String> = None;
    let mut base_url: String;

    if provider == "custom" {
        // Keep the credential name exactly as configured, then re-ask the
        // consumers and re-validate. The endpoint is the operator's: a block
        // that names none (loadable only with both consumers off) is asked for
        // one here — the credential is NEVER sent to a transport's default,
        // which is the guessed endpoint the config guard refuses to load.
        let e = existing.as_ref()?;
        key_env = e.key_env.clone();
        resolved_key = match &e.api_key {
            Some(k) => Some(k.clone()),
            None => resolve_secret(deps, existing.as_ref(), &key_env),
        };
        if resolved_key.as_deref().is_none_or(|k| k.is_empty()) {
            return Some(DecisionModelFlowResult::Rejected(format!(
                "no key resolves for {key_env} — store it with `phantombot vault set {key_env}` and re-run"
            )));
        }
        if let Some(b) = &e.base_url {
            base_url = b.clone();
        } else {
            let stated = e.stated_provider.clone().unwrap_or_default();
            let url = q.value(ValueInput {
                title: format!("{stated} decisions API base URL (the /v1 part)"),
                hint: Some(format!(
                    "no base_url is set for {stated} — nothing is called until you name one"
                )),
                masked: false,
                initial: None,
                allow_empty: false,
            })?;
            if trim(&url).is_empty() {
                return Some(DecisionModelFlowResult::Rejected(
                    "base URL is required".into(),
                ));
            }
            base_url = trim(&url).trim_end_matches('/').to_string();
        }
    } else if provider == "openrouter" {
        // A custom vendor rides the same transport but at its OWN endpoint:
        // picking OpenRouter explicitly must not inherit that URL.
        base_url = if same_provider(existing.as_ref(), "openrouter") {
            existing
                .as_ref()
                .and_then(|e| e.base_url.clone())
                .unwrap_or_else(|| DECISION_MODEL_OPENROUTER_BASE_URL.into())
        } else {
            DECISION_MODEL_OPENROUTER_BASE_URL.into()
        };
        let or_reusable: Vec<&ReusableDecisionModelKey> = reusable_keys
            .iter()
            .filter(|k| k.env != TYPESAFE_API_KEY_ENV)
            .collect();
        let reuse_options: Vec<ChoiceOption> = or_reusable
            .iter()
            .map(|k| ChoiceOption {
                value: format!("reuse:{}", k.env),
                label: format!("Use {}", k.label),
                hint: Some(format!("{} · nothing new to store", k.env)),
            })
            .collect();
        let mut options = reuse_options.clone();
        options.push(ChoiceOption {
            value: "new".into(),
            label: "Enter an OpenRouter API key".into(),
            hint: Some(format!(
                "stored in the vault as {DECISION_MODEL_DEFAULT_KEY_ENV}"
            )),
        });
        let init = existing
            .as_ref()
            .map(|e| format!("reuse:{}", e.key_env))
            .filter(|v| reuse_options.iter().any(|o| &o.value == v))
            .unwrap_or_else(|| {
                reuse_options
                    .first()
                    .map(|o| o.value.clone())
                    .unwrap_or_else(|| "new".into())
            });
        let action = choose_answer(
            q,
            ChooseInput {
                title: format!("OpenRouter credential for {persona}"),
                description: Some(if !reuse_options.is_empty() {
                    "an existing key works as-is — no new credential needed".into()
                } else {
                    "no reusable OpenRouter key found in the vault or environment".into()
                }),
                initial: Some(init),
                options,
            },
        )??;

        if action == "new" {
            let typed = q.value(ValueInput {
                title: format!("OpenRouter API key for {persona}"),
                hint: Some("openrouter.ai/keys — checked before it is stored".into()),
                masked: true,
                initial: None,
                allow_empty: false,
            })?;
            if trim(&typed).is_empty() {
                return Some(DecisionModelFlowResult::Rejected("key is required".into()));
            }
            api_key = Some(trim(&typed).to_string());
            key_env = DECISION_MODEL_DEFAULT_KEY_ENV.into();
            resolved_key = api_key.clone();
        } else {
            key_env = js_slice_from(&action, "reuse:".len());
            resolved_key = resolve_secret(deps, existing.as_ref(), &key_env);
            if resolved_key.as_deref().is_none_or(|k| k.is_empty()) {
                return Some(DecisionModelFlowResult::Rejected(format!(
                    "{key_env} does not resolve in this persona's vault or the host environment"
                )));
            }
        }
    } else {
        // Direct TypeSafe.
        base_url = if same_provider(existing.as_ref(), "typesafe") {
            existing
                .as_ref()
                .and_then(|e| e.base_url.clone())
                .unwrap_or_else(|| DECISION_MODEL_TYPESAFE_BASE_URL.into())
        } else {
            DECISION_MODEL_TYPESAFE_BASE_URL.into()
        };
        let url = q.value(ValueInput {
            title: "TypeSafe API base URL (the /v1 part)".into(),
            hint: Some("confirm against your TypeSafe dashboard".into()),
            masked: false,
            initial: Some(base_url.clone()),
            allow_empty: false,
        })?;
        if trim(&url).is_empty() {
            return Some(DecisionModelFlowResult::Rejected(
                "base URL is required".into(),
            ));
        }
        base_url = trim(&url).trim_end_matches('/').to_string();

        let same_ts = same_provider(existing.as_ref(), "typesafe");
        let ts_reusable: Vec<&ReusableDecisionModelKey> = reusable_keys
            .iter()
            .filter(|k| {
                k.env == TYPESAFE_API_KEY_ENV
                    || (same_ts && existing.as_ref().is_some_and(|e| k.env == e.key_env))
                    || (same_ts && k.env == DECISION_MODEL_DEFAULT_KEY_ENV)
            })
            .collect();
        let existing_key = if same_ts {
            let e = existing.as_ref()?;
            resolve_secret(deps, existing.as_ref(), &e.key_env)
        } else {
            None
        };

        if !ts_reusable.is_empty() {
            let reuse_options: Vec<ChoiceOption> = ts_reusable
                .iter()
                .map(|k| ChoiceOption {
                    value: format!("reuse:{}", k.env),
                    label: format!("Use {}", k.label),
                    hint: Some(format!("{} · nothing new to store", k.env)),
                })
                .collect();
            let mut options = reuse_options.clone();
            options.push(ChoiceOption {
                value: "new".into(),
                label: "Enter a TypeSafe API token".into(),
                hint: Some(format!(
                    "stored in the vault as {DECISION_MODEL_DEFAULT_KEY_ENV}"
                )),
            });
            let init = existing
                .as_ref()
                .map(|e| format!("reuse:{}", e.key_env))
                .filter(|v| reuse_options.iter().any(|o| &o.value == v))
                .unwrap_or_else(|| {
                    reuse_options
                        .first()
                        .map(|o| o.value.clone())
                        .unwrap_or_else(|| "new".into())
                });
            let action = choose_answer(
                q,
                ChooseInput {
                    title: format!("TypeSafe API token for {persona}"),
                    description: None,
                    initial: Some(init),
                    options,
                },
            )??;
            if action == "new" {
                key_env = if same_ts {
                    existing.as_ref()?.key_env.clone()
                } else {
                    DECISION_MODEL_DEFAULT_KEY_ENV.into()
                };
            } else {
                key_env = js_slice_from(&action, "reuse:".len());
                resolved_key = resolve_secret(deps, existing.as_ref(), &key_env);
            }
        } else if existing_key.as_deref().is_some_and(|k| !k.is_empty()) {
            let e = existing.as_ref()?;
            let action = choose_answer(
                q,
                ChooseInput {
                    title: format!("TypeSafe API token for {persona}"),
                    description: None,
                    initial: Some("keep".into()),
                    options: vec![
                        ChoiceOption {
                            value: "keep".into(),
                            label: format!("Keep the stored token ({})", e.key_env),
                            hint: None,
                        },
                        ChoiceOption {
                            value: "replace".into(),
                            label: "Replace it".into(),
                            hint: None,
                        },
                    ],
                },
            )??;
            if action == "keep" {
                key_env = e.key_env.clone();
                resolved_key = existing_key.clone();
            } else {
                key_env = e.key_env.clone();
            }
        } else {
            key_env = if same_ts {
                existing.as_ref()?.key_env.clone()
            } else {
                DECISION_MODEL_DEFAULT_KEY_ENV.into()
            };
        }

        if resolved_key.is_none() {
            let typed = q.value(ValueInput {
                title: format!("TypeSafe API token for {persona}"),
                hint: Some("checked before it is stored".into()),
                masked: true,
                initial: None,
                allow_empty: false,
            })?;
            if trim(&typed).is_empty() {
                return Some(DecisionModelFlowResult::Rejected(
                    "token is required".into(),
                ));
            }
            api_key = Some(trim(&typed).to_string());
            resolved_key = api_key.clone();
        }
    }

    // 3. MODEL SELECTION (in the same way Brain gives a model list)
    let keeps_provider = provider == "custom" || same_provider(existing.as_ref(), &provider);
    let current_model: String = if keeps_provider {
        match existing.as_ref() {
            Some(e) => e.model.clone(),
            None => DECISION_MODEL_DEFAULT_MODEL.into(),
        }
    } else {
        DECISION_MODEL_DEFAULT_MODEL.into()
    };

    let fetch_provider = if provider == "custom" {
        existing
            .as_ref()
            .and_then(|e| e.stated_provider.clone())
            .unwrap_or_else(|| "custom".into())
    } else {
        provider.clone()
    };
    let fetcher_key = resolved_key.clone().unwrap_or_default();
    let available = deps.fetch_models(&fetch_provider, &fetcher_key, Some(&base_url));
    let mut model_options: Vec<ChoiceOption> = if available.is_empty() {
        vec![DECISION_MODEL_DEFAULT_MODEL.to_string()]
    } else {
        available
    }
    .into_iter()
    .map(|m| {
        let hint = if m == DECISION_MODEL_DEFAULT_MODEL {
            Some("recommended · default".to_string())
        } else if existing.as_ref().is_some_and(|e| e.model == m) {
            Some("current".to_string())
        } else {
            None
        };
        ChoiceOption {
            value: m.clone(),
            label: m,
            hint,
        }
    })
    .collect();

    if !model_options.iter().any(|o| o.value == current_model) {
        let hint = if existing.as_ref().is_some_and(|e| e.model == current_model) {
            Some("current".to_string())
        } else {
            None
        };
        model_options.insert(
            0,
            ChoiceOption {
                value: current_model.clone(),
                label: current_model.clone(),
                hint,
            },
        );
    }

    let provider_label = if provider == "custom" {
        existing
            .as_ref()
            .and_then(|e| e.stated_provider.clone())
            .unwrap_or_else(|| "custom endpoint".into())
    } else if provider == "openrouter" {
        "OpenRouter".into()
    } else {
        "TypeSafe".into()
    };

    let model: String = match q.search(SearchInput {
        title: "Decision model".into(),
        banner: Some(format!("Selecting the decision model for {provider_label}")),
        description: Some(
            "Type to search models or enter a custom model id (default: typesafe/jev-1.13)".into(),
        ),
        initial: Some(current_model.clone()),
        options: model_options.clone(),
    }) {
        SearchAnswer::Answered(picked) => {
            let picked = picked?;
            trim(&picked).to_string()
        }
        SearchAnswer::Unsupported => {
            let mut options: Vec<ChoiceOption> = model_options.iter().take(15).cloned().collect();
            options.push(ChoiceOption {
                value: "custom_input".into(),
                label: "Enter custom model id...".into(),
                hint: None,
            });
            let choice = choose_answer(
                q,
                ChooseInput {
                    title: format!("Decision model for {persona}"),
                    description: None,
                    initial: Some(current_model.clone()),
                    options,
                },
            )??;
            if choice == "custom_input" {
                let custom_model = q.value(ValueInput {
                    title: format!("Model id for {provider_label}"),
                    hint: Some("e.g. typesafe/jev-1.13".into()),
                    masked: false,
                    initial: Some(current_model.clone()),
                    allow_empty: false,
                })?;
                if trim(&custom_model).is_empty() {
                    return Some(DecisionModelFlowResult::Rejected(
                        "model id is required".into(),
                    ));
                }
                trim(&custom_model).to_string()
            } else {
                choice
            }
        }
    };

    // 4. CONSUMERS — judge and router are independent: a user may reasonably
    //    want the cheap router without moving their security control.
    let current = current_consumers(existing.as_ref());
    let current_hint =
        |value: &str| -> Option<String> { (current == Some(value)).then(|| "current".to_string()) };
    let consumers = choose_answer(
        q,
        ChooseInput {
            title: format!("What should the decision model do for {persona}?"),
            description: Some(
                "the judge screens untrusted input (a security control); the router makes the primary/coder brain-swap choice (routing quality)"
                    .into(),
            ),
            initial: Some(current.unwrap_or("both").to_string()),
            options: vec![
                ChoiceOption {
                    value: "both".into(),
                    label: "Both — judge and router".into(),
                    hint: current_hint("both"),
                },
                ChoiceOption {
                    value: "judge".into(),
                    label: "Threat judge only".into(),
                    hint: current_hint("judge"),
                },
                ChoiceOption {
                    value: "router".into(),
                    label: "Brain-swap router only".into(),
                    hint: current_hint("router"),
                },
                ChoiceOption {
                    value: "neither".into(),
                    label: "Neither — store the credential, stay disabled".into(),
                    hint: current_hint("neither"),
                },
            ],
        },
    )??;

    // 5. TEST & APPLY (like in Brain) — live decision probe confirms
    //    credentials and routing before anything is applied.
    loop {
        let test_pick = choose_answer(
            q,
            ChooseInput {
                title: format!("Ready to test {provider_label} ({model})?"),
                description: Some(
                    "A quick live decision probe confirms credentials and model routing before anything runs against real traffic."
                        .into(),
                ),
                initial: Some("test".into()),
                options: vec![
                    ChoiceOption {
                        value: "test".into(),
                        label: "Test now (recommended)".into(),
                        hint: Some("sends one test decision; applies when successful".into()),
                    },
                    ChoiceOption {
                        value: "skip".into(),
                        label: "Apply without testing".into(),
                        hint: Some("saves the configuration immediately".into()),
                    },
                ],
            },
        )??;
        if test_pick == "skip" {
            break;
        }

        let request = TestBrainRequest {
            persona: persona.to_string(),
            harness: format!("Decision Model ({model})"),
            frame_title: vec!["decision-model".into(), persona.to_string(), "test".into()],
            description: "Sending a test decision to verify model responses and credentials."
                .into(),
        };
        let base_for_probe = base_url.clone();
        let key_for_probe = resolved_key.clone().unwrap_or_default();
        let model_for_probe = model.clone();
        let mut probe = || -> TestProbeResult {
            let v = deps.validate(&ValidateInput {
                base_url: base_for_probe.clone(),
                api_key: key_for_probe.clone(),
                model: Some(model_for_probe.clone()),
            });
            if v.ok {
                TestProbeResult {
                    ok: true,
                    detail: format!(
                        "Decision model responded successfully (pong: ok, model: {model_for_probe})"
                    ),
                }
            } else {
                TestProbeResult {
                    ok: false,
                    detail: v.error.unwrap_or_else(|| "Validation failed".into()),
                }
            }
        };
        match q.test_brain(request, &mut probe) {
            Some(TestBrainOutcome::Ok { apply, .. }) => {
                if apply {
                    break; // Confirmed apply
                }
                return None; // Discard on request
            }
            Some(TestBrainOutcome::Fail { retry, detail }) => {
                if retry {
                    continue; // Retry
                }
                return Some(DecisionModelFlowResult::Rejected(format!(
                    "test failed: {detail}"
                )));
            }
            None => {
                // Non-interactive fallback: run validate directly
                let v = deps.validate(&ValidateInput {
                    base_url: base_url.clone(),
                    api_key: resolved_key.clone().unwrap_or_default(),
                    model: Some(model.clone()),
                });
                if !v.ok {
                    return Some(DecisionModelFlowResult::Rejected(
                        v.error.unwrap_or_else(|| "key validation failed".into()),
                    ));
                }
                break;
            }
        }
    }

    let judge_on = consumers == "both" || consumers == "judge";
    let router_on = consumers == "both" || consumers == "router";
    let (update_provider, stated, summary_provider) = if provider == "custom" {
        let e = existing.as_ref()?;
        (
            e.provider.clone(),
            stated_present(existing.as_ref()),
            e.stated_provider.clone().unwrap_or_default(),
        )
    } else {
        (provider.clone(), None, provider.clone())
    };
    let mut summary = format!(
        "{summary_provider} ({model}) · judge {} · router {}",
        if judge_on { "on" } else { "off" },
        if router_on { "on" } else { "off" }
    );
    match &api_key {
        Some(_) => summary.push_str(&format!(" · key stored as {key_env}")),
        None => summary.push_str(&format!(" · reusing {key_env}")),
    }
    Some(DecisionModelFlowResult::Update {
        update: DecisionModelConfigUpdate {
            provider: update_provider,
            stated_provider: stated,
            model: Some(model),
            base_url: Some(base_url),
            key_env,
            api_key,
            judge: ConsumerUpdate { enabled: judge_on },
            router: ConsumerUpdate { enabled: router_on },
        },
        summary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DecisionConsumer as ConsumerSettings, DecisionJudge as JudgeSettings};
    use std::collections::{HashMap, VecDeque};

    const EMBED_KEY_ENV: &str = "PHANTOMBOT_OPENAI_COMPATIBLE_API_KEY";

    fn env_map() -> HashMap<String, String> {
        [
            (EMBED_KEY_ENV, "sk-or-embeddings"),
            (DECISION_MODEL_DEFAULT_KEY_ENV, "sk-jev-stored"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn settings(
        provider: &str,
        stated: Option<&str>,
        model: &str,
        base_url: Option<&str>,
        key_env: &str,
        api_key: Option<&str>,
        judge_on: bool,
        router_on: bool,
    ) -> DecisionModelSettings {
        DecisionModelSettings {
            provider: provider.into(),
            stated_provider: stated.map(str::to_string),
            model: model.into(),
            base_url: base_url.map(str::to_string),
            key_env: key_env.into(),
            api_key: api_key.map(str::to_string),
            judge: JudgeSettings {
                enabled: judge_on,
                timeout_ms: 1500,
                threshold: 80.0,
            },
            router: ConsumerSettings {
                enabled: router_on,
                timeout_ms: 300,
            },
        }
    }

    #[derive(Default)]
    struct FakeQ {
        choose_answers: VecDeque<Option<String>>,
        value_answers: VecDeque<Option<String>>,
        search_answers: VecDeque<Option<String>>,
        search_enabled: bool,
        test_results: VecDeque<TestBrainOutcome>,
        asked_chooses: Vec<ChooseInput>,
        asked_searches: Vec<SearchInput>,
        asked_values: Vec<ValueInput>,
        probe_calls: usize,
    }

    impl FakeQ {
        fn new(script: Vec<Option<&str>>, typed: Vec<Option<&str>>) -> FakeQ {
            FakeQ {
                choose_answers: script.into_iter().map(|s| s.map(str::to_string)).collect(),
                value_answers: typed.into_iter().map(|s| s.map(str::to_string)).collect(),
                search_enabled: true,
                ..Default::default()
            }
        }
        fn searched(mut self, answers: Vec<Option<&str>>) -> Self {
            self.search_answers = answers.into_iter().map(|s| s.map(str::to_string)).collect();
            self
        }
        fn no_search(mut self) -> Self {
            self.search_enabled = false;
            self
        }
        fn with_test(mut self, result: TestBrainOutcome) -> Self {
            self.test_results.push_back(result);
            self
        }
    }

    impl DecisionModelQuestions for FakeQ {
        fn choose(&mut self, input: ChooseInput) -> Option<String> {
            self.asked_chooses.push(input);
            self.choose_answers.pop_front().flatten()
        }
        fn value(&mut self, input: ValueInput) -> Option<String> {
            self.asked_values.push(input);
            self.value_answers.pop_front().flatten()
        }
        fn search(&mut self, input: SearchInput) -> SearchAnswer {
            self.asked_searches.push(input.clone());
            if !self.search_enabled {
                return SearchAnswer::Unsupported;
            }
            // fakeQ: `searches.shift() ?? input.initial`
            let answer = self
                .search_answers
                .pop_front()
                .flatten()
                .or_else(|| input.initial.clone());
            SearchAnswer::Answered(answer)
        }
        fn test_brain(
            &mut self,
            _request: TestBrainRequest,
            probe: &mut dyn FnMut() -> TestProbeResult,
        ) -> Option<TestBrainOutcome> {
            let result = self.test_results.pop_front()?;
            if matches!(result, TestBrainOutcome::Ok { .. }) {
                probe();
                self.probe_calls += 1;
            }
            Some(result)
        }
    }

    struct FakeDeps {
        existing: Option<DecisionModelSettings>,
        reusable_keys: Vec<ReusableDecisionModelKey>,
        env: HashMap<String, String>,
        models: Vec<String>,
        validated: Vec<ValidateInput>,
        validate_queue: VecDeque<ValidateResult>,
        fetch_calls: Vec<(String, String, Option<String>)>,
    }

    impl FakeDeps {
        fn new(existing: Option<DecisionModelSettings>) -> FakeDeps {
            FakeDeps {
                existing,
                reusable_keys: vec![ReusableDecisionModelKey {
                    env: EMBED_KEY_ENV.into(),
                    label: "the OpenRouter key already used for embeddings".into(),
                }],
                env: env_map(),
                models: vec![DECISION_MODEL_DEFAULT_MODEL.into()],
                validated: vec![],
                validate_queue: VecDeque::new(),
                fetch_calls: vec![],
            }
        }
        fn reusable(mut self, keys: &[(&str, &str)]) -> Self {
            self.reusable_keys = keys
                .iter()
                .map(|(env, label)| ReusableDecisionModelKey {
                    env: (*env).into(),
                    label: (*label).into(),
                })
                .collect();
            self
        }
        fn models(mut self, models: &[&str]) -> Self {
            self.models = models.iter().map(|m| (*m).into()).collect();
            self
        }
        fn env(mut self, name: &str, value: &str) -> Self {
            self.env.insert(name.into(), value.into());
            self
        }
        fn validate_error(mut self, error: &str) -> Self {
            self.validate_queue.push_back(ValidateResult {
                ok: false,
                error: Some(error.into()),
            });
            self
        }
    }

    impl DecisionModelFlowDeps for FakeDeps {
        fn existing(&self) -> Option<&DecisionModelSettings> {
            self.existing.as_ref()
        }
        fn reusable_keys(&self) -> &[ReusableDecisionModelKey] {
            &self.reusable_keys
        }
        fn get_secret(&mut self, key_env: &str) -> Option<String> {
            self.env.get(key_env).cloned()
        }
        fn fetch_models(
            &mut self,
            provider: &str,
            api_key: &str,
            base_url: Option<&str>,
        ) -> Vec<String> {
            self.fetch_calls.push((
                provider.into(),
                api_key.into(),
                base_url.map(str::to_string),
            ));
            self.models.clone()
        }
        fn validate(&mut self, settings: &ValidateInput) -> ValidateResult {
            self.validated.push(settings.clone());
            self.validate_queue.pop_front().unwrap_or(ValidateResult {
                ok: true,
                error: None,
            })
        }
    }

    fn update_of(result: Option<DecisionModelFlowResult>) -> DecisionModelConfigUpdate {
        match result {
            Some(DecisionModelFlowResult::Update { update, .. }) => update,
            other => panic!("expected an update, got {other:?}"),
        }
    }

    fn parts_of(result: Option<DecisionModelFlowResult>) -> (DecisionModelConfigUpdate, String) {
        match result {
            Some(DecisionModelFlowResult::Update { update, summary }) => (update, summary),
            other => panic!("expected an update, got {other:?}"),
        }
    }

    fn rejected_of(result: Option<DecisionModelFlowResult>) -> String {
        match result {
            Some(DecisionModelFlowResult::Rejected(reason)) => reason,
            other => panic!("expected a rejection, got {other:?}"),
        }
    }

    // ---- frictionless OpenRouter reuse -------------------------------------

    #[test]
    fn an_existing_key_means_no_token_prompt_and_nothing_new_stored() {
        let mut q = FakeQ::new(
            vec![
                Some("openrouter"),
                Some(&format!("reuse:{EMBED_KEY_ENV}")),
                Some("both"),
                Some("test"),
            ],
            vec![],
        );
        let mut deps = FakeDeps::new(None);
        let (update, summary) = parts_of(configure_decision_model("robbie", &mut q, &mut deps));
        assert_eq!(update.provider, "openrouter");
        assert_eq!(update.key_env, EMBED_KEY_ENV);
        assert_eq!(update.api_key, None);
        assert_eq!(update.judge, ConsumerUpdate { enabled: true });
        assert_eq!(update.router, ConsumerUpdate { enabled: true });
        assert!(summary.contains(&format!("reusing {EMBED_KEY_ENV}")));
        assert!(q.asked_values.is_empty());
        let titles: Vec<&str> = q.asked_chooses.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "Decision model for robbie",
                "OpenRouter credential for robbie",
                "What should the decision model do for robbie?",
                "Ready to test OpenRouter (typesafe/jev-1.13)?"
            ]
        );
        let search_titles: Vec<&str> = q.asked_searches.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(search_titles, vec!["Decision model"]);
        assert_eq!(
            q.asked_chooses[1].initial.as_deref(),
            Some(format!("reuse:{EMBED_KEY_ENV}").as_str())
        );
    }

    #[test]
    fn with_nothing_to_reuse_the_token_prompt_appears_and_the_key_is_stored() {
        let mut q = FakeQ::new(
            vec![
                Some("openrouter"),
                Some("new"),
                Some("router"),
                Some("test"),
            ],
            vec![Some("sk-or-typed")],
        );
        let mut deps = FakeDeps::new(None).reusable(&[]);
        let update = update_of(configure_decision_model("robbie", &mut q, &mut deps));
        assert_eq!(update.api_key.as_deref(), Some("sk-or-typed"));
        assert_eq!(update.key_env, DECISION_MODEL_DEFAULT_KEY_ENV);
        assert!(!update.judge.enabled);
        assert_eq!(update.router, ConsumerUpdate { enabled: true });
        assert_eq!(q.asked_values.len(), 1);
    }

    #[test]
    fn validation_runs_even_on_a_reused_key_and_a_failure_rejects() {
        let mut q = FakeQ::new(
            vec![
                Some("openrouter"),
                Some(&format!("reuse:{EMBED_KEY_ENV}")),
                Some("both"),
                Some("test"),
            ],
            vec![],
        );
        let mut deps = FakeDeps::new(None).validate_error("401 Unauthorized");
        let reason = rejected_of(configure_decision_model("robbie", &mut q, &mut deps));
        assert_eq!(deps.validated[0].api_key, "sk-or-embeddings");
        assert!(reason.contains("401"));
    }

    // ---- direct TypeSafe ---------------------------------------------------

    #[test]
    fn asks_for_endpoint_and_token_on_a_fresh_setup() {
        let mut q = FakeQ::new(
            vec![Some("typesafe"), Some("both"), Some("test")],
            vec![Some("https://ts.example/v1"), Some("ts-token-1")],
        );
        let mut deps = FakeDeps::new(None);
        let update = update_of(configure_decision_model("robbie", &mut q, &mut deps));
        assert_eq!(update.provider, "typesafe");
        assert_eq!(update.base_url.as_deref(), Some("https://ts.example/v1"));
        assert_eq!(update.api_key.as_deref(), Some("ts-token-1"));
        assert!(update.judge.enabled);
        assert_eq!(q.asked_values.len(), 2);
    }

    #[test]
    fn an_existing_typesafe_token_is_offered_back_and_keep_stores_nothing() {
        let existing = settings(
            "typesafe",
            None,
            DECISION_MODEL_DEFAULT_MODEL,
            Some("https://api.typesafe.ai/v1"),
            DECISION_MODEL_DEFAULT_KEY_ENV,
            None,
            true,
            false,
        );
        let mut q = FakeQ::new(
            vec![Some("typesafe"), Some("keep"), Some("judge"), Some("test")],
            vec![Some("https://api.typesafe.ai/v1")],
        );
        let mut deps = FakeDeps::new(Some(existing));
        let update = update_of(configure_decision_model("robbie", &mut q, &mut deps));
        assert_eq!(update.api_key, None);
        assert_eq!(update.key_env, DECISION_MODEL_DEFAULT_KEY_ENV);
        assert_eq!(q.asked_values.len(), 1);
    }

    // ---- model selection like Brain ---------------------------------------

    #[test]
    fn search_list_allows_picking_an_alternative_decision_model() {
        let mut q = FakeQ::new(
            vec![
                Some("openrouter"),
                Some(&format!("reuse:{EMBED_KEY_ENV}")),
                Some("both"),
                Some("test"),
            ],
            vec![],
        )
        .searched(vec![Some("typesafe/jev-2.0")]);
        let mut deps = FakeDeps::new(None).models(&["typesafe/jev-1.13", "typesafe/jev-2.0"]);
        let (update, summary) = parts_of(configure_decision_model("robbie", &mut q, &mut deps));
        assert_eq!(update.model.as_deref(), Some("typesafe/jev-2.0"));
        assert!(summary.contains("typesafe/jev-2.0"));
        assert_eq!(q.asked_searches.len(), 1);
        assert!(q.asked_searches[0]
            .options
            .iter()
            .any(|o| o.value == "typesafe/jev-2.0"));
    }

    #[test]
    fn falls_back_to_choose_when_search_is_absent_allowing_custom_text_input() {
        let mut q = FakeQ::new(
            vec![
                Some("openrouter"),
                Some(&format!("reuse:{EMBED_KEY_ENV}")),
                Some("custom_input"),
                Some("both"),
                Some("test"),
            ],
            vec![Some("custom/my-decision-model")],
        )
        .no_search();
        let mut deps = FakeDeps::new(None);
        let update = update_of(configure_decision_model("robbie", &mut q, &mut deps));
        assert_eq!(update.model.as_deref(), Some("custom/my-decision-model"));
    }

    // ---- live test & apply step -------------------------------------------

    #[test]
    fn test_brain_success_with_apply_saves_the_configuration() {
        let mut q = FakeQ::new(
            vec![
                Some("openrouter"),
                Some(&format!("reuse:{EMBED_KEY_ENV}")),
                Some("both"),
                Some("test"),
            ],
            vec![],
        )
        .with_test(TestBrainOutcome::Ok {
            apply: true,
            detail: "pong ok".into(),
        });
        let mut deps = FakeDeps::new(None);
        let update = update_of(configure_decision_model("robbie", &mut q, &mut deps));
        assert_eq!(deps.validated.len(), 1);
        assert_eq!(q.probe_calls, 1);
        assert_eq!(update.provider, "openrouter");
    }

    #[test]
    fn test_brain_success_with_apply_false_cancels_without_saving() {
        let mut q = FakeQ::new(
            vec![
                Some("openrouter"),
                Some(&format!("reuse:{EMBED_KEY_ENV}")),
                Some("both"),
                Some("test"),
            ],
            vec![],
        )
        .with_test(TestBrainOutcome::Ok {
            apply: false,
            detail: "pong ok".into(),
        });
        let mut deps = FakeDeps::new(None);
        assert_eq!(configure_decision_model("robbie", &mut q, &mut deps), None);
    }

    #[test]
    fn choosing_skip_bypasses_live_validation_and_applies_immediately() {
        let mut q = FakeQ::new(
            vec![
                Some("openrouter"),
                Some(&format!("reuse:{EMBED_KEY_ENV}")),
                Some("both"),
                Some("skip"),
            ],
            vec![],
        );
        let mut deps = FakeDeps::new(None);
        assert!(configure_decision_model("robbie", &mut q, &mut deps).is_some());
        assert!(deps.validated.is_empty());
    }

    // ---- off, consumers and cancel ---------------------------------------

    #[test]
    fn off_disables_both_consumers_and_keeps_the_block_for_reenabling() {
        let existing = settings(
            "openrouter",
            None,
            DECISION_MODEL_DEFAULT_MODEL,
            Some("https://openrouter.ai/api/v1"),
            DECISION_MODEL_DEFAULT_KEY_ENV,
            None,
            true,
            true,
        );
        let mut q = FakeQ::new(vec![Some("off")], vec![]);
        let mut deps = FakeDeps::new(Some(existing));
        let (update, summary) = parts_of(configure_decision_model("robbie", &mut q, &mut deps));
        assert!(!update.judge.enabled);
        assert!(!update.router.enabled);
        assert!(summary.contains("off"));
    }

    #[test]
    fn consumers_are_independent_judge_only_no_router() {
        let mut q = FakeQ::new(
            vec![
                Some("openrouter"),
                Some(&format!("reuse:{EMBED_KEY_ENV}")),
                Some("judge"),
                Some("test"),
            ],
            vec![],
        );
        let mut deps = FakeDeps::new(None);
        let update = update_of(configure_decision_model("robbie", &mut q, &mut deps));
        assert!(update.judge.enabled);
        assert!(!update.router.enabled);
    }

    #[test]
    fn esc_anywhere_cancels_the_whole_flow_and_writes_nothing() {
        let mut q = FakeQ::new(vec![None], vec![]);
        let mut deps = FakeDeps::new(None);
        assert_eq!(configure_decision_model("robbie", &mut q, &mut deps), None);

        let mut q2 = FakeQ::new(vec![Some("openrouter"), None], vec![]);
        let mut deps2 = FakeDeps::new(None);
        assert_eq!(
            configure_decision_model("robbie", &mut q2, &mut deps2),
            None
        );
    }

    // ---- an unknown vendor name is kept, never rewritten ------------------

    fn acme_existing() -> DecisionModelSettings {
        settings(
            "openrouter",
            Some("acme"),
            DECISION_MODEL_DEFAULT_MODEL,
            Some("https://api.acme.dev/v1"),
            "ACME_API_KEY",
            Some("sk-acme"),
            true,
            false,
        )
    }

    #[test]
    fn keep_acme_is_offered_and_preselected_and_keeping_it_asks_nothing_vendor_specific() {
        let mut q = FakeQ::new(vec![Some("custom"), Some("both"), Some("test")], vec![]);
        let mut deps = FakeDeps::new(Some(acme_existing()));
        let (update, summary) = parts_of(configure_decision_model("robbie", &mut q, &mut deps));
        assert!(q.asked_chooses[0]
            .options
            .iter()
            .any(|o| o.value == "custom"));
        assert_eq!(q.asked_chooses[0].initial.as_deref(), Some("custom"));
        assert!(q.asked_values.is_empty());
        assert_eq!(update.provider, "openrouter");
        assert_eq!(update.stated_provider.as_deref(), Some("acme"));
        assert_eq!(update.base_url.as_deref(), Some("https://api.acme.dev/v1"));
        assert_eq!(update.key_env, "ACME_API_KEY");
        assert_eq!(update.api_key, None);
        assert!(update.router.enabled);
        assert!(summary.starts_with("acme"));
    }

    #[test]
    fn keeping_it_validates_at_the_custom_endpoint_and_a_missing_key_rejects_instead_of_prompting()
    {
        let mut q = FakeQ::new(vec![Some("custom"), Some("judge"), Some("test")], vec![]);
        let mut deps = FakeDeps::new(Some(acme_existing()));
        configure_decision_model("robbie", &mut q, &mut deps);
        assert_eq!(deps.validated[0].base_url, "https://api.acme.dev/v1");

        let mut no_key = acme_existing();
        no_key.api_key = None;
        let mut q2 = FakeQ::new(vec![Some("custom"), Some("judge"), Some("test")], vec![]);
        let mut deps2 = FakeDeps::new(Some(no_key));
        let reason = rejected_of(configure_decision_model("robbie", &mut q2, &mut deps2));
        assert!(reason.contains("ACME_API_KEY"));
        assert!(q2.asked_values.is_empty());
    }

    #[test]
    fn off_keeps_the_stated_name_too() {
        let mut q = FakeQ::new(vec![Some("off")], vec![]);
        let mut deps = FakeDeps::new(Some(acme_existing()));
        let update = update_of(configure_decision_model("robbie", &mut q, &mut deps));
        assert_eq!(update.stated_provider.as_deref(), Some("acme"));
        assert_eq!(update.provider, "openrouter");
    }

    #[test]
    fn picking_openrouter_explicitly_drops_the_stated_name_and_the_custom_endpoint() {
        let mut q = FakeQ::new(
            vec![
                Some("openrouter"),
                Some(&format!("reuse:{EMBED_KEY_ENV}")),
                Some("judge"),
                Some("test"),
            ],
            vec![],
        );
        let mut deps = FakeDeps::new(Some(acme_existing()));
        let update = update_of(configure_decision_model("robbie", &mut q, &mut deps));
        assert_eq!(q.asked_chooses[0].initial.as_deref(), Some("custom"));
        assert_eq!(update.stated_provider, None);
        assert_eq!(update.provider, "openrouter");
        assert_eq!(
            update.base_url.as_deref(),
            Some(DECISION_MODEL_OPENROUTER_BASE_URL)
        );
    }

    // ---- a custom vendor with NO base_url is never probed at a guessed endpoint

    fn acme_no_url() -> DecisionModelSettings {
        settings(
            "openrouter",
            Some("acme"),
            "acme/decision-v2",
            None,
            "ACME_API_KEY",
            Some("sk-acme"),
            false,
            false,
        )
    }

    #[test]
    fn keeping_it_asks_for_the_endpoint_and_validates_only_there_openrouter_ai_never_sees_the_key()
    {
        let mut q = FakeQ::new(
            vec![Some("custom"), Some("judge"), Some("test")],
            vec![Some("https://api.acme.dev/v1/")],
        );
        let mut deps = FakeDeps::new(Some(acme_no_url()));
        let update = update_of(configure_decision_model("robbie", &mut q, &mut deps));
        assert!(q.asked_chooses[0]
            .options
            .iter()
            .any(|o| o.value == "custom"));
        let titles: Vec<&str> = q.asked_values.iter().map(|v| v.title.as_str()).collect();
        assert_eq!(titles, vec!["acme decisions API base URL (the /v1 part)"]);
        assert_eq!(deps.validated.len(), 1);
        assert_eq!(deps.validated[0].base_url, "https://api.acme.dev/v1");
        assert_eq!(deps.validated[0].api_key, "sk-acme");
        assert!(!deps
            .validated
            .iter()
            .any(|v| v.base_url.contains("openrouter.ai")));
        assert_eq!(update.stated_provider.as_deref(), Some("acme"));
        assert_eq!(update.base_url.as_deref(), Some("https://api.acme.dev/v1"));
        assert_eq!(update.key_env, "ACME_API_KEY");
        assert_eq!(update.model.as_deref(), Some("acme/decision-v2"));
        assert!(update.judge.enabled);
    }

    #[test]
    fn an_empty_endpoint_rejects_before_any_call_and_esc_cancels() {
        let mut q = FakeQ::new(
            vec![Some("custom"), Some("judge"), Some("test")],
            vec![Some("")],
        );
        let mut deps = FakeDeps::new(Some(acme_no_url()));
        let reason = rejected_of(configure_decision_model("robbie", &mut q, &mut deps));
        assert!(reason.contains("base URL is required"));
        assert!(deps.validated.is_empty());

        let mut q2 = FakeQ::new(
            vec![Some("custom"), Some("judge"), Some("test")],
            vec![None],
        );
        let mut deps2 = FakeDeps::new(Some(acme_no_url()));
        assert_eq!(
            configure_decision_model("robbie", &mut q2, &mut deps2),
            None
        );
        assert!(deps2.validated.is_empty());
    }

    #[test]
    fn a_missing_key_rejects_first_no_endpoint_question_no_call() {
        let mut existing = acme_no_url();
        existing.api_key = None;
        let mut q = FakeQ::new(
            vec![Some("custom"), Some("judge"), Some("test")],
            vec![Some("https://api.acme.dev/v1")],
        );
        let mut deps = FakeDeps::new(Some(existing));
        let reason = rejected_of(configure_decision_model("robbie", &mut q, &mut deps));
        assert!(reason.contains("ACME_API_KEY"));
        assert!(q.asked_values.is_empty());
        assert!(deps.validated.is_empty());
    }

    #[test]
    fn off_carries_the_absence_through_the_update_names_no_endpoint_to_write() {
        let mut q = FakeQ::new(vec![Some("off")], vec![]);
        let mut deps = FakeDeps::new(Some(acme_no_url()));
        let update = update_of(configure_decision_model("robbie", &mut q, &mut deps));
        assert_eq!(update.stated_provider.as_deref(), Some("acme"));
        assert_eq!(update.base_url, None);
        assert_eq!(update.key_env, "ACME_API_KEY");
    }

    // ---- a provider SWITCH never reaches into the previous provider's state

    #[test]
    fn acme_to_direct_typesafe_the_new_token_lands_in_the_default_slot_never_over_acme_api_key() {
        let mut q = FakeQ::new(
            vec![Some("typesafe"), Some("both"), Some("test")],
            vec![Some("https://api.typesafe.ai/v1"), Some("ts-token-new")],
        );
        let mut deps = FakeDeps::new(Some(acme_existing()));
        let update = update_of(configure_decision_model("robbie", &mut q, &mut deps));
        let titles: Vec<&str> = q.asked_chooses.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "Decision model for robbie",
                "What should the decision model do for robbie?",
                "Ready to test TypeSafe (typesafe/jev-1.13)?"
            ]
        );
        assert_eq!(update.provider, "typesafe");
        assert_eq!(update.stated_provider, None);
        assert_eq!(update.key_env, DECISION_MODEL_DEFAULT_KEY_ENV);
        assert_eq!(update.api_key.as_deref(), Some("ts-token-new"));
        assert_eq!(update.model.as_deref(), Some(DECISION_MODEL_DEFAULT_MODEL));
        assert_eq!(
            update.base_url.as_deref(),
            Some("https://api.typesafe.ai/v1")
        );
        assert_eq!(
            deps.validated[0].model.as_deref(),
            Some(DECISION_MODEL_DEFAULT_MODEL)
        );
    }

    #[test]
    fn acme_to_openrouter_validates_and_persists_the_default_model_not_acme_decision_v2() {
        let mut q = FakeQ::new(
            vec![
                Some("openrouter"),
                Some(&format!("reuse:{EMBED_KEY_ENV}")),
                Some("judge"),
                Some("test"),
            ],
            vec![],
        );
        let mut deps = FakeDeps::new(Some(acme_existing()));
        let update = update_of(configure_decision_model("robbie", &mut q, &mut deps));
        assert_eq!(
            deps.validated[0].model.as_deref(),
            Some(DECISION_MODEL_DEFAULT_MODEL)
        );
        assert_eq!(update.model.as_deref(), Some(DECISION_MODEL_DEFAULT_MODEL));
        assert_eq!(update.key_env, EMBED_KEY_ENV);
        assert_eq!(update.api_key, None);
    }

    #[test]
    fn openrouter_reusing_the_embeddings_key_to_direct_typesafe_does_not_store_over_the_embeddings_key(
    ) {
        let existing = settings(
            "openrouter",
            None,
            DECISION_MODEL_DEFAULT_MODEL,
            Some("https://openrouter.ai/api/v1"),
            EMBED_KEY_ENV,
            None,
            true,
            true,
        );
        let mut q = FakeQ::new(
            vec![Some("typesafe"), Some("both"), Some("test")],
            vec![Some("https://api.typesafe.ai/v1"), Some("ts-token-new")],
        );
        let mut deps = FakeDeps::new(Some(existing));
        let update = update_of(configure_decision_model("robbie", &mut q, &mut deps));
        assert_eq!(update.key_env, DECISION_MODEL_DEFAULT_KEY_ENV);
        assert_eq!(update.api_key.as_deref(), Some("ts-token-new"));
    }

    #[test]
    fn the_same_provider_keeps_its_pin() {
        let pinned = settings(
            "openrouter",
            None,
            "typesafe/jev-next",
            Some("https://openrouter.ai/api/v1"),
            EMBED_KEY_ENV,
            None,
            true,
            true,
        );
        let mut q = FakeQ::new(
            vec![
                Some("openrouter"),
                Some(&format!("reuse:{EMBED_KEY_ENV}")),
                Some("both"),
                Some("test"),
            ],
            vec![],
        );
        let mut deps = FakeDeps::new(Some(pinned));
        let update = update_of(configure_decision_model("robbie", &mut q, &mut deps));
        assert_eq!(
            deps.validated[0].model.as_deref(),
            Some("typesafe/jev-next")
        );
        assert_eq!(update.model.as_deref(), Some("typesafe/jev-next"));

        let ts = settings(
            "typesafe",
            None,
            "typesafe/jev-next",
            Some("https://api.typesafe.ai/v1"),
            "MY_TS_TOKEN",
            None,
            true,
            false,
        );
        let mut q2 = FakeQ::new(
            vec![Some("typesafe"), Some("keep"), Some("judge"), Some("test")],
            vec![Some("https://api.typesafe.ai/v1")],
        );
        let mut deps2 = FakeDeps::new(Some(ts)).env("MY_TS_TOKEN", "ts-stored");
        let update2 = update_of(configure_decision_model("robbie", &mut q2, &mut deps2));
        assert_eq!(update2.key_env, "MY_TS_TOKEN");
        assert_eq!(update2.api_key, None);
        assert_eq!(update2.model.as_deref(), Some("typesafe/jev-next"));
    }

    // ---- extra coverage of the deps seam ----------------------------------

    #[test]
    fn fetch_models_receives_the_resolved_key_and_endpoint() {
        let mut q = FakeQ::new(
            vec![
                Some("openrouter"),
                Some(&format!("reuse:{EMBED_KEY_ENV}")),
                Some("both"),
                Some("skip"),
            ],
            vec![],
        );
        let mut deps = FakeDeps::new(None);
        configure_decision_model("robbie", &mut q, &mut deps);
        assert_eq!(
            deps.fetch_calls,
            vec![(
                "openrouter".to_string(),
                "sk-or-embeddings".to_string(),
                Some(DECISION_MODEL_OPENROUTER_BASE_URL.to_string())
            )]
        );
    }

    #[test]
    fn a_typed_token_is_required_when_nothing_resolves() {
        let mut q = FakeQ::new(
            vec![Some("typesafe"), Some("both"), Some("test")],
            vec![Some("https://api.typesafe.ai/v1"), Some("  ")],
        );
        let mut deps = FakeDeps::new(None).reusable(&[]);
        let reason = rejected_of(configure_decision_model("robbie", &mut q, &mut deps));
        assert_eq!(reason, "token is required");
    }

    #[test]
    fn direct_validation_failure_without_a_test_screen_rejects_with_the_deps_error() {
        let mut q = FakeQ::new(
            vec![
                Some("openrouter"),
                Some(&format!("reuse:{EMBED_KEY_ENV}")),
                Some("both"),
                Some("test"),
            ],
            vec![],
        );
        let mut deps = FakeDeps::new(None).validate_error("model not found");
        // no test screen: the flow validates directly
        let reason = rejected_of(configure_decision_model("robbie", &mut q, &mut deps));
        assert_eq!(reason, "model not found");
    }

    #[test]
    fn test_brain_failure_retries_then_returns_rejected_when_retry_is_declined() {
        let mut q = FakeQ::new(
            vec![
                Some("openrouter"),
                Some(&format!("reuse:{EMBED_KEY_ENV}")),
                Some("both"),
                Some("test"),
                Some("test"),
            ],
            vec![],
        )
        .with_test(TestBrainOutcome::Fail {
            retry: true,
            detail: "rate limited".into(),
        })
        .with_test(TestBrainOutcome::Fail {
            retry: false,
            detail: "still failing".into(),
        });
        let mut deps = FakeDeps::new(None);
        let reason = rejected_of(configure_decision_model("robbie", &mut q, &mut deps));
        assert_eq!(reason, "test failed: still failing");
    }
}
