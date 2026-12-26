//! Filesystem isolation for the NATIVE (embedded) pi engine
//! (`src/lib/nativeAgentDir.ts`).
//!
//! The embedded engine must NEVER touch the user's own `~/.pi` — not to read
//! keys, not to write auth, not to stamp extensions. One environment variable
//! does the isolation: pi resolves everything user-owned through
//! `PI_CODING_AGENT_DIR`, which native mode points at a phantombot-owned dir.
//! Every native side door (harness child env, `--list-models`, auth-store
//! writes, the managed extension dir) goes through HERE.
//!
//! The agent dir is PER-PERSONA (`personas/<persona>/agent` under the native
//! root): auth.json holds per-persona state. The LEGACY host-level dir
//! (`<root>/agent`) is the migration source a persona's first ensure()
//! absorbs from — auth.json OAUTH-FILTERED (one operator's login must not
//! become every persona's stored fallback), local-config files verbatim —
//! and the agent dir for a bare persona-less NON-relayed hand-run. A
//! persona-less RELAYED turn gets a per-turn EPHEMERAL dir instead (see
//! `seed_ephemeral_agent_config`).
//!
//! Unrouted here: the native pi invoke consumer lands with the embedded-pi
//! module; the helpers are unit-tested against the TypeScript behaviours.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::paths;

/// Pi's own env var for relocating its agent dir (pi config.js ENV_AGENT_DIR).
pub const ENV_PI_AGENT_DIR: &str = "PI_CODING_AGENT_DIR";

/// Sentinel file (written into the persona agent dir) marking the legacy
/// auth.json migration as CONVERGED (issue #609). The relayed-turn strip
/// deletes it whenever it removes a store entry, so a stripped store becomes
/// re-absorbable on the next ensure().
pub const LEGACY_ABSORBED_MARKER: &str = ".legacy-absorbed";

/// Pi LOCAL-CONFIG files a persona dir inherits from the legacy dir so
/// `useLocalConfig` (tier-2) turns keep resolving the same provider/models.
const LEGACY_AGENT_CONFIG_FILES: [&str; 3] = ["settings.json", "models.json", "models-store.json"];

/// Pi's OWN built-in default tool set when `defaultTools` is absent from
/// settings.json (pi 0.85.1 `dist/core/sdk.js`: `defaultActiveToolNames`).
const PI_DEFAULT_TOOLS: [&str; 4] = ["read", "bash", "edit", "write"];

/// The shell tool pi only exposes when `defaultTools` names it explicitly.
const PI_POWERSHELL_TOOL: &str = "powershell";

/// Settings file inside an agent dir that carries `defaultTools`.
const PI_SETTINGS_FILE: &str = "settings.json";

/// The settings.json key pi reads the initial built-in tool selection from.
const PI_DEFAULT_TOOLS_KEY: &str = "defaultTools";

/// The marker text written by [`mark_legacy_auth_absorbed`].
const LEGACY_ABSORBED_TEXT: &str =
    "Written by phantombot (absorbLegacyNativeAgent): the legacy auth.json \
migration has converged. Deleted automatically whenever the \
relayed-turn strip removes a store entry, so the next ensure() \
re-absorbs.\n";

/// Node's `process.platform` spelling, so callers comparing against "win32"
/// behave exactly like the TypeScript.
pub fn current_platform() -> &'static str {
    if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

/// The data home a native spawn will actually resolve: the caller's explicit
/// value, or `xdgDataHome()` (issue #719).
pub fn resolve_native_data_home(data_home: Option<&Path>) -> PathBuf {
    data_home
        .map(Path::to_path_buf)
        .unwrap_or_else(paths::xdg_data_home)
}

/// The phantombot-owned root for the embedded engine's files.
pub fn native_agent_root(data_home: &Path) -> PathBuf {
    data_home.join("pi-native")
}

/// The agent dir the native engine sees as "its" `~/.pi/agent`.
///
/// PER-PERSONA when a persona is given (`personas/<persona>/agent`); without
/// one — a bare `phantombot __native` hand-run — the LEGACY host-level dir.
pub fn native_agent_dir(data_home: &Path, persona: Option<&str>) -> PathBuf {
    match persona.filter(|p| !p.is_empty()) {
        Some(p) => native_agent_root(data_home)
            .join("personas")
            .join(p)
            .join("agent"),
        None => native_agent_root(data_home).join("agent"),
    }
}

/// What [`absorb_legacy_native_agent`] inherited from the legacy dir.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LegacyAbsorbResult {
    /// True when a (filtered) auth.json was written into the persona store.
    pub auth: bool,
    /// Local-config files copied verbatim (subset of [`LEGACY_AGENT_CONFIG_FILES`]).
    pub config_files: Vec<String>,
}

