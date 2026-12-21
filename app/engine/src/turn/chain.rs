//! Building the harness chain from config (src/harnesses/buildChain.ts) and
//! deciding which pi engine a chain id runs (src/lib/harnessReconcile.ts
//! `piEngineFor`, read-time half). `harness_spec` is the pure decision; the
//! concrete harness types (claude, pi, codex) turn a spec into a `Harness`.

use std::path::PathBuf;
use std::sync::Arc;

use crate::config::{ClaudeHarness, CodexHarness, Config, Harnesses, PiRouting};
use crate::js;
use crate::turn::claude::{ClaudeHarness as ClaudeImpl, ClaudeHarnessConfig};
use crate::turn::codex::{CodexHarness as CodexImpl, CodexHarnessConfig};
use crate::turn::harness::Harness;
use crate::turn::pi::{PiHarness, PiHarnessConfig, PiMode};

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
    match persona {
        Some(p) => config.chain_for(p),
        None => &config.harnesses.chain,
    }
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

/// `buildHarness` (buildChain.ts): construct one chain id's harness, or
/// `None` when the id is unknown. Shared by the chain builder and the brain
/// probe so a probed harness is constructed exactly like a real turn's.
pub fn build_harness(config: &Config, id: &str) -> Option<Arc<dyn Harness>> {
    match harness_spec(config, id)? {
        HarnessSpec::Claude(c) => Some(Arc::new(ClaudeImpl::new(ClaudeHarnessConfig {
            bin: c.bin,
            model: c.model,
            fallback_model: c.fallback_model,
            reasoning_replay: None,
        }))),
        HarnessSpec::Codex(c) => Some(Arc::new(CodexImpl::new(CodexHarnessConfig {
            bin: c.bin,
            model: c.model,
            reasoning_replay: None,
        }))),
        HarnessSpec::Pi(spec) => Some(Arc::new(PiHarness::new(PiHarnessConfig {
            id: Some(spec.id.clone()),
            bin: spec.bin.clone(),
            mode: Some(match spec.engine {
                PiEngine::Native => PiMode::Native,
                PiEngine::Host => PiMode::Host,
            }),
            command: None,
            routing: spec.routing.clone(),
            api_key_env: spec.api_key_env.clone(),
            max_old_space_mb: spec.max_old_space_mb,
            decision_model_router: spec.decision_model_router.clone(),
            reasoning_replay: None,
        }))),
    }
}

/// `buildHarnessChain` (buildChain.ts): the persona's chain ids built in order;
/// unknown ids warn on `err` and are skipped. Empty means "no harnesses
/// configured" (the callers exit 2 with a hint).
pub fn build_harness_chain(
    config: &Config,
    err: &mut dyn std::io::Write,
    persona: Option<&str>,
) -> Vec<Arc<dyn Harness>> {
    let mut out = Vec::new();
    for id in harness_chain_ids(config, persona) {
        match build_harness(config, id) {
            Some(h) => out.push(h),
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

    fn chain_config(chain: &[&str], persona_chain: Option<(&str, &[&str])>) -> Config {
        let mut h = harnesses();
        h.chain = chain.iter().map(|s| s.to_string()).collect();
        if let Some((p, ids)) = persona_chain {
            let mut m = BTreeMap::new();
            m.insert(p.to_string(), ids.iter().map(|s| s.to_string()).collect());
            h.personas = Some(m);
        }
        Config {
            default_persona: "omar".into(),
            autostart_personas: None,
            autostart_modes: None,
            persona_layer: None,
            harness_idle_timeout_ms: 0,
            harness_hard_timeout_ms: 0,
            harness_soft_timeout_ms: None,
            harness_nudge_cap: None,
            harness_tool_timeout_ms: None,
            harness_thinking_timeout_ms: None,
            harness_startup_timeout_ms: 0,
            personas_dir: PathBuf::from("/tmp/personas"),
            memory_db_path: PathBuf::from("/tmp/memory.sqlite"),
            config_path: PathBuf::from("/tmp/config.toml"),
            harnesses: h,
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

    #[test]
    fn build_harness_constructs_each_kind_with_its_id() {
        let config = chain_config(&["claude", "codex", "native", "pi-primary"], None);
        let claude = build_harness(&config, "claude").unwrap();
        assert_eq!(claude.id(), "claude");
        let codex = build_harness(&config, "codex").unwrap();
        assert_eq!(codex.id(), "codex");
        let native = build_harness(&config, "native").unwrap();
        assert_eq!(native.id(), "native");
        let pi = build_harness(&config, "pi-primary").unwrap();
        assert_eq!(pi.id(), "pi-primary");
    }

    #[test]
    fn build_harness_chain_warns_and_skips_unknown_ids() {
        let config = chain_config(&["claude", "gemini", "native"], None);
        let mut err: Vec<u8> = Vec::new();
        let chain = build_harness_chain(&config, &mut err, None);
        let ids: Vec<String> = chain.iter().map(|h| h.id().to_string()).collect();
        assert_eq!(ids, vec!["claude".to_string(), "native".to_string()]);
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "warning: unknown harness 'gemini', skipping\n"
        );
    }

    #[test]
    fn build_harness_chain_uses_the_persona_chain_override() {
        let config = chain_config(&["claude"], Some(("kai", &["pi-host"])));
        let mut err: Vec<u8> = Vec::new();
        let chain = build_harness_chain(&config, &mut err, Some("kai"));
        let ids: Vec<String> = chain.iter().map(|h| h.id().to_string()).collect();
        assert_eq!(ids, vec!["pi-host".to_string()]);
        assert!(err.is_empty());
    }

    #[test]
    fn build_harness_maps_pi_engine_to_mode() {
        let config = chain_config(&["native", "pi-host"], None);
        assert!(build_harness(&config, "native")
            .unwrap()
            .supports_security_session());
        assert!(!build_harness(&config, "pi-host")
            .unwrap()
            .supports_security_session());
    }
}
