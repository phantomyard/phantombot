//! `engine.decisionModels` (`src/engine/decisionModels.ts`): a key check and
//! the model list for the decision model slot, for an app's own setup UI.
//!
//! The list is the one the `phantombot decision-model` wizard offers. Only the
//! built-in transports are checkable: a custom decisions provider has a
//! caller-supplied endpoint, and this takes none (no caller-directed egress).
//! Nothing is stored; the key reaches the vault only through `configure`.

use serde_json::{json, Map, Value};

use crate::config::provider_key_probe::{
    probe_key_endpoint_with, probe_provider_key, KeyProbeResult, KeyProbeStatus,
    LiveKeyProbeFetcher,
};
use crate::decision_model_cli::{fetch_decision_models_with, LiveDecisionModelsFetch};
use crate::engine_errors::{EngineError, EngineErrorCode};
use crate::js;
use crate::turn::decision_model::{DECISION_MODEL_DEFAULT_MODEL, DECISION_MODEL_TYPESAFE_BASE_URL};

const PROVIDERS: [&str; 2] = ["openrouter", "typesafe"];
const MAX_KEY_CHARS: usize = 4096;

/// `decisionModelProviders()`: the providers that serve decision models. A
/// decision model answers on the decisions API, which no other provider offers,
/// so this is the whole list.
pub fn decision_model_providers() -> Value {
    json!([
        {"id": "openrouter", "label": "OpenRouter"},
        {"id": "typesafe", "label": "TypeSafe", "defaultModel": DECISION_MODEL_DEFAULT_MODEL},
    ])
}

/// The two calls [`check_decision_model`] makes, side by side.
pub trait DecisionModelBackends: Sync {
    fn probe(&self, provider: &str, key: &str) -> KeyProbeResult;
    fn models(&self, provider: &str, key: &str) -> Vec<String>;
}

pub struct LiveDecisionModelBackends;

impl DecisionModelBackends for LiveDecisionModelBackends {
    fn probe(&self, provider: &str, key: &str) -> KeyProbeResult {
        if provider == "openrouter" {
            return probe_provider_key(provider, key, None);
        }
        // TypeSafe has no key-info endpoint; its model list authenticates (401
        // for a bad token, 403 for none), so that status is the verdict.
        probe_key_endpoint_with(
            &mut LiveKeyProbeFetcher,
            &format!("{DECISION_MODEL_TYPESAFE_BASE_URL}/models"),
            &[("Authorization".into(), format!("Bearer {key}"))],
        )
    }
    fn models(&self, provider: &str, key: &str) -> Vec<String> {
        fetch_decision_models_with(provider, key, None, &LiveDecisionModelsFetch)
    }
}

/// `DecisionModelCheck`; `status` means what it does in `providers.check`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionModelCheck {
    pub status: KeyProbeStatus,
    /// Human-readable evidence. Never contains the key.
    pub detail: String,
    /// `[]` for a rejected or missing key, so a list never reads as proof the
    /// key works; otherwise it starts with the default model.
    pub models: Vec<String>,
}

impl DecisionModelCheck {
    pub fn to_value(&self) -> Value {
        json!({"status": self.status.as_str(), "detail": self.detail, "models": self.models})
    }
}

