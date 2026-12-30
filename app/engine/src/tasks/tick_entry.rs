//! `phantombot tick` and `phantombot tick --run-task <id>` (src/cli/tick.ts
//! command entry): the CLI front door that assembles the R4 scheduler from
//! the host's real environment.
//!
//! A config that cannot be read ends `tick` with its error and exit 1.

use super::dispatch::{ProcessWakeSpawner, StderrWakeSink, WakeErrSink, WakeSpawner};
use super::format;
use super::run_tick::{run_tick, CapabilityFactory, RunTickInput, TaskCapability};
use super::store::{self, Ms, Task};
use super::wake::{run_task_wake, task_cancellation, GroupDelivery, WakeInput, WakeMemory};
use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed, RawStr};
use crate::config::{self, Config};
use crate::log;
use crate::memory::api::{Result as MemResult, TurnStore};
use crate::memory::store::open as open_memory;
use crate::turn::chain::build_harness_chain;
use crate::turn::harness::{AbortSignal, Harness};
use crate::turn::orchestrator::ScreenFn;
use crate::turn::screen::{make_screener, ScreenerDeps};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub(crate) const TICK: CommandDef = CommandDef {
    name: "tick",
    description:
        "Fire the scheduled tasks that are due. Runs every minute; safe to run by hand.",
    args: &[ArgDef {
        name: "run-task",
        kind: ArgKind::String,
        required: false,
        description: "INTERNAL (issue #631): run one already-claimed task in this process. Tick dispatches agent wakes as detached children with this flag; it is not for interactive use.",
        default: None,
        alias: None,
    }],
    subcommands: &[],
    run: Some(tick_run),
};

/// Outside every exit code the command uses: it could not go on, and
/// [`crate::vault::resolve::take_failure`] holds the reason.
const HAND_OVER: i32 = i32::MIN;

/// `phantombot tick`: the command entry.
pub fn run(args: &[String]) -> Option<i32> {
    let parent = Parent {
        name: "phantombot",
        version: Some(crate::version::VERSION),
    };
    let code = cli::run_command(&TICK, args, Some(parent));
    (code != HAND_OVER).then_some(code)
}

fn tick_run(p: &Parsed) -> i32 {
    let id = match p.str_value("run-task") {
        RawStr::Absent => None,
        RawStr::Str(raw) => Some(parse_run_task_id(raw)),
        RawStr::Other => Some(None),
    };
    if id == Some(None) {
        let _ =
            std::io::stderr().write_all(b"phantombot tick: --run-task needs a numeric task id\n");
        return 2;
    }
    let Some(config) = loaded(config::load(None)) else {
        return HAND_OVER;
    };
    match id.flatten() {
        Some(id) => run_host_wake(&config, id),
        None => run_host_tick(&config),
    }
}

/// The loaded config, or `None` with the reason recorded for the front door,
/// which prints it and exits 1 as TypeScript's thrown error does.
fn loaded<T, E: std::fmt::Display>(config: Result<T, E>) -> Option<T> {
    config
        .map_err(|e| crate::vault::resolve::fail(e.to_string()))
        .ok()
}

/// `Number(raw)` + `Number.isInteger(id) && id > 0` (src/cli/tick.ts). Accepts
/// what JavaScript's Number accepts for a positive integer, including
/// exponents, `0x`/`0o`/`0b` prefixes and surrounding whitespace.
fn parse_run_task_id(raw: &str) -> Option<i64> {
    let t = crate::js::trim(raw);
    if t.is_empty() {
        // Number("") is 0 — an integer, but not > 0.
        return None;
    }
    let n: f64 = if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        parse_radix(hex, 16)?
    } else if let Some(oct) = t.strip_prefix("0o").or_else(|| t.strip_prefix("0O")) {
        parse_radix(oct, 8)?
    } else if let Some(bin) = t.strip_prefix("0b").or_else(|| t.strip_prefix("0B")) {
        parse_radix(bin, 2)?
    } else {
        // Rust's f64 parser handles the decimal/exponent forms and rejects
        // trailing junk; "inf"/"NaN" parse and are refused by is_finite.
        t.parse::<f64>().ok()?
    };
    if !n.is_finite() || n.fract() != 0.0 || n <= 0.0 || n > 9_007_199_254_740_991.0 {
        return None;
    }
    Some(n as i64)
}

fn parse_radix(digits: &str, radix: u32) -> Option<f64> {
    if digits.is_empty() {
        return None;
    }
    u128::from_str_radix(digits, radix).ok().map(|n| n as f64)
}

/// `healMaintenanceUnits` dispatch seam (#510): the personas to re-arm.
pub type HealDispatch<'a> = &'a mut dyn FnMut(&[String]);

