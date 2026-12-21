//! Building the harness chain from config (src/harnesses/buildChain.ts) and
//! deciding which pi engine a chain id runs (src/lib/harnessReconcile.ts
//! `piEngineFor`, read-time half). `harness_spec` is the pure decision; the
//! concrete harness types (claude, pi, codex) turn a spec into a `Harness`.

use std::path::PathBuf;

use crate::config::{ClaudeHarness, CodexHarness, Config, Harnesses, PiRouting};
use crate::js;

pub const NATIVE_HARNESS_ID: &str = "native";
pub const PI_HOST_HARNESS_ID: &str = "pi-host";
pub const LEGACY_PI_HARNESS_ID: &str = "pi";
/// `ENV_PI_API_KEY` (piRouting.ts).
pub const ENV_PI_API_KEY: &str = "PHANTOMBOT_PI_API_KEY";

/// `PiEngineType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PiEngine {
    Native,
    Host,
}

/// `routingIsConfigured`: phantombot-managed routing, no local opt-out.
pub fn routing_is_configured(routing: Option<&PiRouting>) -> bool {
    let Some(r) = routing else { return false };
    if r.use_local_config == Some(true) {
        return false;
    }
    [
        &r.provider,
        &r.primary_model,
        &r.image_model,
        &r.coding_model,
    ]
    .iter()
    .any(|v| v.as_deref().is_some_and(|s| !js::trim(s).is_empty()))
}

/// `decideLegacyPi` at read time: host facts are never probed here
/// (`hostPiInstalled` / `nativeKeyResolvable` undefined).
fn decide_legacy_pi(routing_configured: bool) -> PiEngine {
    if routing_configured {
        PiEngine::Native
    } else {
        PiEngine::Host
    }
}

/// `piEngineFor`: the engine a chain id runs, or None when it is not a pi id.
pub fn pi_engine_for(h: &Harnesses, id: &str) -> Option<PiEngine> {
    match id {
        NATIVE_HARNESS_ID => return Some(PiEngine::Native),
        PI_HOST_HARNESS_ID => return Some(PiEngine::Host),
        LEGACY_PI_HARNESS_ID => {
            return Some(decide_legacy_pi(routing_is_configured(
                h.pi.routing.as_ref(),
            )))
        }
        _ => {}
    }
    let inst = h.instances.as_ref()?.get(id)?;
    match inst.kind.as_str() {
        NATIVE_HARNESS_ID => Some(PiEngine::Native),
        PI_HOST_HARNESS_ID => Some(PiEngine::Host),
        LEGACY_PI_HARNESS_ID => Some(decide_legacy_pi(routing_is_configured(
            inst.routing.as_ref(),
        ))),
        _ => None,
    }
}

/// `piInstanceSecretName`.
pub fn pi_instance_secret_name(id: &str) -> String {
    let mut out = String::from("PHANTOMBOT_PI_API_KEY_");
    let mut in_run = false;
    for c in id.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_uppercase());
            in_run = false;
        } else if !in_run {
            out.push('_');
            in_run = true;
        }
    }
    out
}

/// `nativeApiKeyNameFor`: the vault key a chain id's embedded engine reads.
pub fn native_api_key_name_for(config: &Config, id: &str) -> Option<String> {
    if pi_engine_for(&config.harnesses, id) != Some(PiEngine::Native) {
        return None;
    }
    let named = config
        .harnesses
        .instances
        .as_ref()
        .is_some_and(|i| i.contains_key(id));
    Some(if named {
        pi_instance_secret_name(id)
    } else {
        ENV_PI_API_KEY.to_string()
    })
}

/// `harnessChainIds`: the persona's own chain when non-empty, else the host's.
pub fn harness_chain_ids<'a>(config: &'a Config, persona: Option<&str>) -> &'a [String] {
    if let Some(p) = persona {
        if let Some(own) = config.harnesses.personas.as_ref().and_then(|m| m.get(p)) {
            if !own.is_empty() {
                return own;
            }
        }
    }
    &config.harnesses.chain
}

/// The Jev brain-swap router threaded into a pi harness (issue #597).
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionModelRouter {
    pub base_url: String,
    pub model: String,
    pub key_env: String,
    pub timeout_ms: u64,
    pub personas_dir: PathBuf,
}

/// The constructor arguments of `PiHarness`.
#[derive(Debug, Clone, PartialEq)]
pub struct PiSpec {
    pub id: String,
    pub bin: String,
    pub routing: Option<PiRouting>,
    pub engine: PiEngine,
    pub max_old_space_mb: Option<u64>,
    /// Named instances read their own suffixed key; None = ENV_PI_API_KEY.
    pub api_key_env: Option<String>,
    pub decision_model_router: Option<DecisionModelRouter>,
}

/// What `buildHarness` would construct for one chain id.
#[derive(Debug, Clone, PartialEq)]
pub enum HarnessSpec {
    Claude(ClaudeHarness),
    Codex(CodexHarness),
    Pi(Box<PiSpec>),
}

