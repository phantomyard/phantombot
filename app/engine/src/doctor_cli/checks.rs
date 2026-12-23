//! The production checks behind `phantombot doctor` that read one subsystem
//! each: channels, vault, tasks, decision model, default persona, timers and
//! systemd.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;

use super::report::*;
use crate::binary_identity::is_current_phantombot_binary;
use crate::channels::phantomchat::persona_store;
use crate::config::Config;
use crate::maintenance_heal::served_personas;
use crate::mcp_registry::load_registry;
use crate::persona_default::{
    default_persona_defect, default_persona_provenance_in, list_persona_dirs,
};
use crate::schedule::{
    classify_cadence, default_review_interval_ms, operator_time_zone_name, Cadence,
};
use crate::services::systemd::{
    build_systemctl_env, default_unit_path, drifted_unit_names, ensure_systemd_units_current,
    ensure_user_systemd_env_process, heartbeat_instance_timer, heartbeat_service_path,
    heartbeat_timer_path, phantombot_unit_targets, tick_service_path, tick_timer_path,
    EnsureUnitsCurrentOptions, PhantombotUnitPathOverrides, ProcessSystemctlRunner,
    SystemctlRunner, TICK_TIMER_NAME,
};
use crate::tasks::store::{self as task_store, claim_is_stale, Store};
use crate::timer_health::{
    load_persona_heartbeat_last_fired, load_tick_last_fired, TimerLastFired,
    HEARTBEAT_STALE_MINUTES, TICK_STALE_MINUTES,
};
use crate::turn::decision_model_health::{
    load_decision_model_health, window_expired, DECISION_MODEL_HEALTH_WINDOW_HOURS,
};
use crate::turn::nightly::{load_nightly_state, nightly_health};
use crate::vault::{identity, store as vault_store};
use crate::{js, log};

/// `servedPersonasOf(config)`.
pub(super) fn served(config: &Config) -> Vec<String> {
    served_personas(
        &config.default_persona,
        config.autostart_personas.as_deref().unwrap_or_default(),
    )
}

pub(super) fn current_exe() -> String {
    std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Telegram
// ---------------------------------------------------------------------------

struct TelegramRow {
    persona: String,
    stated: bool,
    runnable_accounts: usize,
    listeners: usize,
    missing_persona_dir: bool,
}

/// `rows.get(persona) ?? insert`, keeping first-seen order like a JS Map.
fn row<'a>(rows: &'a mut Vec<TelegramRow>, persona: &str) -> &'a mut TelegramRow {
    let at = match rows.iter().position(|r| r.persona == persona) {
        Some(at) => at,
        None => {
            rows.push(TelegramRow {
                persona: persona.to_string(),
                stated: false,
                runnable_accounts: 0,
                listeners: 0,
                missing_persona_dir: false,
            });
            rows.len() - 1
        }
    };
    &mut rows[at]
}

fn channel_truthy(config: &Config, key: &str) -> bool {
    js::truthy(config.channels.get(key))
}

