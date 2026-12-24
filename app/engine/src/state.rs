//! Phantombot-managed runtime state (`src/state.ts`): lives at
//! `$XDG_DATA_HOME/phantombot/state.json`.
//!
//! Distinct from config.toml: config.toml is user-owned and hand-edited,
//! state.json is phantombot-owned and mutated by commands like
//! `set-default-persona`. Resolution priority for any value in both:
//! env > state > toml > default.
//!
//! Saves are atomic, and every `default_persona` change appends a forensic
//! entry (timestamp, pid, ppid, argv, old -> new) to `state-audit.log`.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::paths;
use crate::turn::cooldown_persist::write_file_atomic;

/// `State`: only the fields the engine owns; unknown keys on disk survive a
/// load/save round-trip through `extra` (TS spreads the parsed object).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct State {
    pub default_persona: Option<String>,
    pub harness_bins: Option<BTreeMap<String, String>>,
    pub extra: BTreeMap<String, Value>,
}

impl State {
    /// `typeof parsed === "object" && parsed !== null ? parsed : {}`, typed:
    /// only strings count as `default_persona` and only a string-valued
    /// object as `harness_bins`; anything else stays in `extra` untouched.
    fn from_value(parsed: Value) -> State {
        let map = match parsed {
            Value::Object(map) => map,
            _ => return State::default(),
        };
        let mut state = State::default();
        for (key, value) in map {
            match key.as_str() {
                "default_persona" => match value {
                    Value::String(s) => state.default_persona = Some(s),
                    Value::Null => {}
                    other => {
                        state.extra.insert(key, other);
                    }
                },
                "harness_bins" => match value {
                    Value::Object(bins) => {
                        let mut out = BTreeMap::new();
                        let mut ok = true;
                        for (k, v) in &bins {
                            match v {
                                Value::String(s) => {
                                    out.insert(k.clone(), s.clone());
                                }
                                _ => ok = false,
                            }
                        }
                        if ok {
                            state.harness_bins = Some(out);
                        } else {
                            state.extra.insert(key, Value::Object(bins));
                        }
                    }
                    Value::Null => {}
                    other => {
                        state.extra.insert(key, other);
                    }
                },
                _ => {
                    state.extra.insert(key, value);
                }
            }
        }
        state
    }

    /// `JSON.stringify(state, null, 2)` shape: known fields then unknown ones.
    fn to_value(&self) -> Value {
        let mut map = Map::new();
        if let Some(name) = &self.default_persona {
            map.insert("default_persona".into(), Value::String(name.clone()));
        }
        if let Some(bins) = &self.harness_bins {
            let obj: Map<String, Value> = bins
                .iter()
                .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                .collect();
            map.insert("harness_bins".into(), Value::Object(obj));
        }
        for (k, v) in &self.extra {
            map.entry(k.clone()).or_insert_with(|| v.clone());
        }
        Value::Object(map)
    }
}

/// `statePath()`: `PHANTOMBOT_STATE` override, else
/// `$XDG_DATA_HOME/phantombot/state.json`.
pub fn state_path() -> PathBuf {
    paths::host_location("PHANTOMBOT_STATE", || {
        paths::join(&paths::xdg_data_home(), "phantombot").join("state.json")
    })
}

/// `auditPath()`: the audit log lives next to the state file it tracks;
/// an explicit `PHANTOMBOT_STATE_AUDIT` wins.
pub fn audit_path() -> PathBuf {
    audit_path_for(&state_path())
}

fn audit_path_for(state_path: &Path) -> PathBuf {
    let explicit = crate::engine_scope::host_location_env("PHANTOMBOT_STATE_AUDIT");
    if let Some(explicit) = explicit.filter(|v| !v.is_empty()) {
        return PathBuf::from(explicit);
    }
    match state_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join("state-audit.log"),
        _ => PathBuf::from("state-audit.log"),
    }
}

