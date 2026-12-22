//! R1 shared interface: the typed `Config` (src/config.ts `Config`).
//!
//! Field names mirror the TS interface in snake_case. Sections the turn
//! engine reads (timeouts, harnesses, durable facts, decision model, paths)
//! are typed; the rest stay `serde_json::Value` until their owning area
//! (R5 channels/voice, R7 update) types them. `load` / `load_for_persona`
//! are the R1 loader port (loadConfig + applyPersonaLayer); until that lands
//! they return `MemError`, so R3 can build against the signatures now.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::memory::api::{MemError, Result};

pub mod harness_availability;
pub mod harness_bin_path;
pub mod harness_config_repair;
pub mod harness_reconcile;
pub mod native_key_copy;
pub mod openai_compatible_credentials;
pub mod persona_config;
pub mod pi_custom_provider;
pub mod pi_extension_assets;
pub mod pi_extension_provision;
pub mod pi_models;
pub mod pi_routing;
pub mod provider_key_probe;
pub mod provider_model_catalog;
pub mod specialized_providers;

/// `PiRoutingConfig` (src/lib/piRouting.ts).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PiRouting {
    pub provider: Option<String>,
    pub base_url: Option<String>,
    pub primary_model: Option<String>,
    pub image_model: Option<String>,
    pub coding_model: Option<String>,
    pub use_local_config: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HarnessInstance {
    /// `PiEngineType | "pi"`.
    pub kind: String,
    pub bin: String,
    pub routing: Option<PiRouting>,
    pub max_old_space_mb: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeHarness {
    pub bin: String,
    pub model: String,
    pub fallback_model: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PiHarness {
    pub bin: String,
    pub max_payload_bytes: Option<u64>,
    pub max_old_space_mb: Option<u64>,
    pub routing: Option<PiRouting>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CodexHarness {
    pub bin: String,
    pub model: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Harnesses {
    pub chain: Vec<String>,
    /// persona -> its own chain.
    pub personas: Option<BTreeMap<String, Vec<String>>>,
    pub own_bins: Option<Vec<String>>,
    pub instances: Option<BTreeMap<String, HarnessInstance>>,
    pub claude: ClaudeHarness,
    pub pi: PiHarness,
    pub codex: Option<CodexHarness>,
}

/// `FactSourceTier`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FactSourceTier {
    pub weight: f64,
    pub half_life_days: f64,
    pub max_age_days: f64,
}

/// `FactSourceTiers` keyed by FactSource.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FactSourceTiers {
    pub principal: FactSourceTier,
    pub self_observed: FactSourceTier,
    pub other: FactSourceTier,
    pub unverified: FactSourceTier,
}

/// `DEFAULT_FACT_TIERS`.
pub const DEFAULT_FACT_TIERS: FactSourceTiers = FactSourceTiers {
    principal: FactSourceTier {
        weight: 1.0,
        half_life_days: 180.0,
        max_age_days: 365.0,
    },
    self_observed: FactSourceTier {
        weight: 0.6,
        half_life_days: 30.0,
        max_age_days: 90.0,
    },
    other: FactSourceTier {
        weight: 0.3,
        half_life_days: 7.0,
        max_age_days: 30.0,
    },
    unverified: FactSourceTier {
        weight: 0.3,
        half_life_days: 14.0,
        max_age_days: 60.0,
    },
};

/// `DurableFactsSettings`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DurableFacts {
    pub enabled: bool,
    pub max_injected: usize,
    pub min_confidence: f64,
    pub max_extract_per_turn: usize,
    pub tiers: FactSourceTiers,
    pub inject_floor: f64,
    pub debug: bool,
    pub lease_ms: u64,
}

/// `LEASE_COMMIT_MARGIN_MS`.
pub const LEASE_COMMIT_MARGIN_MS: u64 = 300_000;

/// `DEFAULT_DURABLE_FACTS`.
pub const DEFAULT_DURABLE_FACTS: DurableFacts = DurableFacts {
    enabled: true,
    max_injected: 8,
    min_confidence: 0.5,
    max_extract_per_turn: 4,
    tiers: DEFAULT_FACT_TIERS,
    inject_floor: 0.05,
    debug: false,
    lease_ms: 3_900_000,
};

/// `DecisionModelConsumerSettings`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DecisionConsumer {
    pub enabled: bool,
    pub timeout_ms: u64,
}

/// `DecisionModelJudgeSettings`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DecisionJudge {
    pub enabled: bool,
    pub timeout_ms: u64,
    pub threshold: f64,
}

/// `DecisionModelSettings` (`config.jev`).
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionModel {
    /// "typesafe" | "openrouter".
    pub provider: String,
    pub stated_provider: Option<String>,
    pub model: String,
    pub base_url: Option<String>,
    pub key_env: String,
    pub api_key: Option<String>,
    pub judge: DecisionJudge,
    pub router: DecisionConsumer,
}