/// `telegramHealthReport`: mirrors listener planning closely enough to
/// diagnose a persona that states an account and gets no listener.
pub(super) fn telegram_health(
    config: &Config,
    persona_configs: &[(String, Config)],
) -> TelegramReport {
    let mut rows: Vec<TelegramRow> = Vec::new();
    let layer = |name: &str| {
        persona_configs
            .iter()
            .find(|(n, _)| n == name)
            .map(|x| &x.1)
    };
    let add_account = |rows: &mut Vec<TelegramRow>, persona: &str| {
        let exists = config.personas_dir.join(persona).exists();
        let current = row(rows, persona);
        current.stated = true;
        current.runnable_accounts += 1;
        if exists {
            current.listeners += 1;
        } else {
            current.missing_persona_dir = true;
        }
    };
    let states = |c: &Config| channel_truthy(c, "telegram") || channel_truthy(c, "telegramStated");

    row(&mut rows, &config.default_persona).stated = states(config);
    if channel_truthy(config, "telegram") {
        add_account(&mut rows, &config.default_persona);
    }

    let mut autostart_with_account: Vec<&str> = Vec::new();
    for persona in config.autostart_personas.iter().flatten() {
        if *persona == config.default_persona {
            continue;
        }
        let own = layer(persona);
        row(&mut rows, persona).stated |= own.is_some_and(states);
        if own.is_some_and(|c| channel_truthy(c, "telegram")) {
            add_account(&mut rows, persona);
            autostart_with_account.push(persona);
        }
    }

    let stated = config.channels.get("telegramPersonasStated");
    for persona in stated.and_then(Value::as_array).into_iter().flatten() {
        if let Some(persona) = persona.as_str() {
            row(&mut rows, persona).stated = true;
        }
    }
    let bound = config.channels.get("telegramPersonas");
    for persona in bound.and_then(Value::as_object).into_iter().flatten() {
        if !autostart_with_account.contains(&persona.0.as_str()) {
            add_account(&mut rows, persona.0);
        }
    }

    // A directly requested persona belongs in the report even when it is not
    // in the boot roster (`doctor --persona <name>` before autostart).
    for (persona, own) in persona_configs {
        let missing = !config.personas_dir.join(persona).exists();
        let current = row(&mut rows, persona);
        current.stated |= states(own);
        // The account itself is complete, so report "not planned", never the
        // false "no bot_token" diagnosis.
        if channel_truthy(own, "telegram") && current.runnable_accounts == 0 {
            current.runnable_accounts = 1;
            current.missing_persona_dir = missing;
        }
    }

    let personas: Vec<TelegramPersona> = rows
        .into_iter()
        .map(|r| TelegramPersona {
            healthy: !r.stated || r.listeners > 0,
            detail: if !r.stated {
                "not configured"
            } else if r.listeners > 0 {
                "runnable"
            } else if r.runnable_accounts == 0 {
                "states an account but has no bot_token"
            } else if r.missing_persona_dir {
                "account resolved but persona directory is missing"
            } else {
                "account resolved but no listener is planned"
            }
            .to_string(),
            persona: r.persona,
            stated: r.stated,
            listeners: r.listeners,
        })
        .collect();
    TelegramReport {
        healthy: personas.iter().all(|p| p.healthy),
        listeners: personas.iter().map(|p| p.listeners).sum(),
        personas,
    }
}

// ---------------------------------------------------------------------------
// PhantomChat
// ---------------------------------------------------------------------------

/// Why the persona's channel did not load: the three causes need different
/// fixes, so the report names the actual one.
fn phantomchat_load_failure(dir: &Path) -> String {
    match identity::read_nsec(&dir.join(identity::IDENTITY_FILE)) {
        None => "phantomchat.json present but identity.json is missing — no usable key".to_string(),
        Some(nsec) if persona_store::identity_from_nsec(&nsec).is_none() => {
            "identity.json holds an invalid nsec: not a valid nsec or 64-char hex secret key"
                .to_string()
        }
        Some(_) => "phantomchat.json is unparseable — identity.json itself is fine".to_string(),
    }
}

/// The two settings [`persona_store::load`] does not carry: trust-on-first-use
/// and how many `relay_npubs` decode.
fn phantomchat_extras(path: &Path) -> (bool, usize) {
    let parsed: Value = std::fs::read(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&String::from_utf8_lossy(&raw)).ok())
        .unwrap_or(Value::Null);
    let relay: Vec<String> = parsed
        .get("relay_npubs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    (
        parsed.get("tofu") == Some(&Value::Bool(true)),
        crate::persona::decode_allowed_npubs(&relay).len(),
    )
}

