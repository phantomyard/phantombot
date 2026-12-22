//! Writer for Pi's own auth store: `~/.pi/agent/auth.json`
//! (`src/lib/piAuthStore.ts`).
//!
//! Two jobs, both around the embedded engine's auth resolution:
//!   - the brain wizard merge-writes the operator's provider key into Pi's
//!     own store (and can snapshot/restore it around the write so declining
//!     the configuration rolls the key back byte for byte);
//!   - the relayed native turn strips the provider's `api_key` entry from
//!     the PER-PERSONA agent dir before spawn, so the per-turn env relay is
//!     the only resolution source while a key is being relayed. That strip is
//!     fail-closed: a failed strip, or an `oauth` entry that would outrank
//!     the relayed env key, aborts the relayed turn before spawn.
//!
//! The host's `~/.pi` is shared user state (interactive logins): this module
//! is write-only there. `remove_pi_api_key` HARD-REQUIRES an explicit
//! `agent_dir` target and never deletes from the host store. Every writer is
//! serialized in-process (per path in TS; one lock here), reads -> merges into
//! a unique exclusively-created 0600 tempfile -> renames atomically.
//!
//! Unrouted here: the native pi invoke consumer lands with the embedded-pi
//! module; the helpers are unit-tested against the TypeScript behaviours.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Map, Value};

use crate::paths;
use crate::turn::native_agent_dir::LEGACY_ABSORBED_MARKER;

/// In-process serialization of auth-store writers: `auth.json` is updated
/// read -> merge -> rename, which is only safe if no two writers overlap.
/// TS keeps a per-path promise chain; one global lock is stronger and just as
/// correct (every operation is short local file IO).
static WRITE_LOCK: Mutex<()> = Mutex::new(());

fn lock() -> std::sync::MutexGuard<'static, ()> {
    WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where an auth-store write/read should land. Default (both `None`): the
/// host pi's own `~/.pi/agent/auth.json`. Native callers pass `agent_dir` —
/// the isolated per-persona dir (`turn::native_agent_dir`) — because the
/// embedded engine must never read or write the user's `~/.pi`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PiAuthTarget {
    pub home: Option<PathBuf>,
    pub agent_dir: Option<PathBuf>,
}

impl PiAuthTarget {
    /// The host store under `home` (`~/.pi/agent/auth.json`).
    pub fn home(home: impl Into<PathBuf>) -> Self {
        Self {
            home: Some(home.into()),
            agent_dir: None,
        }
    }

    /// An explicit agent dir (`<agentDir>/auth.json`).
    pub fn agent_dir(dir: impl Into<PathBuf>) -> Self {
        Self {
            home: None,
            agent_dir: Some(dir.into()),
        }
    }
}

/// `piAuthJsonPath`: `<home>/.pi/agent/auth.json`.
pub fn pi_auth_json_path(home: &Path) -> PathBuf {
    home.join(".pi").join("agent").join("auth.json")
}

fn auth_path_for(target: Option<&PiAuthTarget>) -> PathBuf {
    if let Some(dir) = target.and_then(|t| t.agent_dir.as_ref()) {
        return dir.join("auth.json");
    }
    let home = target
        .and_then(|t| t.home.clone())
        .unwrap_or_else(paths::home);
    pi_auth_json_path(&home)
}

/// The result of [`merge_pi_api_key`]'s pure merge decision.
#[derive(Debug, Clone, PartialEq)]
pub enum PiAuthMerge {
    Write(Map<String, Value>),
    SkipOauth,
    Refuse(String),
}

