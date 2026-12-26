//! `phantombot doctor` (`src/cli/doctor.ts`, R7, #861 item 12): the health
//! report over memory, channels, vault, timers, systemd and harnesses, plus
//! the repairs doctor still owns (systemd units and timers, the managed Pi
//! extension, editor connectors, legacy-`pi` configs, orphaned tasks). It
//! never runs an LLM, and it does not run the nightly: the sweep owns itself.
//!
//! [`report`] is the `--json` document, [`checks`] and [`harness_config`]
//! gather it, [`render`] prints the human summary.
//!
//! Recorded divergences:
//! - no `nativeAssets` section: the Rust engine extracts no embedded-pi
//!   package directory, so there is nothing to drift;
//! - a config or state.json that does not load prints `doctor: <reason>` and
//!   exits 1, where TypeScript dies on the uncaught error;
//! - a memory database Rust cannot open (it predates the schema stamp) is
//!   logged and reported with zero counts; TypeScript migrates it first;
//! - orphaned tasks whose deactivation fails stay unrepaired (exit 1);
//!   TypeScript reported that run as "scan skipped", healthy;
//! - parser error texts (TOML, JSON, an invalid nsec) are Rust's.

mod checks;
mod harness_config;
mod render;
pub mod report;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::acp_auto_install::{known_editors, reconcile_editor_connectors};
use crate::binary_identity::is_current_phantombot_binary;
use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::cli_prompt::{LinePrompter, Prompter, ValuePrompt};
use crate::config::harness_availability::{
    check_configured_harnesses, expand_systemd_path, missing_harnesses, resolved_harness_bins,
};
use crate::config::pi_extension_provision::{
    ensure_routing_extension, host_desired_routing, remove_routing_extension,
    routing_extension_status,
};
use crate::config::{with_host_harness_bins, Config, Harnesses};
use crate::log_rotate::{configured_keep, configured_max_bytes, inspect_log_dir};
use crate::memory::backup::{check_integrity, list_restore_points, IntegrityResult};
use crate::memory::drawer_ingest::drawer_path;
use crate::memory::drawers::DRAWER_KINDS;
use crate::pbot_host::resolve_persona;
use crate::services::systemd::{
    heartbeat_instance_timer, user_bus_available, PHANTOMBOT_SERVICE_PATH, TICK_TIMER_NAME,
};
use crate::turn::nightly::{load_nightly_state, nightly_health, NightlyHealthStatus};
use crate::{js, log, version};

use harness_config::{harness_config_report, HarnessConfigInput, LoadConfig};
use report::*;

const HOUR_MS: f64 = 3_600_000.0;
/// Window for the capture-health check: a "dry day" is judged over 24h.
const CAPTURE_WINDOW_HOURS: i64 = 24;
/// Below this many user turns a day without captures is simply a quiet day.
const DRY_DAY_TURN_THRESHOLD: i64 = 20;

/// One check: the production wiring, skipped, or a stand-in report.
#[derive(Default)]
pub enum Check<F> {
    #[default]
    Real,
    Skip,
    With(F),
}

type Make<'a, T> = Check<Box<dyn FnOnce() -> T + 'a>>;
type SystemdCheck<'a> = Check<Box<dyn FnOnce(&[String]) -> Option<SystemdReport> + 'a>>;
type HarnessConfigCheck<'a> = Check<Box<dyn FnOnce(bool) -> Option<HarnessConfigReport> + 'a>>;
type EditorsCheck<'a> = Check<Box<dyn FnOnce(bool) -> Vec<EditorReport> + 'a>>;

