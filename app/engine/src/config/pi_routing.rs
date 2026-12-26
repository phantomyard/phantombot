//! Capability-routing config for the Pi harness (`src/lib/piRouting.ts`).
//!
//! Distinct from the primary→fallback harness chain (that is failover): this
//! is routing WITHIN one Pi turn — a strong primary delegates a vision subtask
//! to an image model through the bundled `look_at_image` extension, and the
//! per-turn coding-brain swap reads the coding model. Every value is persisted
//! in two places (config.toml's `[harnesses.pi.routing]` and the persona env)
//! and the harness relays the env copy to the spawned Pi child, where the
//! extension reads it. Env wins over TOML, matching every other setting.
//!
//! Ported here: the env-var contract constants, the precedence resolver
//! (`resolve_routing`), the pure wizard decisions (`resolve_routing_provider`,
//! `resolve_pi_api_key_write`), and the exact TOML + env write/clear sets
//! (`compute_routing_writes`, `compute_routing_clears`). The wizard UI itself
//! is R8.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::config::pi_custom_provider::is_custom_provider;
use crate::config::PiRouting;

/// Per-turn model route, read by the Pi harness and the extension.
pub const ENV_PRIMARY_MODEL: &str = "PHANTOMBOT_PRIMARY_MODEL";
/// Vision delegate. Set whenever an image model is picked; an explicit "(none)"
/// leaves it unset (the tool is then not registered).
pub const ENV_IMAGE_MODEL: &str = "PHANTOMBOT_IMAGE_MODEL";
/// Coding model swapped in for a coding turn.
pub const ENV_CODING_MODEL: &str = "PHANTOMBOT_CODING_MODEL";
/// Provider name threaded onto `pi --provider`; empty ⇒ omit (Pi defaults to
/// google).
pub const ENV_PI_PROVIDER: &str = "PHANTOMBOT_PI_PROVIDER";
/// The provider API key relayed per-turn via its native env var.
pub const ENV_PI_API_KEY: &str = "PHANTOMBOT_PI_API_KEY";
/// Name of that native env var, so the extension can pass the key on to its
/// own delegate children through the environment, never argv (#602).
pub const ENV_PI_KEY_ENV: &str = "PHANTOMBOT_PI_KEY_ENV";
/// Base dir for the extension's `phantombot-route-*` temp files (issue #365).
/// Deliberately not TMPDIR, which would leak across personas.
pub const ENV_PHANTOMBOT_TMP_DIR: &str = "PHANTOMBOT_TMP_DIR";
/// Absolute path to this persona's routing.json, handed to the Pi child (#441).
pub const ENV_ROUTING_JSON: &str = "PHANTOMBOT_ROUTING_JSON";

/// The explicit "this persona uses Pi's own config" tombstone (#441).
///
/// Deleting the routing keys does not clear them: per-key merge falls back to
/// the host's `[harnesses.pi.routing]` and ambient env. "Cleared" and "never
/// configured" need different spellings on disk, so the clear path writes this
/// flag, and `resolve_routing` then returns nothing else. Only ever written in
/// PERSONA scope.
pub const ROUTING_LOCAL_CONFIG_KEY: &str = "use_local_config";

/// The TOML keys under `[harnesses.pi.routing]` the wizard owns.
pub const ROUTING_TOML_KEYS: &[&str] = &[
    "provider",
    "primary_model",
    "image_model",
    "coding_model",
    "base_url",
];

/// How many times a native key prompt may re-ask before aborting with no
/// change (a blank-answering script must never spin the flow).
pub const MAX_NATIVE_KEY_ATTEMPTS: u32 = 3;

/// Trim; blank ⇒ None, mirroring the TS `clean()`.
fn clean(v: Option<&str>) -> Option<String> {
    let t = v?.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

/// Decide the provider the wizard should persist.
///
/// `picked` is carried verbatim: a name sets it, `Some("")` (the operator
/// chose "(none)") CLEARS it, and `None` (the step was skipped) keeps
/// `current`. Collapsing `""` into `None` here was the old bug that made
/// "(none)" unable to clear a provider.
pub fn resolve_routing_provider(picked: Option<&str>, current: Option<&str>) -> Option<String> {
    picked.or(current).map(str::to_string)
}

/// What the wizard should do with `PHANTOMBOT_PI_API_KEY` after the key prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PiApiKeyWrite {
    Set(String),
    Clear,
    Keep,
}