/// `phantomchatHealthReport`: every persona that HAS a phantomchat.json. One
/// without it does not use the channel and is not a finding.
///
/// The autostart gate mirrors the boot path: `autostart_personas` absent means
/// every configured identity starts; present (even empty) is the whole truth.
pub(super) fn phantomchat_health(host: &Config) -> PhantomchatReport {
    let mut personas: Vec<PhantomchatPersona> = Vec::new();
    let roster = host.autostart_personas.as_ref().map(|_| served(host));
    for persona in list_persona_dirs(host) {
        let dir = host.personas_dir.join(&persona);
        let path = dir.join(persona_store::PHANTOMCHAT_FILE);
        if !path.exists() {
            continue;
        }
        let Some(pc) = persona_store::load(&dir) else {
            // The boot path reads this as "not configured" and skips the
            // persona silently, so it is the one worth being loudest about.
            personas.push(PhantomchatPersona {
                persona,
                stated: true,
                npub: None,
                relays: 0,
                allowed: 0,
                tofu: false,
                listener: false,
                healthy: false,
                detail: phantomchat_load_failure(&dir),
            });
            continue;
        };
        let (tofu, relay_senders) = phantomchat_extras(&path);
        let listener = roster.as_ref().is_none_or(|r| r.contains(&persona));
        let allowed = pc.allowed_hex.len() + relay_senders;
        let relays = pc.relays.len();
        let detail = if !listener {
            "configured but not in autostart_personas — no listener is started; \
             delete phantomchat.json if muting it is deliberate"
                .to_string()
        } else if allowed == 0 && !tofu {
            // Reported but never fatal: a persona not yet paired is
            // legitimately in this state.
            format!("runnable on {relays} relay(s), but no allowed npubs and TOFU off — nothing can reach it yet")
        } else {
            format!("runnable on {relays} relay(s), {allowed} allowed sender(s)")
        };
        personas.push(PhantomchatPersona {
            persona,
            stated: true,
            npub: Some(pc.identity.npub),
            relays,
            allowed,
            tofu,
            listener,
            healthy: listener,
            detail,
        });
    }
    PhantomchatReport {
        healthy: personas.iter().all(|p| p.healthy),
        listeners: personas.iter().filter(|p| p.listener && p.healthy).count(),
        personas,
    }
}

// ---------------------------------------------------------------------------
// Vault
// ---------------------------------------------------------------------------

/// `defaultCheckVault`: can each served persona read its own secrets? Opens an
/// EXISTING vault only, so a health check never provisions an identity.
pub(super) fn vault_health(host: &Config) -> VaultReport {
    let mut personas: Vec<VaultPersona> = Vec::new();
    for persona in served(host) {
        let dir = host.personas_dir.join(&persona);
        if !dir.exists() {
            continue;
        }
        let present = vault_store::vault_path(&dir).exists();
        let nsec = identity::read_nsec(&dir.join(identity::IDENTITY_FILE));
        let mut entry = VaultPersona {
            persona,
            present,
            identity: nsec.is_some(),
            secrets: 0,
            undecryptable: Vec::new(),
            healthy: true,
            detail: "no vault yet".to_string(),
        };
        if present && nsec.is_none() {
            entry.healthy = false;
            entry.detail = "vault.sqlite present but identity.json is missing — its key derives from that nsec, so nothing in it can be decrypted".to_string();
        } else if present {
            match read_vault(&dir) {
                Ok((secrets, undecryptable)) => {
                    entry.healthy = undecryptable.is_empty();
                    entry.detail = if undecryptable.is_empty() {
                        format!("{secrets} secret(s) readable")
                    } else {
                        format!(
                            "{secrets} secret(s) readable, {} will NOT decrypt: {}",
                            undecryptable.len(),
                            undecryptable.join(", ")
                        )
                    };
                    entry.secrets = secrets;
                    entry.undecryptable = undecryptable;
                }
                Err(e) => {
                    entry.healthy = false;
                    entry.detail = format!("vault could not be opened: {e}");
                }
            }
        }
        personas.push(entry);
    }
    VaultReport {
        healthy: personas.iter().all(|p| p.healthy),
        personas,
    }
}

/// Decrypts row by row: one poisoned row is collected by name, it does not
/// abort the persona's check.
fn read_vault(dir: &Path) -> Result<(usize, Vec<String>), String> {
    let secret = identity::read_secret(dir)
        .ok_or_else(|| "not a valid nsec or 64-char hex secret key".to_string())?;
    let vault = vault_store::Vault::open_existing(dir, &secret).map_err(|e| e.to_string())?;
    let mut secrets = 0;
    let mut undecryptable = Vec::new();
    for name in vault.list().map_err(|e| e.to_string())? {
        match vault.get(&name) {
            Ok(Some(Ok(_))) => secrets += 1,
            _ => undecryptable.push(name),
        }
    }
    Ok((secrets, undecryptable))
}