/// `checkDecisionModel(provider, apiKey)`.
pub fn check_decision_model(
    provider: &str,
    api_key: &str,
    backends: &dyn DecisionModelBackends,
) -> Result<DecisionModelCheck, EngineError> {
    if !PROVIDERS.contains(&provider) {
        let mut details = Map::new();
        details.insert("provider".into(), json!(provider));
        return Err(EngineError::with_details(
            EngineErrorCode::InvalidArgument,
            "decision-model provider must be 'openrouter' or 'typesafe'",
            details,
        ));
    }
    if api_key.encode_utf16().count() > MAX_KEY_CHARS {
        return Err(EngineError::new(
            EngineErrorCode::InvalidArgument,
            "apiKey must be a string",
        ));
    }
    let key = js::trim(api_key);
    if key.is_empty() {
        return Ok(DecisionModelCheck {
            status: KeyProbeStatus::Unverified,
            detail: "no key to check".into(),
            models: Vec::new(),
        });
    }
    let (probe, models) = std::thread::scope(|scope| {
        let models = scope.spawn(|| backends.models(provider, key));
        let probe = backends.probe(provider, key);
        (probe, models.join().unwrap_or_default())
    });
    Ok(DecisionModelCheck {
        models: if probe.status == KeyProbeStatus::Invalid {
            Vec::new()
        } else {
            models
        },
        status: probe.status,
        detail: probe.detail,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Fake {
        status: KeyProbeStatus,
        models_fail: bool,
        calls: Mutex<Vec<(&'static str, String, String)>>,
    }

    fn fake(status: KeyProbeStatus) -> Fake {
        Fake {
            status,
            models_fail: false,
            calls: Mutex::default(),
        }
    }

    impl DecisionModelBackends for Fake {
        fn probe(&self, provider: &str, key: &str) -> KeyProbeResult {
            let call = ("probe", provider.into(), key.into());
            self.calls.lock().unwrap().push(call);
            KeyProbeResult {
                status: self.status,
                detail: "HTTP".into(),
            }
        }
        fn models(&self, provider: &str, key: &str) -> Vec<String> {
            let call = ("models", provider.into(), key.into());
            self.calls.lock().unwrap().push(call);
            if self.models_fail {
                std::panic::resume_unwind(Box::new("boom"));
            }
            vec!["typesafe/jev-1.13".into(), "liquid/d1".into()]
        }
    }

    #[test]
    fn the_provider_list_is_the_one_check_accepts() {
        let list = decision_model_providers();
        assert_eq!(
            list,
            json!([
                {"id": "openrouter", "label": "OpenRouter"},
                {"id": "typesafe", "label": "TypeSafe", "defaultModel": "typesafe/jev-1.13"},
            ])
        );
        let ids: Vec<&str> = list
            .as_array()
            .unwrap()
            .iter()
            .map(|provider| provider["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, PROVIDERS);
    }

    #[test]
    fn an_accepted_key_lists_the_decision_models() {
        let backends = fake(KeyProbeStatus::Verified);
        let check = check_decision_model("openrouter", "  sk-or-good  ", &backends).unwrap();
        assert_eq!(
            check.to_value(),
            json!({"status": "verified", "detail": "HTTP",
                "models": ["typesafe/jev-1.13", "liquid/d1"]})
        );
        // The trimmed key reaches both calls, for the provider asked for.
        let mut calls = backends.calls.into_inner().unwrap();
        calls.sort();
        let call = |kind| (kind, "openrouter".to_string(), "sk-or-good".to_string());
        assert_eq!(calls, [call("models"), call("probe")]);
    }

    #[test]
    fn only_a_rejected_key_hides_the_list() {
        let check = |status| {
            let check = check_decision_model("typesafe", "k", &fake(status)).unwrap();
            assert_eq!(check.status, status);
            check.models.len()
        };
        assert_eq!(check(KeyProbeStatus::Invalid), 0);
        assert_eq!(check(KeyProbeStatus::Unverified), 2);
    }

    #[test]
    fn a_model_list_that_blows_up_keeps_the_key_verdict() {
        let mut backends = fake(KeyProbeStatus::Verified);
        backends.models_fail = true;
        let check = check_decision_model("openrouter", "k", &backends).unwrap();
        assert_eq!(check.status, KeyProbeStatus::Verified);
        assert!(check.models.is_empty());
    }

    #[test]
    fn no_key_and_bad_arguments_make_no_request() {
        let backends = fake(KeyProbeStatus::Verified);
        let check = check_decision_model("openrouter", "   ", &backends).unwrap();
        assert_eq!(check.status, KeyProbeStatus::Unverified);
        assert_eq!(check.detail, "no key to check");
        assert!(check.models.is_empty());

        let long = "x".repeat(5000);
        for (provider, key) in [
            ("custom", "k"),
            ("OpenRouter", "k"),
            ("", "k"),
            ("openrouter", long.as_str()),
        ] {
            let error = check_decision_model(provider, key, &backends).unwrap_err();
            assert_eq!(error.code, EngineErrorCode::InvalidArgument);
        }
        assert!(backends.calls.into_inner().unwrap().is_empty());
    }
}