/// Options for ensure()/absorb()/nativeAgentEnv().
#[derive(Debug, Clone)]
pub struct NativeAgentDirOptions {
    /// `false` on a RELAYED turn: skip the legacy auth.json absorb — the
    /// pre-spawn strip would empty the migrated entry this same turn
    /// (round-7). Local-config files are still absorbed; default `true`.
    pub absorb_auth: bool,
    /// Platform override for the win32 shell-tool seed (issue #614).
    pub platform: Option<String>,
}

impl Default for NativeAgentDirOptions {
    fn default() -> Self {
        Self {
            absorb_auth: true,
            platform: None,
        }
    }
}

/// Create `dir` (and parents) at 0700 (umask-masked): the dirs hold
/// credential and model-config files, and a group-writable dir would let
/// another local user unlink/substitute them (round-7, Kai/Robbie).
fn ensure_dir_0700(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(dir)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
    }
}

/// Write a fresh file at 0600 (explicit mode survives a 0002 umask; rename()
/// preserves the staged mode, so the final file is 0600 too — round-6, Kai).
fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(contents)?;
    file.flush()
}

fn staged_name(target: &Path, tag: &str) -> PathBuf {
    let mut s = target.as_os_str().to_os_string();
    s.push(format!(".{tag}-{}.tmp", std::process::id()));
    PathBuf::from(s)
}

fn remove_quietly(path: &Path) {
    let _ = fs::remove_file(path);
}

/// WINDOWS SHELL REACHABILITY (issue #614).
///
/// On win32 phantombot seeds `defaultTools` with pi's own defaults PLUS
/// `powershell`: a box with Git Bash keeps bash, a box without still runs
/// commands. ONLY AN ABSENT KEY IS THE SEED CASE — a present `defaultTools`
/// (whatever its shape) is an explicit selection and is left byte-for-byte
/// alone; unparseable / non-object settings.json is refused, not clobbered.
/// Best-effort, never panics: a failed seed degrades to pi's own defaults.
pub fn ensure_windows_shell_tools(dir: &Path, platform: Option<&str>) -> bool {
    let platform: &str = match platform {
        Some(p) => p,
        None => current_platform(),
    };
    if platform != "win32" {
        return false;
    }
    let target = dir.join(PI_SETTINGS_FILE);
    let mut settings: Map<String, Value> = Map::new();
    if target.exists() {
        let parsed: Value = match fs::read_to_string(&target)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
        {
            Some(v) => v,
            None => return false, // unparseable: refuse, retry next ensure()
        };
        match parsed {
            Value::Object(map) => settings = map,
            _ => return false, // not a settings object: refuse, retry next ensure()
        }
    }
    // PRESENT means the operator (or an earlier seed) owns this key: refuse.
    // `contains_key` so `null`, `[]` and `""` are all recognised as set.
    if settings.contains_key(PI_DEFAULT_TOOLS_KEY) {
        return false;
    }
    let tools: Vec<Value> = PI_DEFAULT_TOOLS
        .iter()
        .chain(std::iter::once(&PI_POWERSHELL_TOOL))
        .map(|t| Value::String((*t).to_string()))
        .collect();
    settings.insert(PI_DEFAULT_TOOLS_KEY.to_string(), Value::Array(tools));
    let staged = staged_name(&target, "tools");
    let body = serde_json::to_string_pretty(&Value::Object(settings))
        .map(|s| format!("{s}\n"))
        .unwrap_or_default();
    let ok = ensure_dir_0700(dir).is_ok()
        && write_private(&staged, body.as_bytes()).is_ok()
        && fs::rename(&staged, &target).is_ok();
    if !ok {
        remove_quietly(&staged);
    }
    ok
}

/// Copy one legacy agent-dir file into a persona's own dir without clobbering
/// an existing target. Staged write + atomic rename, best-effort.
fn absorb_file_into(dir: &Path, data_home: &Path, name: &str) -> bool {
    let legacy = native_agent_dir(data_home, None).join(name);
    let target = dir.join(name);
    if !legacy.exists() || target.exists() {
        return false;
    }
    let staged = staged_name(&target, "absorb");
    let ok = ensure_dir_0700(dir).is_ok()
        && fs::copy(&legacy, &staged).is_ok()
        && fs::rename(&staged, &target).is_ok();
    if !ok {
        remove_quietly(&staged);
    }
    ok
}

/// Read the legacy auth.json under `dataHome`, drop every OAUTH entry, and
/// return the filtered store — or None when there is nothing safe to absorb
/// (no file, or a file phantombot refuses to interpret). An empty result is
/// still a RESULT: writing `{}` converges the absorb.
fn filtered_legacy_auth(data_home: &Path) -> Option<Map<String, Value>> {
    let legacy = native_agent_dir(data_home, None).join("auth.json");
    if !legacy.exists() {
        return None;
    }
    let parsed: Value = serde_json::from_str(&fs::read_to_string(&legacy).ok()?).ok()?;
    let Value::Object(parsed) = parsed else {
        return None; // not an auth store: refuse, retry next ensure()
    };
    let mut filtered = Map::new();
    for (provider, entry) in parsed {
        // Same oauth test as removePiApiKey: a login entry is type "oauth"
        // and belongs to the ONE operator who made it.
        if let Value::Object(obj) = &entry {
            if obj.get("type").and_then(Value::as_str) == Some("oauth") {
                continue;
            }
        }
        filtered.insert(provider, entry);
    }
    Some(filtered)
}