/// `buildHarness`, minus construction: None when the id is unknown.
pub fn harness_spec(config: &Config, id: &str) -> Option<HarnessSpec> {
    let h = &config.harnesses;
    if id == "claude" {
        return Some(HarnessSpec::Claude(h.claude.clone()));
    }
    if id == "codex" {
        return Some(HarnessSpec::Codex(h.codex.clone().unwrap_or(
            CodexHarness {
                bin: "codex".into(),
                model: String::new(),
            },
        )));
    }
    let engine = pi_engine_for(h, id)?;
    let instance = h.instances.as_ref().and_then(|i| i.get(id));
    let (bin, routing) = match instance {
        Some(i) => (i.bin.clone(), i.routing.clone()),
        None => (h.pi.bin.clone(), h.pi.routing.clone()),
    };
    let decision_model_router = config.jev.as_ref().and_then(|j| {
        if !j.router.enabled {
            return None;
        }
        Some(DecisionModelRouter {
            base_url: j.base_url.clone()?,
            model: j.model.clone(),
            key_env: j.key_env.clone(),
            timeout_ms: j.router.timeout_ms,
            personas_dir: config.personas_dir.clone(),
        })
    });
    Some(HarnessSpec::Pi(Box::new(PiSpec {
        id: id.to_string(),
        bin,
        routing,
        engine,
        max_old_space_mb: instance
            .and_then(|i| i.max_old_space_mb)
            .or(h.pi.max_old_space_mb),
        api_key_env: instance.map(|_| pi_instance_secret_name(id)),
        decision_model_router,
    })))
}

/// `buildHarnessChain`, minus construction: unknown ids are warned on `err`
/// and skipped. An empty result means "no harnesses configured" (exit 2).
pub fn chain_specs(
    config: &Config,
    err: &mut dyn std::io::Write,
    persona: Option<&str>,
) -> Vec<HarnessSpec> {
    let mut out = Vec::new();
    for id in harness_chain_ids(config, persona) {
        match harness_spec(config, id) {
            Some(s) => out.push(s),
            None => {
                let _ = writeln!(err, "warning: unknown harness '{id}', skipping");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::HarnessInstance;
    use std::collections::BTreeMap;

    #[test]
    fn instance_secret_name_collapses_runs() {
        assert_eq!(
            pi_instance_secret_name("pi-primary"),
            "PHANTOMBOT_PI_API_KEY_PI_PRIMARY"
        );
        assert_eq!(
            pi_instance_secret_name("a--b.c"),
            "PHANTOMBOT_PI_API_KEY_A_B_C"
        );
        assert_eq!(pi_instance_secret_name("x-"), "PHANTOMBOT_PI_API_KEY_X_");
    }

    #[test]
    fn routing_configured_needs_a_non_blank_field_and_no_opt_out() {
        assert!(!routing_is_configured(None));
        let mut r = PiRouting {
            provider: Some("  ".into()),
            ..Default::default()
        };
        assert!(!routing_is_configured(Some(&r)));
        r.coding_model = Some("m".into());
        assert!(routing_is_configured(Some(&r)));
        r.use_local_config = Some(true);
        assert!(!routing_is_configured(Some(&r)));
        // base_url alone is not routing (TS key list omits it).
        let b = PiRouting {
            base_url: Some("https://x".into()),
            ..Default::default()
        };
        assert!(!routing_is_configured(Some(&b)));
    }

    fn harnesses() -> Harnesses {
        let mut instances = BTreeMap::new();
        instances.insert(
            "pi-primary".into(),
            HarnessInstance {
                kind: "native".into(),
                bin: "pi".into(),
                routing: None,
                max_old_space_mb: Some(512),
            },
        );
        instances.insert(
            "old".into(),
            HarnessInstance {
                kind: "pi".into(),
                bin: "pi".into(),
                routing: None,
                max_old_space_mb: None,
            },
        );
        instances.insert(
            "weird".into(),
            HarnessInstance {
                kind: "gemini".into(),
                bin: "g".into(),
                routing: None,
                max_old_space_mb: None,
            },
        );
        Harnesses {
            chain: vec![],
            personas: None,
            own_bins: None,
            instances: Some(instances),
            claude: ClaudeHarness {
                bin: "claude".into(),
                model: String::new(),
                fallback_model: String::new(),
            },
            pi: Default::default(),
            codex: None,
        }
    }

    #[test]
    fn engine_resolution_matches_ts() {
        let h = harnesses();
        assert_eq!(pi_engine_for(&h, "native"), Some(PiEngine::Native));
        assert_eq!(pi_engine_for(&h, "pi-host"), Some(PiEngine::Host));
        assert_eq!(pi_engine_for(&h, "pi"), Some(PiEngine::Host));
        assert_eq!(pi_engine_for(&h, "pi-primary"), Some(PiEngine::Native));
        assert_eq!(pi_engine_for(&h, "old"), Some(PiEngine::Host));
        assert_eq!(pi_engine_for(&h, "weird"), None);
        assert_eq!(pi_engine_for(&h, "claude"), None);
        let mut routed = h.clone();
        routed.pi.routing = Some(PiRouting {
            provider: Some("openrouter".into()),
            ..Default::default()
        });
        assert_eq!(pi_engine_for(&routed, "pi"), Some(PiEngine::Native));
    }
}
