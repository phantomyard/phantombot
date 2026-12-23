//! `computeHarnessConfigReport`: the legacy-`pi` reconcile (written when
//! repair is on) and the health of the native harness slots.

use std::path::Path;

use super::report::{ConfigChange, ConfigFile, HarnessConfigReport, NativeKey};
use crate::config::harness_availability::resolve_harness_availability;
use crate::config::harness_config_repair::{
    list_harness_config_files, reconcile_harness_config_files, ReconcileHarnessConfigFilesInput,
};
use crate::config::harness_reconcile::{pi_engine_for, routing_is_configured, PiEngine};
use crate::config::native_key_copy::{
    copy_native_keys, native_slots_for, open_existing_persona_vault, CopyNativeKeysInput,
    NativeKeyCopyResult, NativeKeySource, NativeKeyVault,
};
use crate::config::Config;
use crate::turn::chain::{pi_instance_secret_name, ENV_PI_API_KEY};

/// `loadConfig(persona)`.
pub type LoadConfig<'a> = &'a dyn Fn(Option<&str>) -> Result<Config, String>;
/// The one key question: its text in, the pasted key out. `None` declines.
pub type AskKey<'a> = &'a mut dyn FnMut(&str) -> Option<String>;

pub struct HarnessConfigInput<'a> {
    pub host: &'a Config,
    pub config: &'a Config,
    pub persona: &'a str,
    pub repair: bool,
    pub path_env: &'a str,
    pub load_config: LoadConfig<'a>,
    /// Override the legacy host auth store the copy pass reads.
    pub auth_path: Option<&'a Path>,
    pub ask_key: AskKey<'a>,
}

/// The copy pass for one chain. Repair may provision a vault, writing the key
/// is the point; an inspection opens only what already exists.
fn audit(
    cfg: &Config,
    persona: Option<&str>,
    repair: bool,
    auth_path: Option<&Path>,
) -> Result<Option<NativeKeyCopyResult>, String> {
    if native_slots_for(&cfg.harnesses, persona).is_empty() {
        return Ok(None);
    }
    let dir = cfg
        .personas_dir
        .join(persona.unwrap_or(&cfg.default_persona));
    let mut vault = if repair {
        Some(crate::vault::resolve::open_or_create(&dir)?)
    } else {
        open_existing_persona_vault(&dir)
    };
    Ok(Some(copy_native_keys(CopyNativeKeysInput {
        harnesses: &cfg.harnesses,
        persona,
        vault: vault.as_mut().map(|v| v as &mut dyn NativeKeyVault),
        auth_path,
        dry_run: !repair,
    })))
}

fn key_question(where_: &str, providers: &[String]) -> String {
    let mut unique: Vec<&str> = Vec::new();
    for p in providers {
        if !p.is_empty() && !unique.contains(&p.as_str()) {
            unique.push(p);
        }
    }
    let unique = if unique.is_empty() {
        "the brain's".to_string()
    } else {
        unique.join(", ")
    };
    format!("No API key found for {where_} (provider: {unique}). Paste the API key — it is saved once for every native brain and never displayed:")
}

struct KeyResult {
    persona: Option<String>,
    result: NativeKeyCopyResult,
    repaired_with: Option<String>,
}