// ---------------------------------------------------------------------------
// Scheduled tasks
// ---------------------------------------------------------------------------

/// `defaultTaskClaimHealth` (#631). Best effort: an unreadable store reports
/// nothing outstanding, the memory-db check is the one that names a broken DB.
pub(super) fn task_claim_health(db_path: &Path, now: i64) -> TaskClaims {
    task_store::open_write(db_path)
        .and_then(|store| read_claims(&store, now))
        .unwrap_or_default()
}

fn read_claims(store: &Store, now: i64) -> Option<TaskClaims> {
    let mut out = TaskClaims::default();
    let local = crate::tasks::format::hostname().unwrap_or_default();
    for t in store.claimed()? {
        let Some(claim) = &t.claim else { continue };
        if claim_is_stale(claim, None, &local, crate::liveness::is_alive) {
            out.stale.push(StaleClaim {
                id: t.id,
                description: t.description,
                persona: t.persona,
            });
        } else {
            let budget = claim.budget_ms.unwrap_or(Store::DEFAULT_CLAIM_BUDGET_MS);
            out.running.push(RunningClaim {
                id: t.id,
                minutes: minutes(now - claim.claimed_at),
                budget_minutes: (budget as f64 / 60_000.0).ceil() as i64,
                description: t.description,
                persona: t.persona,
            });
        }
    }
    // Recurring rows late by more than 3× their review interval: the
    // dispatcher-starvation signature, not a task seconds from its slot.
    for t in store.due(now)? {
        if t.one_off {
            continue;
        }
        let interval = cadence(&t.schedule, now).map(default_review_interval_ms);
        let late = now - t.next_run_at;
        if interval.is_some_and(|i| late > 3 * i) {
            out.overdue.push(OverdueTask {
                id: t.id,
                overdue_minutes: minutes(late),
                description: t.description,
                persona: t.persona,
            });
        }
    }
    Some(out)
}

/// How often a schedule fires. The scheduler refuses to answer for a zone it
/// cannot name or close to a clock change; how far apart two fires are does
/// not depend on either, so UTC stands in.
fn cadence(schedule: &str, now: i64) -> Option<Cadence> {
    operator_time_zone_name()
        .and_then(|tz| classify_cadence(schedule, now, &tz))
        .or_else(|| classify_cadence(schedule, now, "Etc/UTC"))
}

/// `Math.round(ms / 60_000)`.
fn minutes(ms: i64) -> i64 {
    (ms as f64 / 60_000.0 + 0.5).floor() as i64
}

/// Active tasks of ANY persona whose directory is gone (#632). With repair on
/// they are deactivated, the same terminal state `tick` uses.
pub(super) fn orphaned_tasks(host: &Config, repair: bool, now: i64) -> OrphanedTasksReport {
    let store = task_store::open_write(&host.memory_db_path);
    let Some((store, active)) = store.and_then(|s| s.all_active().map(|a| (s, a))) else {
        log::debug("doctor: orphaned-task scan skipped", &[]);
        return OrphanedTasksReport {
            healthy: true,
            orphans: Vec::new(),
            repaired: false,
            detail: "scan skipped — task store unavailable".to_string(),
        };
    };
    let orphans: Vec<OrphanedTask> = active
        .into_iter()
        .filter(|t| !host.personas_dir.join(&t.persona).exists())
        .map(|t| OrphanedTask {
            id: t.id,
            persona: t.persona,
            description: t.description,
        })
        .collect();
    if orphans.is_empty() {
        return OrphanedTasksReport {
            healthy: true,
            orphans,
            repaired: false,
            detail: "no active tasks point at a missing persona dir".to_string(),
        };
    }
    // `None` is a write that failed (locked database): claim no repair, so the
    // run still exits 1.
    let repaired = repair
        && orphans.iter().all(|o| {
            store
                .deactivate_with_reason(
                    o.id,
                    "orphaned: persona dir missing — deactivated by doctor --fix (#632)",
                    now,
                )
                .is_some()
        });
    OrphanedTasksReport {
        healthy: false,
        detail: format!(
            "{} active task(s) whose persona dir is missing{}",
            orphans.len(),
            match (repaired, repair) {
                (true, _) => " — deactivated this run",
                (false, true) => " — could NOT be deactivated, the task store refused the write",
                (false, false) => " (run with repair to deactivate)",
            }
        ),
        orphans,
        repaired,
    }
}