/// `config.tick`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Tick {
    pub max_concurrent_wakes: Option<usize>,
    pub wake_timeout_ms: Option<u64>,
}

/// `config.promptCache` (src/config.ts `PromptCacheSettings`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PromptCacheSettings {
    /// Enable cache-friendly serialization order and bounded append-only epochs.
    pub enabled: bool,
    /// Maximum rendered UTF-8 bytes retained in one disposable epoch.
    pub max_epoch_bytes: usize,
}

impl Default for PromptCacheSettings {
    fn default() -> Self {
        DEFAULT_PROMPT_CACHE
    }
}

pub const DEFAULT_PROMPT_CACHE: PromptCacheSettings = PromptCacheSettings {
    enabled: false,
    max_epoch_bytes: 80_000,
};

/// `Config` (src/config.ts).
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub default_persona: String,
    pub autostart_personas: Option<Vec<String>>,
    /// persona -> "login" | "boot".
    pub autostart_modes: Option<BTreeMap<String, String>>,
    pub persona_layer: Option<String>,
    pub harness_idle_timeout_ms: u64,
    pub harness_hard_timeout_ms: u64,
    pub harness_soft_timeout_ms: Option<u64>,
    pub harness_nudge_cap: Option<u32>,
    pub harness_tool_timeout_ms: Option<u64>,
    pub harness_thinking_timeout_ms: Option<u64>,
    pub harness_startup_timeout_ms: u64,
    pub personas_dir: PathBuf,
    pub memory_db_path: PathBuf,
    pub config_path: PathBuf,
    pub harnesses: Harnesses,
    /// R5 types this (telegram accounts, stated flags).
    pub channels: serde_json::Value,
    pub telegram_streaming: Option<serde_json::Value>,
    pub prompt_cache: Option<serde_json::Value>,
    pub tick: Option<Tick>,
    pub chattiness: Option<bool>,
    /// "stable" | "preview" (top-level `update_channel`).
    pub update_channel: Option<String>,
    pub vault_agent_env: Option<Vec<String>>,
    /// Resolved by `memory::config::resolve` for search; raw here.
    pub embeddings: serde_json::Value,
    pub retrieval: Option<serde_json::Value>,
    pub durable_facts: Option<DurableFacts>,
    /// R5 types this (`VoiceConfig`).
    pub voice: serde_json::Value,
    pub jev: Option<DecisionModel>,
    pub p2p: Option<serde_json::Value>,
}

impl Config {
    /// `config.durableFacts ?? DEFAULT_DURABLE_FACTS`.
    pub fn durable_facts_or_default(&self) -> DurableFacts {
        self.durable_facts.unwrap_or(DEFAULT_DURABLE_FACTS)
    }

    /// `config.promptCache ?? DEFAULT_PROMPT_CACHE`. Accepts the config-file
    /// spelling (`max_epoch_bytes`) and the `Config` spelling (`maxEpochBytes`).
    pub fn prompt_cache_or_default(&self) -> PromptCacheSettings {
        let Some(v) = &self.prompt_cache else {
            return DEFAULT_PROMPT_CACHE;
        };
        let enabled = v
            .get("enabled")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(DEFAULT_PROMPT_CACHE.enabled);
        let max_epoch_bytes = v
            .get("maxEpochBytes")
            .or_else(|| v.get("max_epoch_bytes"))
            .and_then(serde_json::Value::as_u64)
            .filter(|n| *n > 0)
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_PROMPT_CACHE.max_epoch_bytes);
        PromptCacheSettings {
            enabled,
            max_epoch_bytes,
        }
    }

    /// `harnessChainIds(config, persona)` (buildChain.ts): the persona's own
    /// `harnesses.personas` chain when NON-EMPTY, else the host chain. An empty
    /// override (`chain = []`) falls back — it must never yield zero harnesses.
    pub fn chain_for(&self, persona: &str) -> &[String] {
        pick_chain(
            self.harnesses.personas.as_ref(),
            persona,
            &self.harnesses.chain,
        )
    }
}

fn pick_chain<'a>(
    personas: Option<&'a BTreeMap<String, Vec<String>>>,
    persona: &str,
    host: &'a [String],
) -> &'a [String] {
    personas
        .and_then(|p| p.get(persona))
        .filter(|c| !c.is_empty())
        .map(Vec::as_slice)
        .unwrap_or(host)
}

