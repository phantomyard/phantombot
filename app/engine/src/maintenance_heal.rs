//! `lib/maintenanceHeal.ts`, ported: host maintenance self-heal reachable
//! from paths that do not depend on the scheduled maintenance job still
//! being alive (#510).
//!
//! The tick path is gated three ways: only the installed binary (never a dev
//! run), only when a served persona's heartbeat marker is actually stale, and
//! then at most once per [`TICK_HEAL_MIN_INTERVAL_MINUTES`].
//!
//! [`heal_maintenance_units`] is the service-manager dispatch
//! (`healMaintenanceUnits`): Linux → systemd units, macOS → launchd heartbeat
//! plists, Windows → scheduled tasks, anything else → a no-op.

use crate::binary_identity::is_phantombot_binary;
use crate::js;
use crate::log;
use crate::paths;
use crate::services::{
    launchd::{self, EnsureLaunchdHeartbeatOptions, EnsureLaunchdHeartbeatResult, LaunchctlRunner},
    systemd::{self, EnsureUnitsCurrentOptions, EnsureUnitsCurrentResult, SystemctlRunner},
    task_scheduler::{self, EnsureTasksCurrentOptions, EnsureTasksCurrentResult, SchtasksRunner},
};
use crate::timer_health::{load_persona_heartbeat_last_fired_in, HEARTBEAT_STALE_MINUTES};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Where a heal was triggered from — carried into the log line so a repair
/// found in the logs names the path that saved the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaintenanceHealSource {
    Heartbeat,
    Start,
    Tick,
}

impl MaintenanceHealSource {
    pub fn as_str(self) -> &'static str {
        match self {
            MaintenanceHealSource::Heartbeat => "heartbeat",
            MaintenanceHealSource::Start => "start",
            MaintenanceHealSource::Tick => "tick",
        }
    }
}

/// Minimum gap between two tick-driven heals. Tick fires every minute; the
/// heal costs a service-manager round trip per served persona and on a host
/// it cannot repair would otherwise log on every fire.
pub const TICK_HEAL_MIN_INTERVAL_MINUTES: f64 = 15.0;

/// `$XDG_STATE_HOME/phantombot` — the marker directory.
fn state_dir() -> PathBuf {
    paths::xdg_state_home().join("phantombot")
}

/// `currentPlatform()` narrowed to the platforms that have a service manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealPlatform {
    Linux,
    Darwin,
    Windows,
    Unsupported,
}

impl HealPlatform {
    /// `process.platform` → the dispatch enum.
    pub fn from_name(platform: &str) -> Self {
        match platform {
            "linux" => HealPlatform::Linux,
            "darwin" => HealPlatform::Darwin,
            "win32" | "windows" => HealPlatform::Windows,
            _ => HealPlatform::Unsupported,
        }
    }

    pub fn current() -> Self {
        if cfg!(target_os = "linux") {
            HealPlatform::Linux
        } else if cfg!(target_os = "macos") {
            HealPlatform::Darwin
        } else if cfg!(target_os = "windows") {
            HealPlatform::Windows
        } else {
            HealPlatform::Unsupported
        }
    }
}

/// `process.execPath` — the binary the heal templates point at.
pub fn current_binary_path() -> String {
    std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default()
}

fn json_strings(items: &[String]) -> Value {
    Value::Array(items.iter().cloned().map(Value::from).collect())
}

/// `healMaintenanceUnits`: production self-heal, dispatched to the host's
/// service-manager backend. Silent on healthy boxes; logs a notice only on
/// repair. A no-op on any platform without a backend.
pub fn heal_maintenance_units(
    platform: HealPlatform,
    bin_path: &str,
    personas: &[String],
    persona: Option<&str>,
    source: MaintenanceHealSource,
) {
    let _ = dispatch_heal(
        platform,
        || {
            let _ = heal_systemd_units(bin_path, personas, source);
        },
        || {
            let _ = heal_launchd_plists(bin_path, personas, source);
        },
        || {
            let _ = heal_scheduled_tasks(bin_path, persona, source);
        },
        || {},
    );
}

/// Run only the platform's branch — the switch itself as a seam, so the
/// dispatch is testable without a real service manager.
fn dispatch_heal(
    platform: HealPlatform,
    linux: impl FnOnce(),
    darwin: impl FnOnce(),
    windows: impl FnOnce(),
    other: impl FnOnce(),
) -> HealPlatform {
    match platform {
        HealPlatform::Linux => linux(),
        HealPlatform::Darwin => darwin(),
        HealPlatform::Windows => windows(),
        HealPlatform::Unsupported => other(),
    }
    platform
}