/// Pure merge decision: given the raw existing file content (`None` when the
/// file does not exist yet — a fresh install starts from an empty object),
/// decide what writing `provider`'s api_key should do.
pub fn merge_pi_api_key(existing_text: Option<&str>, provider: &str, api_key: &str) -> PiAuthMerge {
    let mut store: Map<String, Value> = Map::new();
    if let Some(text) = existing_text {
        let parsed: Value = match serde_json::from_str(text) {
            Ok(v) => v,
            Err(_) => {
                return PiAuthMerge::Refuse(
                    "existing auth.json is not valid JSON — refusing to clobber it".into(),
                )
            }
        };
        let Value::Object(map) = parsed else {
            return PiAuthMerge::Refuse(
                "existing auth.json is not a JSON object — refusing to clobber it".into(),
            );
        };
        store = map;
        if let Some(current) = store.get(provider) {
            if current.get("type").and_then(Value::as_str) == Some("oauth") {
                return PiAuthMerge::SkipOauth;
            }
        }
    }
    let mut entry = Map::new();
    entry.insert("type".into(), Value::String("api_key".into()));
    entry.insert("key".into(), Value::String(api_key.into()));
    store.insert(provider.into(), Value::Object(entry));
    PiAuthMerge::Write(store)
}

/// `JSON.stringify(store, null, 2) + "\n"`.
fn render_store(store: &Map<String, Value>) -> String {
    let mut out = serde_json::to_string_pretty(store).unwrap_or_else(|_| "{}".into());
    out.push('\n');
    out
}

fn random_suffix() -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let bytes: [u8; 6] = rand::random();
    (0..6)
        .map(|i| ALPHABET[(bytes[i] as usize) % ALPHABET.len()] as char)
        .collect()
}

/// Unique, exclusively-created 0600 tempfile beside `path`, written and
/// renamed over it. A fixed `auth.json.tmp` would let overlapping writers
/// clobber each other's tempfile (PR #314 review).
fn write_atomic_0600(path: &Path, contents: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            fs::create_dir_all(dir)?;
        }
    }
    let tmp = PathBuf::from(format!(
        "{}.{}.{}.tmp",
        path.display(),
        std::process::id(),
        random_suffix()
    ));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let res = (|| -> std::io::Result<()> {
        let mut f = opts.open(&tmp)?;
        f.write_all(contents.as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

fn read_existing(path: &Path) -> std::io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The raw bytes of Pi's auth.json, or `None` when the file does not exist.
/// Paired with [`restore_pi_auth`] so the brain wizard can roll the key write
/// back when the operator declines the configuration it was collected for.
pub fn snapshot_pi_auth(target: Option<&PiAuthTarget>) -> std::io::Result<Option<String>> {
    let path = auth_path_for(target);
    let _guard = lock();
    read_existing(&path)
}

/// Result of [`restore_pi_auth`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiAuthRestoreResult {
    pub ok: bool,
    pub path: PathBuf,
    pub reason: Option<String>,
}

/// Put a [`snapshot_pi_auth`] result back, atomically. `None` means the file
/// did not exist when the snapshot was taken, so it is removed again rather
/// than left holding a key the operator discarded. Never panics or throws: a
/// failed rollback is reported because the caller is already on an error path.
pub fn restore_pi_auth(
    snapshot: Option<&str>,
    target: Option<&PiAuthTarget>,
) -> PiAuthRestoreResult {
    let path = auth_path_for(target);
    let _guard = lock();
    let res = match snapshot {
        None => match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        },
        Some(contents) => write_atomic_0600(&path, contents),
    };
    match res {
        Ok(()) => PiAuthRestoreResult {
            ok: true,
            path,
            reason: None,
        },
        Err(e) => PiAuthRestoreResult {
            ok: false,
            path,
            reason: Some(e.to_string()),
        },
    }
}

/// Result of [`write_pi_api_key`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiAuthWriteResult {
    pub ok: bool,
    pub path: PathBuf,
    pub skipped: Option<&'static str>,
    pub reason: Option<String>,
}

impl PiAuthWriteResult {
    fn ok(path: PathBuf) -> Self {
        Self {
            ok: true,
            path,
            skipped: None,
            reason: None,
        }
    }

    fn skipped_oauth(path: PathBuf) -> Self {
        Self {
            ok: true,
            path,
            skipped: Some("oauth-present"),
            reason: None,
        }
    }

    fn fail(path: PathBuf, reason: String) -> Self {
        Self {
            ok: false,
            path,
            skipped: None,
            reason: Some(reason),
        }
    }
}