// ---------------------------------------------------------------------------
// Decision model (#597)
// ---------------------------------------------------------------------------

fn fallback_method(consumer: &str) -> &'static str {
    if consumer == "judge" {
        "harness judge"
    } else {
        "keyword scorer"
    }
}

/// `buildDecisionModelReport`: configuration plus the fallback ledger. `None`
/// without a `[jev]` block, which is a valid, fully working state.
pub(super) fn decision_model(
    config: &Config,
    persona_dir: &Path,
    now_ms: f64,
) -> Option<DecisionModelReport> {
    let jev = config.jev.as_ref()?;
    let health = load_decision_model_health(persona_dir);
    let enabled = [
        ("judge", jev.judge.enabled, health.judge),
        ("router", jev.router.enabled, health.router),
    ];
    let consumers: Vec<DecisionConsumerReport> = enabled
        .into_iter()
        .filter(|(_, on, _)| *on)
        .map(|(consumer, _, h)| {
            // The window only rolls on the next WRITE, so an idle persona's
            // counters are expired here too; the last-seen facts carry over.
            let live = h
                .as_ref()
                .filter(|h| !window_expired(h, now_ms, DECISION_MODEL_HEALTH_WINDOW_HOURS));
            let set = |v: Option<String>| v.filter(|s| !s.is_empty());
            DecisionConsumerReport {
                consumer,
                calls: live.map_or(0, |h| h.calls),
                fallbacks: live.map_or(0, |h| h.fallbacks),
                consecutive_fallbacks: h.as_ref().map_or(0, |h| h.consecutive_fallbacks),
                last_ok_at: set(h.as_ref().and_then(|h| h.last_ok_at.clone())),
                last_fallback_at: set(h.as_ref().and_then(|h| h.last_fallback_at.clone())),
                last_error: set(h.and_then(|h| h.last_error)),
            }
        })
        .collect();
    // Enabled with an unresolved key falls back on every call, so it is
    // degraded even with an empty ledger.
    let key_missing = !consumers.is_empty() && jev.api_key.as_deref().is_none_or(str::is_empty);
    let falling: Vec<&DecisionConsumerReport> =
        consumers.iter().filter(|c| c.fallbacks > 0).collect();
    let detail = if consumers.is_empty() {
        format!(
            "configured ({}) but no consumer enabled — harness judge · keyword router deciding",
            jev.provider
        )
    } else if key_missing {
        let each: Vec<String> = consumers
            .iter()
            .map(|c| {
                format!(
                    "{} falling back to the {} on every call",
                    c.consumer,
                    fallback_method(c.consumer)
                )
            })
            .collect();
        format!(
            "enabled but the key ({}) is unresolved in vault/env — {}",
            jev.key_env,
            each.join("; ")
        )
    } else if !falling.is_empty() {
        let each: Vec<String> = falling
            .iter()
            .map(|c| {
                format!(
                    "{} fell back {}/{} call(s) to the {}{}",
                    c.consumer,
                    c.fallbacks,
                    c.calls,
                    fallback_method(c.consumer),
                    c.last_error
                        .as_ref()
                        .map(|e| format!(" — last error: {e}"))
                        .unwrap_or_default()
                )
            })
            .collect();
        each.join("; ")
    } else if consumers.iter().all(|c| c.calls == 0) {
        let last = consumers.iter().find_map(|c| c.last_fallback_at.as_ref());
        format!(
            "enabled; no calls recorded in this window yet{}",
            last.map(|at| format!(" (last fallback {at}, outside the current window)"))
                .unwrap_or_default()
        )
    } else {
        let each: Vec<String> = consumers
            .iter()
            .map(|c| format!("{} decided {}/{} call(s)", c.consumer, c.calls, c.calls))
            .collect();
        each.join("; ")
    };
    Some(DecisionModelReport {
        provider: jev.provider.clone(),
        model: jev.model.clone(),
        judge_enabled: jev.judge.enabled,
        router_enabled: jev.router.enabled,
        degraded: key_missing || !falling.is_empty(),
        key_missing,
        window_hours: DECISION_MODEL_HEALTH_WINDOW_HOURS,
        detail,
        consumers,
    })
}