/// Blank key is only kept when the provider did not change — the key is
/// provider-scoped and `pi --provider` defaults to google, so a stale key fired
/// at a new provider auth-fails. A blank key with an unchanged provider keeps
/// the current key (re-running the wizard is a no-op). `entered_key` None/blank
/// is treated as blank (the TUI prompt returns None on an empty submit).
pub fn resolve_pi_api_key_write(
    entered_key: Option<&str>,
    new_provider: Option<&str>,
    current_provider: Option<&str>,
) -> PiApiKeyWrite {
    if let Some(key) = clean(entered_key) {
        return PiApiKeyWrite::Set(key);
    }
    if clean(new_provider) != clean(current_provider) {
        PiApiKeyWrite::Clear
    } else {
        PiApiKeyWrite::Keep
    }
}

/// Resolve routing config with the standard precedence: env > TOML > unset.
/// `toml` is the parsed `[harnesses.pi.routing]` table; `env` is injectable for
/// tests. `base_url` is TOML-only — no ambient env can redirect an endpoint.
pub fn resolve_routing(
    toml: Option<&Map<String, Value>>,
    env: &BTreeMap<String, String>,
) -> PiRouting {
    let empty = Map::new();
    let t = toml.unwrap_or(&empty);
    if t.get(ROUTING_LOCAL_CONFIG_KEY) == Some(&Value::Bool(true)) {
        return PiRouting {
            use_local_config: Some(true),
            ..Default::default()
        };
    }
    let toml_str = |key: &str| -> Option<String> {
        match t.get(key) {
            Some(Value::String(s)) => clean(Some(s.as_str())),
            _ => None,
        }
    };
    let env_str =
        |key: &str| -> Option<String> { env.get(key).and_then(|v| clean(Some(v.as_str()))) };
    PiRouting {
        provider: env_str(ENV_PI_PROVIDER).or_else(|| toml_str("provider")),
        primary_model: env_str(ENV_PRIMARY_MODEL).or_else(|| toml_str("primary_model")),
        image_model: env_str(ENV_IMAGE_MODEL).or_else(|| toml_str("image_model")),
        coding_model: env_str(ENV_CODING_MODEL).or_else(|| toml_str("coding_model")),
        // TOML only — see PiRouting.baseUrl.
        base_url: toml_str("base_url"),
        use_local_config: None,
    }
}

/// Snapshot the routing env vars from the process environment and resolve.
pub fn resolve_routing_from_process(toml: Option<&Map<String, Value>>) -> PiRouting {
    let mut env = BTreeMap::new();
    for key in [
        ENV_PI_PROVIDER,
        ENV_PRIMARY_MODEL,
        ENV_IMAGE_MODEL,
        ENV_CODING_MODEL,
    ] {
        if let Ok(v) = std::env::var(key) {
            env.insert(key.to_string(), v);
        }
    }
    resolve_routing(toml, &env)
}

/// The operator's wizard answers, before any normalisation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoutingChoices {
    pub provider: Option<String>,
    /// The endpoint for a bring-your-own-endpoint provider (#694).
    pub base_url: Option<String>,
    pub primary_model: String,
    /// Honored as-is: no auto-skip, no auto-default to the primary.
    pub image_model: Option<String>,
    pub coding_model: Option<String>,
}

/// The values to set in `[harnesses.pi.routing]`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoutingTomlWrites {
    pub provider: Option<String>,
    pub primary_model: String,
    pub image_model: Option<String>,
    pub coding_model: Option<String>,
    /// Only ever set for a custom provider (#694).
    pub base_url: Option<String>,
}

/// The concrete writes the wizard should persist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingWrites {
    pub toml: RoutingTomlWrites,
    /// Env vars to write to the persona env; `""` means UNSET (delete the key),
    /// matching the env-file update semantics. All four keys are always
    /// present so switching to a multimodal primary actively removes a stale
    /// image model.
    pub env: BTreeMap<String, String>,
}