/// Merge-write an api_key for `provider` into Pi's auth.json, preserving
/// every other entry. Atomic (unique tmpfile at 0600 + rename). Never throws:
/// failures come back in the result so the wizard can fall back to the
/// env-injected catalog refresh.
pub fn write_pi_api_key(
    provider: &str,
    api_key: &str,
    target: Option<&PiAuthTarget>,
) -> PiAuthWriteResult {
    let path = auth_path_for(target);
    let _guard = lock();
    let existing = match read_existing(&path) {
        Ok(v) => v,
        Err(e) => return PiAuthWriteResult::fail(path, e.to_string()),
    };
    match merge_pi_api_key(existing.as_deref(), provider, api_key) {
        PiAuthMerge::Refuse(reason) => PiAuthWriteResult::fail(path, reason),
        PiAuthMerge::SkipOauth => PiAuthWriteResult::skipped_oauth(path),
        PiAuthMerge::Write(store) => match write_atomic_0600(&path, &render_store(&store)) {
            Ok(()) => PiAuthWriteResult::ok(path),
            Err(e) => PiAuthWriteResult::fail(path, e.to_string()),
        },
    }
}

/// Result of [`remove_pi_api_key`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiAuthRemoveResult {
    pub ok: bool,
    pub path: PathBuf,
    pub removed: bool,
    pub skipped: Option<&'static str>,
    pub reason: Option<String>,
}

impl PiAuthRemoveResult {
    fn ok(path: PathBuf, removed: bool) -> Self {
        Self {
            ok: true,
            path,
            removed,
            skipped: None,
            reason: None,
        }
    }

    fn skipped_oauth(path: PathBuf) -> Self {
        Self {
            ok: true,
            path,
            removed: false,
            skipped: Some("oauth-present"),
            reason: None,
        }
    }

    fn fail(path: PathBuf, reason: String) -> Self {
        Self {
            ok: false,
            path,
            removed: false,
            skipped: None,
            reason: Some(reason),
        }
    }
}