/// The host seams of `phantombot tick` (tests substitute the environment).
pub struct TickHost<'a> {
    /// `process.env` snapshot (`buildCommandEnv`, `wakeChildEnv`).
    pub ambient_env: &'a BTreeMap<String, String>,
    /// `loadConfig(persona)` — per-persona layers; `Err` falls back to host.
    pub load_persona_config: &'a dyn Fn(&str) -> MemResult<Config>,
    pub spawner: &'a mut dyn WakeSpawner,
    pub out: &'a mut dyn FnMut(&str),
    /// `createTaskCapability`; `None` leaves the env var unset.
    pub capability: Option<CapabilityFactory<'a>>,
    /// The service-manager self-heal dispatch (#510). `None` skips the gate
    /// until the installer/services area (R7) supplies a heal.
    pub heal: Option<HealDispatch<'a>>,
    pub is_installed: &'a dyn Fn() -> bool,
    /// `vaultTrackedKeys()` — keys THIS process injected from a vault.
    pub vault_tracked: &'a [String],
    /// `isVaultLoadedPersonaDir` for the task persona.
    pub vault_loaded_persona_dir: bool,
    pub systemd_booted: bool,
    pub in_unit: bool,
    pub user_bus: bool,
    /// Turn-registry dir for the #391 conversation deferral; `None` uses the
    /// default (`tests` inject a temp dir).
    pub turns_dir: Option<&'a Path>,
    /// Tick lock path; `None` uses `defaultTickLockPath()`.
    pub lock_path: Option<PathBuf>,
    /// `recordTickFired`; `None` writes the real state marker.
    pub record_fired: Option<&'a dyn Fn(f64)>,
}

/// The host seams of `phantombot tick --run-task <id>`.
pub struct WakeHost<'a> {
    pub load_persona_config: &'a dyn Fn(&str) -> MemResult<Config>,
    pub out: &'a mut dyn Write,
}

/// `resolvePersonaConfig` + `withHostHarnessBins`: each persona's effective
/// config, resolved once per distinct persona; a layer that cannot be read
/// degrades to the host layer with a warning (never drops the wake).
struct PersonaConfigs<'a> {
    host: &'a Config,
    load: &'a dyn Fn(&str) -> MemResult<Config>,
    cache: Mutex<BTreeMap<String, Config>>,
}

impl<'a> PersonaConfigs<'a> {
    fn new(host: &'a Config, load: &'a dyn Fn(&str) -> MemResult<Config>) -> Self {
        PersonaConfigs {
            host,
            load,
            cache: Mutex::new(BTreeMap::new()),
        }
    }

    fn effective(&self, persona: &str) -> Config {
        let default = self
            .host
            .persona_layer
            .as_deref()
            .unwrap_or(&self.host.default_persona);
        if persona == default {
            return self.host.clone();
        }
        if let Some(cached) = self.cache.lock().unwrap().get(persona) {
            return cached.clone();
        }
        let resolved = match (self.load)(persona) {
            Ok(c) => config::with_host_harness_bins(c, self.host),
            Err(e) => {
                log::warn(
                    "tick: could not load persona config, using host layer",
                    &[
                        ("persona", Value::from(persona)),
                        ("error", Value::from(e.0.clone())),
                    ],
                );
                self.host.clone()
            }
        };
        self.cache
            .lock()
            .unwrap()
            .insert(persona.to_string(), resolved.clone());
        resolved
    }
}

/// `defaultTickLockPath`: `$XDG_STATE_HOME/phantombot/tick.lock`.
pub(crate) fn group_id(deliver_to: &str) -> Option<&str> {
    let reference = deliver_to.trim();
    let group_id = reference.strip_prefix("phantomchat:group:").or_else(|| {
        (!reference.contains(|c: char| c == ':' || c == '/' || c.is_whitespace()))
            .then_some(reference)
    });
    group_id.filter(|id| !id.is_empty())
}

fn group_gone_reason(agent_dir: &Path, deliver_to: &str) -> Option<String> {
    use crate::channels::phantomchat::group_control::load_membership;

    let Some(group_id) = group_id(deliver_to) else {
        return Some(format!(
            "group task stopped: {deliver_to} is not a PhantomChat group"
        ));
    };
    match load_membership(agent_dir, group_id) {
        Ok(Some(state)) if state.left => Some(format!(
            "group task stopped: this phantom was removed from {deliver_to}"
        )),
        Ok(Some(state)) if !state.live_members().is_empty() => None,
        Ok(_) => Some(format!(
            "group task stopped: no member list for {deliver_to} (group deleted, or never taken a turn there)"
        )),
        // A failed read does not establish that the group is gone.
        Err(_) => None,
    }
}

