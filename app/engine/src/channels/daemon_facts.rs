//! Daemon-lifetime durable-fact extraction drain (#626).
//!
//! Short-lived processes (`tick`, `ask`) enqueue an extraction request; only
//! the long-lived daemon owns its memory handle for the whole life. This task
//! drains the queue: one immediate sweep, then every 60 seconds, sequential so
//! a slow pass never stacks on itself, and stopping once the daemon shuts
//! down. Per-persona resolution keeps strict persona isolation: the host config
//! serves the default persona only, configured personas use the daemon's loaded
//! configs, and a dormant persona is loaded from its own config layer on
//! demand. A load failure leaves the row queued for the next sweep.

use std::{collections::HashMap, path::Path, sync::Arc, time::Duration};

use serde_json::json;

use crate::{
    config::{self, Config},
    log,
    memory::store,
    turn::{
        chain::build_harness_chain,
        durable_facts::{
            drain_fact_extraction_requests, make_extraction_complete, ExtractionTimeouts,
            FactExtractionDrainTarget,
        },
        harness::AbortSignal,
    },
};

use super::daemon_lifecycle::DaemonLifecycle;

/// The sweep cadence from `src/cli/run.ts`.
pub(crate) const DRAIN_INTERVAL: Duration = Duration::from_secs(60);

enum SelectedConfig<'a> {
    Borrowed(&'a Config),
    Owned(Box<Config>),
}

impl SelectedConfig<'_> {
    fn config(&self) -> &Config {
        match self {
            SelectedConfig::Borrowed(config) => config,
            SelectedConfig::Owned(config) => config,
        }
    }
}

/// Pick the persona layer the drain may use — never another persona's config.
fn select_persona_config<'a>(
    persona: &str,
    default_persona: &str,
    host: &'a Config,
    configs: &'a HashMap<String, Config>,
    personas_dir: &Path,
    load: &mut dyn FnMut(&str) -> Result<Config, String>,
) -> Result<Option<SelectedConfig<'a>>, String> {
    if persona == default_persona {
        return Ok(Some(SelectedConfig::Borrowed(host)));
    }
    if let Some(config) = configs.get(persona) {
        return Ok(Some(SelectedConfig::Borrowed(config)));
    }
    if !personas_dir.join(persona).is_dir() {
        return Ok(None);
    }
    let layer = load(persona)?;
    Ok(Some(SelectedConfig::Owned(Box::new(
        config::with_host_harness_bins(layer, host),
    ))))
}

fn build_target(persona: &str, config: &Config) -> Option<FactExtractionDrainTarget> {
    let settings = config.durable_facts?;
    if !settings.enabled {
        return None;
    }
    let mut sink = std::io::sink();
    let harnesses = build_harness_chain(config, &mut sink, Some(persona));
    let agent_dir = config.personas_dir.join(persona);
    let complete = make_extraction_complete(
        &harnesses,
        ExtractionTimeouts::from_config(config),
        Some(&agent_dir),
        None,
    )?;
    Some(FactExtractionDrainTarget { settings, complete })
}

/// Resolve one queued persona to its drain target. `Ok(None)` means the
/// persona is unknown to this host (its row is dropped); `Err` means the
/// persona's config could not be loaded right now (its row stays queued).
pub(crate) fn resolve_drain_target(
    persona: &str,
    default_persona: &str,
    host: &Config,
    configs: &HashMap<String, Config>,
    personas_dir: &Path,
    load: &mut dyn FnMut(&str) -> Result<Config, String>,
) -> Result<Option<FactExtractionDrainTarget>, String> {
    let selected =
        select_persona_config(persona, default_persona, host, configs, personas_dir, load)?;
    Ok(selected.and_then(|config| build_target(persona, config.config())))
}

/// One sequential sweep over the queued extraction requests.
pub(crate) fn run_drain_sweep(
    memory_db_path: &Path,
    default_persona: &str,
    host: &Config,
    configs: &HashMap<String, Config>,
    signal: Option<&AbortSignal>,
) -> (usize, usize) {
    let memory = match store::open(memory_db_path) {
        Ok(memory) => memory,
        Err(error) => {
            log::warn(
                "run: durable-fact extraction drain could not open memory",
                &[("error", json!(error.to_string()))],
            );
            return (0, 0);
        }
    };
    let personas_dir = host.personas_dir.clone();
    let mut load = |persona: &str| config::load(Some(persona)).map_err(|error| error.to_string());
    let (drained, retried) = drain_fact_extraction_requests(
        &memory,
        &mut |persona| {
            resolve_drain_target(
                persona,
                default_persona,
                host,
                configs,
                &personas_dir,
                &mut load,
            )
        },
        signal,
    );
    if drained + retried > 0 {
        log::info(
            "run: durable-fact extraction drain",
            &[("drained", json!(drained)), ("retried", json!(retried))],
        );
    }
    (drained, retried)
}