/// The path overrides a launchd heal test needs to keep writes in a tmpdir.
#[derive(Debug, Clone, Default)]
pub struct LaunchdHealPaths {
    pub home: Option<PathBuf>,
    pub agents_dir: Option<PathBuf>,
    pub legacy_heartbeat_path: Option<PathBuf>,
    pub legacy_nightly_path: Option<PathBuf>,
}

/// `healLaunchd` (#491/#510): reconcile one per-persona heartbeat plist per
/// served persona, bootout plists of personas no longer served, retire the
/// legacy single-persona heartbeat once its replacement is loaded, and retire
/// the dead nightly plist. Idempotent; silent when nothing drifted.
pub fn heal_launchd_plists(
    bin_path: &str,
    personas: &[String],
    source: MaintenanceHealSource,
) -> Option<EnsureLaunchdHeartbeatResult> {
    if !is_phantombot_binary(bin_path) {
        return None;
    }
    let domain = launchd::gui_domain(None).ok()?;
    let mut launchctl = launchd::ProcessLaunchctlRunner;
    heal_launchd_plists_with(
        bin_path,
        personas,
        source,
        Some(&domain),
        &mut launchctl,
        &LaunchdHealPaths::default(),
    )
}

/// The gated launchd heal with an injected domain + runner (tests).
pub fn heal_launchd_plists_with(
    bin_path: &str,
    personas: &[String],
    source: MaintenanceHealSource,
    domain: Option<&str>,
    launchctl: &mut dyn LaunchctlRunner,
    paths: &LaunchdHealPaths,
) -> Option<EnsureLaunchdHeartbeatResult> {
    if !is_phantombot_binary(bin_path) {
        return None;
    }
    let domain = domain?;
    let r = launchd::ensure_launchd_heartbeat_instances(
        launchctl,
        &EnsureLaunchdHeartbeatOptions {
            bin_path: bin_path.to_string(),
            personas: personas.to_vec(),
            domain: domain.to_string(),
            home: paths.home.clone(),
            agents_dir: paths.agents_dir.clone(),
            legacy_heartbeat_path: paths.legacy_heartbeat_path.clone(),
            legacy_nightly_path: paths.legacy_nightly_path.clone(),
        },
    )
    .ok()?;
    if !r.rewrote.is_empty()
        || !r.bootstrapped.is_empty()
        || !r.removed.is_empty()
        || r.retired_legacy
        || r.retired_nightly
        || !r.reload_failed.is_empty()
        || !r.remove_failed.is_empty()
    {
        log::info(
            "maintenance heal: healed launchd heartbeat plists",
            &[
                ("source", Value::from(source.as_str())),
                ("rewrote", json_strings(&r.rewrote)),
                ("bootstrapped", json_strings(&r.bootstrapped)),
                ("removed", json_strings(&r.removed)),
                ("retiredLegacy", Value::from(r.retired_legacy)),
                ("retiredNightly", Value::from(r.retired_nightly)),
                ("reloadFailed", json_strings(&r.reload_failed)),
                ("removeFailed", json_strings(&r.remove_failed)),
            ],
        );
    }
    Some(r)
}

/// `healSystemd` (#486): idempotently ensure all phantombot systemd units are
/// present and timers are armed — including one heartbeat instance per served
/// persona. Skips on Linux hosts where the user-systemd bus isn't reachable
/// (e.g. SSH without lingering).
pub fn heal_systemd_units(
    bin_path: &str,
    personas: &[String],
    source: MaintenanceHealSource,
) -> Option<EnsureUnitsCurrentResult> {
    if !is_phantombot_binary(bin_path) {
        return None;
    }
    let sys_env = systemd::ensure_user_systemd_env_process(None);
    if !sys_env.ready {
        return None;
    }
    let ambient: std::collections::BTreeMap<String, String> = std::env::vars().collect();
    let env = systemd::build_systemctl_env(&sys_env, &ambient);
    let mut systemctl = systemd::ProcessSystemctlRunner { env };
    heal_systemd_units_with(
        bin_path,
        personas,
        source,
        sys_env.ready,
        &mut systemctl,
        &EnsureUnitsCurrentOptions::default(),
    )
}

