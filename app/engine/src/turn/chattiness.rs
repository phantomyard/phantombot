//! Per-conversation "chattiness" toggle for interim progress narration
//! (`src/lib/chattiness.ts`, R6 #861).
//!
//! While a phantom works, text the model emits BEFORE a tool call is buffered
//! and flushed to the chat as a progress bubble. Some users like the running
//! commentary; others feel spammed. Chattiness turns those interim bubbles off
//! for one conversation without touching anything else — the FINAL answer
//! always posts.
//!
//! `on` streams narration (the default), `off` is quiet. A per-conversation
//! override is persistent (no TTL) and WINS over the config default; absence
//! of an entry means "defer to `chattiness = true/false` in config.toml".
//! Mirrors `coderSwap.ts`'s override store, except the key separator is a
//! SPACE (`<persona> <conversation>`), not NUL.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::js;
use crate::paths;

/// Persisted override. `Default` is represented as the absence of an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChattinessMode {
    On,
    Off,
}

impl ChattinessMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ChattinessMode::On => "on",
            ChattinessMode::Off => "off",
        }
    }
}

/// A normalized `/chattiness` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChattinessRequest {
    On,
    Off,
    Default,
}

/// `normalizeChattinessRequest`: friendly synonyms for `/chattiness <arg>`,
/// `None` for anything unrecognized. Only strings match (`value === "on"`),
/// so any non-string input is `None`.
pub fn normalize_chattiness_request(value: &str) -> Option<ChattinessRequest> {
    match value {
        "on" | "enable" | "enabled" | "loud" | "verbose" => Some(ChattinessRequest::On),
        "off" | "disable" | "disabled" | "quiet" | "silent" | "no" => Some(ChattinessRequest::Off),
        "default" | "clear" | "auto" | "reset" | "" => Some(ChattinessRequest::Default),
        _ => None,
    }
}

/// `chattinessStatePath()`: `PHANTOMBOT_CHATTINESS_STATE` wins when set (even
/// empty, like `??`), else `<xdgStateHome>/phantombot/chattiness-overrides.json`.
pub fn chattiness_state_path() -> PathBuf {
    chattiness_state_path_for(std::env::var_os("PHANTOMBOT_CHATTINESS_STATE").as_deref())
}

pub fn chattiness_state_path_for(env: Option<&OsStr>) -> PathBuf {
    match env {
        Some(v) => PathBuf::from(v),
        None => paths::join(
            &paths::join(&paths::xdg_state_home(), "phantombot"),
            "chattiness-overrides.json",
        ),
    }
}

#[derive(Debug, Clone, PartialEq)]
struct StoredOverride {
    mode: String,
    touched_at: String,
}

/// JavaScript template literal: `${persona} ${conversation}` — a space.
fn key(persona: &str, conversation: &str) -> String {
    format!("{persona} {conversation}")
}

/// `load`: missing → empty; unreadable/invalid JSON → Err (the TS loader
/// rethrows anything but ENOENT); a non-object document → empty.
fn load(path: &Path) -> io::Result<BTreeMap<String, StoredOverride>> {
    let mut out = BTreeMap::new();
    let raw = match std::fs::read_to_string(path) {
        Ok(r) => r,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e),
    };
    let parsed: Value = serde_json::from_str(&raw)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let Value::Object(map) = parsed else {
        return Ok(out);
    };
    for (k, v) in map {
        let Value::Object(entry) = v else { continue };
        let mode = entry.get("mode").and_then(Value::as_str);
        let touched_at = entry.get("touchedAt").and_then(Value::as_str);
        if let (Some(mode), Some(touched_at)) = (mode, touched_at) {
            out.insert(
                k,
                StoredOverride {
                    mode: mode.to_string(),
                    touched_at: touched_at.to_string(),
                },
            );
        }
    }
    Ok(out)
}

/// `save`: `mkdir(dirname, { recursive: true })` then
/// `JSON.stringify(state, null, 2) + "\n"`.
fn save(state: &BTreeMap<String, StoredOverride>, path: &Path) -> io::Result<()> {
    let mut root = Map::new();
    for (k, v) in state {
        let mut entry = Map::new();
        entry.insert("mode".into(), Value::String(v.mode.clone()));
        entry.insert("touchedAt".into(), Value::String(v.touched_at.clone()));
        root.insert(k.clone(), Value::Object(entry));
    }
    let mut text = serde_json::to_string_pretty(&Value::Object(root))
        .map_err(|e| io::Error::other(e.to_string()))?;
    text.push('\n');
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(path, text)
}

/// Read the persistent override for a conversation, or `None` (defer to the
/// config default).
pub fn get_chattiness_override(
    persona: &str,
    conversation: &str,
) -> io::Result<Option<ChattinessMode>> {
    get_chattiness_override_at(&chattiness_state_path(), persona, conversation)
}

