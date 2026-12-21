//! File-backed persistence for the harness cooldown store
//! (src/lib/cooldownPersist.ts).
//!
//! Scope is the HOST, not the persona: a window the PROVIDER set outlives our
//! process (`phantombot update` restarts the service), so a restart inside a
//! quota window must not re-probe a harness we have been told is closed.
//!
//! Never `state.json` — see the TS file for why. A cooldown we cannot read or
//! write degrades to "no cooldown", never to a failed turn.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use serde_json::Value;

use crate::paths;
use crate::turn::cooldown::{CooldownPersistence, HarnessCooldownState};

/// `cooldownPath()`.
pub fn cooldown_path() -> PathBuf {
    paths::host_location("PHANTOMBOT_COOLDOWN_STATE", || {
        paths::join(&paths::xdg_data_home(), "phantombot/harness-cooldown.json")
    })
}

/// `loadCooldownState`: missing, torn or wrong-shaped state is "nothing
/// persisted" — a cooldown we cannot read is a cooldown we do not have.
pub fn load_cooldown_state(path: &Path) -> BTreeMap<String, HarnessCooldownState> {
    let mut out = BTreeMap::new();
    let raw = match fs::read_to_string(path) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return out,
        Err(e) => {
            crate::log::warn(
                "cooldown: unreadable state file — starting with none",
                &[
                    ("path", Value::String(path.display().to_string())),
                    ("error", Value::String(e.to_string())),
                ],
            );
            return out;
        }
    };
    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            crate::log::warn(
                "cooldown: unreadable state file — starting with none",
                &[
                    ("path", Value::String(path.display().to_string())),
                    ("error", Value::String(e.to_string())),
                ],
            );
            return out;
        }
    };
    let Value::Object(obj) = parsed else {
        return out;
    };
    for (id, value) in obj {
        let Value::Object(fields) = value else {
            continue;
        };
        let until = match fields.get("cooldownUntilMs") {
            Some(Value::Number(n)) => match n.as_f64() {
                Some(f) if f.is_finite() => n.as_i64().or(Some(f as i64)).unwrap_or(0),
                _ => continue,
            },
            _ => continue,
        };
        let failures = match fields.get("consecutiveFailures") {
            Some(Value::Number(n)) => {
                let f = n.as_f64().unwrap_or(0.0);
                if f > 0.0 {
                    n.as_u64().unwrap_or(f as u64).max(1) as u32
                } else {
                    1
                }
            }
            _ => 1,
        };
        out.insert(
            id,
            HarnessCooldownState {
                consecutive_failures: failures,
                cooldown_until_ms: until,
            },
        );
    }
    out
}

/// Render `JSON.stringify(entries, null, 2) + "\n"` with the same field order.
fn render_state(entries: &BTreeMap<String, HarnessCooldownState>) -> String {
    if entries.is_empty() {
        return "{}\n".to_string();
    }
    let mut out = String::from("{\n");
    for (i, (id, state)) in entries.iter().enumerate() {
        if i > 0 {
            out.push_str(",\n");
        }
        let key = serde_json::to_string(id).unwrap_or_else(|_| "\"\"".to_string());
        out.push_str("  ");
        out.push_str(&key);
        out.push_str(": {\n");
        out.push_str(&format!(
            "    \"consecutiveFailures\": {},\n",
            state.consecutive_failures
        ));
        out.push_str(&format!(
            "    \"cooldownUntilMs\": {}\n",
            state.cooldown_until_ms
        ));
        out.push_str("  }");
    }
    out.push_str("\n}\n");
    out
}

fn random_suffix(n: usize) -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let bytes: [u8; 16] = rand::random();
    (0..n)
        .map(|i| ALPHABET[(bytes[i % 16] as usize) % ALPHABET.len()] as char)
        .collect()
}