/// `Ok(None)` when there is nothing to say: a claude- or codex-only host has
/// no pi engine in a chain, which is a normal config and not a finding.
pub fn harness_config_report(
    input: HarnessConfigInput<'_>,
) -> Result<Option<HarnessConfigReport>, String> {
    let HarnessConfigInput {
        host,
        config,
        persona,
        repair,
        path_env,
        load_config,
        auth_path,
        ask_key,
    } = input;
    let host_pi_installed = resolve_harness_availability(host, "pi-host", path_env)
        .is_some_and(|h| h.resolved.is_some());
    let files = list_harness_config_files(
        &host.config_path.to_string_lossy(),
        &host.personas_dir.to_string_lossy(),
    );

    let host_routing = routing_is_configured(host.harnesses.pi.routing.as_ref());
    let mut names: Vec<String> = Vec::new();
    let bound = host.harnesses.personas.iter().flat_map(|p| p.keys());
    for name in files.iter().filter_map(|f| f.persona.as_ref()).chain(bound) {
        if !names.contains(name) {
            names.push(name.clone());
        }
    }
    let layers: Vec<(String, Option<Config>)> = names
        .into_iter()
        .map(|name| {
            let layer = load_config(Some(&name)).ok();
            (name, layer)
        })
        .collect();
    let routing_configured = |p: Option<&str>| {
        layers
            .iter()
            .find(|(name, _)| Some(name.as_str()) == p)
            .and_then(|(_, layer)| layer.as_ref())
            .map_or(host_routing, |c| {
                routing_is_configured(c.harnesses.pi.routing.as_ref())
            })
    };

    // Key audit BEFORE the reconcile, so its decision sees whether the key
    // resolves after the copy (#549 switched legacy pi to native without ever
    // copying the key). The host chain is audited against the default
    // persona's vault, the persona that serves it.
    let mut keys: Vec<KeyResult> = Vec::new();
    if let Some(result) = audit(config, None, repair, auth_path)? {
        keys.push(KeyResult {
            persona: None,
            result,
            repaired_with: None,
        });
    }
    for (name, layer) in &layers {
        // An unreadable persona config is reported by the reconcile below.
        let Some(layer) = layer else { continue };
        if let Ok(Some(result)) = audit(layer, Some(name), repair, auth_path) {
            keys.push(KeyResult {
                persona: Some(name.clone()),
                result,
                repaired_with: None,
            });
        }
    }
    let key_resolvable = |p: Option<&str>, instance: Option<&str>| -> Option<bool> {
        let entry = keys.iter().find(|k| k.persona.as_deref() == p)?;
        let secret = match instance {
            Some(id) if !id.is_empty() => pi_instance_secret_name(id),
            _ => ENV_PI_API_KEY.to_string(),
        };
        let slot = entry
            .result
            .slots
            .iter()
            .find(|s| s.secret_name == secret)?;
        Some(slot.source != NativeKeySource::Missing)
    };
    let results = reconcile_harness_config_files(&ReconcileHarnessConfigFilesInput {
        files: &files,
        routing_configured: &routing_configured,
        host_pi_installed,
        native_key_resolvable: Some(&key_resolvable),
        repair,
        now_ms: None,
    });

    // Health of what this persona runs NOW: re-read after a write, so an entry
    // just repaired to native is not reported against its old meaning.
    let reloaded = if results.iter().any(|r| r.written) {
        Some(load_config(Some(persona))?)
    } else {
        None
    };
    let effective = &reloaded.as_ref().unwrap_or(config).harnesses;
    let mut warnings: Vec<String> = Vec::new();
    let mut ids: Vec<&String> = Vec::new();
    let bound = effective.personas.iter().flat_map(|p| p.values().flatten());
    for id in effective.chain.iter().chain(bound) {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    for id in ids {
        match pi_engine_for(effective, id) {
            Some(PiEngine::Host) if !host_pi_installed => warnings.push(format!(
                "'{id}' runs this host's own pi, but no pi binary was found — install pi, or pick Native in Configure → Brain (never switched automatically)"
            )),
            Some(PiEngine::Native) => {
                let routing = match effective.instances.as_ref().and_then(|i| i.get(id)) {
                    Some(instance) => instance.routing.as_ref(),
                    None => effective.pi.routing.as_ref(),
                };
                if !routing_is_configured(routing) {
                    warnings.push(format!(
                        "'{id}' (native) has no provider or model configured — set one in Configure → Brain"
                    ));
                }
            }
            _ => {}
        }
    }

    // Keys no source could supply: ask ONCE per persona and save the answer
    // into every missing native slot of that persona.
    if repair {
        for entry in &mut keys {
            if entry.result.still_missing.is_empty() {
                continue;
            }
            let loaded;
            let (cfg, where_) = match &entry.persona {
                None => (config, "the default persona's chain".to_string()),
                Some(p) => {
                    loaded = load_config(Some(p))?;
                    (&loaded, format!("persona '{p}'"))
                }
            };
            let providers: Vec<String> = entry
                .result
                .still_missing
                .iter()
                .map(|m| m.provider.clone().unwrap_or_else(|| "this brain's".into()))
                .collect();
            let answer = ask_key(&key_question(&where_, &providers));
            let key = answer.as_deref().map(crate::js::trim).unwrap_or_default();
            if key.is_empty() {
                continue;
            }
            let dir = cfg
                .personas_dir
                .join(entry.persona.as_deref().unwrap_or(&cfg.default_persona));
            {
                let vault = crate::vault::resolve::open_or_create(&dir)?;
                for m in &entry.result.still_missing {
                    vault.set(&m.secret_name, key).map_err(|e| e.to_string())?;
                }
            }
            entry.repaired_with = Some("key entered at the prompt".to_string());
            if let Some(result) = audit(cfg, entry.persona.as_deref(), true, auth_path)? {
                entry.result = result;
            }
        }
    }

    let native_keys: Vec<NativeKey> = keys
        .into_iter()
        .flat_map(|entry| {
            let KeyResult {
                persona,
                result,
                repaired_with,
            } = entry;
            result.slots.into_iter().map(move |slot| {
                let resolved = slot.source != NativeKeySource::Missing;
                NativeKey {
                    persona: persona.clone(),
                    id: slot.id,
                    secret_name: slot.secret_name,
                    provider: slot.provider,
                    resolved,
                    repaired_with: repaired_with.clone().filter(|_| resolved),
                }
            })
        })
        .collect();

    if results.is_empty() && warnings.is_empty() && native_keys.iter().all(|k| k.resolved) {
        return Ok(None);
    }
    Ok(Some(HarnessConfigReport {
        files: results
            .into_iter()
            .map(|r| ConfigFile {
                path: r.path,
                persona: r.persona,
                changes: r
                    .changes
                    .into_iter()
                    .map(|c| ConfigChange {
                        path: c.path,
                        from: c.from,
                        to: c.to,
                        reason: c.reason,
                    })
                    .collect(),
                written: r.written,
                backup_path: r.backup_path,
                error: r.error,
            })
            .collect(),
        warnings,
        native_keys,
    }))
}