/// Best-effort write of the legacy-absorb sentinel (issue #609).
fn mark_legacy_auth_absorbed(dir: &Path) {
    let _ = write_private(
        &dir.join(LEGACY_ABSORBED_MARKER),
        LEGACY_ABSORBED_TEXT.as_bytes(),
    );
}

/// Merge the (filtered) legacy providers a persona store is MISSING into a
/// copy of that store — the restore path for a store the relayed-turn strip
/// has emptied or thinned (issue #609). Never overwrites an existing entry.
/// None when the target is unparseable or not a JSON object.
fn merge_missing_legacy_providers(
    target_path: &Path,
    filtered: &Map<String, Value>,
) -> Option<(Map<String, Value>, usize)> {
    let parsed: Value = serde_json::from_str(&fs::read_to_string(target_path).ok()?).ok()?;
    let Value::Object(mut store) = parsed else {
        return None;
    };
    let mut added = 0usize;
    for (provider, entry) in filtered {
        if !store.contains_key(provider) {
            store.insert(provider.clone(), entry.clone());
            added += 1;
        }
    }
    Some((store, added))
}

/// One-time absorb of the LEGACY host-level agent dir into a persona's own
/// scope (see the module header). Best-effort, never panics.
pub fn absorb_legacy_native_agent(
    data_home: &Path,
    persona: &str,
    opts: Option<&NativeAgentDirOptions>,
) -> LegacyAbsorbResult {
    let dir = native_agent_dir(data_home, Some(persona));
    let mut config_files = Vec::new();
    for name in LEGACY_AGENT_CONFIG_FILES {
        if absorb_file_into(&dir, data_home, name) {
            config_files.push(name.to_string());
        }
    }
    let mut auth = false;
    let target = dir.join("auth.json");
    let absorb_auth = opts.is_none_or(|o| o.absorb_auth);
    if absorb_auth && !dir.join(LEGACY_ABSORBED_MARKER).exists() {
        if let Some(filtered) = filtered_legacy_auth(data_home) {
            let write_store = |store: &Map<String, Value>| -> bool {
                let staged = staged_name(&target, "absorb");
                let body = serde_json::to_string_pretty(&Value::Object(store.clone()))
                    .map(|s| format!("{s}\n"))
                    .unwrap_or_default();
                let ok = ensure_dir_0700(&dir).is_ok()
                    && write_private(&staged, body.as_bytes()).is_ok()
                    && fs::rename(&staged, &target).is_ok();
                if !ok {
                    remove_quietly(&staged);
                }
                ok
            };
            // Converged = the migration decision is final for this legacy
            // store: the store was written, or the persona's existing store
            // already covers every legacy provider.
            let mut converged = false;
            if !target.exists() {
                auth = write_store(&filtered);
                converged = auth;
            } else if let Some((store, added)) = merge_missing_legacy_providers(&target, &filtered)
            {
                if added > 0 {
                    auth = write_store(&store);
                    converged = auth;
                } else {
                    converged = true; // persona store already covers the legacy set
                }
            }
            if converged {
                mark_legacy_auth_absorbed(&dir);
            }
        }
    }
    LegacyAbsorbResult { auth, config_files }
}

/// Create the agent dir if missing and return it. Persona-scoped callers also
/// absorb the legacy agent dir; pass `absorb_auth: false` on a RELAYED turn.
pub fn ensure_native_agent_dir(
    data_home: &Path,
    persona: Option<&str>,
    opts: Option<&NativeAgentDirOptions>,
) -> PathBuf {
    let dir = native_agent_dir(data_home, persona);
    let _ = ensure_dir_0700(&dir);
    if let Some(p) = persona.filter(|p| !p.is_empty()) {
        absorb_legacy_native_agent(data_home, p, opts);
    }
    // AFTER the absorb (issue #614): the absorb may have just inherited the
    // legacy settings.json, and the win32 seed must see that file's real
    // `defaultTools`.
    ensure_windows_shell_tools(&dir, opts.and_then(|o| o.platform.as_deref()));
    dir
}

/// Copy the LEGACY local-config files (settings.json / models.json /
/// models-store.json) into a fresh per-turn EPHEMERAL agent dir, best-effort,
/// never clobbering what is already there. Never copies auth.json.
pub fn seed_ephemeral_agent_config(dir: &Path, data_home: &Path, platform: Option<&str>) {
    for name in LEGACY_AGENT_CONFIG_FILES {
        let legacy = native_agent_dir(data_home, None).join(name);
        let target = dir.join(name);
        if !legacy.exists() || target.exists() {
            continue;
        }
        let _ = fs::copy(&legacy, &target);
    }
    ensure_windows_shell_tools(dir, platform);
}