/// `withHostHarnessBins` (src/config.ts): a persona layer takes the host's
/// probed harness binary paths unless the persona deliberately pinned its own
/// (`harnesses.ownBins`). The caller passes the host config for the default
/// persona itself (TypeScript checks `personaConfig === host`).
pub fn with_host_harness_bins(persona_config: Config, host: &Config) -> Config {
    let pinned = persona_config
        .harnesses
        .own_bins
        .clone()
        .unwrap_or_default();
    let mut out = persona_config;
    let pick = |id: &str, pinned: &[String], own: String, host_bin: Option<&str>| -> String {
        if pinned.iter().any(|p| p == id) {
            own
        } else {
            host_bin.map(str::to_string).unwrap_or(own)
        }
    };
    out.harnesses.claude.bin = pick(
        "claude",
        &pinned,
        out.harnesses.claude.bin.clone(),
        Some(&host.harnesses.claude.bin),
    );
    out.harnesses.pi.bin = pick(
        "pi",
        &pinned,
        out.harnesses.pi.bin.clone(),
        Some(&host.harnesses.pi.bin),
    );
    if let Some(codex) = out.harnesses.codex.take() {
        let bin = pick(
            "codex",
            &pinned,
            codex.bin.clone(),
            host.harnesses.codex.as_ref().map(|c| c.bin.as_str()),
        );
        out.harnesses.codex = Some(CodexHarness { bin, ..codex });
    }
    out
}

/// `loadConfig(persona?)`. R1 port pending.
pub fn load(_persona: Option<&str>) -> Result<Config> {
    Err(MemError("config::load not ported yet (R1)".into()))
}

/// `loadConfigForPersona`: host config with the persona layer deep-merged
/// over it (`applyPersonaLayer`). R1 port pending.
pub fn load_for_persona(_persona: &str) -> Result<Config> {
    Err(MemError(
        "config::load_for_persona not ported yet (R1)".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn host_harness_bins_prefer_host_unless_pinned() {
        let host = Config {
            default_persona: "omar".into(),
            autostart_personas: None,
            autostart_modes: None,
            persona_layer: None,
            harness_idle_timeout_ms: 1,
            harness_hard_timeout_ms: 1,
            harness_soft_timeout_ms: None,
            harness_nudge_cap: None,
            harness_tool_timeout_ms: None,
            harness_thinking_timeout_ms: None,
            harness_startup_timeout_ms: 1,
            personas_dir: PathBuf::from("/p"),
            memory_db_path: PathBuf::from("/m.sqlite"),
            config_path: PathBuf::from("/c.toml"),
            harnesses: Harnesses {
                chain: Vec::new(),
                personas: None,
                own_bins: None,
                instances: None,
                claude: ClaudeHarness {
                    bin: "/host/claude".into(),
                    model: "a".into(),
                    fallback_model: "b".into(),
                },
                pi: PiHarness {
                    bin: "/host/pi".into(),
                    ..PiHarness::default()
                },
                codex: Some(CodexHarness {
                    bin: "/host/codex".into(),
                    model: "c".into(),
                }),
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
        };
        let mut persona = host.clone();
        persona.harnesses.own_bins = Some(vec!["pi".into()]);
        persona.harnesses.claude.bin = "/layer/claude".into();
        persona.harnesses.pi.bin = "/layer/pi".into();
        persona.harnesses.codex = Some(CodexHarness {
            bin: "/layer/codex".into(),
            model: "c".into(),
        });
        let out = with_host_harness_bins(persona, &host);
        // A pinned bin stays; everything else takes the host's probed path.
        assert_eq!(out.harnesses.claude.bin, "/host/claude");
        assert_eq!(out.harnesses.pi.bin, "/layer/pi");
        assert_eq!(out.harnesses.codex.as_ref().unwrap().bin, "/host/codex");
        // A host without codex keeps the persona's own bin.
        let mut no_codex = host.clone();
        no_codex.harnesses.codex = None;
        let mut persona2 = host.clone();
        persona2.harnesses.own_bins = None;
        persona2.harnesses.codex = Some(CodexHarness {
            bin: "/layer/codex".into(),
            model: "c".into(),
        });
        let out2 = with_host_harness_bins(persona2, &no_codex);
        assert_eq!(out2.harnesses.codex.as_ref().unwrap().bin, "/layer/codex");
    }

    #[test]
    fn chain_for_matches_harness_chain_ids() {
        let host = v(&["claude", "pi"]);
        let mut map = BTreeMap::new();
        map.insert("kai".to_string(), v(&["pi"]));
        map.insert("empty".to_string(), Vec::new());
        // non-empty override wins
        assert_eq!(pick_chain(Some(&map), "kai", &host), &v(&["pi"])[..]);
        // empty override falls back to host (was: zero harnesses)
        assert_eq!(pick_chain(Some(&map), "empty", &host), &host[..]);
        // no entry / no table -> host
        assert_eq!(pick_chain(Some(&map), "lena", &host), &host[..]);
        assert_eq!(pick_chain(None, "kai", &host), &host[..]);
    }
}