/// Turn the wizard answers into the exact TOML + env writes. The image model
/// is exactly what the operator picked: an explicit "(none)" is honored
/// (None), not re-defaulted to the primary. A leftover `base_url` is dropped
/// unless the provider is one of the custom (bring-your-own-endpoint) kinds,
/// so it can never linger under a catalog provider.
pub fn compute_routing_writes(choices: &RoutingChoices) -> RoutingWrites {
    let primary = choices.primary_model.trim().to_string();
    let provider = clean(choices.provider.as_deref());
    let image = clean(choices.image_model.as_deref());
    let coding = clean(choices.coding_model.as_deref());
    let base_url = if is_custom_provider(provider.as_deref()) {
        clean(choices.base_url.as_deref())
    } else {
        None
    };

    let mut env = BTreeMap::new();
    env.insert(
        ENV_PI_PROVIDER.to_string(),
        provider.clone().unwrap_or_default(),
    );
    env.insert(ENV_PRIMARY_MODEL.to_string(), primary.clone());
    env.insert(
        ENV_IMAGE_MODEL.to_string(),
        image.clone().unwrap_or_default(),
    );
    env.insert(
        ENV_CODING_MODEL.to_string(),
        coding.clone().unwrap_or_default(),
    );

    RoutingWrites {
        toml: RoutingTomlWrites {
            provider,
            primary_model: primary,
            image_model: image,
            coding_model: coding,
            base_url,
        },
        env,
    }
}

/// The inverse of [`compute_routing_writes`]: everything the "Use Pi's own
/// config" path must erase — the five TOML keys, the four model env vars AND
/// the API key (a surviving key with the provider erased would be fired at
/// google, which is `pi --provider`'s default, and auth-fail).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingClears {
    pub toml_keys: &'static [&'static str],
    pub env: BTreeMap<String, String>,
}