/// `RunDoctorInput`. [`RunDoctorInput::new`] is the production wiring; tests
/// replace individual checks.
pub struct RunDoctorInput<'a> {
    pub config: Option<Config>,
    pub persona: Option<&'a str>,
    /// Already-resolved configs for non-default boot personas.
    pub persona_configs: Vec<(String, Config)>,
    /// Perform the repairs doctor owns. The nightly is not among them.
    pub repair: bool,
    pub json: bool,
    pub state_path: PathBuf,
    /// The process environment (`PHANTOMBOT_PERSONA`, `PATH`, `HOME`).
    pub env: BTreeMap<String, String>,
    pub load_config: LoadConfig<'a>,
    /// Asks for a native API key; `None` declines.
    pub ask_key: &'a mut dyn FnMut(&str) -> Option<String>,
    pub check_systemd: SystemdCheck<'a>,
    pub check_timers: Make<'a, TimersReport>,
    pub check_maintenance: Make<'a, Vec<MaintenanceEntry>>,
    pub check_harnesses: Make<'a, HarnessesReport>,
    pub check_harness_config: HarnessConfigCheck<'a>,
    pub check_pi_extension: Make<'a, PiExtensionReport>,
    /// Run the REAL Pi-extension reconcile against this agent dir, without
    /// the installed-binary gate.
    pub pi_extension_agent_dir: Option<PathBuf>,
    pub check_editor_connectors: EditorsCheck<'a>,
    /// `Skip` leaves the section out of the summary.
    pub check_phantomchat: Check<()>,
    pub check_vault: Check<()>,
    /// `Skip` models a platform with no file logs (Linux: journald).
    pub service_log_dir: Check<PathBuf>,
}

impl<'a> RunDoctorInput<'a> {
    pub fn new(
        load_config: LoadConfig<'a>,
        ask_key: &'a mut dyn FnMut(&str) -> Option<String>,
    ) -> RunDoctorInput<'a> {
        RunDoctorInput {
            config: None,
            persona: None,
            persona_configs: Vec::new(),
            repair: true,
            json: false,
            state_path: crate::state::state_path(),
            env: std::env::vars_os()
                .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
                .collect(),
            load_config,
            ask_key,
            check_systemd: Check::Real,
            check_timers: Check::Real,
            check_maintenance: Check::Real,
            check_harnesses: Check::Real,
            check_harness_config: Check::Real,
            check_pi_extension: Check::Real,
            pi_extension_agent_dir: None,
            check_editor_connectors: Check::Real,
            check_phantomchat: Check::Real,
            check_vault: Check::Real,
            service_log_dir: Check::Real,
        }
    }
}

struct Target {
    host: Config,
    config: Config,
    persona: String,
}

/// `loadConfigForPersona`: resolve the persona BEFORE choosing the layer, so
/// the report never carries one persona's name and another one's settings.
fn resolve_target(input: &RunDoctorInput<'_>) -> Result<Target, String> {
    if let Some(config) = &input.config {
        return Ok(Target {
            persona: resolve_persona(input.persona, config, &input.env),
            host: config.clone(),
            config: config.clone(),
        });
    }
    let host = (input.load_config)(None)?;
    let persona = resolve_persona(input.persona, &host, &input.env);
    let held = host.persona_layer.as_ref().unwrap_or(&host.default_persona);
    let config = if persona == *held {
        host.clone()
    } else {
        with_host_harness_bins((input.load_config)(Some(&persona))?, &host)
    };
    Ok(Target {
        host,
        config,
        persona,
    })
}

/// `runDoctor`. 0 = healthy, 1 = a finding (or the report could not be made),
/// 2 = no such persona.
pub fn run_doctor(input: RunDoctorInput<'_>, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    match doctor(input, out, err) {
        Ok(code) => code,
        Err(e) => {
            let _ = writeln!(err, "doctor: {e}");
            1
        }
    }
}

