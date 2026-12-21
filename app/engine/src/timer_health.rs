#![allow(dead_code)] // wired into the run/tick entry points by the next R4 chunk.

//! `lib/timerHealth.ts`, ported: the on-disk "this timer fired" markers
//! doctor stats to tell a dead timer from a busy one.
//!
//! One atomic file per timer in `$XDG_STATE_HOME/phantombot`:
//! `tick.last-fired` and `heartbeat.<persona>.last-fired` (or the legacy
//! unscoped `heartbeat.last-fired`), holding `ISO=<iso> runs=<n>\n`.

use crate::js;
use crate::log;
use crate::paths;
use std::path::{Path, PathBuf};

/// Default staleness bars used by doctor and the maintenance heal.
/// Heartbeat fires every 30m, so 75m tolerates 2 missed fires; tick fires
/// every minute, so 5m tolerates 4.
pub const HEARTBEAT_STALE_MINUTES: f64 = 75.0;
pub const TICK_STALE_MINUTES: f64 = 5.0;

/// `tickMarkerPath`.
pub fn tick_marker_path() -> PathBuf {
    paths::xdg_state_home()
        .join("phantombot")
        .join("tick.last-fired")
}

/// `heartbeatMarkerPath`'s file name.
pub(crate) fn heartbeat_marker_file(persona: Option<&str>) -> String {
    match persona {
        Some(p) => format!("heartbeat.{p}.last-fired"),
        None => "heartbeat.last-fired".to_string(),
    }
}

/// `heartbeatMarkerPath`.
pub fn heartbeat_marker_path(persona: Option<&str>) -> PathBuf {
    paths::xdg_state_home()
        .join("phantombot")
        .join(heartbeat_marker_file(persona))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkerPayload {
    pub iso: String,
    pub runs: u64,
}

/// `parseMarker`: last non-empty line, `ISO=<iso>` and optional `runs=<n>`.
pub fn parse_marker(text: &str) -> Option<MarkerPayload> {
    let head = text.lines().rfind(|l| !l.is_empty())?;
    let iso = head
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix("ISO="))
        .filter(|s| !s.is_empty())?;
    // `Date.parse(iso)` must not be NaN; every ISO the engine writes is.
    if !iso.contains('T') {
        return None;
    }
    let runs = head
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix("runs="))
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    Some(MarkerPayload {
        iso: iso.to_string(),
        runs,
    })
}

/// `recordFired`: best-effort marker write; any failure is logged and
/// swallowed so a disk hiccup never breaks the timer's work.
pub fn record_fired(path: &std::path::Path, now_ms: f64) {
    let runs = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| parse_marker(&t))
        .map(|p| p.runs)
        .unwrap_or(0)
        + 1;
    let body = format!("ISO={} runs={runs}\n", js::iso(now_ms));
    let write = || -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, body)
    };
    if let Err(e) = write() {
        log::warn(
            "timerHealth: failed to record fire",
            &[
                ("path", serde_json::Value::from(path.display().to_string())),
                ("error", serde_json::Value::from(e.to_string())),
            ],
        );
    }
}

/// `recordTickFired`.
pub fn record_tick_fired(now_ms: f64) {
    record_fired(&tick_marker_path(), now_ms);
}

/// `recordHeartbeatFired`.
pub fn record_heartbeat_fired(persona: Option<&str>, now_ms: f64) {
    record_fired(&heartbeat_marker_path(persona), now_ms);
}

/// `TimerLastFired`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TimerLastFired {
    /// ISO timestamp of the last recorded fire; `None` when no marker.
    pub iso: Option<String>,
    /// Whole-number minutes since the last fire; `None` when no marker.
    pub age_minutes: Option<f64>,
    /// Total fires recorded (rough — resets on marker corruption).
    pub runs: Option<u64>,
}