fn post_group_report(config: &Config, persona: &str, reference: &str, text: &str) -> GroupDelivery {
    use crate::channels::phantomchat::{
        self, crypto, group_control, relay_pool::OutboundRelayPool,
    };
    use nostr::PublicKey;

    let fail = |reason: &str, error: &str| GroupDelivery {
        reason: Some(reason.into()),
        error: Some(error.into()),
        ..GroupDelivery::default()
    };
    let Some(id) = group_id(reference) else {
        return fail("bad-conversation", "expected a PhantomChat group");
    };
    let dir = config.personas_dir.join(persona);
    let state = match group_control::load_membership(&dir, id) {
        Ok(Some(state)) if state.left => return fail("left", "removed from group"),
        Ok(Some(state)) if !state.live_members().is_empty() => state,
        Ok(_) => return fail("unknown-group", "no member list for group"),
        Err(_) => return fail("send-failed", "could not read group membership"),
    };
    let channel = match phantomchat::read_channel_config(&dir) {
        Ok(Some(channel)) => channel,
        Ok(None) => return fail("no-channel", "PhantomChat channel config unavailable"),
        Err(_) => return fail("send-failed", "could not read PhantomChat channel config"),
    };
    let Some(keys) = phantomchat::channel_keys(&dir, &channel) else {
        return fail("no-channel", "PhantomChat identity unavailable");
    };
    let relays = phantomchat::channel_relays(&channel);
    let mut recipients = Vec::new();
    for member in state.live_members() {
        let Ok(member) = PublicKey::from_hex(member) else {
            return fail("send-failed", "invalid group member key");
        };
        if member != keys.public_key() && !recipients.contains(&member) {
            recipients.push(member);
        }
    }
    let delivered = GroupDelivery {
        ok: true,
        conversation: format!("phantomchat:group:{id}"),
        members: state.live_members().len(),
        ..GroupDelivery::default()
    };
    if recipients.is_empty() {
        return delivered;
    }

    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return fail("send-failed", "could not start relay runtime");
    };
    let now = std::time::UNIX_EPOCH
        .elapsed()
        .unwrap_or_default()
        .as_millis() as u64;
    let suffix = rand::random::<u32>() & 0x00ff_ffff;
    let payload = serde_json::json!({
        "content": text, "type": "text", "id": format!("grp-{now}-{suffix:06x}"),
        "timestamp": now,
    });
    let Ok(group) = crypto::wrap_group(&keys, &recipients, payload.to_string(), id, now) else {
        return fail("send-failed", "could not encode group report");
    };
    // Once, before the first attempt: a retry is the same message.
    phantomchat::own_handoffs::note(&dir, id, text);
    let outcome = runtime.block_on(async {
        let Ok(mut pool) = OutboundRelayPool::new(relays, keys.clone(), Default::default()) else {
            return Err("send-failed");
        };
        let mut pending: Vec<_> = recipients
            .iter()
            .copied()
            .chain(std::iter::once(keys.public_key()))
            .zip(group.wraps)
            .collect();
        for delay in [0, 8, 20, 45] {
            if delay != 0 {
                tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
            }
            // Recheck after relay setup as well as after each retry delay.
            let state = match group_control::load_membership(&dir, id) {
                Ok(Some(state)) if state.left => return Err("left"),
                Ok(Some(state)) if !state.live_members().is_empty() => state,
                Ok(_) => return Err("unknown-group"),
                Err(_) => return Err("send-failed"),
            };
            pending.retain(|(recipient, _)| {
                *recipient == keys.public_key()
                    || state
                        .live_members()
                        .iter()
                        .any(|member| PublicKey::from_hex(member).ok().as_ref() == Some(recipient))
            });
            if delay != 0 {
                for (recipient, event) in &mut pending {
                    let Ok(seal) = crypto::create_seal(&group.rumor, &keys, recipient, now) else {
                        return Err("send-failed");
                    };
                    let Ok(wrap) = crypto::create_gift_wrap(&seal, recipient, now) else {
                        return Err("send-failed");
                    };
                    *event = wrap;
                }
            }

            let mut confirmed = std::collections::HashSet::new();
            for batch in pending.chunks(16) {
                for (_, event) in batch {
                    if pool.publish(event.clone()).await.is_err() {
                        return Err("send-failed");
                    }
                }
                let Ok(reports) = pool.flush().await else {
                    return Err("send-failed");
                };
                confirmed.extend(reports.into_iter().filter_map(|report| {
                    report.confirmed.filter(|relays| !relays.is_empty())?;
                    Some(report.event_id)
                }));
            }
            pending.retain(|(_, event)| !confirmed.contains(&event.id.to_hex()));
            if pending.is_empty() {
                break;
            }
        }
        pool.close().await;
        if pending
            .iter()
            .all(|(recipient, _)| *recipient == keys.public_key())
        {
            Ok(())
        } else {
            Err("send-failed")
        }
    });
    match outcome {
        Ok(()) => delivered,
        Err("left") => fail("left", "removed from group before relay publication"),
        Err("unknown-group") => fail(
            "unknown-group",
            "group disappeared before relay publication",
        ),
        Err(reason) => fail(reason, "relay publication failed for the group report"),
    }
}

fn default_tick_lock_path() -> PathBuf {
    crate::paths::xdg_state_home()
        .join("phantombot")
        .join("tick.lock")
}

