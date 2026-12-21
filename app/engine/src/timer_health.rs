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
use std::path::PathBuf;

/// `tickMarkerPath`.
pub fn tick_marker_path() -> PathBuf {
    paths::xdg_state_home()
        .join("phantombot")
        .join("tick.last-fired")
}

/// `heartbeatMarkerPath`.
pub fn heartbeat_marker_path(persona: Option<&str>) -> PathBuf {
    let file = match persona {
        Some(p) => format!("heartbeat.{p}.last-fired"),
        None => "heartbeat.last-fired".to_string(),
    };
    paths::xdg_state_home().join("phantombot").join(file)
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