fn doctor(
    mut input: RunDoctorInput<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, String> {
    let Target {
        host,
        config,
        persona,
    } = resolve_target(&input)?;
    let repair = input.repair;
    let now_ms = js::now_ms();
    let mut layers = std::mem::take(&mut input.persona_configs);
    if input.config.is_none() {
        // The ONE place non-default layers are loaded: a broken layer warns
        // exactly once here, then drops out of the reconcile below.
        let mut names = host.autostart_personas.clone().unwrap_or_default();
        if persona != host.default_persona && !names.contains(&persona) {
            names.push(persona.clone());
        }
        for name in names {
            if name == host.default_persona || layers.iter().any(|(n, _)| *n == name) {
                continue;
            }
            match (input.load_config)(Some(&name)) {
                Ok(layer) => layers.push((name, layer)),
                Err(e) => log::warn(
                    "doctor: persona config load failed",
                    &[
                        ("persona", Value::String(name)),
                        ("error", Value::String(e)),
                    ],
                ),
            }
        }
    }
    let dir = host.personas_dir.join(&persona);
    if !dir.exists() {
        let _ = writeln!(err, "persona '{persona}' not found at {}", dir.display());
        return Ok(2);
    }

    // Integrity FIRST, before anything opens the database: a corrupt file is
    // the condition doctor most needs to report. One that does not exist yet
    // is not a fault, phantombot creates it on first use.
    let db_present = host.memory_db_path.exists();
    let db = if db_present {
        check_integrity(&host.memory_db_path)
    } else {
        IntegrityResult {
            ok: true,
            detail: "not created yet".to_string(),
        }
    };
    let (capture, task_claims) = if db.ok {
        (
            capture_health(&host, &persona, now_ms),
            Some(checks::task_claim_health(
                &host.memory_db_path,
                now_ms as i64,
            )),
        )
    } else {
        (capture_report(0, 0), None)
    };

    let telegram = checks::telegram_health(&host, &layers);
    let show_phantomchat = !matches!(input.check_phantomchat, Check::Skip);
    let phantomchat = if show_phantomchat {
        checks::phantomchat_health(&host)
    } else {
        PhantomchatReport {
            healthy: true,
            listeners: 0,
            personas: Vec::new(),
        }
    };
    let show_vault = !matches!(input.check_vault, Check::Skip);
    let vault = if show_vault {
        checks::vault_health(&host)
    } else {
        VaultReport {
            healthy: true,
            personas: Vec::new(),
        }
    };
    let decision_model = checks::decision_model(&config, &dir, now_ms);

    // Timers and maintenance come before systemd: a stale marker drives the
    // forced re-arm of a timer systemd still calls active.
    let timers = match input.check_timers {
        Check::Skip => None,
        Check::With(f) => Some(f()),
        Check::Real => checks::timers(&host.default_persona, now_ms),
    };
    let maintenance = match input.check_maintenance {
        Check::Skip => None,
        Check::With(f) => Some(f()),
        Check::Real => checks::maintenance(&host, now_ms),
    };
    let default_persona = checks::default_persona(&host, &input.state_path)?;
    let stale = stale_timer_units(&host, timers.as_ref(), maintenance.as_deref());
    let systemd = match input.check_systemd {
        Check::Skip => None,
        Check::With(f) => f(&stale),
        Check::Real => checks::systemd(repair, &stale, &checks::served(&host)),
    };

    let path_env = input.env.get("PATH").cloned().unwrap_or_default();
    let harnesses = match input.check_harnesses {
        Check::Skip => None,
        Check::With(f) => Some(f()),
        Check::Real => is_current_phantombot_binary().then(|| {
            let path = if cfg!(target_os = "linux") {
                let home = input.env.get("HOME").cloned().unwrap_or_default();
                expand_systemd_path(PHANTOMBOT_SERVICE_PATH, &home)
            } else {
                path_env.clone()
            };
            HarnessesReport {
                checks: check_configured_harnesses(&config, &path),
                path,
            }
        }),
    };
    if let Some(h) = harnesses.as_ref().filter(|_| repair) {
        let bins = resolved_harness_bins(&h.checks)
            .into_iter()
            .map(|(id, bin)| (id, Some(bin)))
            .collect();
        crate::state::save_harness_bins_in(&input.state_path, &bins)?;
    }
    let harness_config = match input.check_harness_config {
        Check::Skip => None,
        Check::With(f) => f(repair),
        Check::Real if is_current_phantombot_binary() => {
            harness_config_report(HarnessConfigInput {
                host: &host,
                config: &config,
                persona: &persona,
                repair,
                path_env: &path_env,
                load_config: input.load_config,
                auth_path: None,
                ask_key: &mut *input.ask_key,
            })
            .unwrap_or_else(|e| {
                log::warn(
                    "doctor: harness config reconcile failed",
                    &[("error", Value::String(e))],
                );
                None
            })
        }
        Check::Real => None,
    };

    let agent_dir = input.pi_extension_agent_dir.as_deref();
    let pi_extension = match input.check_pi_extension {
        Check::Skip => None,
        Check::With(f) => Some(f()),
        Check::Real if agent_dir.is_some() || is_current_phantombot_binary() => {
            let holds_default = input.config.is_none() || persona == host.default_persona;
            let roster = extension_roster(&host, holds_default, &layers);
            Some(reconcile_pi_extension(&roster, agent_dir, repair))
        }
        Check::Real => None,
    };
    let editor_connectors = match input.check_editor_connectors {
        Check::Skip => None,
        Check::With(f) => Some(f(repair)),
        Check::Real => is_current_phantombot_binary().then(|| editors(repair)),
    };

    let log_dir = match input.service_log_dir {
        Check::Skip => None,
        Check::With(dir) => Some(dir),
        Check::Real => crate::services::platform::service_log_dir(None),
    };
    let max_bytes = configured_max_bytes();
    // An unreadable log directory only omits the section.
    let service_logs = log_dir.and_then(|dir| {
        let stats = inspect_log_dir(&dir, Some(max_bytes)).ok()?;
        Some(ServiceLogsReport {
            dir: dir.display().to_string(),
            bytes: stats.bytes,
            max_bytes,
            keep: configured_keep(),
            over_cap: stats.over_cap,
        })
    });

    let update_channel = match config_update_channel(&host) {
        Some(channel) => channel,
        None => crate::update::releases::DEFAULT_UPDATE_CHANNEL.as_str(),
    };
    let report = DoctorReport {
        nightly: nightly_report(&dir, now_ms),
        memory_db: memory_db_report(&host.memory_db_path, &dir, db),
        orphaned_tasks: checks::orphaned_tasks(&host, repair, now_ms as i64),
        embeddings: embeddings_report(&config.embeddings),
        update: UpdateReport {
            channel: update_channel,
            version: version::VERSION.to_string(),
        },
        persona,
        telegram,
        phantomchat,
        vault,
        service_logs,
        capture,
        decision_model,
        default_persona,
        systemd,
        timers,
        maintenance,
        harnesses,
        harness_config,
        pi_extension,
        editor_connectors,
    };

    let code = i32::from(broken(&report, db_present));
    if input.json {
        let text = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
        let _ = writeln!(out, "{text}");
        return Ok(code);
    }
    let extras = render::Extras {
        phantomchat: show_phantomchat,
        vault: show_vault,
        task_claims,
        no_user_bus: no_user_bus(&input.env),
    };
    let _ = out.write_all(render::human(&report, &extras).as_bytes());
    Ok(code)
}

/// The exit code: a diagnostic signal for humans and CI, never a gate on the
/// long-running service. Anything this run repaired counts as healthy.
fn broken(r: &DoctorReport, db_present: bool) -> bool {
    let default_persona = &r.default_persona;
    (db_present && !r.memory_db.healthy)
        || default_persona.defect.is_some()
        || default_persona.mcp_error.is_some()
        || r.nightly.health == NightlyHealthStatus::Error.as_str()
        || r.systemd
            .as_ref()
            .is_some_and(|s| !s.repaired && !s.clean())
        || r.timers
            .as_ref()
            .is_some_and(|t| t.heartbeat.stale || t.tick.stale)
        || r.harnesses
            .as_ref()
            .is_some_and(|h| !missing_harnesses(&h.checks).is_empty())
        || r.harness_config.as_ref().is_some_and(|h| {
            h.native_keys
                .iter()
                .any(|k| !k.resolved && k.repaired_with.is_none())
        })
        || r.pi_extension
            .as_ref()
            .is_some_and(|p| p.drifted && !p.repaired)
        || r.editor_connectors
            .iter()
            .flatten()
            .any(EditorReport::broken)
        || !r.telegram.healthy
        || !r.vault.healthy
        || (!r.orphaned_tasks.healthy && !r.orphaned_tasks.repaired)
        || !r.phantomchat.healthy
}

fn capture_report(user_turns: i64, captures: i64) -> CaptureReport {
    CaptureReport {
        window_hours: CAPTURE_WINDOW_HOURS,
        user_turns,
        captures,
        dry_day: user_turns >= DRY_DAY_TURN_THRESHOLD && captures == 0,
    }
}

/// Real user turns against captures over the window. Opens, and on a fresh
/// box creates, the database.
fn capture_health(host: &Config, persona: &str, now_ms: f64) -> CaptureReport {
    let since = js::iso(now_ms - CAPTURE_WINDOW_HOURS as f64 * HOUR_MS);
    let counts = crate::memory::store::open(&host.memory_db_path).and_then(|store| {
        Ok((
            store.count_user_turns_for_persona_since(persona, "telegram:", &since)?,
            store.count_captures_since(persona, &since)?,
        ))
    });
    match counts {
        Ok((turns, captures)) => capture_report(turns, captures),
        Err(e) => {
            log::warn(
                "doctor: capture counts unavailable",
                &[("error", Value::String(e.to_string()))],
            );
            capture_report(0, 0)
        }
    }
}

fn nightly_report(dir: &Path, now_ms: f64) -> NightlyReport {
    let state = load_nightly_state(dir);
    let health = nightly_health(dir, now_ms, Some(&state), None);
    let text = |key: &str| state.get(key).and_then(Value::as_str).map(str::to_string);
    let last_run = text("last_run").filter(|s| !s.is_empty());
    let age_hours = last_run
        .as_deref()
        .and_then(js::parse_iso)
        .map(|at| ((now_ms - at) / HOUR_MS * 10.0 + 0.5).floor() / 10.0);
    NightlyReport {
        last_run,
        last_status: text("last_status"),
        errors: state
            .get("errors")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|e| js::to_string(Some(e)))
            .collect(),
        age_hours,
        health: health.status.as_str(),
        detail: health.detail,
        backlog: health.backlog,
        oldest_pending: health.oldest_pending,
    }
}