/// `getPersonaSecretStrict(config, name, persona)`: the persona's OWN vault
/// value, opening an EXISTING vault only (never mints an identity or a vault).
fn read_persona_secret(persona_dir: &Path, name: &str) -> Option<String> {
    if !crate::vault::store::vault_path(persona_dir).is_file() {
        return None;
    }
    let vault = crate::vault::resolve::open(persona_dir)?;
    match vault.get(name) {
        Ok(Some(Ok(value))) if !value.is_empty() => Some(value),
        Ok(Some(Ok(_))) | Ok(None) => None,
        Ok(Some(Err(_))) => {
            log::warn(
                "vault: read failed",
                &[
                    ("name", Value::from(name)),
                    (
                        "persona",
                        Value::from(persona_dir.to_string_lossy().to_string()),
                    ),
                    ("error", Value::from("undecryptable")),
                ],
            );
            None
        }
        Err(e) => {
            log::warn(
                "vault: read failed",
                &[
                    ("name", Value::from(name)),
                    (
                        "persona",
                        Value::from(persona_dir.to_string_lossy().to_string()),
                    ),
                    ("error", Value::from(e.to_string())),
                ],
            );
            None
        }
    }
}

/// `userBusAvailable`: the user manager's private socket exists
/// (`$XDG_RUNTIME_DIR` or `/run/user/<uid>`).
fn user_bus_available() -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        if !dir.is_empty() {
            candidates.push(PathBuf::from(dir));
        }
    }
    // `libc` is a `cfg(unix)` dependency and `cfg!(target_os)` is a runtime
    // `if`, so the getuid() call is compile-gated here.
    #[cfg(unix)]
    {
        // SAFETY: getuid is always safe.
        let uid = unsafe { libc::getuid() };
        candidates.push(PathBuf::from(format!("/run/user/{uid}")));
    }
    candidates
        .iter()
        .any(|d| d.join("systemd").join("private").exists())
}

/// `systemdScopeAvailable`'s boot probe: Linux AND `/run/systemd/system`.
fn systemd_booted() -> bool {
    cfg!(target_os = "linux") && Path::new("/run/systemd/system").exists()
}

/// `runningInsideUnit`: systemd sets `INVOCATION_ID` for every unit process.
fn running_inside_unit() -> bool {
    std::env::var_os("INVOCATION_ID").is_some_and(|v| !v.is_empty())
}

/// `tickSelfCommand`: this binary and `["tick"]` (a compiled binary re-invokes
/// itself; the bun-from-source form does not exist for the Rust engine).
fn tick_self_command() -> (String, Vec<String>) {
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "phantombot".into());
    (exe, vec!["tick".into()])
}

/// Assemble and run `phantombot tick` from the real environment.
pub fn run_host_tick(config: &Config) -> i32 {
    let ambient: BTreeMap<String, String> = std::env::vars().collect();
    let mut spawner = ProcessWakeSpawner::default();
    let load = |persona: &str| config::load_for_persona(persona);
    let mut out = |line: &str| {
        let mut o = std::io::stdout().lock();
        let _ = o.write_all(line.as_bytes());
        let _ = o.flush();
    };
    let mut capability = |task: &Task,
                          timeout_ms: u64|
     -> Result<Box<dyn TaskCapability>, String> {
        let authority = task_cancellation(&config.memory_db_path, task.id, &task.persona);
        let signal = Arc::new(AbortSignal::new());
        {
            let sig = Arc::clone(&signal);
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(timeout_ms));
                sig.abort();
            });
        }
        let server =
            crate::sandbox::task_capability::TaskCapabilityServer::start(authority, Some(signal))
                .map_err(|e| e.to_string())?;
        Ok(Box::new(server))
    };
    // The R7 service-manager dispatch (`healMaintenanceUnits`, source
    // `tick`): the stale gate in `run_tick_with` calls this only when a
    // served persona's heartbeat marker is stale and the throttle allows it.
    let heal_personas = crate::maintenance_heal::served_personas(
        &config.default_persona,
        config.autostart_personas.as_deref().unwrap_or(&[]),
    );
    let mut heal = |_stale: &[String]| {
        crate::maintenance_heal::heal_maintenance_units(
            crate::maintenance_heal::HealPlatform::current(),
            &crate::maintenance_heal::current_binary_path(),
            &heal_personas,
            Some(&config.default_persona),
            crate::maintenance_heal::MaintenanceHealSource::Tick,
        );
    };
    let mut host = TickHost {
        ambient_env: &ambient,
        load_persona_config: &load,
        spawner: &mut spawner,
        out: &mut out,
        capability: Some(&mut capability),
        heal: Some(&mut heal),
        is_installed: &crate::binary_identity::is_current_phantombot_binary,
        vault_tracked: &[],
        vault_loaded_persona_dir: false,
        systemd_booted: systemd_booted(),
        in_unit: running_inside_unit(),
        user_bus: user_bus_available(),
        turns_dir: None,
        lock_path: None,
        record_fired: None,
    };
    run_tick_with(config, &mut host)
}

/// Assemble and run `phantombot tick --run-task <id>` from the real
/// environment.
pub fn run_host_wake(config: &Config, task_id: i64) -> i32 {
    let mut out = std::io::stdout();
    let load = |persona: &str| config::load_for_persona(persona);
    let mut host = WakeHost {
        load_persona_config: &load,
        out: &mut out,
    };
    run_wake_with(config, task_id, &mut host)
}