/// `loadState()` from an explicit path: missing file reads as `{}`; a parse
/// error or any other I/O failure propagates (a torn state.json must be loud).
pub fn load_state_in(path: &Path) -> Result<State, String> {
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(State::default()),
        Err(e) => return Err(e.to_string()),
    };
    let parsed: Value = serde_json::from_str(&content).map_err(|e| e.to_string())?;
    Ok(State::from_value(parsed))
}

/// `loadState()`: reads `statePath()`.
pub fn load_state() -> Result<State, String> {
    load_state_in(&state_path())
}

fn state_json(state: &State) -> Result<String, String> {
    serde_json::to_string_pretty(&state.to_value()).map_err(|e| e.to_string())
}

/// Best-effort prior state for the audit delta; a corrupt/unreadable
/// state.json must NOT block a repair write.
fn load_state_for_audit(path: &Path) -> State {
    load_state_in(path).unwrap_or_default()
}

/// Parent PID for the audit entry. `process.ppid` exists on every platform
/// in Node; `libc::getppid` is unix-only, so Windows records 0 rather than
/// guessing.
fn parent_pid() -> i64 {
    #[cfg(unix)]
    {
        (unsafe { libc::getppid() }) as i64
    }
    #[cfg(not(unix))]
    {
        0
    }
}

/// Append-only forensic log of every `default_persona` change. Best-effort:
/// an audit failure never blocks the actual state write.
fn audit_persona_change(state_path: &Path, prev: &State, next: &State) {
    let before = prev.default_persona.clone();
    let after = next.default_persona.clone();
    if before == after {
        return;
    }
    let entry = serde_json::json!({
        "ts": crate::js::iso(crate::js::now_ms()),
        "pid": std::process::id(),
        "ppid": parent_pid(),
        "argv": std::env::args().skip(1).collect::<Vec<String>>().join(" "),
        "from": before,
        "to": after,
        "stack": "",
    });
    let path = audit_path_for(state_path);
    let body = match serde_json::to_string(&entry) {
        Ok(s) => s,
        Err(_) => return,
    };
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            let _ = fs::create_dir_all(dir);
        }
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = f.write_all(format!("{body}\n").as_bytes());
    }
}

/// `assertNotLiveStateWrite(path)` (src/state.ts): the state.json-specific
/// wrapper around `assertTestWritable` that keeps the 2026-09-01 incident's
/// failure message — only the generic error's first line, then the
/// PHANTOMBOT_STATE hint paragraph.
fn assert_not_live_state_write(path: &str) -> Result<(), String> {
    crate::test_guard::assert_test_writable(path, "state.json")
        .map_err(|e| assert_not_live_state_write_message(&e))
}

/// Build the wrapper's message from the generic guard error.
fn assert_not_live_state_write_message(generic: &str) -> String {
    let first = generic.split('\n').next().unwrap_or("");
    format!(
        "{first}\nA test reached a state-writing code path with PHANTOMBOT_STATE pointing at the real host. Point it at a temp dir in the test's own hooks (and restore the saved value, do not delete it)."
    )
}

/// `saveState()` at an explicit path: audit the `default_persona` delta
/// (best-effort) then write atomically (`JSON.stringify(state, null, 2) + "\n"`).
pub fn save_state_in(path: &Path, state: &State) -> Result<PathBuf, String> {
    assert_not_live_state_write(&path.to_string_lossy())?;
    let prev = load_state_for_audit(path);
    audit_persona_change(path, &prev, state);
    let body = format!("{}\n", state_json(state)?);
    write_file_atomic(path, &body).map_err(|e| e.to_string())?;
    Ok(path.to_path_buf())
}

/// `saveState()`: writes `statePath()`.
pub fn save_state(state: &State) -> Result<PathBuf, String> {
    save_state_in(&state_path(), state)
}

/// `saveHarnessBins(updates)`: merge non-empty string paths into
/// `state.harness_bins`; returns the state path, or `None` when nothing
/// changed (no updates or all empty).
pub fn save_harness_bins_in(
    path: &Path,
    updates: &BTreeMap<String, Option<String>>,
) -> Result<Option<PathBuf>, String> {
    let clean: BTreeMap<String, String> = updates
        .iter()
        .filter_map(|(k, v)| match v {
            Some(s) if !s.is_empty() => Some((k.clone(), s.clone())),
            _ => None,
        })
        .collect();
    if clean.is_empty() {
        return Ok(None);
    }
    let mut state = load_state_in(path)?;
    let mut bins = state.harness_bins.clone().unwrap_or_default();
    bins.extend(clean);
    state.harness_bins = Some(bins);
    save_state_in(path, &state)?;
    Ok(Some(path.to_path_buf()))
}