/// Delete a provider's api_key entry from Pi's auth.json — the NATIVE store
/// strip for relayed turns (PR #606 review). HARD-SCOPED: without an explicit
/// `agent_dir` target this refuses outright — the host's `~/.pi` is shared
/// user state and is never deletable by phantombot.
///
/// Guards mirror [`write_pi_api_key`]: an oauth entry for the provider is
/// SKIPPED (never deleted), an unparseable file is refused byte for byte,
/// every other provider's entry is preserved verbatim, and the rewrite is
/// atomic at 0600. Failures come back in the result — the harness turns a
/// failed strip (or a skipped oauth entry, which would outrank the relayed
/// env key) into a fail-closed abort of the relayed turn.
pub fn remove_pi_api_key(provider: &str, target: Option<&PiAuthTarget>) -> PiAuthRemoveResult {
    let path = auth_path_for(target);
    if target.and_then(|t| t.agent_dir.as_ref()).is_none() {
        return PiAuthRemoveResult::fail(
            path,
            "removePiApiKey requires an explicit agentDir target — the host ~/.pi is shared user state and is never deletable by phantombot".into(),
        );
    }
    let _guard = lock();
    let existing = match read_existing(&path) {
        Ok(Some(v)) => v,
        Ok(None) => return PiAuthRemoveResult::ok(path, false),
        Err(e) => return PiAuthRemoveResult::fail(path, e.to_string()),
    };
    let parsed: Value = match serde_json::from_str(&existing) {
        Ok(v) => v,
        Err(_) => {
            return PiAuthRemoveResult::fail(
                path,
                "existing auth.json is not valid JSON — refusing to rewrite it".into(),
            )
        }
    };
    let Value::Object(mut store) = parsed else {
        return PiAuthRemoveResult::fail(
            path,
            "existing auth.json is not a JSON object — refusing to rewrite it".into(),
        );
    };
    let Some(current) = store.get(provider) else {
        return PiAuthRemoveResult::ok(path, false);
    };
    if current.get("type").and_then(Value::as_str) == Some("oauth") {
        return PiAuthRemoveResult::skipped_oauth(path);
    }
    store.remove(provider);
    // Issue #609: the strip must also invalidate the legacy-absorb sentinel.
    // ORDERING MATTERS (PR #610 review): the marker is deleted BEFORE the
    // stripped store is committed. A crash after marker removal leaves the
    // OLD store untouched and the next tier-2 ensure re-absorbs; committing
    // first would leave a thinned/`{}` store behind an intact marker forever.
    let marker = path
        .parent()
        .map(|dir| dir.join(LEGACY_ABSORBED_MARKER))
        .unwrap_or_else(|| PathBuf::from(LEGACY_ABSORBED_MARKER));
    match fs::remove_file(&marker) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return PiAuthRemoveResult::fail(
                path,
                format!(
                    "could not invalidate {} before stripping ({e}) — aborting so the store never sits thinned behind an intact marker",
                    LEGACY_ABSORBED_MARKER
                ),
            )
        }
    }
    match write_atomic_0600(&path, &render_store(&store)) {
        Ok(()) => PiAuthRemoveResult::ok(path, true),
        Err(e) => PiAuthRemoveResult::fail(path, e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn temp_home() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    fn unix_mode(path: &Path) -> Option<u32> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            Some(fs::metadata(path).unwrap().permissions().mode() & 0o777)
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            None
        }
    }

    fn seed(agent_dir: &Path, store: Value) {
        fs::create_dir_all(agent_dir).unwrap();
        let mut text = serde_json::to_string_pretty(&store).unwrap();
        text.push('\n');
        fs::write(agent_dir.join("auth.json"), text).unwrap();
    }

    #[test]
    fn pi_auth_json_path_points_at_home_pi_agent_auth() {
        assert_eq!(
            pi_auth_json_path(Path::new("/h")),
            PathBuf::from("/h/.pi/agent/auth.json")
        );
    }

    #[test]
    fn merge_fresh_install_starts_from_empty() {
        let r = merge_pi_api_key(None, "openrouter", "sk-or-1");
        let PiAuthMerge::Write(store) = r else {
            panic!("expected write");
        };
        assert_eq!(store.len(), 1);
        assert_eq!(store["openrouter"]["type"], "api_key");
        assert_eq!(store["openrouter"]["key"], "sk-or-1");
    }

    #[test]
    fn merge_preserves_other_entries_verbatim() {
        let existing = serde_json::json!({
            "google": { "type": "api_key", "key": "gk" },
            "google-gemini-cli": { "type": "oauth", "access": "a", "refresh": "r", "expires": 123 }
        })
        .to_string();
        let PiAuthMerge::Write(store) = merge_pi_api_key(Some(&existing), "openrouter", "sk-or-1")
        else {
            panic!("expected write");
        };
        assert_eq!(
            store["google"],
            serde_json::json!({"type": "api_key", "key": "gk"})
        );
        assert_eq!(
            store["google-gemini-cli"],
            serde_json::json!({"type": "oauth", "access": "a", "refresh": "r", "expires": 123})
        );
        assert_eq!(store["openrouter"]["key"], "sk-or-1");
    }

    #[test]
    fn merge_replaces_existing_api_key_for_same_provider() {
        let existing =
            serde_json::json!({"openrouter": {"type": "api_key", "key": "old"}}).to_string();
        let PiAuthMerge::Write(store) = merge_pi_api_key(Some(&existing), "openrouter", "new")
        else {
            panic!("expected write");
        };
        assert_eq!(store["openrouter"]["key"], "new");
    }

    #[test]
    fn merge_skips_when_provider_has_oauth_entry() {
        let existing =
            serde_json::json!({"google-gemini-cli": {"type": "oauth", "access": "a", "refresh": "r"}})
                .to_string();
        assert_eq!(
            merge_pi_api_key(Some(&existing), "google-gemini-cli", "gk"),
            PiAuthMerge::SkipOauth
        );
    }

    #[test]
    fn merge_refuses_unparseable_json() {
        let r = merge_pi_api_key(Some("{not json"), "openrouter", "sk-or-1");
        assert!(matches!(r, PiAuthMerge::Refuse(m) if m.contains("refusing to clobber")));
    }

    #[test]
    fn merge_refuses_non_object_top_level() {
        for text in ["\"str\"", "[1,2]", "42", "null"] {
            let r = merge_pi_api_key(Some(text), "openrouter", "k");
            assert!(matches!(r, PiAuthMerge::Refuse(_)), "text={text}");
        }
    }

    #[test]
    fn write_creates_auth_json_with_parents_at_mode_600() {
        let home = temp_home();
        let target = PiAuthTarget::home(home.path());
        let r = write_pi_api_key("openrouter", "sk-or-1", Some(&target));
        assert!(r.ok, "{r:?}");
        let path = pi_auth_json_path(home.path());
        let store: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            store,
            serde_json::json!({"openrouter": {"type": "api_key", "key": "sk-or-1"}})
        );
        if let Some(mode) = unix_mode(&path) {
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn write_merges_into_existing_store_without_touching_others() {
        let home = temp_home();
        let target = PiAuthTarget::home(home.path());
        assert!(write_pi_api_key("google", "gk", Some(&target)).ok);
        assert!(write_pi_api_key("openrouter", "sk-or-1", Some(&target)).ok);
        let store: Value =
            serde_json::from_str(&fs::read_to_string(pi_auth_json_path(home.path())).unwrap())
                .unwrap();
        assert_eq!(
            store,
            serde_json::json!({
                "google": {"type": "api_key", "key": "gk"},
                "openrouter": {"type": "api_key", "key": "sk-or-1"}
            })
        );
    }

    #[test]
    fn write_leaves_oauth_entry_untouched() {
        let home = temp_home();
        let agent = home.path().join(".pi").join("agent");
        fs::create_dir_all(&agent).unwrap();
        let path = pi_auth_json_path(home.path());
        let before = serde_json::json!({
            "google-gemini-cli": {"type": "oauth", "access": "a", "refresh": "r"}
        })
        .to_string();
        fs::write(&path, &before).unwrap();
        let target = PiAuthTarget::home(home.path());
        let r = write_pi_api_key("google-gemini-cli", "gk", Some(&target));
        assert!(r.ok);
        assert_eq!(r.skipped, Some("oauth-present"));
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
    }

    #[test]
    fn concurrent_writers_for_different_providers_all_land() {
        let home = temp_home();
        let target = Arc::new(PiAuthTarget::home(home.path()));
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let target = Arc::clone(&target);
                std::thread::spawn(move || {
                    let p = format!("provider-{i}");
                    let r = write_pi_api_key(&p, &format!("key-{p}"), Some(&target));
                    (p, r.ok)
                })
            })
            .collect();
        let mut providers = Vec::new();
        for h in handles {
            let (p, ok) = h.join().unwrap();
            assert!(ok, "{p} failed");
            providers.push(p);
        }
        let store: Value =
            serde_json::from_str(&fs::read_to_string(pi_auth_json_path(home.path())).unwrap())
                .unwrap();
        for p in providers {
            assert_eq!(
                store[&p],
                serde_json::json!({"type": "api_key", "key": format!("key-{p}")})
            );
        }
    }

    #[test]
    fn concurrent_writers_leave_no_stray_tempfiles() {
        let home = temp_home();
        let target = Arc::new(PiAuthTarget::home(home.path()));
        let handles: Vec<_> = [("a", "ka"), ("b", "kb")]
            .into_iter()
            .map(|(p, k)| {
                let target = Arc::clone(&target);
                std::thread::spawn(move || {
                    assert!(write_pi_api_key(p, k, Some(&target)).ok);
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let dir = home.path().join(".pi").join("agent");
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn write_unparseable_existing_file_reports_failure_and_does_not_clobber() {
        let home = temp_home();
        let agent = home.path().join(".pi").join("agent");
        fs::create_dir_all(&agent).unwrap();
        let path = pi_auth_json_path(home.path());
        fs::write(&path, "{not json").unwrap();
        let target = PiAuthTarget::home(home.path());
        let r = write_pi_api_key("openrouter", "sk-or-1", Some(&target));
        assert!(!r.ok);
        assert!(r.reason.unwrap_or_default().contains("refusing to clobber"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "{not json");
    }

    #[test]
    fn restore_restores_pre_existing_store_byte_for_byte() {
        let home = temp_home();
        let agent = home.path().join(".pi").join("agent");
        fs::create_dir_all(&agent).unwrap();
        let path = pi_auth_json_path(home.path());
        let before = "{\n  \"anthropic\": {\n    \"type\": \"oauth\",\n    \"refresh\": \"keep-me\"\n  },\n  \"openrouter\": {\n    \"type\": \"api_key\",\n    \"key\": \"sk-old\"\n  }\n}\n";
        fs::write(&path, before).unwrap();
        let target = PiAuthTarget::home(home.path());
        let snap = snapshot_pi_auth(Some(&target)).unwrap();
        assert!(write_pi_api_key("openrouter", "sk-new", Some(&target)).ok);
        let after: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(after["openrouter"]["key"], "sk-new");
        let r = restore_pi_auth(snap.as_deref(), Some(&target));
        assert!(r.ok, "{r:?}");
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
    }

    #[test]
    fn restore_removes_file_when_there_was_none() {
        let home = temp_home();
        let path = pi_auth_json_path(home.path());
        let target = PiAuthTarget::home(home.path());
        let snap = snapshot_pi_auth(Some(&target)).unwrap();
        assert!(snap.is_none());
        assert!(write_pi_api_key("openrouter", "sk-new", Some(&target)).ok);
        assert!(path.exists());
        assert!(restore_pi_auth(snap.as_deref(), Some(&target)).ok);
        assert!(!path.exists());
    }

    #[test]
    fn restore_lands_at_mode_0600() {
        let home = temp_home();
        let path = pi_auth_json_path(home.path());
        let target = PiAuthTarget::home(home.path());
        assert!(write_pi_api_key("openrouter", "sk-one", Some(&target)).ok);
        let snap = snapshot_pi_auth(Some(&target)).unwrap();
        assert!(write_pi_api_key("openrouter", "sk-two", Some(&target)).ok);
        assert!(restore_pi_auth(snap.as_deref(), Some(&target)).ok);
        if let Some(mode) = unix_mode(&path) {
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn restore_leaves_no_tempfile_behind() {
        let home = temp_home();
        let target = PiAuthTarget::home(home.path());
        assert!(write_pi_api_key("openrouter", "sk-one", Some(&target)).ok);
        let snap = snapshot_pi_auth(Some(&target)).unwrap();
        assert!(restore_pi_auth(snap.as_deref(), Some(&target)).ok);
        let entries: Vec<String> = fs::read_dir(home.path().join(".pi").join("agent"))
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["auth.json".to_string()]);
    }

    #[test]
    fn remove_deletes_only_the_providers_api_key_entry() {
        let home = temp_home();
        let agent = home.path().join("agent");
        seed(
            &agent,
            serde_json::json!({
                "openrouter": {"type": "api_key", "key": "sk-or"},
                "anthropic": {"type": "oauth", "access": "a", "refresh": "r"},
                "google": {"type": "api_key", "key": "gk"}
            }),
        );
        let target = PiAuthTarget::agent_dir(&agent);
        let r = remove_pi_api_key("openrouter", Some(&target));
        assert!(r.ok && r.removed, "{r:?}");
        let after: Value =
            serde_json::from_str(&fs::read_to_string(agent.join("auth.json")).unwrap()).unwrap();
        assert!(after.get("openrouter").is_none());
        assert_eq!(
            after["google"],
            serde_json::json!({"type": "api_key", "key": "gk"})
        );
        assert_eq!(
            after["anthropic"],
            serde_json::json!({"type": "oauth", "access": "a", "refresh": "r"})
        );
    }

    #[test]
    fn remove_skips_an_oauth_entry_for_the_provider() {
        let home = temp_home();
        let agent = home.path().join("agent");
        seed(
            &agent,
            serde_json::json!({"openrouter": {"type": "oauth", "access": "a"}}),
        );
        let target = PiAuthTarget::agent_dir(&agent);
        let r = remove_pi_api_key("openrouter", Some(&target));
        assert!(r.ok && !r.removed);
        assert_eq!(r.skipped, Some("oauth-present"));
        let after: Value =
            serde_json::from_str(&fs::read_to_string(agent.join("auth.json")).unwrap()).unwrap();
        assert_eq!(
            after["openrouter"],
            serde_json::json!({"type": "oauth", "access": "a"})
        );
    }

    #[test]
    fn remove_absent_entry_or_absent_file_succeeds_with_nothing_to_do() {
        let home = temp_home();
        let agent = home.path().join("agent");
        seed(
            &agent,
            serde_json::json!({"google": {"type": "api_key", "key": "gk"}}),
        );
        let target = PiAuthTarget::agent_dir(&agent);
        let r = remove_pi_api_key("openrouter", Some(&target));
        assert!(r.ok && !r.removed);
        let missing = PiAuthTarget::agent_dir(home.path().join("nope"));
        let r = remove_pi_api_key("openrouter", Some(&missing));
        assert!(r.ok && !r.removed);
    }

    #[test]
    fn remove_refuses_unparseable_file_byte_for_byte() {
        let home = temp_home();
        let agent = home.path().join("agent");
        fs::create_dir_all(&agent).unwrap();
        fs::write(agent.join("auth.json"), "{not json").unwrap();
        let target = PiAuthTarget::agent_dir(&agent);
        let r = remove_pi_api_key("openrouter", Some(&target));
        assert!(!r.ok);
        assert_eq!(
            fs::read_to_string(agent.join("auth.json")).unwrap(),
            "{not json"
        );
    }

    #[test]
    fn remove_refuses_a_target_without_an_agent_dir() {
        let home = temp_home();
        let target = PiAuthTarget::home(home.path());
        let r = remove_pi_api_key("openrouter", Some(&target));
        assert!(!r.ok);
        assert!(!pi_auth_json_path(home.path()).exists());
        let r = remove_pi_api_key("openrouter", None);
        assert!(!r.ok);
    }

    #[test]
    fn remove_lands_atomically_at_mode_0600_with_no_tempfile_behind() {
        let home = temp_home();
        let agent = home.path().join("agent");
        seed(
            &agent,
            serde_json::json!({"openrouter": {"type": "api_key", "key": "sk"}}),
        );
        let target = PiAuthTarget::agent_dir(&agent);
        let r = remove_pi_api_key("openrouter", Some(&target));
        assert!(r.ok && r.removed);
        let path = agent.join("auth.json");
        if let Some(mode) = unix_mode(&path) {
            assert_eq!(mode, 0o600);
        }
        let entries: Vec<String> = fs::read_dir(&agent)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["auth.json".to_string()]);
    }

    #[test]
    fn strip_deletes_the_sentinel_so_the_thinned_store_stays_re_absorbable() {
        let home = temp_home();
        let agent = home.path().join("agent");
        seed(
            &agent,
            serde_json::json!({"openrouter": {"type": "api_key", "key": "sk"}}),
        );
        fs::write(agent.join(LEGACY_ABSORBED_MARKER), "").unwrap();
        let target = PiAuthTarget::agent_dir(&agent);
        let r = remove_pi_api_key("openrouter", Some(&target));
        assert!(r.ok && r.removed, "{r:?}");
        assert!(!agent.join(LEGACY_ABSORBED_MARKER).exists());
    }

    #[test]
    fn unremovable_sentinel_aborts_the_strip_before_the_store_is_rewritten() {
        let home = temp_home();
        let agent = home.path().join("agent");
        let before = serde_json::json!({"openrouter": {"type": "api_key", "key": "sk"}});
        seed(&agent, before.clone());
        // A marker that cannot be unlinked (a directory) must fail the strip
        // with the store LEFT INTACT — never a stripped store behind an
        // intact marker reporting success (#609).
        fs::create_dir_all(agent.join(LEGACY_ABSORBED_MARKER)).unwrap();
        let target = PiAuthTarget::agent_dir(&agent);
        let r = remove_pi_api_key("openrouter", Some(&target));
        assert!(!r.ok);
        assert!(r
            .reason
            .unwrap_or_default()
            .contains(LEGACY_ABSORBED_MARKER));
        let after: Value =
            serde_json::from_str(&fs::read_to_string(agent.join("auth.json")).unwrap()).unwrap();
        assert_eq!(after, before);
    }
}