/// `writeFileAtomic`: mkdir -p, write temp, fsync, rename, best-effort dir
/// fsync; on failure remove the temp file and return the error.
pub fn write_file_atomic(path: &Path, contents: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            fs::create_dir_all(dir)?;
        }
    }
    let tmp = PathBuf::from(format!(
        "{}.{}.{}.tmp",
        path.display(),
        std::process::id(),
        random_suffix(6)
    ));
    let res = (|| -> std::io::Result<()> {
        let mut f = File::create(&tmp)?;
        f.write_all(contents.as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)?;
        if let Some(dir) = path.parent() {
            let dir = if dir.as_os_str().is_empty() {
                Path::new(".")
            } else {
                dir
            };
            if let Ok(d) = File::open(dir) {
                let _ = d.sync_all();
            }
        }
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

struct Queue {
    pending: Option<String>,
    writing: bool,
    stopped: bool,
}

/// The file sink. `save` is fire-and-forget by contract (the store calls it
/// from `mark_failure`/`mark_success`, on the turn path), so writes happen on
/// a background thread and only the newest snapshot is ever pending — a save
/// during an in-flight write replaces queued-but-unwritten state instead of
/// queueing behind it, and a burst costs at most two writes with the last
/// snapshot always winning.
pub struct FileCooldownPersistence {
    shared: Arc<(Mutex<Queue>, Condvar)>,
    writer: Mutex<Option<JoinHandle<()>>>,
}

impl FileCooldownPersistence {
    /// Resolve once every queued write has settled (tests / graceful shutdown).
    pub fn settled(&self) {
        let (lock, cv) = &*self.shared;
        let mut q = lock.lock().unwrap();
        while q.pending.is_some() || q.writing {
            q = cv.wait(q).unwrap();
        }
    }

    /// Stop the writer thread and wait for it to exit.
    pub fn shutdown(&self) {
        let (lock, cv) = &*self.shared;
        {
            let mut q = lock.lock().unwrap();
            q.stopped = true;
            cv.notify_all();
        }
        if let Some(handle) = self.writer.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

impl CooldownPersistence for FileCooldownPersistence {
    fn save(&self, entries: &BTreeMap<String, HarnessCooldownState>) {
        let body = render_state(entries);
        let (lock, cv) = &*self.shared;
        let mut q = lock.lock().unwrap();
        q.pending = Some(body);
        cv.notify_all();
    }
}

/// `fileCooldownPersistence(path)`.
pub fn file_cooldown_persistence(path: PathBuf) -> Arc<FileCooldownPersistence> {
    let shared = Arc::new((
        Mutex::new(Queue {
            pending: None,
            writing: false,
            stopped: false,
        }),
        Condvar::new(),
    ));
    let writer_shared = Arc::clone(&shared);
    let writer_path = path.clone();
    let handle = thread::spawn(move || loop {
        let body = {
            let (lock, cv) = &*writer_shared;
            let mut q = lock.lock().unwrap();
            loop {
                if q.stopped && q.pending.is_none() {
                    return;
                }
                if let Some(b) = q.pending.take() {
                    q.writing = true;
                    break b;
                }
                q = cv.wait(q).unwrap();
            }
        };
        if let Err(e) = write_file_atomic(&writer_path, &body) {
            crate::log::debug(
                "cooldown: failed to persist state",
                &[
                    ("path", Value::String(writer_path.display().to_string())),
                    ("error", Value::String(e.to_string())),
                ],
            );
        }
        let (lock, cv) = &*writer_shared;
        let mut q = lock.lock().unwrap();
        q.writing = false;
        cv.notify_all();
    });
    Arc::new(FileCooldownPersistence {
        shared,
        writer: Mutex::new(Some(handle)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::cooldown::CooldownStore;

    #[test]
    fn path_is_overridable_and_never_state_json() {
        let prev = std::env::var_os("PHANTOMBOT_COOLDOWN_STATE");
        std::env::set_var("PHANTOMBOT_COOLDOWN_STATE", "/tmp/x.json");
        assert_eq!(cooldown_path(), PathBuf::from("/tmp/x.json"));
        match prev {
            Some(v) => std::env::set_var("PHANTOMBOT_COOLDOWN_STATE", v),
            None => std::env::remove_var("PHANTOMBOT_COOLDOWN_STATE"),
        }
        assert!(!cooldown_path().display().to_string().contains("state.json"));
    }

    #[test]
    fn missing_file_is_no_cooldown() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_cooldown_state(&dir.path().join("nope.json")).is_empty());
    }

    #[test]
    fn torn_file_is_no_cooldown_not_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("c.json");
        fs::write(&p, "{\"codex\": {\"cooldownUn").unwrap();
        assert!(load_cooldown_state(&p).is_empty());
    }

    #[test]
    fn unusable_deadlines_are_dropped_good_ones_kept() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("c.json");
        fs::write(
            &p,
            r#"{"codex":{"consecutiveFailures":2,"cooldownUntilMs":123},"broken":{"consecutiveFailures":2},"alsoBroken":"nonsense"}"#,
        )
        .unwrap();
        let loaded = load_cooldown_state(&p);
        assert_eq!(loaded.len(), 1);
        assert_eq!(
            loaded["codex"],
            HarnessCooldownState {
                consecutive_failures: 2,
                cooldown_until_ms: 123
            }
        );
    }

    #[test]
    fn missing_failure_count_defaults_to_one() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("c.json");
        fs::write(&p, r#"{"codex":{"cooldownUntilMs":123}}"#).unwrap();
        assert_eq!(load_cooldown_state(&p)["codex"].consecutive_failures, 1);
    }

    #[test]
    fn round_trip_window_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("c.json");
        let now = Arc::new(Mutex::new(1_000_000i64));
        let n = Arc::clone(&now);
        let before = CooldownStore::new(move || 0.5, move || *n.lock().unwrap());
        let sink = file_cooldown_persistence(p.clone());
        before.hydrate(&BTreeMap::new(), Some(sink.clone()));
        before.mark_failure("codex", Some(4 * 3_600_000));
        sink.settled();
        let raw = fs::read_to_string(&p).unwrap();
        assert!(raw.contains("\"consecutiveFailures\": 1"));
        assert!(raw.contains(&format!(
            "\"cooldownUntilMs\": {}",
            1_000_000 + 4 * 3_600_000
        )));
        assert!(raw.ends_with("\n"));

        let after = CooldownStore::new(|| 0.5, || 1_000_000);
        after.hydrate(&load_cooldown_state(&p), None);
        assert!(after.is_cooled_down("codex").cooled);
        sink.shutdown();
    }

    #[test]
    fn last_snapshot_wins_after_a_rapid_burst() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("burst.json");
        let sink = file_cooldown_persistence(p.clone());
        let now = 1_000_000i64;
        for i in 1..=20u32 {
            let mut entries = BTreeMap::new();
            entries.insert(
                "codex".to_string(),
                HarnessCooldownState {
                    consecutive_failures: i,
                    cooldown_until_ms: now + i as i64 * 1000,
                },
            );
            sink.save(&entries);
        }
        sink.settled();
        let on_disk = load_cooldown_state(&p);
        assert_eq!(on_disk["codex"].consecutive_failures, 20);
        assert_eq!(on_disk["codex"].cooldown_until_ms, now + 20_000);
        sink.shutdown();
    }

    #[test]
    fn save_during_in_flight_write_is_not_lost() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("inflight.json");
        let sink = file_cooldown_persistence(p.clone());
        let now = 1_000_000i64;
        let mut first = BTreeMap::new();
        first.insert(
            "codex".to_string(),
            HarnessCooldownState {
                consecutive_failures: 1,
                cooldown_until_ms: now + 1000,
            },
        );
        sink.save(&first);
        let mut second = BTreeMap::new();
        second.insert(
            "codex".to_string(),
            HarnessCooldownState {
                consecutive_failures: 9,
                cooldown_until_ms: now + 9000,
            },
        );
        sink.save(&second);
        sink.settled();
        assert_eq!(load_cooldown_state(&p)["codex"].consecutive_failures, 9);
        sink.shutdown();
    }

    #[test]
    fn clear_persists_empty_state_and_keeps_the_sink() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("cleared.json");
        let sink = file_cooldown_persistence(p.clone());
        let store = CooldownStore::new(|| 0.5, || 0);
        store.hydrate(&BTreeMap::new(), Some(sink.clone()));
        store.mark_failure("codex", None);
        sink.settled();
        assert_eq!(
            load_cooldown_state(&p).keys().collect::<Vec<_>>(),
            vec!["codex"]
        );
        store.clear();
        sink.settled();
        assert!(load_cooldown_state(&p).is_empty());
        // The sink survives clear(), so later failures still persist.
        store.mark_failure("codex", None);
        sink.settled();
        assert_eq!(
            load_cooldown_state(&p).keys().collect::<Vec<_>>(),
            vec!["codex"]
        );
        sink.shutdown();
    }
}