pub fn get_chattiness_override_at(
    path: &Path,
    persona: &str,
    conversation: &str,
) -> io::Result<Option<ChattinessMode>> {
    let state = load(path)?;
    Ok(state
        .get(&key(persona, conversation))
        .and_then(|entry| match entry.mode.as_str() {
            "on" => Some(ChattinessMode::On),
            "off" => Some(ChattinessMode::Off),
            _ => None,
        }))
}

/// Force the override to "on" or "off" for a conversation.
pub fn set_chattiness_override(
    persona: &str,
    conversation: &str,
    mode: ChattinessMode,
    now_ms: Option<f64>,
) -> io::Result<()> {
    set_chattiness_override_at(
        &chattiness_state_path(),
        persona,
        conversation,
        mode,
        now_ms,
    )
}

pub fn set_chattiness_override_at(
    path: &Path,
    persona: &str,
    conversation: &str,
    mode: ChattinessMode,
    now_ms: Option<f64>,
) -> io::Result<()> {
    let mut state = load(path)?;
    state.insert(
        key(persona, conversation),
        StoredOverride {
            mode: mode.as_str().to_string(),
            touched_at: js::iso(now_ms.unwrap_or_else(js::now_ms)),
        },
    );
    save(&state, path)
}

/// Clear the override → the conversation defers to the config default.
pub fn clear_chattiness_override(persona: &str, conversation: &str) -> io::Result<()> {
    clear_chattiness_override_at(&chattiness_state_path(), persona, conversation)
}

pub fn clear_chattiness_override_at(
    path: &Path,
    persona: &str,
    conversation: &str,
) -> io::Result<()> {
    let mut state = load(path)?;
    state.remove(&key(persona, conversation));
    save(&state, path)
}

/// Apply a normalized request: "on"/"off" persist; "default" clears.
pub fn apply_chattiness_request(
    persona: &str,
    conversation: &str,
    request: ChattinessRequest,
    now_ms: Option<f64>,
) -> io::Result<()> {
    apply_chattiness_request_at(
        &chattiness_state_path(),
        persona,
        conversation,
        request,
        now_ms,
    )
}

pub fn apply_chattiness_request_at(
    path: &Path,
    persona: &str,
    conversation: &str,
    request: ChattinessRequest,
    now_ms: Option<f64>,
) -> io::Result<()> {
    match request {
        ChattinessRequest::Default => clear_chattiness_override_at(path, persona, conversation),
        ChattinessRequest::On => {
            set_chattiness_override_at(path, persona, conversation, ChattinessMode::On, now_ms)
        }
        ChattinessRequest::Off => {
            set_chattiness_override_at(path, persona, conversation, ChattinessMode::Off, now_ms)
        }
    }
}

/// Resolve whether interim narration bubbles should be SHOWN for a
/// conversation. Precedence: a per-conversation override wins; absent, fall
/// back to the config default (`chattiness = true/false`).
pub fn resolve_narration_enabled(
    persona: &str,
    conversation: &str,
    config_default: bool,
) -> io::Result<bool> {
    resolve_narration_enabled_at(
        &chattiness_state_path(),
        persona,
        conversation,
        config_default,
    )
}