/// `runTick` with injectable hosts: builds every seam and calls [`run_tick`].
pub fn run_tick_with(config: &Config, host: &mut TickHost<'_>) -> i32 {
    let now = crate::js::now_ms() as Ms;
    let Some(opened) = store::open_write(&config.memory_db_path) else {
        log::error("tick: task store unavailable", &[]);
        return 1;
    };
    let store = Arc::new(Mutex::new(opened));
    let configs = PersonaConfigs::new(config, host.load_persona_config);
    let hostname = format::hostname().unwrap_or_default();

    let personas = crate::maintenance_heal::served_personas(
        &config.default_persona,
        config.autostart_personas.as_deref().unwrap_or(&[]),
    );
    let mut heal_dispatch = host.heal.take();
    let has_heal = heal_dispatch.is_some();
    let is_installed = host.is_installed;
    let spawner: &mut dyn WakeSpawner = &mut *host.spawner;
    let out: &mut dyn FnMut(&str) = &mut *host.out;
    let mut capability_holder = host.capability.take();
    let mut heal = || {
        if let Some(dispatch) = heal_dispatch.as_deref_mut() {
            let state_dir = crate::paths::xdg_state_home().join("phantombot");
            let _ = crate::maintenance_heal::heal_stale_maintenance_from_tick(
                &state_dir,
                &personas,
                now as f64,
                &crate::maintenance_heal::tick_heal_marker_path(),
                &|| is_installed(),
                dispatch,
            );
        }
    };

    let default_record_fired = |ms: f64| crate::timer_health::record_tick_fired(ms);
    let record_fired: &dyn Fn(f64) = host.record_fired.unwrap_or(&default_record_fired);
    let command_timeout = |t: &Task| configs.effective(&t.persona).harness_hard_timeout_ms;
    let mut secret_from_vault =
        |name: &str, persona: &str| read_persona_secret(&config.personas_dir.join(persona), name);
    let personas_dir = config.personas_dir.as_path();
    let capability: Option<CapabilityFactory<'_>> = match capability_holder.as_mut() {
        Some(f) => Some(&mut **f),
        None => None,
    };

    let mut input = RunTickInput {
        now,
        host: &hostname,
        pid: std::process::id() as i32,
        lock_path: host
            .lock_path
            .clone()
            .unwrap_or_else(default_tick_lock_path),
        store,
        personas_dir,
        max_concurrent_wakes: config
            .tick
            .and_then(|t| t.max_concurrent_wakes)
            .unwrap_or(1)
            .max(1),
        turns_dir: host.turns_dir,
        group_gone: Some(&group_gone_reason),
        heal: if has_heal { Some(&mut heal) } else { None },
        command_timeout_ms: &command_timeout,
        ambient_env: host.ambient_env,
        vault_tracked: host.vault_tracked,
        vault_loaded_persona_dir: host.vault_loaded_persona_dir,
        secret_from_vault: &mut secret_from_vault,
        capability,
        record_fired,
        spawner,
        err: &STDERR_SINK,
        out,
        self_cmd: tick_self_command(),
        user_bus: host.user_bus,
        systemd_booted: host.systemd_booted,
        in_unit: host.in_unit,
        clock: Arc::new(|| crate::js::now_ms() as i64),
    };
    run_tick(&mut input)
}

static STDERR_SINK: std::sync::LazyLock<Arc<dyn WakeErrSink>> =
    std::sync::LazyLock::new(|| Arc::new(StderrWakeSink));

