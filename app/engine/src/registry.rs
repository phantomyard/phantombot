//! The read side of `lib/turnRegistry.ts` (#404): which turns are running.
//!
//! Reading prunes, as it does in TypeScript: a record that is not JSON, has
//! no numeric `pid` or string `persona`, or finished (or started, if it never
//! finished) over two hours ago and is not running, is deleted.

use crate::{js, liveness, paths};
use serde_json::Value;
use std::path::PathBuf;

pub const MAX_TURN_LIFETIME_MS: f64 = 60.0 * 60.0 * 1000.0;
const RETENTION_MS: f64 = 2.0 * 60.0 * 60.0 * 1000.0;

/// On unless `PHANTOMBOT_TURN_REGISTRY` says off (`NODE_ENV` is ignored, as in
/// every compiled engine; see `workspace_lock::locks_enabled`).
pub fn enabled() -> bool {
    js::toggle("PHANTOMBOT_TURN_REGISTRY", true)
}

pub fn default_dir() -> PathBuf {
    paths::host_location("PHANTOMBOT_TURN_REGISTRY_DIR", || {
        paths::xdg_state_home().join("phantombot").join("turns")
    })
}

/// `isRunning`.
pub fn is_running(record: &Value, now: f64) -> bool {
    if js::truthy(record.get("finished_at")) {
        return false;
    }
    if let Some(started) = js::date_parse(record.get("started_at")) {
        if now - started > MAX_TURN_LIFETIME_MS {
            return false;
        }
    }
    liveness::is_same_process(record.get("pid"), record.get("pid_start"))
}

fn is_expired(record: &Value, now: f64, running: bool) -> bool {
    if running {
        return false;
    }
    let stamp = match record.get("finished_at") {
        Some(Value::Null) | None => record.get("started_at"),
        some => some,
    };
    match js::date_parse(stamp) {
        None => true,
        Some(t) => now - t > RETENTION_MS,
    }
}

pub struct Snapshot {
    pub running: Vec<Value>,
    pub recent: Vec<Value>,
}

/// `readRegistry`.
pub fn read(dir: &std::path::Path, now: f64) -> Snapshot {
    let mut snap = Snapshot {
        running: vec![],
        recent: vec![],
    };
    if !enabled() {
        return snap;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return snap;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".json") {
            continue;
        }
        let path = paths::join(dir, &name);
        let parsed = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
        let Some(record) = parsed.filter(|r| {
            r.get("pid").is_some_and(Value::is_number)
                && r.get("persona").is_some_and(Value::is_string)
        }) else {
            let _ = std::fs::remove_file(&path);
            continue;
        };
        let live = is_running(&record, now);
        if is_expired(&record, now, live) {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        if live {
            snap.running.push(record);
        } else {
            snap.recent.push(record);
        }
    }
    snap
}