pub fn resolve_narration_enabled_at(
    path: &Path,
    persona: &str,
    conversation: &str,
    config_default: bool,
) -> io::Result<bool> {
    match get_chattiness_override_at(path, persona, conversation)? {
        Some(mode) => Ok(mode == ChattinessMode::On),
        None => Ok(config_default),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> TempDir {
            static N: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "phantombot-chattiness-test-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
        fn path(&self) -> PathBuf {
            self.0.join("state.json")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const NOW: f64 = 1_766_000_000_000.0;

    #[test]
    fn normalize_on_synonyms() {
        for v in ["on", "enable", "enabled", "loud", "verbose"] {
            assert_eq!(normalize_chattiness_request(v), Some(ChattinessRequest::On));
        }
    }

    #[test]
    fn normalize_off_synonyms() {
        for v in ["off", "disable", "disabled", "quiet", "silent", "no"] {
            assert_eq!(
                normalize_chattiness_request(v),
                Some(ChattinessRequest::Off)
            );
        }
    }

    #[test]
    fn normalize_default_synonyms() {
        for v in ["default", "clear", "auto", "reset", ""] {
            assert_eq!(
                normalize_chattiness_request(v),
                Some(ChattinessRequest::Default)
            );
        }
    }

    #[test]
    fn normalize_rejects_unknown_and_is_case_sensitive() {
        assert_eq!(normalize_chattiness_request("maybe"), None);
        assert_eq!(normalize_chattiness_request("ON"), None);
        assert_eq!(normalize_chattiness_request(" on"), None);
    }

    #[test]
    fn state_path_honors_env_and_defaults_under_state_home() {
        assert_eq!(
            chattiness_state_path_for(Some(OsStr::new("/tmp/x/state.json"))),
            PathBuf::from("/tmp/x/state.json")
        );
        assert_eq!(
            chattiness_state_path_for(Some(OsStr::new(""))),
            PathBuf::from("")
        );
        let default = chattiness_state_path_for(None);
        assert!(default.ends_with("phantombot/chattiness-overrides.json"));
        assert!(default.starts_with(paths::xdg_state_home()));
    }

    #[test]
    fn unset_is_none() {
        let dir = TempDir::new();
        assert_eq!(
            get_chattiness_override_at(&dir.path(), "lena", "telegram:1").unwrap(),
            None
        );
    }

    #[test]
    fn set_get_clear_round_trip() {
        let dir = TempDir::new();
        let p = dir.path();
        set_chattiness_override_at(&p, "lena", "telegram:1", ChattinessMode::Off, Some(NOW))
            .unwrap();
        assert_eq!(
            get_chattiness_override_at(&p, "lena", "telegram:1").unwrap(),
            Some(ChattinessMode::Off)
        );
        set_chattiness_override_at(&p, "lena", "telegram:1", ChattinessMode::On, Some(NOW))
            .unwrap();
        assert_eq!(
            get_chattiness_override_at(&p, "lena", "telegram:1").unwrap(),
            Some(ChattinessMode::On)
        );
        clear_chattiness_override_at(&p, "lena", "telegram:1").unwrap();
        assert_eq!(
            get_chattiness_override_at(&p, "lena", "telegram:1").unwrap(),
            None
        );
    }

    #[test]
    fn apply_request_default_clears() {
        let dir = TempDir::new();
        let p = dir.path();
        apply_chattiness_request_at(&p, "lena", "telegram:1", ChattinessRequest::Off, Some(NOW))
            .unwrap();
        assert_eq!(
            get_chattiness_override_at(&p, "lena", "telegram:1").unwrap(),
            Some(ChattinessMode::Off)
        );
        apply_chattiness_request_at(
            &p,
            "lena",
            "telegram:1",
            ChattinessRequest::Default,
            Some(NOW),
        )
        .unwrap();
        assert_eq!(
            get_chattiness_override_at(&p, "lena", "telegram:1").unwrap(),
            None
        );
    }

    #[test]
    fn overrides_are_scoped_per_persona_and_conversation() {
        let dir = TempDir::new();
        let p = dir.path();
        set_chattiness_override_at(&p, "lena", "telegram:1", ChattinessMode::Off, Some(NOW))
            .unwrap();
        assert_eq!(
            get_chattiness_override_at(&p, "kai", "telegram:1").unwrap(),
            None
        );
        assert_eq!(
            get_chattiness_override_at(&p, "lena", "telegram:2").unwrap(),
            None
        );
    }

    #[test]
    fn state_file_writes_json_stringify_format_with_space_key() {
        let dir = TempDir::new();
        let p = dir.path();
        set_chattiness_override_at(&p, "lena", "telegram:1", ChattinessMode::Off, Some(NOW))
            .unwrap();
        let raw = std::fs::read_to_string(&p).unwrap();
        let expected = format!(
            "{{\n  \"lena telegram:1\": {{\n    \"mode\": \"off\",\n    \"touchedAt\": \"{}\"\n  }}\n}}\n",
            js::iso(NOW)
        );
        assert_eq!(raw, expected);
    }

    #[test]
    fn invalid_json_is_an_error_but_non_object_is_empty() {
        let dir = TempDir::new();
        let p = dir.path();
        std::fs::write(&p, "{not json").unwrap();
        assert!(get_chattiness_override_at(&p, "lena", "telegram:1").is_err());
        std::fs::write(&p, "[]").unwrap();
        assert_eq!(
            get_chattiness_override_at(&p, "lena", "telegram:1").unwrap(),
            None
        );
    }

    #[test]
    fn save_creates_missing_parent_dirs() {
        let dir = TempDir::new();
        let p = dir.0.join("nested/deeper/state.json");
        set_chattiness_override_at(&p, "lena", "telegram:1", ChattinessMode::On, Some(NOW))
            .unwrap();
        assert_eq!(
            get_chattiness_override_at(&p, "lena", "telegram:1").unwrap(),
            Some(ChattinessMode::On)
        );
    }

    #[test]
    fn resolve_narration_follows_config_default_without_override() {
        let dir = TempDir::new();
        let p = dir.path();
        assert!(resolve_narration_enabled_at(&p, "lena", "telegram:1", true).unwrap());
        assert!(!resolve_narration_enabled_at(&p, "lena", "telegram:1", false).unwrap());
    }

    #[test]
    fn resolve_narration_override_wins_over_config_default() {
        let dir = TempDir::new();
        let p = dir.path();
        set_chattiness_override_at(&p, "lena", "telegram:1", ChattinessMode::On, Some(NOW))
            .unwrap();
        assert!(resolve_narration_enabled_at(&p, "lena", "telegram:1", false).unwrap());
        set_chattiness_override_at(&p, "lena", "telegram:1", ChattinessMode::Off, Some(NOW))
            .unwrap();
        assert!(!resolve_narration_enabled_at(&p, "lena", "telegram:1", true).unwrap());
    }
}