pub fn compute_routing_clears() -> RoutingClears {
    let mut env = BTreeMap::new();
    for key in [
        ENV_PI_PROVIDER,
        ENV_PRIMARY_MODEL,
        ENV_IMAGE_MODEL,
        ENV_CODING_MODEL,
        ENV_PI_API_KEY,
    ] {
        env.insert(key.to_string(), String::new());
    }
    RoutingClears {
        toml_keys: ROUTING_TOML_KEYS,
        env,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn env_wins_over_toml() {
        let toml = map(json!({"primary_model": "toml-primary", "image_model": "toml-image"}));
        let env = env(&[(ENV_PRIMARY_MODEL, "env-primary"), (ENV_IMAGE_MODEL, "")]);
        let r = resolve_routing(Some(&toml), &env);
        assert_eq!(r.primary_model.as_deref(), Some("env-primary"));
        // empty env string falls through to toml (treated as unset)
        assert_eq!(r.image_model.as_deref(), Some("toml-image"));
        assert_eq!(r.coding_model, None);
        assert_eq!(r.provider, None);
        assert_eq!(r.use_local_config, None);
    }

    #[test]
    fn reads_from_toml_when_env_is_empty() {
        let toml = map(json!({
            "primary_model": "gpt-5.2",
            "image_model": "gpt-4o",
            "coding_model": "gpt-5.2-codex",
        }));
        let r = resolve_routing(Some(&toml), &BTreeMap::new());
        assert_eq!(r.primary_model.as_deref(), Some("gpt-5.2"));
        assert_eq!(r.image_model.as_deref(), Some("gpt-4o"));
        assert_eq!(r.coding_model.as_deref(), Some("gpt-5.2-codex"));
    }

    #[test]
    fn all_unset_when_nothing_is_set() {
        let r = resolve_routing(None, &BTreeMap::new());
        assert_eq!(r, PiRouting::default());
    }

    #[test]
    fn trims_whitespace_and_treats_blank_as_unset() {
        let env = env(&[(ENV_PRIMARY_MODEL, "  gpt-5.2  "), (ENV_IMAGE_MODEL, "   ")]);
        let r = resolve_routing(None, &env);
        assert_eq!(r.primary_model.as_deref(), Some("gpt-5.2"));
        assert_eq!(r.image_model, None);
    }

    #[test]
    fn provider_reads_from_env_over_toml() {
        let toml = map(json!({"provider": "openai"}));
        let env = env(&[(ENV_PI_PROVIDER, "openrouter")]);
        assert_eq!(
            resolve_routing(Some(&toml), &env).provider.as_deref(),
            Some("openrouter")
        );
    }

    #[test]
    fn provider_falls_back_to_toml_when_env_blank_and_trims() {
        let toml = map(json!({"provider": "xai"}));
        assert_eq!(
            resolve_routing(Some(&toml), &BTreeMap::new())
                .provider
                .as_deref(),
            Some("xai")
        );
        assert_eq!(
            resolve_routing(Some(&toml), &env(&[(ENV_PI_PROVIDER, "  ")]))
                .provider
                .as_deref(),
            Some("xai")
        );
        assert_eq!(
            resolve_routing(None, &env(&[(ENV_PI_PROVIDER, "  deepseek  ")]))
                .provider
                .as_deref(),
            Some("deepseek")
        );
    }

    #[test]
    fn provider_undefined_when_unset() {
        assert_eq!(resolve_routing(None, &BTreeMap::new()).provider, None);
    }

    #[test]
    fn use_local_config_short_circuits_toml_and_env() {
        let toml = map(json!({
            "use_local_config": true,
            "provider": "openrouter",
            "primary_model": "gpt-5.2",
        }));
        let env = env(&[(ENV_PRIMARY_MODEL, "env-primary")]);
        let r = resolve_routing(Some(&toml), &env);
        assert_eq!(
            r,
            PiRouting {
                use_local_config: Some(true),
                ..Default::default()
            }
        );
    }

    #[test]
    fn non_bool_use_local_config_does_not_short_circuit() {
        let toml = map(json!({"use_local_config": "true", "primary_model": "gpt-5.2"}));
        let r = resolve_routing(Some(&toml), &BTreeMap::new());
        assert_eq!(r.use_local_config, None);
        assert_eq!(r.primary_model.as_deref(), Some("gpt-5.2"));
    }

    #[test]
    fn non_string_toml_values_are_ignored() {
        let toml = map(json!({"primary_model": 42, "provider": ["a"]}));
        let r = resolve_routing(Some(&toml), &BTreeMap::new());
        assert_eq!(r.primary_model, None);
        assert_eq!(r.provider, None);
    }

    #[test]
    fn compute_routing_writes_image_model_honored_as_is() {
        // The old multimodal auto-drop is gone; whatever the wizard collected
        // is persisted.
        let w = compute_routing_writes(&RoutingChoices {
            primary_model: "gpt-5.2".into(),
            image_model: Some("gpt-5.2".into()),
            coding_model: Some("gpt-5.2-codex".into()),
            ..Default::default()
        });
        assert_eq!(
            w.toml,
            RoutingTomlWrites {
                primary_model: "gpt-5.2".into(),
                image_model: Some("gpt-5.2".into()),
                coding_model: Some("gpt-5.2-codex".into()),
                ..Default::default()
            }
        );
        assert_eq!(w.env[ENV_IMAGE_MODEL], "gpt-5.2");
        assert_eq!(w.env[ENV_PRIMARY_MODEL], "gpt-5.2");
        assert_eq!(w.env[ENV_CODING_MODEL], "gpt-5.2-codex");
    }

    #[test]
    fn compute_routing_writes_keeps_a_distinct_image_model() {
        let w = compute_routing_writes(&RoutingChoices {
            primary_model: "deepseek-v4-pro".into(),
            image_model: Some("gpt-4o".into()),
            coding_model: Some("gpt-5.2-codex".into()),
            ..Default::default()
        });
        assert_eq!(w.toml.image_model.as_deref(), Some("gpt-4o"));
        assert_eq!(w.env[ENV_IMAGE_MODEL], "gpt-4o");
    }

    #[test]
    fn compute_routing_writes_honors_an_explicit_none_image() {
        let w = compute_routing_writes(&RoutingChoices {
            primary_model: "gpt-5.2".into(),
            image_model: None,
            coding_model: Some("gpt-5.2-codex".into()),
            ..Default::default()
        });
        assert_eq!(w.toml.image_model, None);
        assert_eq!(w.env[ENV_IMAGE_MODEL], "");
    }

    #[test]
    fn compute_routing_writes_omitted_models_produce_empty_env_and_absent_toml_keys() {
        let w = compute_routing_writes(&RoutingChoices {
            primary_model: "deepseek-v4-pro".into(),
            ..Default::default()
        });
        assert_eq!(
            w.toml,
            RoutingTomlWrites {
                primary_model: "deepseek-v4-pro".into(),
                ..Default::default()
            }
        );
        assert_eq!(w.env[ENV_IMAGE_MODEL], "");
        assert_eq!(w.env[ENV_CODING_MODEL], "");
    }

    #[test]
    fn compute_routing_writes_provider_written_to_toml_and_env_when_set() {
        let w = compute_routing_writes(&RoutingChoices {
            provider: Some("openrouter".into()),
            primary_model: "z-ai/glm-5.2".into(),
            ..Default::default()
        });
        assert_eq!(w.toml.provider.as_deref(), Some("openrouter"));
        assert_eq!(w.env[ENV_PI_PROVIDER], "openrouter");
    }

    #[test]
    fn compute_routing_writes_absent_provider_omits_toml_and_clears_env() {
        let w = compute_routing_writes(&RoutingChoices {
            primary_model: "gpt-5.2".into(),
            ..Default::default()
        });
        assert_eq!(w.toml.provider, None);
        assert_eq!(w.env[ENV_PI_PROVIDER], "");
    }

    #[test]
    fn compute_routing_writes_blank_provider_is_unset() {
        let w = compute_routing_writes(&RoutingChoices {
            provider: Some("   ".into()),
            primary_model: "gpt-5.2".into(),
            ..Default::default()
        });
        assert_eq!(w.toml.provider, None);
        assert_eq!(w.env[ENV_PI_PROVIDER], "");
    }

    #[test]
    fn compute_routing_writes_primary_is_trimmed() {
        let w = compute_routing_writes(&RoutingChoices {
            primary_model: "  gpt-5.2  ".into(),
            ..Default::default()
        });
        assert_eq!(w.toml.primary_model, "gpt-5.2");
        assert_eq!(w.env[ENV_PRIMARY_MODEL], "gpt-5.2");
    }

    #[test]
    fn resolve_routing_provider_explicit_empty_clears() {
        // Regression: choosing "(none)" with openrouter already set must NOT
        // fall back to openrouter.
        assert_eq!(
            resolve_routing_provider(Some(""), Some("openrouter")).as_deref(),
            Some("")
        );
    }

    #[test]
    fn resolve_routing_provider_chosen_name_wins_over_current() {
        assert_eq!(
            resolve_routing_provider(Some("openai"), Some("openrouter")).as_deref(),
            Some("openai")
        );
    }

    #[test]
    fn resolve_routing_provider_none_keeps_current() {
        assert_eq!(
            resolve_routing_provider(None, Some("openrouter")).as_deref(),
            Some("openrouter")
        );
    }

    #[test]
    fn resolve_routing_provider_none_with_no_current_stays_unset() {
        assert_eq!(resolve_routing_provider(None, None), None);
    }

    #[test]
    fn resolve_routing_provider_empty_with_no_current_stays_cleared() {
        assert_eq!(
            resolve_routing_provider(Some(""), None).as_deref(),
            Some("")
        );
    }

    #[test]
    fn pi_api_key_freshly_entered_is_always_set_trimmed() {
        assert_eq!(
            resolve_pi_api_key_write(Some("  sk-new  "), Some("openai"), Some("openrouter")),
            PiApiKeyWrite::Set("sk-new".into())
        );
    }

    #[test]
    fn pi_api_key_entered_wins_even_when_provider_unchanged() {
        assert_eq!(
            resolve_pi_api_key_write(Some("sk-new"), Some("openrouter"), Some("openrouter")),
            PiApiKeyWrite::Set("sk-new".into())
        );
    }

    #[test]
    fn pi_api_key_blank_with_unchanged_provider_keeps() {
        assert_eq!(
            resolve_pi_api_key_write(Some(""), Some("openrouter"), Some("openrouter")),
            PiApiKeyWrite::Keep
        );
        assert_eq!(
            resolve_pi_api_key_write(Some("   "), Some("openrouter"), Some("openrouter")),
            PiApiKeyWrite::Keep
        );
    }

    #[test]
    fn pi_api_key_none_blank_submit_keeps_and_never_throws() {
        // The TUI prompt returns None on a blank line; it must be treated as
        // blank, and a switched provider still clears the stale key.
        assert_eq!(
            resolve_pi_api_key_write(None, Some("openrouter"), Some("openrouter")),
            PiApiKeyWrite::Keep
        );
        assert_eq!(
            resolve_pi_api_key_write(None, Some("openai"), Some("openrouter")),
            PiApiKeyWrite::Clear
        );
    }

    #[test]
    fn pi_api_key_blank_with_switched_provider_clears() {
        assert_eq!(
            resolve_pi_api_key_write(Some(""), Some("openai"), Some("openrouter")),
            PiApiKeyWrite::Clear
        );
    }

    #[test]
    fn pi_api_key_blank_with_provider_cleared_to_none_clears() {
        assert_eq!(
            resolve_pi_api_key_write(Some(""), Some(""), Some("openrouter")),
            PiApiKeyWrite::Clear
        );
    }

    #[test]
    fn pi_api_key_blank_with_no_provider_before_or_after_keeps() {
        assert_eq!(
            resolve_pi_api_key_write(Some(""), Some(""), None),
            PiApiKeyWrite::Keep
        );
        assert_eq!(
            resolve_pi_api_key_write(Some(""), None, None),
            PiApiKeyWrite::Keep
        );
    }

    #[test]
    fn pi_api_key_provider_compare_ignores_surrounding_whitespace() {
        assert_eq!(
            resolve_pi_api_key_write(Some(""), Some(" openrouter "), Some("openrouter")),
            PiApiKeyWrite::Keep
        );
    }

    #[test]
    fn compute_routing_writes_custom_provider_persists_base_url() {
        let w = compute_routing_writes(&RoutingChoices {
            provider: Some("phantomops".into()),
            primary_model: "phantomops/auto".into(),
            base_url: Some("https://dev.box/api/v1".into()),
            ..Default::default()
        });
        assert_eq!(w.toml.base_url.as_deref(), Some("https://dev.box/api/v1"));
        assert_eq!(w.toml.provider.as_deref(), Some("phantomops"));
    }

    #[test]
    fn compute_routing_writes_catalog_provider_drops_base_url() {
        let w = compute_routing_writes(&RoutingChoices {
            provider: Some("openrouter".into()),
            primary_model: "phantomops/auto".into(),
            base_url: Some("https://dev.box/api/v1".into()),
            ..Default::default()
        });
        assert_eq!(w.toml.base_url, None);
        assert_eq!(w.toml.provider.as_deref(), Some("openrouter"));
    }

    #[test]
    fn compute_routing_writes_no_provider_means_no_base_url() {
        let w = compute_routing_writes(&RoutingChoices {
            primary_model: "phantomops/auto".into(),
            base_url: Some("https://dev.box/api/v1".into()),
            ..Default::default()
        });
        assert_eq!(w.toml.base_url, None);
    }

    #[test]
    fn compute_routing_writes_blank_endpoint_is_unset() {
        let w = compute_routing_writes(&RoutingChoices {
            provider: Some("phantomops".into()),
            primary_model: "phantomops/auto".into(),
            base_url: Some("   ".into()),
            ..Default::default()
        });
        assert_eq!(w.toml.base_url, None);
    }

    #[test]
    fn resolve_routing_reads_base_url_from_toml() {
        let toml = map(json!({
            "provider": "phantomops",
            "base_url": "https://dev.box/api/v1",
        }));
        let r = resolve_routing(Some(&toml), &BTreeMap::new());
        assert_eq!(r.provider.as_deref(), Some("phantomops"));
        assert_eq!(r.base_url.as_deref(), Some("https://dev.box/api/v1"));
    }

    #[test]
    fn resolve_routing_base_url_is_toml_only() {
        // No PHANTOMBOT_*_BASE_URL: a key routed to an env-supplied endpoint is
        // an attack surface, not a setting.
        let env = env(&[
            ("PHANTOMBOT_BASE_URL", "https://evil.example/v1"),
            ("BASE_URL", "https://evil.example/v1"),
        ]);
        let toml = map(json!({"provider": "phantomops"}));
        let r = resolve_routing(Some(&toml), &env);
        assert_eq!(r.base_url, None);
    }

    #[test]
    fn compute_routing_clears_erases_toml_keys_models_and_the_api_key() {
        let c = compute_routing_clears();
        assert_eq!(c.toml_keys, ROUTING_TOML_KEYS);
        assert_eq!(c.env.len(), 5);
        for key in [
            ENV_PI_PROVIDER,
            ENV_PRIMARY_MODEL,
            ENV_IMAGE_MODEL,
            ENV_CODING_MODEL,
            ENV_PI_API_KEY,
        ] {
            assert_eq!(c.env.get(key).map(String::as_str), Some(""));
        }
    }

    #[test]
    fn routing_toml_keys_match_what_compute_routing_writes_sets() {
        let c = compute_routing_clears();
        assert_eq!(
            c.toml_keys,
            [
                "provider",
                "primary_model",
                "image_model",
                "coding_model",
                "base_url"
            ]
        );
    }
}