/// The gated systemd heal with an injected runner + path overrides (tests).
/// Only `overrides`, the legacy-heartbeat paths and `force_rearm_timers` are
/// read: `bin_path` and `personas` come from the dispatch arguments.
pub fn heal_systemd_units_with(
    bin_path: &str,
    personas: &[String],
    source: MaintenanceHealSource,
    user_bus_ready: bool,
    systemctl: &mut dyn SystemctlRunner,
    overrides: &EnsureUnitsCurrentOptions,
) -> Option<EnsureUnitsCurrentResult> {
    if !is_phantombot_binary(bin_path) || !user_bus_ready {
        return None;
    }
    let opts = EnsureUnitsCurrentOptions {
        overrides: overrides.overrides.clone(),
        bin_path: bin_path.to_string(),
        personas: Some(personas.to_vec()),
        legacy_heartbeat_service_path: overrides.legacy_heartbeat_service_path.clone(),
        legacy_heartbeat_timer_path: overrides.legacy_heartbeat_timer_path.clone(),
        force_rearm_timers: overrides.force_rearm_timers.clone(),
    };
    let r = systemd::ensure_systemd_units_current(systemctl, &opts).ok()?;
    if !r.rewrote.is_empty() || !r.repaired_timers.is_empty() || !r.disabled_instances.is_empty() {
        log::info(
            "maintenance heal: healed systemd units",
            &[
                ("source", Value::from(source.as_str())),
                ("rewrote", json_strings(&r.rewrote)),
                ("repairedTimers", json_strings(&r.repaired_timers)),
                ("disabledInstances", json_strings(&r.disabled_instances)),
            ],
        );
    }
    Some(r)
}

/// `healTaskScheduler`: re-register any of the four scheduled tasks that
/// drifted from the current binary path (the moved- or updated-binary case).
/// Only fires when we ARE the compiled binary, so a dev run never rewrites
/// tasks.
pub fn heal_scheduled_tasks(
    bin_path: &str,
    persona: Option<&str>,
    source: MaintenanceHealSource,
) -> Option<EnsureTasksCurrentResult> {
    if !is_phantombot_binary(bin_path) {
        return None;
    }
    let mut schtasks = task_scheduler::ProcessSchtasksRunner;
    heal_scheduled_tasks_with(bin_path, persona, source, &mut schtasks)
}

/// The gated schtasks heal against the real base/home dirs (test seam below).
pub fn heal_scheduled_tasks_with(
    bin_path: &str,
    persona: Option<&str>,
    source: MaintenanceHealSource,
    schtasks: &mut dyn SchtasksRunner,
) -> Option<EnsureTasksCurrentResult> {
    if !is_phantombot_binary(bin_path) {
        return None;
    }
    let r = task_scheduler::ensure_tasks_current(EnsureTasksCurrentOptions {
        bin_path: bin_path.to_string(),
        persona: persona.map(str::to_string),
        sid: None,
        xml_dir: None,
        force: false,
        logon: None,
        schtasks,
        patch_action: None,
        account_name: None,
    });
    log_scheduled_task_heal(&r, source);
    Some(r)
}

/// The paths a scheduled-task heal writes under (tests override them to a
/// temp dir; `xml_dir` defaults to the system temp dir inside the backend).
pub struct ScheduledTaskHealEnv<'a> {
    pub base: &'a Path,
    pub home: &'a Path,
    pub sid: Option<&'a str>,
    pub xml_dir: Option<PathBuf>,
}

/// The gated schtasks heal inside a temp base/home (tests).
pub fn heal_scheduled_tasks_in(
    bin_path: &str,
    persona: Option<&str>,
    source: MaintenanceHealSource,
    env: &ScheduledTaskHealEnv<'_>,
    schtasks: &mut dyn SchtasksRunner,
) -> Option<EnsureTasksCurrentResult> {
    if !is_phantombot_binary(bin_path) {
        return None;
    }
    let r = task_scheduler::ensure_tasks_current_in(
        env.base,
        env.home,
        EnsureTasksCurrentOptions {
            bin_path: bin_path.to_string(),
            persona: persona.map(str::to_string),
            sid: env.sid.map(str::to_string),
            xml_dir: env.xml_dir.clone(),
            force: false,
            logon: None,
            schtasks,
            patch_action: None,
            account_name: None,
        },
    );
    log_scheduled_task_heal(&r, source);
    Some(r)
}

fn log_scheduled_task_heal(r: &EnsureTasksCurrentResult, source: MaintenanceHealSource) {
    if !r.rewrote.is_empty() {
        log::info(
            "maintenance heal: healed scheduled tasks",
            &[
                ("source", Value::from(source.as_str())),
                ("rewrote", json_strings(&r.rewrote)),
            ],
        );
    }
}

/// `servedPersonasOf`: the default persona, then any distinct autostart
/// personas in order.
pub fn served_personas(default_persona: &str, autostart_personas: &[String]) -> Vec<String> {
    let mut out = vec![default_persona.to_string()];
    for p in autostart_personas {
        if p != default_persona && !out.iter().any(|x| x == p) {
            out.push(p.clone());
        }
    }
    out
}

/// `tickHealMarkerPath`: `$XDG_STATE_HOME/phantombot/maintenance-heal.last-attempt`.
pub fn tick_heal_marker_path() -> PathBuf {
    state_dir().join("maintenance-heal.last-attempt")
}