fn memory_db_report(path: &Path, persona_dir: &Path, db: IntegrityResult) -> MemoryDbReport {
    let points = list_restore_points(path);
    // Newest first, stopping at the first good one: each check reads a whole
    // snapshot, and the walk back is only worth it when the newest is bad.
    let newest_good = points
        .iter()
        .find(|p| check_integrity(&p.path).ok)
        .map(|p| p.path.display().to_string());
    MemoryDbReport {
        path: path.display().to_string(),
        healthy: db.ok,
        detail: db.detail,
        bytes: std::fs::metadata(path).map(|m| m.len()).unwrap_or(0),
        restore_points: points
            .iter()
            .map(|p| RestorePointReport {
                taken_at: js::iso(p.taken_at as f64),
                bytes: p.bytes,
                path: p.path.display().to_string(),
            })
            .collect(),
        newest_good,
        unretired_drawers: DRAWER_KINDS
            .into_iter()
            .map(drawer_path)
            .filter(|rel| persona_dir.join(rel).exists())
            .collect(),
    }
}

/// Vector search is live only when the selected provider has enough
/// configuration to make a request. Informational: absence is not a fault.
pub(crate) fn embeddings_report(embeddings: &Value) -> EmbeddingsReport {
    let provider = embeddings
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("none");
    let set = |block: &str, key: &str| js::truthy(embeddings.get(block).and_then(|b| b.get(key)));
    EmbeddingsReport {
        semantic_search: match provider {
            "gemini" => set("gemini", "apiKey"),
            "openai-compatible" => {
                set("openaiCompatible", "baseUrl") && set("openaiCompatible", "model")
            }
            _ => false,
        },
        provider: provider.to_string(),
    }
}