/// `loadLastFired`: marker body first (so the ISO does not drift when the
/// file is touched), mtime fallback when the body is unreadable.
pub(crate) fn load_last_fired(path: &Path, now_ms: f64) -> TimerLastFired {
    if !path.exists() {
        return TimerLastFired::default();
    }
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            log::warn(
                "timerHealth: failed to read marker",
                &[
                    ("path", serde_json::Value::from(path.display().to_string())),
                    ("error", serde_json::Value::from(e.to_string())),
                ],
            );
            return TimerLastFired::default();
        }
    };
    if let Some(parsed) = parse_marker(&text) {
        if let Some(t) = js::parse_iso(&parsed.iso) {
            let age_ms = now_ms - t;
            return TimerLastFired {
                iso: Some(parsed.iso),
                age_minutes: Some(0.0_f64.max((age_ms / 60_000.0).round())),
                runs: Some(parsed.runs),
            };
        }
    }
    // Fall back to mtime if the body is unreadable.
    match std::fs::metadata(path).and_then(|m| m.modified()) {
        Ok(mt) => {
            let ms = js::ms_of(mt);
            TimerLastFired {
                iso: Some(js::iso(ms)),
                age_minutes: Some(0.0_f64.max(((now_ms - ms) / 60_000.0).round())),
                runs: None,
            }
        }
        Err(e) => {
            log::warn(
                "timerHealth: failed to read marker",
                &[
                    ("path", serde_json::Value::from(path.display().to_string())),
                    ("error", serde_json::Value::from(e.to_string())),
                ],
            );
            TimerLastFired::default()
        }
    }
}

/// `loadHeartbeatLastFired`.
pub fn load_heartbeat_last_fired(now_ms: f64, persona: Option<&str>) -> TimerLastFired {
    load_last_fired(&heartbeat_marker_path(persona), now_ms)
}

/// `loadPersonaHeartbeatLastFired`: the default persona falls back to the
/// legacy timer-scoped marker when its per-persona file is missing; a
/// NON-default persona gets no fallback (a never-maintained persona must not
/// borrow the legacy marker and look healthy).
pub fn load_persona_heartbeat_last_fired(
    persona: &str,
    is_default: bool,
    now_ms: f64,
) -> TimerLastFired {
    load_persona_heartbeat_last_fired_in(
        &paths::xdg_state_home().join("phantombot"),
        persona,
        is_default,
        now_ms,
    )
}

/// `loadPersonaHeartbeatLastFired` against an explicit state dir (the
/// maintenance-heal port takes the dir so it can be tested off the host).
pub fn load_persona_heartbeat_last_fired_in(
    state_dir: &Path,
    persona: &str,
    is_default: bool,
    now_ms: f64,
) -> TimerLastFired {
    let own = load_last_fired(
        &state_dir.join(heartbeat_marker_file(Some(persona))),
        now_ms,
    );
    if own.iso.is_some() {
        return own;
    }
    if is_default {
        return load_last_fired(&state_dir.join(heartbeat_marker_file(None)), now_ms);
    }
    own
}

/// `loadTickLastFired`.
pub fn load_tick_last_fired(now_ms: f64) -> TimerLastFired {
    load_last_fired(&tick_marker_path(), now_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_round_trips_and_bumps_runs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tick.last-fired");
        record_fired(&path, 1_700_000_000_000.0);
        let first = std::fs::read_to_string(&path).unwrap();
        assert!(
            first.starts_with("ISO=2023-11-14T22:13:20.000Z runs=1\n"),
            "{first}"
        );
        record_fired(&path, 1_700_000_060_000.0);
        let second = std::fs::read_to_string(&path).unwrap();
        assert!(second.ends_with("runs=2\n"), "{second}");
    }

    #[test]
    fn parse_marker_reads_last_line_only() {
        let text = "ISO=2026-01-01T00:00:00.000Z runs=1\nISO=2026-05-20T07:30:00.000Z runs=42\n";
        let p = parse_marker(text).unwrap();
        assert_eq!(p.iso, "2026-05-20T07:30:00.000Z");
        assert_eq!(p.runs, 42);
        assert!(parse_marker("").is_none());
        assert!(parse_marker("garbage\n").is_none());
    }

    #[test]
    fn corrupt_marker_resets_counter() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("heartbeat.omar.last-fired");
        std::fs::write(&path, "nonsense").unwrap();
        record_fired(&path, 1_700_000_000_000.0);
        let p = parse_marker(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(p.runs, 1);
    }
}