/// `staleMaintenancePersonas`: served personas whose heartbeat has not fired
/// inside the staleness bar. A MISSING marker counts as stale — the
/// never-bootstrapped instance (#510).
pub fn stale_maintenance_personas(
    state_dir: &Path,
    personas: &[String],
    now_ms: f64,
) -> Vec<String> {
    let default_persona = personas.first().map(String::as_str);
    let mut stale = Vec::new();
    for persona in personas {
        let m = load_persona_heartbeat_last_fired_in(
            state_dir,
            persona,
            Some(persona.as_str()) == default_persona,
            now_ms,
        );
        match m.age_minutes {
            Some(age) if age <= HEARTBEAT_STALE_MINUTES => {}
            _ => stale.push(persona.clone()),
        }
    }
    stale
}

/// `lastTickHealAttempt`: `None` when no attempt is recorded or the marker is
/// unreadable — i.e. "go ahead".
pub fn last_tick_heal_attempt(path: &Path) -> Option<f64> {
    if !path.exists() {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    js::parse_iso(text.trim())
}

/// `shouldAttemptTickHeal`: only when some served persona is stale, and only
/// once per [`TICK_HEAL_MIN_INTERVAL_MINUTES`]. Records the attempt when it
/// answers true. A clock stepping backward is treated as "too soon" (age is
/// negative), not as a licence to heal every minute.
pub fn should_attempt_tick_heal(
    state_dir: &Path,
    personas: &[String],
    now_ms: f64,
    marker_path: &Path,
) -> TickHealDecision {
    let stale = stale_maintenance_personas(state_dir, personas, now_ms);
    if stale.is_empty() {
        return TickHealDecision { heal: false, stale };
    }
    if let Some(last) = last_tick_heal_attempt(marker_path) {
        let age_minutes = (now_ms - last) / 60_000.0;
        if age_minutes < TICK_HEAL_MIN_INTERVAL_MINUTES {
            return TickHealDecision { heal: false, stale };
        }
    }
    let body = format!("{}\n", js::iso(now_ms));
    let write = || -> std::io::Result<()> {
        if let Some(parent) = marker_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(marker_path, body)
    };
    if let Err(e) = write() {
        // Best-effort: a marker we cannot write means we heal again next
        // minute — noisier than intended, never worse than not healing.
        log::warn(
            "maintenance heal: failed to record tick-heal attempt",
            &[
                ("path", Value::from(marker_path.display().to_string())),
                ("error", Value::from(e.to_string())),
            ],
        );
    }
    TickHealDecision { heal: true, stale }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TickHealDecision {
    pub heal: bool,
    pub stale: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TickHealRun {
    pub healed: bool,
    pub stale: Vec<String>,
}

/// `healStaleMaintenanceFromTick` (#510): gate on being the installed binary,
/// on a served persona actually being stale, and on the throttle — then heal.
/// The service-manager dispatch is supplied by the caller through `heal`
/// attached when the installer area is ported.
pub fn heal_stale_maintenance_from_tick(
    state_dir: &Path,
    personas: &[String],
    now_ms: f64,
    marker_path: &Path,
    is_installed: &dyn Fn() -> bool,
    heal: &mut dyn FnMut(&[String]),
) -> TickHealRun {
    // Never re-arm a real host's units from a dev run.
    if !is_installed() {
        return TickHealRun {
            healed: false,
            stale: Vec::new(),
        };
    }
    let decision = should_attempt_tick_heal(state_dir, personas, now_ms, marker_path);
    if !decision.heal {
        return TickHealRun {
            healed: false,
            stale: decision.stale,
        };
    }
    log::warn(
        "tick: maintenance stale, running self-heal",
        &[(
            "stale",
            Value::Array(decision.stale.iter().cloned().map(Value::from).collect()),
        )],
    );
    heal(&decision.stale);
    TickHealRun {
        healed: true,
        stale: decision.stale,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timer_health::record_fired;

    fn personas(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    fn heartbeat_marker(dir: &Path, persona: &str) -> PathBuf {
        dir.join(format!("heartbeat.{persona}.last-fired"))
    }

    fn fresh_marker(dir: &Path, persona: &str, now_ms: f64) {
        record_fired(&heartbeat_marker(dir, persona), now_ms);
    }

    #[test]
    fn served_personas_dedupes_default() {
        assert_eq!(
            served_personas("max", &personas(&["kai", "max", "kai"])),
            personas(&["max", "kai"])
        );
        assert_eq!(served_personas("max", &[]), personas(&["max"]));
    }

    #[test]
    fn fresh_marker_is_not_stale() {
        let dir = tempfile::tempdir().unwrap();
        let now = 1_800_000_000_000.0;
        fresh_marker(dir.path(), "max", now);
        assert!(stale_maintenance_personas(dir.path(), &personas(&["max"]), now).is_empty());
    }

    #[test]
    fn old_marker_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        let now = 1_800_000_000_000.0;
        fresh_marker(dir.path(), "matt", now);
        let later = now + 41.0 * 60.0 * 60_000.0;
        assert_eq!(
            stale_maintenance_personas(dir.path(), &personas(&["matt"]), later),
            personas(&["matt"])
        );
    }

    #[test]
    fn missing_marker_counts_as_stale() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            stale_maintenance_personas(dir.path(), &personas(&["max"]), 1_800_000_000_000.0),
            personas(&["max"])
        );
    }

    #[test]
    fn only_stale_personas_are_named() {
        let dir = tempfile::tempdir().unwrap();
        let now = 1_800_000_000_000.0;
        fresh_marker(dir.path(), "max", now);
        assert_eq!(
            stale_maintenance_personas(dir.path(), &personas(&["max", "kai"]), now),
            personas(&["kai"])
        );
    }

    #[test]
    fn default_persona_falls_back_to_legacy_marker_only_when_default() {
        let dir = tempfile::tempdir().unwrap();
        let now = 1_800_000_000_000.0;
        record_fired(&dir.path().join("heartbeat.last-fired"), now);
        assert!(stale_maintenance_personas(dir.path(), &personas(&["max"]), now).is_empty());
        assert_eq!(
            stale_maintenance_personas(dir.path(), &personas(&["max", "kai"]), now),
            personas(&["kai"])
        );
    }

    /// No heartbeat marker written: "max" is stale.
    fn stale_host(_dir: &Path, _now: f64) -> Vec<String> {
        personas(&["max"])
    }

    #[test]
    fn healthy_host_heals_not_and_writes_no_marker() {
        let dir = tempfile::tempdir().unwrap();
        let now = 1_800_000_000_000.0;
        fresh_marker(dir.path(), "max", now);
        let marker = dir.path().join("attempt");
        let r = should_attempt_tick_heal(dir.path(), &personas(&["max"]), now, &marker);
        assert!(!r.heal);
        assert!(!marker.exists());
    }

    #[test]
    fn stale_host_heals_and_records_the_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let now = 1_800_000_000_000.0;
        let marker = dir.path().join("attempt");
        let r = should_attempt_tick_heal(dir.path(), &stale_host(dir.path(), now), now, &marker);
        assert!(r.heal);
        assert_eq!(r.stale, personas(&["max"]));
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap().trim(),
            js::iso(now)
        );
    }

    #[test]
    fn second_attempt_inside_the_interval_is_throttled() {
        let dir = tempfile::tempdir().unwrap();
        let now = 1_800_000_000_000.0;
        let marker = dir.path().join("attempt");
        should_attempt_tick_heal(dir.path(), &stale_host(dir.path(), now), now, &marker);
        let r = should_attempt_tick_heal(
            dir.path(),
            &stale_host(dir.path(), now),
            now + 60_000.0,
            &marker,
        );
        assert!(!r.heal);
        assert_eq!(r.stale, personas(&["max"]));
    }

    #[test]
    fn attempt_allowed_again_after_the_interval() {
        let dir = tempfile::tempdir().unwrap();
        let now = 1_800_000_000_000.0;
        let marker = dir.path().join("attempt");
        should_attempt_tick_heal(dir.path(), &stale_host(dir.path(), now), now, &marker);
        let r = should_attempt_tick_heal(
            dir.path(),
            &stale_host(dir.path(), now),
            now + (TICK_HEAL_MIN_INTERVAL_MINUTES + 1.0) * 60_000.0,
            &marker,
        );
        assert!(r.heal);
    }

    #[test]
    fn backwards_clock_does_not_unlock_a_heal_every_minute() {
        let dir = tempfile::tempdir().unwrap();
        let now = 1_800_000_000_000.0;
        let marker = dir.path().join("attempt");
        should_attempt_tick_heal(dir.path(), &stale_host(dir.path(), now), now, &marker);
        let r = should_attempt_tick_heal(
            dir.path(),
            &stale_host(dir.path(), now),
            now - 60.0 * 60_000.0,
            &marker,
        );
        assert!(!r.heal);
    }

    #[test]
    fn unparseable_marker_fails_open() {
        let dir = tempfile::tempdir().unwrap();
        let now = 1_800_000_000_000.0;
        let marker = dir.path().join("attempt");
        std::fs::write(&marker, "not-a-date\n").unwrap();
        let r = should_attempt_tick_heal(dir.path(), &stale_host(dir.path(), now), now, &marker);
        assert!(r.heal);
    }

    #[test]
    fn not_installed_does_nothing_and_leaves_no_trace() {
        let dir = tempfile::tempdir().unwrap();
        let now = 1_800_000_000_000.0;
        let marker = dir.path().join("attempt");
        let mut calls = 0;
        let r = heal_stale_maintenance_from_tick(
            dir.path(),
            &stale_host(dir.path(), now),
            now,
            &marker,
            &|| false,
            &mut |_| calls += 1,
        );
        assert!(!r.healed);
        assert_eq!(calls, 0);
        assert!(!marker.exists());
    }

    #[test]
    fn heals_a_stale_host_and_names_the_stale_personas() {
        let dir = tempfile::tempdir().unwrap();
        let now = 1_800_000_000_000.0;
        let marker = dir.path().join("attempt");
        let mut seen: Vec<Vec<String>> = Vec::new();
        let r = heal_stale_maintenance_from_tick(
            dir.path(),
            &stale_host(dir.path(), now),
            now,
            &marker,
            &|| true,
            &mut |p| seen.push(p.to_vec()),
        );
        assert!(r.healed);
        assert_eq!(seen, vec![personas(&["max"])]);
    }

    #[test]
    fn healthy_host_costs_no_heal_call() {
        let dir = tempfile::tempdir().unwrap();
        let now = 1_800_000_000_000.0;
        fresh_marker(dir.path(), "max", now);
        let marker = dir.path().join("attempt");
        let mut calls = 0;
        let r = heal_stale_maintenance_from_tick(
            dir.path(),
            &personas(&["max"]),
            now,
            &marker,
            &|| true,
            &mut |_| calls += 1,
        );
        assert!(!r.healed);
        assert_eq!(calls, 0);
    }

    #[test]
    fn the_minute_after_a_heal_does_not_heal_again() {
        let dir = tempfile::tempdir().unwrap();
        let now = 1_800_000_000_000.0;
        let marker = dir.path().join("attempt");
        let mut calls = 0;
        let mut heal = |_: &[String]| calls += 1;
        let list = stale_host(dir.path(), now);
        heal_stale_maintenance_from_tick(dir.path(), &list, now, &marker, &|| true, &mut heal);
        heal_stale_maintenance_from_tick(
            dir.path(),
            &list,
            now + 60_000.0,
            &marker,
            &|| true,
            &mut heal,
        );
        assert_eq!(calls, 1);
    }

    // --- the service-manager dispatch (healMaintenanceUnits) ---

    use crate::services::launchd::LaunchctlResult;
    use crate::services::systemd::{
        PhantombotUnitPathOverrides, SystemctlResult, HEARTBEAT_TIMER_NAME, TICK_TIMER_NAME,
    };
    use crate::services::task_scheduler::{SchtasksResult, SchtasksRunner};
    use std::cell::Cell;

    #[test]
    fn platform_names_narrow_to_the_dispatch_enum() {
        assert_eq!(HealPlatform::from_name("linux"), HealPlatform::Linux);
        assert_eq!(HealPlatform::from_name("darwin"), HealPlatform::Darwin);
        assert_eq!(HealPlatform::from_name("win32"), HealPlatform::Windows);
        assert_eq!(HealPlatform::from_name("windows"), HealPlatform::Windows);
        assert_eq!(
            HealPlatform::from_name("freebsd"),
            HealPlatform::Unsupported
        );
    }

    fn ran_branches(platform: HealPlatform) -> Vec<&'static str> {
        let l = Cell::new(false);
        let d = Cell::new(false);
        let w = Cell::new(false);
        let o = Cell::new(false);
        let _ = dispatch_heal(
            platform,
            || l.set(true),
            || d.set(true),
            || w.set(true),
            || o.set(true),
        );
        let mut out = Vec::new();
        if l.get() {
            out.push("linux");
        }
        if d.get() {
            out.push("darwin");
        }
        if w.get() {
            out.push("windows");
        }
        if o.get() {
            out.push("other");
        }
        out
    }

    #[test]
    fn dispatch_runs_only_one_backend_per_platform() {
        assert_eq!(ran_branches(HealPlatform::Linux), vec!["linux"]);
        assert_eq!(ran_branches(HealPlatform::Darwin), vec!["darwin"]);
        assert_eq!(ran_branches(HealPlatform::Windows), vec!["windows"]);
        assert_eq!(ran_branches(HealPlatform::Unsupported), vec!["other"]);
    }

    #[test]
    fn unsupported_hosts_are_a_noop() {
        heal_maintenance_units(
            HealPlatform::Unsupported,
            "/usr/local/bin/phantombot",
            &personas(&["max"]),
            Some("max"),
            MaintenanceHealSource::Tick,
        );
    }

    /// systemctl fake: records calls; `armed` flips is-enabled/is-active.
    struct ScriptedSystemctl {
        calls: Vec<Vec<String>>,
        armed: bool,
    }

    impl SystemctlRunner for ScriptedSystemctl {
        fn run(&mut self, args: &[&str]) -> SystemctlResult {
            self.calls
                .push(args.iter().map(|s| s.to_string()).collect());
            match args {
                ["--user", "is-enabled", _] => SystemctlResult {
                    exit_code: if self.armed { 0 } else { 1 },
                    stdout: if self.armed {
                        "enabled\n"
                    } else {
                        "disabled\n"
                    }
                    .to_string(),
                    stderr: String::new(),
                    signal: None,
                },
                ["--user", "is-active", _] => SystemctlResult {
                    exit_code: if self.armed { 0 } else { 3 },
                    stdout: if self.armed { "active\n" } else { "inactive\n" }.to_string(),
                    stderr: String::new(),
                    signal: None,
                },
                _ => SystemctlResult {
                    exit_code: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    signal: None,
                },
            }
        }
    }

    fn systemd_overrides(dir: &Path) -> EnsureUnitsCurrentOptions {
        EnsureUnitsCurrentOptions {
            overrides: PhantombotUnitPathOverrides {
                unit_path: Some(dir.join("phantombot.service")),
                heartbeat_service_path: Some(dir.join("phantombot-heartbeat@.service")),
                heartbeat_timer_path: Some(dir.join("phantombot-heartbeat@.timer")),
                tick_service_path: Some(dir.join("phantombot-tick.service")),
                tick_timer_path: Some(dir.join("phantombot-tick.timer")),
                nightly_service_path: Some(dir.join("phantombot-nightly.service")),
                nightly_timer_path: Some(dir.join("phantombot-nightly.timer")),
            },
            legacy_heartbeat_service_path: Some(dir.join("legacy-heartbeat.service")),
            legacy_heartbeat_timer_path: Some(dir.join("legacy-heartbeat.timer")),
            ..Default::default()
        }
    }

    #[test]
    fn systemd_heal_skips_a_dev_binary_and_an_unreachable_bus() {
        let dir = tempfile::tempdir().unwrap();
        let o = systemd_overrides(dir.path());
        let mut systemctl = ScriptedSystemctl {
            calls: Vec::new(),
            armed: false,
        };
        assert!(heal_systemd_units_with(
            "/home/x/src/index.ts",
            &personas(&["max"]),
            MaintenanceHealSource::Tick,
            true,
            &mut systemctl,
            &o
        )
        .is_none());
        assert!(heal_systemd_units_with(
            "/usr/local/bin/phantombot",
            &personas(&["max"]),
            MaintenanceHealSource::Tick,
            false,
            &mut systemctl,
            &o
        )
        .is_none());
        assert!(systemctl.calls.is_empty());
        assert!(!dir.path().join("phantombot.service").exists());
    }

    #[test]
    fn systemd_heal_writes_units_then_goes_quiet() {
        let dir = tempfile::tempdir().unwrap();
        let o = systemd_overrides(dir.path());
        let mut systemctl = ScriptedSystemctl {
            calls: Vec::new(),
            armed: false,
        };
        let r = heal_systemd_units_with(
            "/usr/local/bin/phantombot",
            &personas(&["max"]),
            MaintenanceHealSource::Tick,
            true,
            &mut systemctl,
            &o,
        )
        .unwrap();
        assert_eq!(
            r.rewrote,
            vec![
                "phantombot.service",
                "phantombot-heartbeat@.service",
                "phantombot-heartbeat@.timer",
                "phantombot-tick.service",
                "phantombot-tick.timer"
            ]
        );
        assert!(r.repaired_timers.contains(&TICK_TIMER_NAME.to_string()));
        assert!(r.repaired_timers.contains(&heartbeat_instance_timer("max")));
        assert!(!r
            .repaired_timers
            .contains(&HEARTBEAT_TIMER_NAME.to_string()));
        let unit = std::fs::read_to_string(dir.path().join("phantombot.service")).unwrap();
        assert!(unit.contains("ExecStart=/usr/local/bin/phantombot run"));

        // Second pass with every timer armed: nothing left to repair.
        systemctl.armed = true;
        let r2 = heal_systemd_units_with(
            "/usr/local/bin/phantombot",
            &personas(&["max"]),
            MaintenanceHealSource::Tick,
            true,
            &mut systemctl,
            &o,
        )
        .unwrap();
        assert!(r2.rewrote.is_empty());
        assert!(r2.repaired_timers.is_empty());
        assert!(r2.disabled_instances.is_empty());
    }

    fn heartbeat_instance_timer(persona: &str) -> String {
        format!("phantombot-heartbeat@{persona}.timer")
    }

    /// launchctl fake: `print` fails until `loaded` is set; everything else
    /// succeeds.
    struct ScriptedLaunchctl {
        calls: Vec<Vec<String>>,
        loaded: bool,
    }

    impl LaunchctlRunner for ScriptedLaunchctl {
        fn run(&mut self, args: &[&str]) -> LaunchctlResult {
            self.calls
                .push(args.iter().map(|s| s.to_string()).collect());
            if args.first() == Some(&"print") {
                return LaunchctlResult {
                    exit_code: if self.loaded { 0 } else { 1 },
                    stdout: String::new(),
                    stderr: String::new(),
                };
            }
            LaunchctlResult::ok("")
        }
    }

    #[test]
    fn launchd_heal_skips_a_dev_binary_and_a_missing_domain() {
        let dir = tempfile::tempdir().unwrap();
        let paths = LaunchdHealPaths {
            home: Some(dir.path().to_path_buf()),
            agents_dir: Some(dir.path().join("LaunchAgents")),
            ..Default::default()
        };
        let mut launchctl = ScriptedLaunchctl {
            calls: Vec::new(),
            loaded: false,
        };
        assert!(heal_launchd_plists_with(
            "/home/x/src/index.ts",
            &personas(&["max"]),
            MaintenanceHealSource::Tick,
            Some("gui/501"),
            &mut launchctl,
            &paths
        )
        .is_none());
        assert!(heal_launchd_plists_with(
            "/usr/local/bin/phantombot",
            &personas(&["max"]),
            MaintenanceHealSource::Tick,
            None,
            &mut launchctl,
            &paths
        )
        .is_none());
        assert!(launchctl.calls.is_empty());
    }

    #[test]
    fn launchd_heal_bootstraps_the_default_heartbeat_plist() {
        let dir = tempfile::tempdir().unwrap();
        let agents = dir.path().join("LaunchAgents");
        let paths = LaunchdHealPaths {
            home: Some(dir.path().to_path_buf()),
            agents_dir: Some(agents.clone()),
            ..Default::default()
        };
        let mut launchctl = ScriptedLaunchctl {
            calls: Vec::new(),
            loaded: false,
        };
        let r = heal_launchd_plists_with(
            "/usr/local/bin/phantombot",
            &personas(&["max"]),
            MaintenanceHealSource::Start,
            Some("gui/501"),
            &mut launchctl,
            &paths,
        )
        .unwrap();
        assert!(!r.rewrote.is_empty());
        assert!(!r.bootstrapped.is_empty());
        assert!(launchctl
            .calls
            .iter()
            .any(|c| c[0] == "bootstrap" && c[1] == "gui/501"));
        let plist =
            std::fs::read_to_string(agents.join("dev.phantombot.heartbeat.max.plist")).unwrap();
        assert!(plist.contains("/usr/local/bin/phantombot"));
    }

    struct FakeSchtasks {
        calls: Vec<Vec<String>>,
    }

    impl SchtasksRunner for FakeSchtasks {
        fn run(&mut self, args: &[&str]) -> SchtasksResult {
            self.calls
                .push(args.iter().map(|s| s.to_string()).collect());
            if args.first() == Some(&"/Query") {
                return SchtasksResult::fail(1, "not found");
            }
            SchtasksResult::ok("")
        }
    }

    #[test]
    fn scheduled_task_heal_skips_a_dev_binary() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("phantombot");
        std::fs::create_dir_all(&base).unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let mut schtasks = FakeSchtasks { calls: Vec::new() };
        let env = ScheduledTaskHealEnv {
            base: &base,
            home: &home,
            sid: Some("S-1"),
            xml_dir: Some(base.join("xml")),
        };
        assert!(heal_scheduled_tasks_in(
            "/home/x/src/index.ts",
            Some("max"),
            MaintenanceHealSource::Tick,
            &env,
            &mut schtasks
        )
        .is_none());
        assert!(schtasks.calls.is_empty());
        assert!(!base.join("xml").exists());
    }

    #[test]
    fn scheduled_task_heal_registers_drifted_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("phantombot");
        std::fs::create_dir_all(&base).unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let mut schtasks = FakeSchtasks { calls: Vec::new() };
        let env = ScheduledTaskHealEnv {
            base: &base,
            home: &home,
            sid: Some("S-1"),
            xml_dir: Some(base.join("xml")),
        };
        let r = heal_scheduled_tasks_in(
            "C:\\bin\\phantombot.exe",
            Some("max"),
            MaintenanceHealSource::Heartbeat,
            &env,
            &mut schtasks,
        )
        .unwrap();
        assert!(r
            .rewrote
            .contains(&"\\Phantombot\\phantombot-max".to_string()));
        assert!(r.failed.is_empty());
        assert!(schtasks
            .calls
            .iter()
            .any(|c| c[0] == "/Create" && c[2] == "\\Phantombot\\phantombot-max"));
    }
}