fn config_update_channel(host: &Config) -> Option<&'static str> {
    let stated = Value::String(host.update_channel.clone()?);
    crate::update::releases::as_update_channel(&stated).map(|c| c.as_str())
}

/// Timers that fired before and then went stale: the `active (elapsed)`
/// zombies `is-active` cannot see. A marker that never existed is a fresh
/// install and is left to the missing / inactive checks.
fn stale_timer_units(
    host: &Config,
    timers: Option<&TimersReport>,
    maintenance: Option<&[MaintenanceEntry]>,
) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(t) = timers {
        if t.heartbeat.stale && t.heartbeat.last_fired.is_some() {
            out.push(heartbeat_instance_timer(&host.default_persona));
        }
        if t.tick.stale && t.tick.last_fired.is_some() {
            out.push(TICK_TIMER_NAME.to_string());
        }
    }
    for m in maintenance.unwrap_or_default() {
        if m.persona != host.default_persona && m.heartbeat_stale && m.last_heartbeat.is_some() {
            out.push(heartbeat_instance_timer(&m.persona));
        }
    }
    out
}

/// The served roster's harness layers, default persona first. The managed Pi
/// extension dir is ONE per host, so its desired state never comes from the
/// invoking persona's layer alone.
fn extension_roster(
    host: &Config,
    host_holds_default: bool,
    layers: &[(String, Config)],
) -> Vec<Harnesses> {
    let mut out = Vec::new();
    for name in checks::served(host) {
        if name == host.default_persona && host_holds_default {
            out.push(host.harnesses.clone());
        } else if let Some((_, layer)) = layers.iter().find(|(n, _)| *n == name) {
            out.push(layer.harnesses.clone());
        } else if name == host.default_persona {
            log::warn(
                "doctor: pi-extension roster has no layer for the default persona; reconcile may disagree with startup",
                &[("persona", Value::String(name))],
            );
        }
    }
    out
}