/// `saveHarnessBins(updates)` against `statePath()`.
pub fn save_harness_bins(
    updates: &BTreeMap<String, Option<String>>,
) -> Result<Option<PathBuf>, String> {
    save_harness_bins_in(&state_path(), updates)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(tempfile::TempDir);

    impl TempDir {
        fn new(_tag: &str) -> Self {
            Self(tempfile::tempdir().unwrap())
        }
        fn path(&self) -> &Path {
            self.0.path()
        }
    }

    #[test]
    fn state_write_refusal_keeps_the_first_line_plus_the_incident_hint() {
        let generic = "refusing to write state.json outside test isolation: /home/someone/.local/share/phantombot/state.json\nA test reached a persistent-store code path while it resolved to the real host (ambient XDG root, PHANTOMBOT_STATE, or an explicit path into the developer's home). Point it at a temp dir in the test's own hooks — or at the PHANTOMBOT_TEST_ISOLATION_ROOT the preload provides — and restore any env you override.";
        let msg = assert_not_live_state_write_message(generic);
        assert_eq!(
            msg,
            "refusing to write state.json outside test isolation: /home/someone/.local/share/phantombot/state.json\nA test reached a state-writing code path with PHANTOMBOT_STATE pointing at the real host. Point it at a temp dir in the test's own hooks (and restore the saved value, do not delete it)."
        );
    }

    fn read_audit(path: &Path) -> Vec<Value> {
        fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn writes_and_reads_back_default_persona() {
        let dir = TempDir::new("roundtrip");
        let path = dir.path().join("state.json");
        save_state_in(
            &path,
            &State {
                default_persona: Some("kai".into()),
                ..State::default()
            },
        )
        .unwrap();
        assert_eq!(
            load_state_in(&path).unwrap(),
            State {
                default_persona: Some("kai".into()),
                ..State::default()
            }
        );
    }

    #[test]
    fn save_harness_bins_merges_into_state() {
        let dir = TempDir::new("bins");
        let path = dir.path().join("state.json");
        save_state_in(
            &path,
            &State {
                default_persona: Some("kai".into()),
                harness_bins: Some(BTreeMap::from([("pi".to_string(), "/old/pi".to_string())])),
                ..State::default()
            },
        )
        .unwrap();
        let updates = BTreeMap::from([
            ("pi".to_string(), Some("/new/pi".to_string())),
            ("claude".to_string(), Some("/bin/claude".to_string())),
            ("empty".to_string(), Some(String::new())),
            ("none".to_string(), None),
        ]);
        assert_eq!(
            save_harness_bins_in(&path, &updates).unwrap(),
            Some(path.clone())
        );
        let state = load_state_in(&path).unwrap();
        assert_eq!(state.default_persona.as_deref(), Some("kai"));
        assert_eq!(
            state.harness_bins,
            Some(BTreeMap::from([
                ("pi".to_string(), "/new/pi".to_string()),
                ("claude".to_string(), "/bin/claude".to_string()),
            ]))
        );
        // Nothing clean -> no write, returns None.
        let none: BTreeMap<String, Option<String>> = BTreeMap::new();
        assert_eq!(save_harness_bins_in(&path, &none).unwrap(), None);
    }

    #[test]
    fn audit_logs_a_from_to_entry_when_persona_changes() {
        let _env = crate::paths::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = TempDir::new("audit");
        let path = dir.path().join("state.json");
        // Isolate the audit log next to this state file.
        std::env::remove_var("PHANTOMBOT_STATE_AUDIT");
        save_state_in(
            &path,
            &State {
                default_persona: Some("kai".into()),
                ..State::default()
            },
        )
        .unwrap();
        save_state_in(
            &path,
            &State {
                default_persona: Some("robbie".into()),
                ..State::default()
            },
        )
        .unwrap();
        let audit = read_audit(&dir.path().join("state-audit.log"));
        assert_eq!(audit.len(), 2);
        let last = &audit[1];
        assert_eq!(last["from"], "kai");
        assert_eq!(last["to"], "robbie");
        assert!(last["pid"].is_number());
        assert!(last["ppid"].is_number());
        assert!(last["ts"].is_string());
    }

    #[test]
    fn audit_does_not_log_a_noop_write() {
        let _env = crate::paths::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = TempDir::new("noop");
        let path = dir.path().join("state.json");
        save_state_in(
            &path,
            &State {
                default_persona: Some("kai".into()),
                ..State::default()
            },
        )
        .unwrap();
        save_state_in(
            &path,
            &State {
                default_persona: Some("kai".into()),
                ..State::default()
            },
        )
        .unwrap();
        let audit = read_audit(&dir.path().join("state-audit.log"));
        assert_eq!(audit.len(), 1);
        assert!(audit[0]["from"].is_null());
        assert_eq!(audit[0]["to"], "kai");
    }

    #[test]
    fn corrupt_state_does_not_block_a_repair_write() {
        let _env = crate::paths::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = TempDir::new("corrupt");
        let path = dir.path().join("state.json");
        fs::write(&path, "{ this is not valid json").unwrap();
        save_state_in(
            &path,
            &State {
                default_persona: Some("kai".into()),
                ..State::default()
            },
        )
        .unwrap();
        assert_eq!(
            load_state_in(&path).unwrap().default_persona.as_deref(),
            Some("kai")
        );
        let audit = read_audit(&dir.path().join("state-audit.log"));
        let last = audit.last().unwrap();
        assert_eq!(last["to"], "kai");
        assert!(last["from"].is_null());
    }

    #[test]
    fn parent_pid_is_recorded_on_unix_and_zero_elsewhere() {
        #[cfg(unix)]
        assert!(parent_pid() > 0);
        #[cfg(not(unix))]
        assert_eq!(parent_pid(), 0);
    }

    #[test]
    fn audit_log_follows_the_state_file_path() {
        let _env = crate::paths::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = TempDir::new("auditpath");
        let path = dir.path().join("state.json");
        assert_eq!(audit_path_for(&path), dir.path().join("state-audit.log"));
    }

    #[test]
    fn empty_audit_env_falls_back_to_the_state_file_path() {
        let _env = crate::paths::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = TempDir::new("auditempty");
        let path = dir.path().join("state.json");
        std::env::set_var("PHANTOMBOT_STATE_AUDIT", "");
        assert_eq!(audit_path_for(&path), dir.path().join("state-audit.log"));
        std::env::remove_var("PHANTOMBOT_STATE_AUDIT");
    }

    #[test]
    fn an_engine_keeps_its_audit_log_out_of_the_hosts() {
        let _env = crate::paths::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = TempDir::new("auditscope");
        let path = dir.path().join("state.json");
        std::env::set_var("PHANTOMBOT_STATE_AUDIT", "/host/audit.log");
        let scope = crate::engine_scope::EngineScope::default();
        let scoped = crate::engine_scope::run_in_engine_scope(scope, || audit_path_for(&path));
        std::env::remove_var("PHANTOMBOT_STATE_AUDIT");
        assert_eq!(scoped, dir.path().join("state-audit.log"));
    }

    #[test]
    fn unknown_state_keys_survive_a_roundtrip() {
        let dir = TempDir::new("extra");
        let path = dir.path().join("state.json");
        fs::write(&path, r#"{"default_persona":"kai","future_key":42}"#).unwrap();
        let mut state = load_state_in(&path).unwrap();
        assert_eq!(state.extra.get("future_key"), Some(&serde_json::json!(42)));
        state.default_persona = Some("robbie".into());
        save_state_in(&path, &state).unwrap();
        let raw: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["future_key"], 42);
        assert_eq!(raw["default_persona"], "robbie");
    }
}