/// Child-env fragment isolating the embedded engine. ALWAYS fresh values.
pub fn native_agent_env(
    data_home: &Path,
    persona: Option<&str>,
    opts: Option<&NativeAgentDirOptions>,
) -> BTreeMap<String, String> {
    let dir = ensure_native_agent_dir(data_home, persona, opts);
    let mut env = BTreeMap::new();
    env.insert(
        ENV_PI_AGENT_DIR.to_string(),
        dir.to_string_lossy().into_owned(),
    );
    env
}

/// auth.json INSIDE the (persona-scoped when given) agent dir.
pub fn native_auth_path(data_home: &Path, persona: Option<&str>) -> PathBuf {
    native_agent_dir(data_home, persona).join("auth.json")
}

/// Managed extension dir. Deliberately HOST-level even for persona dirs: the
/// extension is stamped once and handed to isolated children explicitly via
/// pi's `--extension` flag.
pub fn native_extensions_dir(data_home: &Path) -> PathBuf {
    native_agent_dir(data_home, None).join("extensions")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn workspace() -> TempDir {
        TempDir::new().expect("tempdir")
    }

    fn write(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
    }

    fn read_json(path: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    // ── persona scoping ────────────────────────────────────────────────────

    #[test]
    fn persona_dir_is_personas_persona_agent_and_bare_is_legacy() {
        let home = workspace();
        let home = home.path();
        assert_eq!(
            native_agent_dir(home, Some("omar")),
            home.join("pi-native")
                .join("personas")
                .join("omar")
                .join("agent")
        );
        assert_eq!(
            native_agent_dir(home, None),
            home.join("pi-native").join("agent")
        );
        assert_eq!(
            native_auth_path(home, Some("omar")),
            home.join("pi-native")
                .join("personas")
                .join("omar")
                .join("agent")
                .join("auth.json")
        );
        assert_eq!(
            native_extensions_dir(home),
            home.join("pi-native").join("agent").join("extensions")
        );
        // An empty persona is falsy in TS: the legacy dir.
        assert_eq!(
            native_agent_dir(home, Some("")),
            native_agent_dir(home, None)
        );
    }

    #[test]
    fn native_agent_env_points_env_var_at_persona_dir_and_creates_it() {
        let home = workspace();
        let env = native_agent_env(home.path(), Some("omar"), None);
        let expected = home
            .path()
            .join("pi-native")
            .join("personas")
            .join("omar")
            .join("agent");
        assert_eq!(
            env.get(ENV_PI_AGENT_DIR),
            Some(&expected.to_string_lossy().into_owned())
        );
        assert!(expected.exists());
    }

    #[test]
    fn resolve_native_data_home_falls_back_to_xdg() {
        let home = workspace();
        assert_eq!(
            resolve_native_data_home(Some(home.path())),
            home.path().to_path_buf()
        );
        assert_eq!(resolve_native_data_home(None), paths::xdg_data_home());
    }

    // ── absorb ─────────────────────────────────────────────────────────────

    #[test]
    fn absorb_without_legacy_dir_is_a_noop() {
        let home = workspace();
        fs::create_dir_all(native_agent_dir(home.path(), Some("omar"))).unwrap();
        assert_eq!(
            absorb_legacy_native_agent(home.path(), "omar", None),
            LegacyAbsorbResult::default()
        );
        assert!(!native_auth_path(home.path(), Some("omar")).exists());
    }

    #[test]
    fn absorb_filters_oauth_entries_and_leaves_the_legacy_file_untouched() {
        let home = workspace();
        let legacy = native_agent_dir(home.path(), None);
        fs::create_dir_all(&legacy).unwrap();
        write(
            &legacy.join("auth.json"),
            &(serde_json::to_string_pretty(&serde_json::json!({
                "openrouter": { "type": "api_key", "key": "sk-legacy" },
                "anthropic": { "type": "oauth", "access": "legacy-oauth" }
            }))
            .unwrap()
                + "\n"),
        );
        let res = absorb_legacy_native_agent(home.path(), "omar", None);
        assert!(res.auth);
        assert_eq!(
            read_json(&native_auth_path(home.path(), Some("omar"))),
            serde_json::json!({ "openrouter": { "type": "api_key", "key": "sk-legacy" } })
        );
        // The legacy file survives untouched — the migration source for every
        // other persona.
        assert_eq!(
            read_json(&legacy.join("auth.json")),
            serde_json::json!({
                "openrouter": { "type": "api_key", "key": "sk-legacy" },
                "anthropic": { "type": "oauth", "access": "legacy-oauth" }
            })
        );
    }

    #[test]
    fn absorbed_auth_json_lands_at_0600() {
        let home = workspace();
        let legacy = native_agent_dir(home.path(), None);
        fs::create_dir_all(&legacy).unwrap();
        write(
            &legacy.join("auth.json"),
            &serde_json::to_string(&serde_json::json!({
                "openrouter": { "type": "api_key", "key": "sk-legacy" }
            }))
            .unwrap(),
        );
        assert!(absorb_legacy_native_agent(home.path(), "omar", None).auth);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(native_auth_path(home.path(), Some("omar")))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn oauth_only_legacy_store_converges_to_empty_object() {
        let home = workspace();
        let legacy = native_agent_dir(home.path(), None);
        fs::create_dir_all(&legacy).unwrap();
        write(
            &legacy.join("auth.json"),
            &serde_json::to_string(&serde_json::json!({
                "openrouter": { "type": "oauth", "access": "legacy-oauth" }
            }))
            .unwrap(),
        );
        assert!(absorb_legacy_native_agent(home.path(), "omar", None).auth);
        assert_eq!(
            read_json(&native_auth_path(home.path(), Some("omar"))),
            serde_json::json!({})
        );
        // Converged: a second absorb is a no-op.
        assert_eq!(
            absorb_legacy_native_agent(home.path(), "omar", None),
            LegacyAbsorbResult::default()
        );
    }

    #[test]
    fn unparseable_legacy_auth_is_refused_but_config_files_still_inherit() {
        let home = workspace();
        let legacy = native_agent_dir(home.path(), None);
        fs::create_dir_all(&legacy).unwrap();
        write(&legacy.join("auth.json"), "not json at all\n");
        write(
            &legacy.join("settings.json"),
            "{\"defaultModel\":\"legacy-model\"}\n",
        );
        let res = absorb_legacy_native_agent(home.path(), "omar", None);
        assert!(!res.auth);
        assert_eq!(res.config_files, vec!["settings.json".to_string()]);
        assert!(!native_auth_path(home.path(), Some("omar")).exists());
        assert_eq!(
            fs::read_to_string(native_agent_dir(home.path(), Some("omar")).join("settings.json"))
                .unwrap(),
            "{\"defaultModel\":\"legacy-model\"}\n"
        );
    }

    #[test]
    fn config_files_inherit_verbatim_and_never_clobber() {
        let home = workspace();
        let legacy = native_agent_dir(home.path(), None);
        fs::create_dir_all(&legacy).unwrap();
        for name in ["settings.json", "models.json", "models-store.json"] {
            write(
                &legacy.join(name),
                &format!("{{\"from\":\"legacy-{name}\"}}\n"),
            );
        }
        let own = native_agent_dir(home.path(), Some("omar"));
        fs::create_dir_all(&own).unwrap();
        write(&own.join("settings.json"), "{\"from\":\"own\"}\n");
        let res = absorb_legacy_native_agent(home.path(), "omar", None);
        let mut names = res.config_files.clone();
        names.sort();
        assert_eq!(
            names,
            vec!["models-store.json".to_string(), "models.json".to_string()]
        );
        assert_eq!(
            fs::read_to_string(own.join("settings.json")).unwrap(),
            "{\"from\":\"own\"}\n"
        );
        assert_eq!(
            fs::read_to_string(own.join("models.json")).unwrap(),
            "{\"from\":\"legacy-models.json\"}\n"
        );
        assert_eq!(
            fs::read_to_string(own.join("models-store.json")).unwrap(),
            "{\"from\":\"legacy-models-store.json\"}\n"
        );
    }

    #[test]
    fn absorb_never_clobbers_an_existing_persona_auth_store() {
        let home = workspace();
        let legacy = native_agent_dir(home.path(), None);
        fs::create_dir_all(&legacy).unwrap();
        write(
            &legacy.join("auth.json"),
            &serde_json::to_string(&serde_json::json!({
                "openrouter": { "type": "api_key", "key": "sk-legacy" }
            }))
            .unwrap(),
        );
        let own = native_agent_dir(home.path(), Some("omar"));
        fs::create_dir_all(&own).unwrap();
        let own_auth = serde_json::json!({
            "openrouter": { "type": "oauth", "access": "own-login" }
        });
        write(
            &own.join("auth.json"),
            &serde_json::to_string(&own_auth).unwrap(),
        );
        assert!(!absorb_legacy_native_agent(home.path(), "omar", None).auth);
        assert_eq!(read_json(&own.join("auth.json")), own_auth);
    }

    #[test]
    fn ensure_creates_dir_and_absorbs_in_one_step_and_is_idempotent_behind_marker() {
        let home = workspace();
        let legacy = native_agent_dir(home.path(), None);
        fs::create_dir_all(&legacy).unwrap();
        write(
            &legacy.join("auth.json"),
            &serde_json::to_string(&serde_json::json!({
                "openrouter": { "type": "api_key", "key": "sk-legacy" }
            }))
            .unwrap(),
        );
        let dir = ensure_native_agent_dir(home.path(), Some("lena"), None);
        assert_eq!(
            dir,
            home.path()
                .join("pi-native")
                .join("personas")
                .join("lena")
                .join("agent")
        );
        assert!(dir.join("auth.json").exists());
        // The sentinel — not the file's existence — is the migration marker:
        // a hand-emptied store behind an intact marker is left alone.
        write(&dir.join("auth.json"), "{}\n");
        ensure_native_agent_dir(home.path(), Some("lena"), None);
        assert_eq!(fs::read_to_string(dir.join("auth.json")).unwrap(), "{}\n");
    }

    // ── issue #609: sentinel marker ────────────────────────────────────────

    fn seed_legacy(home: &Path) -> PathBuf {
        let legacy_dir = native_agent_dir(home, None);
        fs::create_dir_all(&legacy_dir).unwrap();
        write(
            &legacy_dir.join("auth.json"),
            &(serde_json::to_string_pretty(&serde_json::json!({
                "openrouter": { "type": "api_key", "key": "sk-legacy-or" },
                "google": { "type": "api_key", "key": "sk-legacy-goog" }
            }))
            .unwrap()
                + "\n"),
        );
        native_agent_dir(home, Some("omar"))
    }

    #[test]
    fn strip_then_reensure_restores_the_legacy_keys() {
        let home = workspace();
        let own = seed_legacy(home.path());
        ensure_native_agent_dir(home.path(), Some("omar"), None);
        assert!(own.join(LEGACY_ABSORBED_MARKER).exists());
        // Simulate the relayed-turn strip emptying the store and deleting
        // the sentinel.
        write(&own.join("auth.json"), "{}\n");
        fs::remove_file(own.join(LEGACY_ABSORBED_MARKER)).unwrap();
        ensure_native_agent_dir(home.path(), Some("omar"), None);
        assert_eq!(
            read_json(&own.join("auth.json")),
            serde_json::json!({
                "openrouter": { "type": "api_key", "key": "sk-legacy-or" },
                "google": { "type": "api_key", "key": "sk-legacy-goog" }
            })
        );
        assert!(own.join(LEGACY_ABSORBED_MARKER).exists());
    }

    #[test]
    fn partial_strip_restores_only_the_stripped_provider() {
        let home = workspace();
        let own = seed_legacy(home.path());
        ensure_native_agent_dir(home.path(), Some("omar"), None);
        write(
            &own.join("auth.json"),
            &serde_json::to_string(&serde_json::json!({
                "google": { "type": "api_key", "key": "sk-legacy-goog" }
            }))
            .unwrap(),
        );
        fs::remove_file(own.join(LEGACY_ABSORBED_MARKER)).unwrap();
        let res = absorb_legacy_native_agent(home.path(), "omar", None);
        assert!(res.auth);
        assert_eq!(
            read_json(&own.join("auth.json")),
            serde_json::json!({
                "openrouter": { "type": "api_key", "key": "sk-legacy-or" },
                "google": { "type": "api_key", "key": "sk-legacy-goog" }
            })
        );
    }

    #[test]
    fn wizard_written_store_merges_missing_legacy_providers_and_keeps_its_own() {
        let home = workspace();
        let own = seed_legacy(home.path());
        fs::create_dir_all(&own).unwrap();
        write(
            &own.join("auth.json"),
            &(serde_json::to_string_pretty(&serde_json::json!({
                "openrouter": { "type": "api_key", "key": "sk-wizard-fresh" }
            }))
            .unwrap()
                + "\n"),
        );
        let res = absorb_legacy_native_agent(home.path(), "omar", None);
        assert!(res.auth);
        assert_eq!(
            read_json(&own.join("auth.json")),
            serde_json::json!({
                "openrouter": { "type": "api_key", "key": "sk-wizard-fresh" },
                "google": { "type": "api_key", "key": "sk-legacy-goog" }
            })
        );
        assert!(own.join(LEGACY_ABSORBED_MARKER).exists());
    }

    #[test]
    fn absorb_auth_false_skips_the_auth_absorb_and_never_writes_the_sentinel() {
        let home = workspace();
        let own = seed_legacy(home.path());
        ensure_native_agent_dir(home.path(), Some("omar"), None);
        write(&own.join("auth.json"), "{}\n");
        fs::remove_file(own.join(LEGACY_ABSORBED_MARKER)).unwrap();

        let opts = NativeAgentDirOptions {
            absorb_auth: false,
            ..Default::default()
        };
        ensure_native_agent_dir(home.path(), Some("omar"), Some(&opts));
        assert_eq!(read_json(&own.join("auth.json")), serde_json::json!({}));
        assert!(!own.join(LEGACY_ABSORBED_MARKER).exists());

        ensure_native_agent_dir(home.path(), Some("omar"), None);
        assert_eq!(
            read_json(&own.join("auth.json")),
            serde_json::json!({
                "openrouter": { "type": "api_key", "key": "sk-legacy-or" },
                "google": { "type": "api_key", "key": "sk-legacy-goog" }
            })
        );
    }

    #[test]
    fn unparseable_persona_store_is_refused_with_no_marker_and_retries() {
        let home = workspace();
        let own = seed_legacy(home.path());
        write(&own.join("auth.json"), "not json at all\n");
        assert!(!absorb_legacy_native_agent(home.path(), "omar", None).auth);
        assert!(!own.join(LEGACY_ABSORBED_MARKER).exists());
        assert_eq!(
            fs::read_to_string(own.join("auth.json")).unwrap(),
            "not json at all\n"
        );
        write(&own.join("auth.json"), "{}\n");
        assert!(absorb_legacy_native_agent(home.path(), "omar", None).auth);
        assert_eq!(
            read_json(&own.join("auth.json")),
            serde_json::json!({
                "openrouter": { "type": "api_key", "key": "sk-legacy-or" },
                "google": { "type": "api_key", "key": "sk-legacy-goog" }
            })
        );
    }

    #[test]
    fn relayed_turn_skips_auth_but_still_inherits_config() {
        let home = workspace();
        let legacy = native_agent_dir(home.path(), None);
        fs::create_dir_all(&legacy).unwrap();
        write(
            &legacy.join("auth.json"),
            &serde_json::to_string(&serde_json::json!({
                "openrouter": { "type": "api_key", "key": "sk-legacy-shared" }
            }))
            .unwrap(),
        );
        write(
            &legacy.join("settings.json"),
            &(serde_json::to_string_pretty(&serde_json::json!({ "defaultModel": "legacy-model" }))
                .unwrap()
                + "\n"),
        );
        let opts = NativeAgentDirOptions {
            absorb_auth: false,
            ..Default::default()
        };
        let dir = ensure_native_agent_dir(home.path(), Some("omar"), Some(&opts));
        assert!(!dir.join("auth.json").exists());
        assert!(fs::read_to_string(dir.join("settings.json"))
            .unwrap()
            .contains("legacy-model"));
        ensure_native_agent_dir(home.path(), Some("omar"), None);
        assert_eq!(
            read_json(&dir.join("auth.json")),
            serde_json::json!({ "openrouter": { "type": "api_key", "key": "sk-legacy-shared" } })
        );
        assert_eq!(
            read_json(&legacy.join("auth.json")),
            serde_json::json!({ "openrouter": { "type": "api_key", "key": "sk-legacy-shared" } })
        );
    }

    #[test]
    fn persona_dir_tree_is_created_at_0700() {
        let home = workspace();
        let dir = ensure_native_agent_dir(home.path(), Some("omar"), None);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for p in [
                home.path().join("pi-native"),
                home.path().join("pi-native").join("personas"),
                home.path().join("pi-native").join("personas").join("omar"),
                dir.clone(),
            ] {
                let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o700, "{}", p.display());
            }
        }
        let _ = dir;
    }

    #[test]
    fn seed_ephemeral_agent_config_copies_config_never_auth_and_never_clobbers() {
        let home = workspace();
        let legacy = native_agent_dir(home.path(), None);
        fs::create_dir_all(&legacy).unwrap();
        write(
            &legacy.join("auth.json"),
            &serde_json::to_string(&serde_json::json!({
                "openrouter": { "type": "api_key", "key": "sk-legacy" }
            }))
            .unwrap(),
        );
        write(&legacy.join("models.json"), "{\"custom\":true}\n");
        let eph = workspace();
        seed_ephemeral_agent_config(eph.path(), home.path(), None);
        assert_eq!(
            read_json(&eph.path().join("models.json")),
            serde_json::json!({ "custom": true })
        );
        assert!(!eph.path().join("auth.json").exists());
        write(&eph.path().join("models.json"), "{\"own\":true}\n");
        seed_ephemeral_agent_config(eph.path(), home.path(), None);
        assert_eq!(
            fs::read_to_string(eph.path().join("models.json")).unwrap(),
            "{\"own\":true}\n"
        );
    }

    // ── issue #614: win32 seeds pi's opt-in powershell tool ────────────────

    #[test]
    fn win32_seeds_pi_defaults_plus_powershell() {
        let home = workspace();
        let dir = ensure_native_agent_dir(
            home.path(),
            Some("omar"),
            Some(&NativeAgentDirOptions {
                platform: Some("win32".into()),
                ..Default::default()
            }),
        );
        let settings = read_json(&dir.join("settings.json"));
        assert_eq!(
            settings["defaultTools"],
            serde_json::json!(["read", "bash", "edit", "write", "powershell"])
        );
    }

    #[test]
    fn non_win32_never_writes_settings_json() {
        let home = workspace();
        let dir = ensure_native_agent_dir(
            home.path(),
            Some("omar"),
            Some(&NativeAgentDirOptions {
                platform: Some("linux".into()),
                ..Default::default()
            }),
        );
        assert!(!dir.join("settings.json").exists());
    }

    #[test]
    fn default_platform_does_not_seed_unless_windows() {
        let home = workspace();
        let dir = ensure_native_agent_dir(home.path(), Some("omar"), None);
        assert_eq!(dir.join("settings.json").exists(), cfg!(windows));
    }

    #[test]
    fn existing_settings_keeps_every_other_key_and_only_adds_default_tools() {
        let home = workspace();
        let dir = native_agent_dir(home.path(), Some("omar"));
        fs::create_dir_all(&dir).unwrap();
        write(
            &dir.join("settings.json"),
            &serde_json::to_string(&serde_json::json!({
                "defaultModel": "gpt-5",
                "theme": "dark"
            }))
            .unwrap(),
        );
        ensure_native_agent_dir(
            home.path(),
            Some("omar"),
            Some(&NativeAgentDirOptions {
                platform: Some("win32".into()),
                ..Default::default()
            }),
        );
        assert_eq!(
            read_json(&dir.join("settings.json")),
            serde_json::json!({
                "defaultModel": "gpt-5",
                "theme": "dark",
                "defaultTools": ["read", "bash", "edit", "write", "powershell"]
            })
        );
    }

    #[test]
    fn present_default_tools_is_left_byte_for_byte_alone() {
        for body in [
            "{\"defaultTools\":[\"ls\",\"read\",\"grep\"]}",
            "{\"defaultTools\":[],\"defaultModel\":\"gpt-5\"}",
            "{\"defaultTools\":[\"read\"]}",
            "{\"defaultTools\":\"read\"}",
            "{\"defaultTools\":null}",
            "{\"defaultTools\":42}",
            "{\"defaultTools\":{}}",
            "{\"defaultTools\":[\"powershell\"]}",
        ] {
            let home = workspace();
            let dir = native_agent_dir(home.path(), Some("omar"));
            fs::create_dir_all(&dir).unwrap();
            write(&dir.join("settings.json"), body);
            assert!(
                !ensure_windows_shell_tools(&dir, Some("win32")),
                "must refuse present key: {body}"
            );
            assert_eq!(fs::read_to_string(dir.join("settings.json")).unwrap(), body);
        }
    }

    #[test]
    fn unparseable_or_non_object_settings_json_is_refused_not_clobbered() {
        for body in ["{ not json", "[]"] {
            let home = workspace();
            let dir = native_agent_dir(home.path(), Some("omar"));
            fs::create_dir_all(&dir).unwrap();
            write(&dir.join("settings.json"), body);
            assert!(!ensure_windows_shell_tools(&dir, Some("win32")));
            assert_eq!(fs::read_to_string(dir.join("settings.json")).unwrap(), body);
        }
    }

    #[test]
    fn seed_is_idempotent_second_ensure_writes_nothing() {
        let home = workspace();
        let opts = NativeAgentDirOptions {
            platform: Some("win32".into()),
            ..Default::default()
        };
        let dir = ensure_native_agent_dir(home.path(), Some("omar"), Some(&opts));
        let seeded = fs::read_to_string(dir.join("settings.json")).unwrap();
        assert!(!ensure_windows_shell_tools(&dir, Some("win32")));
        assert_eq!(
            fs::read_to_string(dir.join("settings.json")).unwrap(),
            seeded
        );
    }

    #[test]
    fn seed_runs_after_absorb_so_a_migrated_default_tools_survives() {
        let home = workspace();
        let legacy = native_agent_dir(home.path(), None);
        fs::create_dir_all(&legacy).unwrap();
        write(
            &legacy.join("settings.json"),
            &serde_json::to_string(&serde_json::json!({
                "defaultTools": ["read", "bash"],
                "defaultModel": "gpt-5"
            }))
            .unwrap(),
        );
        let dir = ensure_native_agent_dir(
            home.path(),
            Some("omar"),
            Some(&NativeAgentDirOptions {
                platform: Some("win32".into()),
                ..Default::default()
            }),
        );
        assert_eq!(
            read_json(&dir.join("settings.json")),
            serde_json::json!({ "defaultTools": ["read", "bash"], "defaultModel": "gpt-5" })
        );
    }

    #[test]
    fn seeded_settings_json_lands_at_0600() {
        let home = workspace();
        let dir = ensure_native_agent_dir(
            home.path(),
            Some("omar"),
            Some(&NativeAgentDirOptions {
                platform: Some("win32".into()),
                ..Default::default()
            }),
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.join("settings.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = dir;
    }

    #[test]
    fn ephemeral_dir_gets_the_win32_seed_too() {
        let home = workspace();
        let eph = workspace();
        seed_ephemeral_agent_config(eph.path(), home.path(), Some("win32"));
        let settings = read_json(&eph.path().join("settings.json"));
        assert_eq!(
            settings["defaultTools"],
            serde_json::json!(["read", "bash", "edit", "write", "powershell"])
        );
    }

    #[test]
    fn windows_platform_spelling_is_win32() {
        if cfg!(windows) {
            assert_eq!(current_platform(), "win32");
        } else {
            assert_ne!(current_platform(), "win32");
        }
    }
}