fn reconcile_pi_extension(
    roster: &[Harnesses],
    agent_dir: Option<&Path>,
    repair: bool,
) -> PiExtensionReport {
    let routing = host_desired_routing(roster);
    let status = routing_extension_status(routing.as_ref(), agent_dir);
    let mut repaired = false;
    if repair && status.drifted {
        if status.should_exist {
            ensure_routing_extension(routing.as_ref(), agent_dir);
        } else {
            remove_routing_extension(agent_dir);
        }
        // The writers swallow their I/O errors, so ask the disk whether the
        // repair took instead of claiming it.
        repaired = !routing_extension_status(routing.as_ref(), agent_dir).drifted;
        if !repaired {
            log::warn("doctor: pi extension repair failed", &[]);
        }
    }
    PiExtensionReport {
        should_exist: status.should_exist,
        present: status.present,
        drifted: status.drifted,
        dir: status.dir.display().to_string(),
        repaired,
    }
}

fn editors(repair: bool) -> Vec<EditorReport> {
    reconcile_editor_connectors(&checks::current_exe(), repair, &known_editors(), None, None)
        .into_iter()
        .map(|e| EditorReport {
            editor: e.editor,
            action: e.action.as_str(),
            settings_path: e.settings_path,
            error: e.error,
            proposed_api: e.proposed_api.map(|p| p.as_str()),
            proposed_api_error: e.proposed_api_error,
        })
        .collect()
}

/// #672: on a systemd boot, agent wakes need the user bus. Without a systemd
/// boot there is no tick unit and the bus is irrelevant.
fn no_user_bus(env: &BTreeMap<String, String>) -> bool {
    #[cfg(unix)]
    // SAFETY: getuid cannot fail.
    let uid = Some(unsafe { libc::getuid() });
    #[cfg(not(unix))]
    let uid = None;
    cfg!(target_os = "linux")
        && is_current_phantombot_binary()
        && Path::new("/run/systemd/system").exists()
        && !user_bus_available(
            true,
            env.get("XDG_RUNTIME_DIR").map(String::as_str),
            uid,
            None,
        )
}

// ---------------------------------------------------------------------------
// Command
// ---------------------------------------------------------------------------

const DOCTOR_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description:
            "Persona name (default: PHANTOMBOT_PERSONA env, then the configured default persona).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "repair",
        kind: ArgKind::Boolean,
        required: false,
        description:
            "Repair drifted systemd units, timers, the Pi extension and editor connectors. Pass --no-repair to only report.",
        default: Some("true"),
        alias: None,
    },
    ArgDef {
        name: "json",
        kind: ArgKind::Boolean,
        required: false,
        description: "Emit the report as JSON (for schedulers / scripts).",
        default: Some("false"),
        alias: None,
    },
];

pub(crate) const DOCTOR: CommandDef = CommandDef {
    name: "doctor",
    description:
        "Report memory, channel, timer and harness health. Repairs nothing; the nightly sweep does.",
    args: DOCTOR_ARGS,
    subcommands: &[],
    run: Some(doctor_run),
};

/// `promptForNativeKey` over the terminal. Without a TTY it always declines
/// and the report names the command to run instead.
pub(crate) fn ask_key_live(question: &str) -> Option<String> {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        return None;
    }
    // stderr, so `--json` keeps stdout to the document.
    LinePrompter::new(stdin.lock(), std::io::stderr()).value(&ValuePrompt {
        title: question.to_string(),
        hint: None,
        masked: true,
        initial: None,
        allow_empty: true,
    })
}

fn doctor_run(a: &Parsed) -> i32 {
    let persona = a.truthy_text("persona");
    let load = |persona: Option<&str>| crate::config::load(persona).map_err(|e| e.to_string());
    let mut ask = ask_key_live;
    let mut input = RunDoctorInput::new(&load, &mut ask);
    input.persona = persona.as_deref();
    input.repair = a.truthy("repair");
    input.json = a.truthy("json");
    run_doctor(input, &mut std::io::stdout(), &mut std::io::stderr())
}

/// `phantombot doctor` (its arguments).
pub fn run(args: &[String]) -> i32 {
    cli::run_command(
        &DOCTOR,
        args,
        Some(Parent {
            name: "phantombot",
            version: Some(version::VERSION),
        }),
    )
}