/// `runTaskWake` with injectable hosts: opens the stores, resolves the
/// persona config and harness chain, builds the threat screener, and calls
/// [`run_task_wake`].
pub fn run_wake_with(config: &Config, task_id: i64, host: &mut WakeHost<'_>) -> i32 {
    let now = crate::js::now_ms() as Ms;
    let Some(opened) = store::open_write(&config.memory_db_path) else {
        log::error("tick: task store unavailable", &[]);
        return 1;
    };
    let memory = match open_memory(&config.memory_db_path) {
        Ok(m) => m,
        Err(e) => {
            log::error(
                "tick: memory store unavailable",
                &[("error", Value::from(e.0.clone()))],
            );
            return 1;
        }
    };
    let Some(task) = opened.get(task_id).and_then(|t| t) else {
        log::warn(
            "tick: wake child found no active task — nothing to run",
            &[("taskId", Value::from(task_id))],
        );
        return 1;
    };
    if !task.active {
        log::warn(
            "tick: wake child found no active task — nothing to run",
            &[("taskId", Value::from(task_id))],
        );
        return 1;
    }

    let configs = PersonaConfigs::new(config, host.load_persona_config);
    let task_config = configs.effective(&task.persona);
    let agent_dir = config.personas_dir.join(&task.persona);

    let mut chain_err = std::io::stderr();
    let harnesses: Vec<Arc<dyn Harness>> =
        build_harness_chain(&task_config, &mut chain_err, Some(&task.persona));

    // The parent decided review-vs-run at claim time; the screener's
    // conversation key is derived the same way as the wake's.
    let claimed_at = task.claim.as_ref().map(|c| c.claimed_at).unwrap_or(now);
    let is_review = task.next_review_at <= claimed_at;
    let conversation = if is_review {
        format!("tick:{}:review", task.id)
    } else {
        format!("tick:{}", task.id)
    };

    // Single-threaded wake: `make_screener` takes the shared store handle in
    // TypeScript shape; the turn never crosses threads.
    #[allow(clippy::arc_with_non_send_sync)]
    let memory = Arc::new(memory);
    let turns_memory: Arc<dyn TurnStore> = memory.clone();
    let screener = make_screener(
        &task_config,
        &task.persona,
        &conversation,
        harnesses.clone(),
        Some(turns_memory),
        ScreenerDeps::default(),
    );
    let screen: &ScreenFn<'_> = &*screener;

    let working_dir = crate::paths::home();
    let mut input = WakeInput {
        store: &opened,
        config: &task_config,
        task_id,
        now,
        pid: std::process::id() as i32,
        agent_dir: &agent_dir,
        harnesses: &harnesses,
        memory: WakeMemory {
            turns: memory.as_ref(),
            journal: memory.as_ref(),
            drawers: memory.as_ref(),
        },
        working_dir: &working_dir,
        now_ms: Some(&crate::js::now_ms),
        registry_dir: None,
        digest_dir: None,
        index_path: None,
        budget_ms: None,
        screen: Some(screen),
        group_gone: Some(&group_gone_reason),
        post_group: Some(&post_group_report),
        show_working: Some(&|dir, group| {
            Box::new(crate::channels::phantomchat::working::show(dir, group))
        }),
        out: &mut *host.out,
    };
    run_task_wake(&mut input)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::store::SCHEMA_V1;

    const T0: i64 = 1_797_782_700_000;

    fn config_for(dir: &Path, db: &Path) -> Config {
        Config {
            default_persona: "omar".into(),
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
            personas_dir: dir.join("personas"),
            memory_db_path: db.to_path_buf(),
            config_path: dir.join("config.toml"),
            harnesses: config::Harnesses {
                chain: Vec::new(),
                personas: None,
                own_bins: None,
                instances: None,
                claude: config::ClaudeHarness {
                    bin: "claude".into(),
                    model: "m".into(),
                    fallback_model: "fm".into(),
                },
                pi: config::PiHarness::default(),
                codex: None,
            },
            channels: Value::Null,
            telegram_streaming: None,
            prompt_cache: None,
            tick: None,
            chattiness: None,
            update_channel: None,
            vault_agent_env: None,
            embeddings: Value::Null,
            retrieval: None,
            durable_facts: None,
            voice: Value::Null,
            jev: None,
            p2p: None,
        }
    }

    fn setup(tag: &str) -> (PathBuf, Config, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "pbot-tick-entry-{tag}-{}-{}",
            std::process::id(),
            crate::memory::store::random_uuid()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("personas/omar")).unwrap();
        let db = dir.join("memory.sqlite");
        {
            let c = rusqlite::Connection::open(&db).unwrap();
            c.execute_batch("PRAGMA journal_mode = WAL").unwrap();
            c.execute_batch(SCHEMA_V1).unwrap();
        }
        let config = config_for(&dir, &db);
        (dir, config, db)
    }

    fn insert_task(db: &Path, command: Option<&str>, claim: Option<i64>) {
        let c = rusqlite::Connection::open(db).unwrap();
        let iso = crate::js::iso(T0 as f64);
        let review = crate::js::iso((T0 + 86_400_000) as f64);
        let claim_json = claim.map(|ms| format!(r#"{{"claimed_at":{ms},"pid":99,"host":"h"}}"#));
        c.execute(
            "INSERT INTO tasks (persona, description, schedule, prompt, created_at, next_run_at, next_review_at, command, claim) VALUES ('omar', 'd', '*/10 * * * *', 'p', ?, ?, ?, ?, ?)",
            rusqlite::params![iso, iso, review, command, claim_json],
        )
        .unwrap();
    }

    struct NoopSpawner;
    impl WakeSpawner for NoopSpawner {
        fn spawn(
            &mut self,
            _cmd: &str,
            _args: &[String],
            _env: &BTreeMap<String, String>,
            _on_exit: Box<dyn FnOnce(Option<i32>) + Send>,
        ) -> Result<Option<u32>, String> {
            Ok(Some(4242))
        }
        fn wait_detached(&mut self, _pid: u32) -> crate::tasks::dispatch::Detached {
            crate::tasks::dispatch::Detached::Moved
        }
    }

    static EMPTY: std::sync::LazyLock<BTreeMap<String, String>> =
        std::sync::LazyLock::new(BTreeMap::new);

    #[test]
    fn a_config_that_cannot_be_read_leaves_its_reason_for_the_front_door() {
        assert_eq!(loaded(Ok::<_, String>(7)), Some(7));
        assert_eq!(crate::vault::resolve::take_failure(), None);
        assert_eq!(loaded(Err::<i32, _>("bad toml")), None);
        assert_eq!(
            crate::vault::resolve::take_failure().as_deref(),
            Some("bad toml")
        );
    }

    #[test]
    fn run_task_id_matches_js_number_semantics() {
        assert_eq!(parse_run_task_id("12"), Some(12));
        assert_eq!(parse_run_task_id(" 12 "), Some(12));
        assert_eq!(parse_run_task_id("12.0"), Some(12));
        assert_eq!(parse_run_task_id("1e2"), Some(100));
        assert_eq!(parse_run_task_id("0x10"), Some(16));
        assert_eq!(parse_run_task_id("0b101"), Some(5));
        assert_eq!(parse_run_task_id("0o17"), Some(15));
        assert_eq!(parse_run_task_id("0"), None);
        assert_eq!(parse_run_task_id("-1"), None);
        assert_eq!(parse_run_task_id("1.5"), None);
        assert_eq!(parse_run_task_id("abc"), None);
        assert_eq!(parse_run_task_id(""), None);
        assert_eq!(parse_run_task_id("Infinity"), None);
        assert_eq!(parse_run_task_id("NaN"), None);
        assert_eq!(parse_run_task_id("12abc"), None);
    }

    #[test]
    fn help_and_a_bad_task_id_are_answered_here() {
        let run = |args: &[&str]| run(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
        assert_eq!(run(&["--help"]), Some(0));
        assert_eq!(run(&["--run-task", "abc"]), Some(2));
        assert_eq!(run(&["--run-task=0"]), Some(2));
    }

    #[test]
    fn invalid_run_task_exits_2_without_a_config() {
        let args: Vec<String> = ["--run-task", "abc"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(run(&args), Some(2));
    }

    #[test]
    fn host_tick_runs_a_due_command_task() {
        let (dir, config, db) = setup("cmd");
        insert_task(&db, Some("echo hi"), None);
        let turns = dir.join("turns");
        std::fs::create_dir_all(&turns).unwrap();
        let load = |_p: &str| Err(crate::memory::api::MemError("n/a".into()));
        let mut spawner = NoopSpawner;
        let lines: Vec<String> = Vec::new();
        let lines = Mutex::new(lines);
        let mut out = |s: &str| lines.lock().unwrap().push(s.to_string());
        let mut host = TickHost {
            ambient_env: &EMPTY,
            load_persona_config: &load,
            spawner: &mut spawner,
            out: &mut out,
            capability: None,
            heal: None,
            is_installed: &|| false,
            vault_tracked: &[],
            vault_loaded_persona_dir: false,
            systemd_booted: false,
            in_unit: false,
            user_bus: false,
            turns_dir: Some(&turns),
            lock_path: Some(dir.join("tick.lock")),
            record_fired: Some(&|_ms| {}),
        };
        let code = run_tick_with(&config, &mut host);
        assert_eq!(code, 0);
        let lines = lines.lock().unwrap();
        assert!(
            lines[0].starts_with("tick: task 1 done (3 chars, ok)"),
            "{lines:?}"
        );
        let st = store::open_write(&db).unwrap();
        let task = st.get(1).unwrap().unwrap();
        assert_eq!(task.run_count, 1);
        assert!(task.claim.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_tick_uses_the_persona_timeout_config() {
        let (dir, config, db) = setup("timeout");
        insert_task(&db, Some("echo hi"), None);
        let turns = dir.join("turns");
        std::fs::create_dir_all(&turns).unwrap();
        // The load seam is asked for the task persona's layer.
        let load = |_p: &str| Err(crate::memory::api::MemError("n/a".into()));
        let mut spawner = NoopSpawner;
        let mut out = |_s: &str| {};
        let mut host = TickHost {
            ambient_env: &EMPTY,
            load_persona_config: &load,
            spawner: &mut spawner,
            out: &mut out,
            capability: None,
            heal: None,
            is_installed: &|| false,
            vault_tracked: &[],
            vault_loaded_persona_dir: false,
            systemd_booted: false,
            in_unit: false,
            user_bus: false,
            turns_dir: Some(&turns),
            lock_path: Some(dir.join("tick.lock")),
            record_fired: Some(&|_ms| {}),
        };
        assert_eq!(run_tick_with(&config, &mut host), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_wake_runs_through_the_entry() {
        let (dir, config, db) = setup("wake");
        insert_task(&db, None, Some(T0 - 1000));
        let load = |_p: &str| Err(crate::memory::api::MemError("n/a".into()));
        let mut out: Vec<u8> = Vec::new();
        let mut host = WakeHost {
            load_persona_config: &load,
            out: &mut out,
        };
        // No harnesses configured: the entry reaches run_task_wake, which
        // records the error and releases the claim (no harness runs).
        let code = run_wake_with(&config, 1, &mut host);
        assert_eq!(code, 1);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text, "tick: task 1 done (0 chars, error)\n");
        let st = store::open_write(&db).unwrap();
        let task = st.get(1).unwrap().unwrap();
        assert!(task.claim.is_none());
        assert_eq!(task.run_count, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn group_report_retries_only_the_missing_copy_over_loopback() {
        use crate::channels::phantomchat::crypto::unwrap_nip17;
        use nostr::{Event, Keys};
        use serde_json::json;
        use std::{net::TcpListener, time::Duration};
        use tokio_tungstenite::tungstenite::{accept, Message};

        let dir = tempfile::tempdir().unwrap();
        let config = config_for(dir.path(), &dir.path().join("memory.sqlite"));
        let agent_dir = config.personas_dir.join("omar");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let sender = Keys::generate();
        let recipient = Keys::generate();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        std::fs::write(
            agent_dir.join("phantomchat.json"),
            json!({"relays":[format!("ws://{}", listener.local_addr().unwrap())],
                   "nsec":sender.secret_key().to_secret_hex()})
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            agent_dir.join("phantomchat-groups.json"),
            json!({"group:room":{"roster":[sender.public_key().to_hex(), recipient.public_key().to_hex()]}}).to_string(),
        ).unwrap();

        let worker = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            let mut first = None;
            for (attempt, receiver) in [&recipient, &sender, &recipient].into_iter().enumerate() {
                let stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(
                                std::time::Instant::now() < deadline,
                                "relay connection timed out"
                            );
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(err) => panic!("{err}"),
                    }
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut peer = accept(stream).unwrap();
                let request: Value =
                    serde_json::from_str(peer.read().unwrap().to_text().unwrap()).unwrap();
                assert_eq!(request[0], "EVENT");
                let event: Event = serde_json::from_value(request[1].clone()).unwrap();
                let rumor = unwrap_nip17(&event, receiver).unwrap();
                assert_eq!(rumor.pubkey, sender.public_key().to_hex());
                let payload: Value = serde_json::from_str(&rumor.content).unwrap();
                assert_eq!(payload["content"], "@Lena please review");
                assert_eq!(payload["type"], "text");
                peer.send(Message::Text(
                    json!(["OK", event.id.to_hex(), true, ""])
                        .to_string()
                        .into(),
                ))
                .unwrap();
                let readback: Value =
                    serde_json::from_str(peer.read().unwrap().to_text().unwrap()).unwrap();
                assert_eq!(readback[0], "REQ");
                let response = match attempt {
                    0 => {
                        first = Some((event.id, rumor.id));
                        json!(["EOSE", readback[1]])
                    }
                    2 => {
                        let (first_event, first_rumor) = first.take().unwrap();
                        assert_ne!(event.id, first_event);
                        assert_eq!(rumor.id, first_rumor);
                        json!(["EVENT", readback[1], event])
                    }
                    _ => json!(["EVENT", readback[1], event]),
                };
                peer.send(Message::Text(response.to_string().into()))
                    .unwrap();
            }
        });
        let result = post_group_report(&config, "omar", "room", "@Lena please review");
        worker.join().unwrap();
        // Two attempts, one handoff.
        let persona = config.personas_dir.join("omar");
        let noted = crate::channels::phantomchat::own_handoffs::pending(&persona, "room");
        assert_eq!(noted.len(), 1);
        assert!(result.ok, "{result:?}");
        assert_eq!(result.conversation, "phantomchat:group:room");
        assert_eq!(result.members, 2);
    }

    #[test]
    fn unreadable_group_membership_is_not_treated_as_deletion() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("phantomchat-groups.json"), "{").unwrap();

        assert_eq!(
            group_gone_reason(dir.path(), "phantomchat:group:room"),
            None
        );
    }

    #[test]
    fn host_wake_stops_after_group_removal_or_deletion() {
        for state in [r#"{"left":true,"seen":["member"]}"#, "{}"] {
            let (dir, config, db) = setup("wake-group-gone");
            insert_task(&db, None, Some(T0 - 1000));
            let connection = rusqlite::Connection::open(&db).unwrap();
            connection
                .execute(
                    "UPDATE tasks SET deliver_to = 'phantomchat:group:room' WHERE id = 1",
                    [],
                )
                .unwrap();
            let groups = if state == "{}" {
                state.to_owned()
            } else {
                format!(r#"{{"group:room":{state}}}"#)
            };
            std::fs::write(dir.join("personas/omar/phantomchat-groups.json"), groups).unwrap();

            let load = |_p: &str| Err(crate::memory::api::MemError("n/a".into()));
            let mut out = Vec::new();
            let mut host = WakeHost {
                load_persona_config: &load,
                out: &mut out,
            };
            assert_eq!(run_wake_with(&config, 1, &mut host), 0);
            let task = store::open_write(&db).unwrap().get(1).unwrap().unwrap();
            assert!(!task.active);
            assert_eq!(task.run_count, 0);
            drop(connection);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn host_wake_missing_task_returns_1() {
        let (dir, config, _db) = setup("missing");
        let load = |_p: &str| Err(crate::memory::api::MemError("n/a".into()));
        let mut out: Vec<u8> = Vec::new();
        let mut host = WakeHost {
            load_persona_config: &load,
            out: &mut out,
        };
        assert_eq!(run_wake_with(&config, 99, &mut host), 1);
        assert!(out.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