// ---------------------------------------------------------------------------
// The host default persona (#505)
// ---------------------------------------------------------------------------

/// `defaultCheckDefaultPersona`: who am I when `--persona` is omitted, and is
/// that persona usable? Cheap and read-only.
pub(super) fn default_persona(
    host: &Config,
    state_path: &Path,
) -> Result<DefaultPersonaReport, String> {
    let resolved = host.default_persona.clone();
    let dir = host.personas_dir.join(&resolved);
    let provenance = default_persona_provenance_in(host, state_path)?;
    let exists = dir.exists();
    let served = served(host).contains(&resolved);
    let defect = default_persona_defect(host, &resolved).map(str::to_string);
    let (mcp_servers, mcp_error) = match exists.then(|| load_registry(&dir)) {
        Some(Ok(registry)) => (registry.mcp_servers.len(), None),
        Some(Err(e)) => (0, Some(e)),
        None => (0, None),
    };
    // An empty default next to a populated sibling is the signature of a
    // stale or migrated default. A sibling's broken registry is not this
    // check's business.
    let mcp_elsewhere: Vec<String> = list_persona_dirs(host)
        .into_iter()
        .filter(|name| *name != resolved)
        .filter(|name| {
            load_registry(&host.personas_dir.join(name)).is_ok_and(|r| !r.mcp_servers.is_empty())
        })
        .collect();
    let mcp_moved = mcp_servers == 0 && !mcp_elsewhere.is_empty();
    let detail = if let Some(defect) = &defect {
        format!("NOT usable: {defect}")
    } else if let Some(e) = &mcp_error {
        format!("mcp.json does not load: {e}")
    } else if mcp_moved {
        format!(
            "usable, but no MCP servers registered while {} has some — \
             commands run without --persona will not see them",
            mcp_elsewhere.join(", ")
        )
    } else {
        format!(
            "usable; {mcp_servers} MCP server(s); {}",
            if served {
                "served"
            } else {
                "NOT in the served set"
            }
        )
    };
    Ok(DefaultPersonaReport {
        healthy: defect.is_none() && mcp_error.is_none() && served && !mcp_moved,
        resolved,
        provenance,
        exists,
        served,
        defect,
        mcp_servers,
        mcp_error,
        mcp_elsewhere,
        detail,
    })
}

// ---------------------------------------------------------------------------
// Timers and maintenance
// ---------------------------------------------------------------------------

pub(super) fn timer_section(m: TimerLastFired, threshold_minutes: f64) -> TimerSection {
    TimerSection {
        stale: m.age_minutes.is_none_or(|age| age > threshold_minutes),
        last_fired: m.iso,
        age_minutes: m.age_minutes,
        threshold_minutes,
    }
}

/// `computeTimersReport`. `None` outside the real binary, like every other
/// service-manager check, so tests and dev runs stay inert.
pub(super) fn timers(default_persona: &str, now_ms: f64) -> Option<TimersReport> {
    is_current_phantombot_binary().then(|| TimersReport {
        heartbeat: timer_section(
            load_persona_heartbeat_last_fired(default_persona, true, now_ms),
            HEARTBEAT_STALE_MINUTES,
        ),
        tick: timer_section(load_tick_last_fired(now_ms), TICK_STALE_MINUTES),
    })
}

