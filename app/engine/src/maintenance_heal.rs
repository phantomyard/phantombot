#![allow(dead_code)] // wired into the `phantombot tick` CLI entry by the next R4 chunk.

//! `lib/maintenanceHeal.ts`, ported: host maintenance self-heal reachable
//! from paths that do not depend on the scheduled maintenance job still
//! being alive (#510).
//!
//! The tick path is gated three ways: only the installed binary (never a dev
//! run), only when a served persona's heartbeat marker is actually stale, and
//! then at most once per [`TICK_HEAL_MIN_INTERVAL_MINUTES`]. The service
//! manager dispatch (`healMaintenanceUnits`: systemd/launchd/schtasks
//! reconcile) is not ported yet; the caller supplies the heal as a seam.

use crate::js;
use crate::log;
use crate::paths;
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
}