/// Runs for the listener lifetime: immediate sweep plus one every
/// [`DRAIN_INTERVAL`], waiting for each sweep before scheduling the next.
pub(crate) async fn drain_loop(
    daemon: &DaemonLifecycle,
    default_persona: String,
    host: Arc<Config>,
    configs: Arc<HashMap<String, Config>>,
    signal: AbortSignal,
) {
    let memory_db_path = host.memory_db_path.clone();
    loop {
        let db = memory_db_path.clone();
        let default = default_persona.clone();
        let host = host.clone();
        let configs = configs.clone();
        let sweep_signal = signal.clone();
        let sweep = tokio::task::spawn_blocking(move || {
            run_drain_sweep(&db, &default, &host, &configs, Some(&sweep_signal))
        })
        .await;
        if let Err(error) = sweep {
            log::warn(
                "run: durable-fact extraction drain threw",
                &[("error", json!(error.to_string()))],
            );
        }
        if signal.is_aborted() {
            break;
        }
        tokio::select! {
            _ = tokio::time::sleep(DRAIN_INTERVAL) => {}
            _ = daemon.wait_for_shutdown() => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope_config(root: &Path) -> Config {
        Config {
            default_persona: "main".into(),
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
            personas_dir: root.join("personas"),
            memory_db_path: root.join("memory.sqlite"),
            config_path: root.join("config.toml"),
            harnesses: crate::config::Harnesses {
                chain: Vec::new(),
                personas: None,
                own_bins: None,
                instances: None,
                claude: crate::config::ClaudeHarness {
                    bin: "claude".into(),
                    model: "m".into(),
                    fallback_model: "fm".into(),
                },
                pi: crate::config::PiHarness::default(),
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

    #[test]
    fn default_persona_uses_the_host_config_and_known_personas_use_their_layer() {
        let dir = tempfile::tempdir().unwrap();
        let host = scope_config(dir.path());
        let mut known = scope_config(dir.path());
        known.default_persona = "known".into();
        let configs = HashMap::from([("known".to_string(), known)]);
        let mut load = |_persona: &str| panic!("known persona must not be reloaded");

        let selected =
            select_persona_config("main", "main", &host, &configs, dir.path(), &mut load)
                .unwrap()
                .unwrap();
        assert_eq!(selected.config().default_persona, host.default_persona);

        let selected =
            select_persona_config("known", "main", &host, &configs, dir.path(), &mut load)
                .unwrap()
                .unwrap();
        assert_eq!(selected.config().default_persona, "known");
    }

    #[test]
    fn dormant_persona_loads_on_demand_and_unknown_personas_are_not_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let host = scope_config(dir.path());
        let configs = HashMap::new();
        let loads = std::cell::Cell::new(0);
        let mut load = |_persona: &str| {
            loads.set(loads.get() + 1);
            Ok(scope_config(dir.path()))
        };
        // No persona dir yet → unknown, never loaded.
        let selected =
            select_persona_config("dormant", "main", &host, &configs, dir.path(), &mut load)
                .unwrap();
        assert!(selected.is_none());
        assert_eq!(loads.get(), 0);

        std::fs::create_dir_all(dir.path().join("dormant")).unwrap();
        let selected =
            select_persona_config("dormant", "main", &host, &configs, dir.path(), &mut load)
                .unwrap()
                .unwrap();
        assert_eq!(loads.get(), 1);
        assert!(matches!(selected, SelectedConfig::Owned(_)));
    }

    #[test]
    fn transient_config_load_failure_surfaces_instead_of_dropping_the_row() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("dormant")).unwrap();
        let host = scope_config(dir.path());
        let configs = HashMap::new();
        let mut load = |_persona: &str| Err("disk busy".to_string());
        let error =
            match resolve_drain_target("dormant", "main", &host, &configs, dir.path(), &mut load) {
                Err(error) => error,
                Ok(_) => panic!("load failure must surface"),
            };
        assert_eq!(error, "disk busy");
    }

    #[test]
    fn disabled_or_unconfigured_durable_facts_has_no_drain_target() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = scope_config(dir.path());
        config.durable_facts = None;
        assert!(build_target("main", &config).is_none());
        config.durable_facts = Some(crate::config::DurableFacts {
            enabled: false,
            ..crate::config::DEFAULT_DURABLE_FACTS
        });
        assert!(build_target("main", &config).is_none());
    }

    #[test]
    fn sweep_opens_the_memory_store_and_tolerates_an_empty_queue() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.sqlite");
        let host = scope_config(dir.path());
        let configs = HashMap::new();
        let result = run_drain_sweep(&db, &host.default_persona, &host, &configs, None);
        assert_eq!(result, (0, 0));
        assert!(db.exists());
    }
}