/// `defaultCheckMaintenance` (#486): last heartbeat and nightly backlog for
/// every persona this host serves.
pub(super) fn maintenance(host: &Config, now_ms: f64) -> Option<Vec<MaintenanceEntry>> {
    if !is_current_phantombot_binary() {
        return None;
    }
    let mut out = Vec::new();
    for persona in served(host) {
        let dir = host.personas_dir.join(&persona);
        if !dir.exists() {
            continue;
        }
        let marker =
            load_persona_heartbeat_last_fired(&persona, persona == host.default_persona, now_ms);
        let state = load_nightly_state(&dir);
        let health = nightly_health(&dir, now_ms, Some(&state), None);
        out.push(MaintenanceEntry {
            persona,
            heartbeat_stale: marker
                .age_minutes
                .is_none_or(|age| age > HEARTBEAT_STALE_MINUTES),
            last_heartbeat: marker.iso,
            heartbeat_age_minutes: marker.age_minutes,
            nightly_backlog: health.backlog,
            nightly_oldest_pending: health.oldest_pending,
            nightly_last_run: health.last_run,
        });
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// systemd
// ---------------------------------------------------------------------------

/// `defaultCheckSystemd`. `None` where the user bus is unreachable or this is
/// not the real binary: silence beats a misleading WARN.
pub(super) fn systemd(
    repair: bool,
    stale_timers: &[String],
    personas: &[String],
) -> Option<SystemdReport> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let sys_env = ensure_user_systemd_env_process(None);
    if !sys_env.ready || !is_current_phantombot_binary() {
        return None;
    }
    let ambient: BTreeMap<String, String> = std::env::vars().collect();
    let mut systemctl = ProcessSystemctlRunner {
        env: build_systemctl_env(&sys_env, &ambient),
    };
    let paths = PhantombotUnitPathOverrides {
        unit_path: Some(default_unit_path()),
        heartbeat_service_path: Some(heartbeat_service_path()),
        heartbeat_timer_path: Some(heartbeat_timer_path()),
        tick_service_path: Some(tick_service_path()),
        tick_timer_path: Some(tick_timer_path()),
        ..Default::default()
    };
    Some(check_units(
        &mut systemctl,
        &current_exe(),
        paths,
        repair,
        stale_timers,
        personas,
    ))
}

/// The check itself, over an injected runner and unit paths.
pub(super) fn check_units(
    systemctl: &mut dyn SystemctlRunner,
    bin_path: &str,
    overrides: PhantombotUnitPathOverrides,
    repair: bool,
    stale_timers: &[String],
    personas: &[String],
) -> SystemdReport {
    let targets = phantombot_unit_targets(bin_path, &overrides);
    let missing_unit_files: Vec<String> = targets
        .iter()
        .filter(|t| !t.path.exists())
        .map(|t| {
            t.path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        })
        .collect();
    // A unit file that exists but no longer matches this binary's template:
    // present and "active", so neither of the other two lists can see it.
    let drifted_unit_files = drifted_unit_names(&targets, &|p| std::fs::read_to_string(p).ok());
    let inactive_timers = inactive_timers(systemctl, personas);
    let mut report = SystemdReport {
        missing_unit_files,
        drifted_unit_files,
        inactive_timers,
        repaired: false,
    };
    if repair && (!report.clean() || !stale_timers.is_empty()) {
        let heal = ensure_systemd_units_current(
            systemctl,
            &EnsureUnitsCurrentOptions {
                overrides,
                bin_path: bin_path.to_string(),
                personas: Some(personas.to_vec()),
                force_rearm_timers: stale_timers.to_vec(),
                ..Default::default()
            },
        );
        match heal {
            Ok(h) => {
                report.repaired = !h.rewrote.is_empty()
                    || !h.repaired_timers.is_empty()
                    || !h.removed_retired.is_empty()
                    || !h.disabled_instances.is_empty();
            }
            Err(e) => log::warn(
                "doctor: systemd heal failed",
                &[("error", Value::String(e.to_string()))],
            ),
        }
    }
    report
}

/// Tick plus one heartbeat instance per served persona (#486). A missing or
/// disabled instance reads as "not active" and takes the same repair path.
fn inactive_timers(systemctl: &mut dyn SystemctlRunner, personas: &[String]) -> Vec<String> {
    std::iter::once(TICK_TIMER_NAME.to_string())
        .chain(personas.iter().map(|p| heartbeat_instance_timer(p)))
        .filter(|unit| {
            let r = systemctl.run(&["--user", "is-active", unit]);
            r.exit_code != 0 || r.stdout.trim() != "active"
        })
        .collect()
}
