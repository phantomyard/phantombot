//! Harness binary detection and PATH search (src/lib/harnessAvailability.ts).
//!
//! The SINGLE detector: the wizard (`phantombot harness`), `doctor`, `run`,
//! `ask`, `nightly` and `tick` resolve every configured harness through these
//! helpers, so they can never disagree on the same box (#450). One resolver
//! applies every fallback phantombot knows about:
//!
//!   - `resolve_harness_binary` — an absolute bin tries platform executable
//!     extensions; a bare name is swept across `PATH`, then the broad
//!     `harness_search_path` sweep (home package-manager bins, nvm/fnm,
//!     Homebrew on macOS, `%APPDATA%\npm` on Windows).
//!   - `resolve_harness_availability` — a stale absolute bin whose file is
//!     gone falls back to the bare default name (#150), and the `stateKey`
//!     decides where a resolved path may be persisted.
//!   - `apply_resolved_harness_bins` — copy-on-write rewrites of the config's
//!     bins, so oneshots spawn the same absolute paths the daemon does (#181
//!     §1).
//!
//! `resolve_harness_bins_for_config` also records the resolved folders for the
//! harness children's PATH; saving the paths in `state.json` is the caller's.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use crate::config::harness_bin_path::{current_platform, PLATFORM_DARWIN, PLATFORM_WIN32};
use crate::config::{CodexHarness, Config};
use crate::turn::chain::{pi_engine_for, PiEngine};

/// Where a resolved binary was found (`source`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessSource {
    Path,
    Configured,
    Search,
}

impl HarnessSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            HarnessSource::Path => "path",
            HarnessSource::Configured => "configured",
            HarnessSource::Search => "search",
        }
    }
}

/// The `state.json harness_bins` key an availability persists under.
///
/// Mirrors the TS shape where `stateKey === undefined` means "the id itself",
/// `null` means "never persist" (the embedded `native` engine is this binary
/// and must not be pinned across updates), and a string names the key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StateKey {
    /// `stateKey === undefined` — persist under the harness id.
    Id,
    /// `stateKey === null` — never persist.
    Never,
    /// `stateKey === <key>`.
    Key(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessAvailability {
    pub id: String,
    pub bin: String,
    pub resolved: Option<String>,
    pub source: Option<HarnessSource>,
    pub state_key: StateKey,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedHarnessBinary {
    pub path: Option<String>,
    pub source: Option<HarnessSource>,
}

fn path_delimiter() -> char {
    if current_platform() == PLATFORM_WIN32 {
        ';'
    } else {
        ':'
    }
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// `harnessBin(config, id)` — the configured bin for a chain id.
pub fn harness_bin(config: &Config, id: &str) -> Option<String> {
    harness_bin_with_exec(
        config,
        id,
        &std::env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
    )
}

/// As [`harness_bin`], with the embedded engine's own executable injected
/// (TS reads `process.execPath`).
pub fn harness_bin_with_exec(config: &Config, id: &str, exec_path: &str) -> Option<String> {
    if id == "claude" {
        return Some(config.harnesses.claude.bin.clone());
    }
    if id == "codex" {
        return Some(
            config
                .harnesses
                .codex
                .as_ref()
                .map(|c| c.bin.clone())
                .unwrap_or_else(|| "codex".to_string()),
        );
    }
    let engine = pi_engine_for(&config.harnesses, id)?;
    match engine {
        // Native runs the pi engine compiled into THIS binary, so its
        // "binary" is always present: detection reports it installed.
        PiEngine::Native => Some(exec_path.to_string()),
        PiEngine::Host => Some(
            config
                .harnesses
                .instances
                .as_ref()
                .and_then(|i| i.get(id))
                .map(|i| i.bin.clone())
                .unwrap_or_else(|| config.harnesses.pi.bin.clone()),
        ),
    }
}

fn default_harness_bin(id: &str) -> Option<&'static str> {
    if id == "claude" {
        return Some("claude");
    }
    if id == "pi-host" || id == "pi" {
        return Some("pi");
    }
    if id == "codex" {
        return Some("codex");
    }
    if id.starts_with("pi-") {
        return Some("pi");
    }
    None
}

/// `expandSystemdPath(path, home)` — `%h` placeholders in a unit's PATH.
pub fn expand_systemd_path(path: &str, home: &str) -> String {
    path.replace("%h", home)
}

/// `executableExtensions(platform, pathext)`.
pub fn executable_extensions(platform: &str, pathext: Option<&str>) -> Vec<String> {
    if platform != PLATFORM_WIN32 {
        return vec![String::new()];
    }
    let raw = pathext.unwrap_or(".COM;.EXE;.BAT;.CMD");
    let mut out = vec![String::new()];
    out.extend(
        raw.split(';')
            .map(str::trim)
            .filter(|e| !e.is_empty())
            .map(str::to_string),
    );
    out
}

fn host_extensions() -> Vec<String> {
    executable_extensions(current_platform(), std::env::var("PATHEXT").ok().as_deref())
}

#[cfg(unix)]
fn has_x_ok(path: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(c.as_ptr(), libc::X_OK) == 0 }
}

#[cfg(not(unix))]
fn has_x_ok(_path: &Path) -> bool {
    true
}

fn executable_file(path: &Path) -> bool {
    let Ok(info) = std::fs::metadata(path) else {
        return false;
    };
    if !info.is_file() {
        return false;
    }
    // The Unix execute bit isn't modeled on Windows: access(X_OK) there can
    // spuriously fail (or pass) and would wrongly reject a real `.cmd`/`.exe`.
    // A regular file with a PATHEXT-recognised extension is runnable; on
    // win32 the is_file() check above is the gate.
    if current_platform() != PLATFORM_WIN32 && !has_x_ok(path) {
        return false;
    }
    true
}

fn resolve_executable(base_path: &str) -> Option<PathBuf> {
    for ext in host_extensions() {
        let candidate = PathBuf::from(format!("{base_path}{ext}"));
        if executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn which_binary_path(bin: &str, path_env: &str) -> Option<PathBuf> {
    let as_path = Path::new(bin);
    if as_path.is_absolute() {
        return resolve_executable(bin);
    }
    for dir in path_env.split(path_delimiter()) {
        if dir.is_empty() {
            continue;
        }
        let joined = Path::new(dir).join(bin);
        if let Some(found) = resolve_executable(&joined.to_string_lossy()) {
            return Some(found);
        }
    }
    None
}

/// `whichBinary(bin, pathEnv)`.
pub fn which_binary(bin: &str, path_env: &str) -> Option<String> {
    which_binary_path(bin, path_env).map(|p| p.to_string_lossy().into_owned())
}

fn existing_child_dirs(parent: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|entry| parent.join(entry.file_name()))
        .collect()
}

/// `harnessSearchPath(home, platform)` — PATH plus every package-manager bin
/// directory phantombot knows about.
pub fn harness_search_path(
    home: &Path,
    platform: &str,
    path_env: &str,
    appdata: Option<&str>,
) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let add = |dir: PathBuf, dirs: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>| {
        if seen.insert(dir.clone()) {
            dirs.push(dir);
        }
    };
    for dir in path_env.split(path_delimiter()) {
        if !dir.is_empty() {
            add(PathBuf::from(dir), &mut dirs, &mut seen);
        }
    }
    let static_dirs = [
        home.join(".local").join("bin"),
        home.join(".npm-global").join("bin"),
        home.join(".npm").join("bin"),
        home.join(".bun").join("bin"),
        home.join(".volta").join("bin"),
        home.join(".pi").join("agent").join("bin"),
        home.join(".local")
            .join("share")
            .join("pi-node")
            .join("bin"),
        home.join(".local")
            .join("share")
            .join("pi-node")
            .join("current")
            .join("bin"),
    ];
    for dir in static_dirs {
        add(dir, &mut dirs, &mut seen);
    }
    if platform == PLATFORM_DARWIN {
        // A macOS app launched from Finder/Dock inherits launchd's PATH
        // (/usr/bin:/bin:/usr/sbin:/sbin), which misses Homebrew.
        add(PathBuf::from("/opt/homebrew/bin"), &mut dirs, &mut seen);
        add(PathBuf::from("/usr/local/bin"), &mut dirs, &mut seen);
    }
    if current_platform() == PLATFORM_WIN32 {
        if let Some(app_data) = appdata {
            if !app_data.is_empty() {
                add(Path::new(app_data).join("npm"), &mut dirs, &mut seen);
            }
        }
    }
    for node_dir in existing_child_dirs(&home.join(".nvm").join("versions").join("node")) {
        add(node_dir.join("bin"), &mut dirs, &mut seen);
    }
    for node_dir in existing_child_dirs(&home.join(".fnm").join("node-versions")) {
        add(
            node_dir.join("installation").join("bin"),
            &mut dirs,
            &mut seen,
        );
    }
    for app_dir in existing_child_dirs(&home.join(".local").join("share")) {
        for child in existing_child_dirs(&app_dir) {
            let name = child.to_string_lossy();
            if name.contains("node-") || name.contains("node-v") {
                add(child.join("bin"), &mut dirs, &mut seen);
            }
        }
    }
    dirs
}

/// The live search path `resolveHarnessBinary` sweeps after `PATH`.
pub fn default_search_path() -> Vec<PathBuf> {
    harness_search_path(
        &home_dir(),
        current_platform(),
        &std::env::var("PATH").unwrap_or_default(),
        std::env::var("APPDATA").ok().as_deref(),
    )
}

/// `resolveHarnessBinary(bin, pathEnv)` against an explicit search-path sweep.
pub fn resolve_harness_binary_with_search(
    bin: &str,
    path_env: &str,
    search: &[PathBuf],
) -> ResolvedHarnessBinary {
    if Path::new(bin).is_absolute() {
        return match resolve_executable(bin) {
            Some(path) => ResolvedHarnessBinary {
                path: Some(path.to_string_lossy().into_owned()),
                source: Some(HarnessSource::Configured),
            },
            None => ResolvedHarnessBinary::default(),
        };
    }
    if let Some(from_path) = which_binary_path(bin, path_env) {
        return ResolvedHarnessBinary {
            path: Some(from_path.to_string_lossy().into_owned()),
            source: Some(HarnessSource::Path),
        };
    }
    for dir in search {
        let candidate = dir.join(bin);
        if let Some(found) = resolve_executable(&candidate.to_string_lossy()) {
            return ResolvedHarnessBinary {
                path: Some(found.to_string_lossy().into_owned()),
                source: Some(HarnessSource::Search),
            };
        }
    }
    ResolvedHarnessBinary::default()
}

/// `resolveHarnessBinary(bin, pathEnv)` — PATH then the live search sweep.
pub fn resolve_harness_binary(bin: &str, path_env: &str) -> ResolvedHarnessBinary {
    resolve_harness_binary_with_search(bin, path_env, &default_search_path())
}

/// `resolveHarnessAvailability(config, id, pathEnv)` against explicit search
/// dirs and embedded-executable path.
pub fn resolve_harness_availability_with(
    config: &Config,
    id: &str,
    path_env: &str,
    search: &[PathBuf],
    exec_path: &str,
) -> Option<HarnessAvailability> {
    let bin = harness_bin_with_exec(config, id, exec_path)?;
    let mut resolved = resolve_harness_binary_with_search(&bin, path_env, search);
    if resolved.path.is_none() && Path::new(&bin).is_absolute() {
        // Stale absolute path (#150): retry with the bare default name.
        if let Some(fallback_bin) = default_harness_bin(id) {
            resolved = resolve_harness_binary_with_search(fallback_bin, path_env, search);
        }
    }
    let engine = pi_engine_for(&config.harnesses, id);
    let state_key = match engine {
        Some(PiEngine::Native) => StateKey::Never,
        Some(PiEngine::Host)
            if !config
                .harnesses
                .instances
                .as_ref()
                .is_some_and(|i| i.contains_key(id)) =>
        {
            StateKey::Key("pi".to_string())
        }
        _ => StateKey::Id,
    };
    Some(HarnessAvailability {
        id: id.to_string(),
        bin,
        resolved: resolved.path,
        source: resolved.source,
        state_key,
    })
}

/// `resolveHarnessAvailability(config, id, pathEnv)`.
pub fn resolve_harness_availability(
    config: &Config,
    id: &str,
    path_env: &str,
) -> Option<HarnessAvailability> {
    let exec_path = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    resolve_harness_availability_with(config, id, path_env, &default_search_path(), &exec_path)
}

fn configured_harness_ids(config: &Config) -> Vec<String> {
    let mut ids: Vec<String> = config.harnesses.chain.clone();
    if let Some(personas) = &config.harnesses.personas {
        for chain in personas.values() {
            ids.extend(chain.iter().cloned());
        }
    }
    ids
}

/// `checkConfiguredHarnesses(config, pathEnv)` with explicit search dirs.
pub fn check_configured_harnesses_with(
    config: &Config,
    path_env: &str,
    search: &[PathBuf],
    exec_path: &str,
) -> Vec<HarnessAvailability> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for id in configured_harness_ids(config) {
        if !seen.insert(id.clone()) {
            continue;
        }
        if let Some(availability) =
            resolve_harness_availability_with(config, &id, path_env, search, exec_path)
        {
            out.push(availability);
        }
    }
    out
}

/// `checkConfiguredHarnesses(config, pathEnv)`.
pub fn check_configured_harnesses(config: &Config, path_env: &str) -> Vec<HarnessAvailability> {
    let exec_path = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    check_configured_harnesses_with(config, path_env, &default_search_path(), &exec_path)
}

/// `missingHarnesses(availability)`.
pub fn missing_harnesses(availability: &[HarnessAvailability]) -> Vec<HarnessAvailability> {
    availability
        .iter()
        .filter(|h| h.resolved.is_none())
        .cloned()
        .collect()
}

/// `resolvedHarnessBins(availability)` — the resolved paths keyed by their
/// `state.json` key (`null` stateKey is never persisted).
pub fn resolved_harness_bins(availability: &[HarnessAvailability]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for h in availability {
        let Some(resolved) = &h.resolved else {
            continue;
        };
        let key = match &h.state_key {
            StateKey::Never => continue,
            StateKey::Id => h.id.clone(),
            StateKey::Key(key) => key.clone(),
        };
        out.insert(key, resolved.clone());
    }
    out
}

/// `applyResolvedHarnessBins(config, availability)` — copy-on-write rewrite
/// of the config bins to the resolved absolute paths.
pub fn apply_resolved_harness_bins(
    config: &Config,
    availability: &[HarnessAvailability],
) -> Config {
    let bins = resolved_harness_bins(availability);
    let mut out = config.clone();
    if let Some(bin) = bins.get("claude") {
        out.harnesses.claude.bin = bin.clone();
    }
    if let Some(bin) = bins.get("pi") {
        out.harnesses.pi.bin = bin.clone();
    }
    if let Some(instances) = out.harnesses.instances.as_mut() {
        for (id, instance) in instances.iter_mut() {
            if let Some(bin) = bins.get(id) {
                instance.bin = bin.clone();
            }
        }
    }
    if let Some(bin) = bins.get("codex") {
        let existing = out.harnesses.codex.take().unwrap_or(CodexHarness {
            bin: "codex".to_string(),
            model: String::new(),
        });
        out.harnesses.codex = Some(CodexHarness {
            bin: bin.clone(),
            ..existing
        });
    }
    out
}

/// The outcome of resolving every configured harness's bin.
pub struct ResolvedHarnessBins {
    pub config: Config,
    pub missing: Vec<HarnessAvailability>,
    /// Resolved absolute paths keyed for `state.json harness_bins`
    /// (the caller persists these with [`crate::state::save_harness_bins`]).
    pub bins: BTreeMap<String, String>,
}

/// `resolveHarnessBinsForConfig` on a supplied availability list (tests, and
/// callers that already checked).
pub fn resolve_harness_bins_from_checks(
    config: &Config,
    checks: &[HarnessAvailability],
) -> ResolvedHarnessBins {
    let bins = resolved_harness_bins(checks);
    let next = if bins.is_empty() {
        config.clone()
    } else {
        apply_resolved_harness_bins(config, checks)
    };
    ResolvedHarnessBins {
        config: next,
        missing: missing_harnesses(checks),
        bins,
    }
}

/// `resolveHarnessBinsForConfig(config)` — resolve every configured harness
/// against the live filesystem, rewrite the bins, and report the missing.
pub fn resolve_harness_bins_for_config(config: &Config, path_env: &str) -> ResolvedHarnessBins {
    let checks = check_configured_harnesses(config, path_env);
    let resolved = resolve_harness_bins_from_checks(config, &checks);
    crate::turn::child_path::record_harness_bin_dirs(resolved.bins.values());
    resolved
}

/// The stderr warning `resolveHarnessBinsForConfig` writes for missing bins.
pub fn missing_warning(missing: &[HarnessAvailability]) -> Option<String> {
    if missing.is_empty() {
        return None;
    }
    let mut out = String::from("warning: configured harness binary not found:\n");
    for h in missing {
        out.push_str(&format!("  {}: '{}'\n", h.id, h.bin));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ClaudeHarness, HarnessInstance, Harnesses, PiHarness};
    use std::collections::BTreeMap;

    fn base_config(chain: &[&str]) -> Config {
        Config {
            default_persona: "omar".into(),
            autostart_personas: None,
            autostart_modes: None,
            persona_layer: None,
            harness_idle_timeout_ms: 0,
            harness_hard_timeout_ms: 0,
            harness_soft_timeout_ms: None,
            harness_nudge_cap: None,
            harness_tool_timeout_ms: None,
            harness_thinking_timeout_ms: None,
            harness_startup_timeout_ms: 0,
            personas_dir: PathBuf::from("/tmp/personas"),
            memory_db_path: PathBuf::from("/tmp/memory.sqlite"),
            config_path: PathBuf::from("/tmp/config.toml"),
            harnesses: Harnesses {
                chain: chain.iter().map(|s| s.to_string()).collect(),
                personas: None,
                own_bins: None,
                instances: None,
                claude: ClaudeHarness {
                    bin: "claude".into(),
                    model: String::new(),
                    fallback_model: String::new(),
                },
                pi: PiHarness {
                    bin: "pi".into(),
                    ..Default::default()
                },
                codex: None,
            },
            channels: serde_json::Value::Null,
            telegram_streaming: None,
            prompt_cache: None,
            tick: None,
            chattiness: None,
            update_channel: None,
            vault_agent_env: None,
            embeddings: serde_json::Value::Null,
            retrieval: None,
            durable_facts: None,
            voice: serde_json::Value::Null,
            jev: None,
            p2p: None,
        }
    }

    fn make_executable(path: &Path) {
        std::fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(path, perms).unwrap();
        }
    }

    #[test]
    fn expand_systemd_path_expands_every_placeholder() {
        assert_eq!(
            expand_systemd_path("%h/.local/bin:/usr/bin", "/home/test"),
            "/home/test/.local/bin:/usr/bin"
        );
        assert_eq!(
            expand_systemd_path("%h/bin:%h/.local/bin", "/home/test"),
            "/home/test/bin:/home/test/.local/bin"
        );
    }

    #[test]
    fn executable_extensions_posix_is_bare_only() {
        assert_eq!(executable_extensions("linux", None), vec![""]);
        assert_eq!(executable_extensions("darwin", None), vec![""]);
    }

    #[test]
    fn executable_extensions_windows_tries_bare_then_pathext() {
        assert_eq!(
            executable_extensions("win32", Some(".COM;.EXE;.BAT;.CMD")),
            vec!["", ".COM", ".EXE", ".BAT", ".CMD"]
        );
        let default = executable_extensions("win32", None);
        assert!(default.contains(&".CMD".to_string()));
        assert!(default.contains(&".EXE".to_string()));
        assert_eq!(
            executable_extensions("win32", Some(" .EXE ; ; .CMD ")),
            vec!["", ".EXE", ".CMD"]
        );
    }

    #[test]
    fn which_binary_resolves_absolute_paths_and_misses() {
        assert_eq!(which_binary("/bin/sh", "").as_deref(), Some("/bin/sh"));
        assert_eq!(which_binary("/tmp/definitely-not-there-12345", ""), None);
    }

    #[test]
    fn which_binary_ignores_executable_directories() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("pi");
        std::fs::create_dir(&bin_dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(which_binary(bin_dir.to_str().unwrap(), ""), None);
        assert_eq!(which_binary("pi", dir.path().to_str().unwrap()), None);
    }

    #[test]
    fn which_binary_resolves_bare_names_from_path_env() {
        let dir = tempfile::tempdir().unwrap();
        let sh = dir.path().join("sh");
        make_executable(&sh);
        assert_eq!(
            which_binary("sh", dir.path().to_str().unwrap()),
            Some(sh.to_string_lossy().into_owned())
        );
    }

    #[test]
    fn harness_bin_resolves_each_harness_kind() {
        let mut config = base_config(&["claude", "codex", "native", "pi-host", "pi-primary"]);
        config.harnesses.claude.bin = "claude-cli".into();
        config.harnesses.pi.bin = "pi-cli".into();
        config.harnesses.instances = Some(BTreeMap::from([(
            "pi-primary".to_string(),
            HarnessInstance {
                kind: "pi-host".into(),
                bin: "pi".into(),
                routing: None,
                max_old_space_mb: None,
            },
        )]));
        assert_eq!(
            harness_bin_with_exec(&config, "claude", "/x/phantombot").as_deref(),
            Some("claude-cli")
        );
        assert_eq!(
            harness_bin_with_exec(&config, "codex", "/x/phantombot").as_deref(),
            Some("codex")
        );
        assert_eq!(
            harness_bin_with_exec(&config, "native", "/x/phantombot").as_deref(),
            Some("/x/phantombot")
        );
        assert_eq!(
            harness_bin_with_exec(&config, "pi-host", "/x/phantombot").as_deref(),
            Some("pi-cli")
        );
        assert_eq!(
            harness_bin_with_exec(&config, "pi-primary", "/x/phantombot").as_deref(),
            Some("pi")
        );
        assert_eq!(harness_bin_with_exec(&config, "wat", "/x/phantombot"), None);
    }

    #[test]
    fn check_configured_harnesses_resolves_available_and_missing() {
        let dir = tempfile::tempdir().unwrap();
        let sh = dir.path().join("sh");
        make_executable(&sh);
        let mut config = base_config(&["claude", "pi"]);
        config.harnesses.claude.bin = "sh".into();
        config.harnesses.pi.bin = "definitely-missing-pi".into();
        let results = check_configured_harnesses_with(
            &config,
            dir.path().to_str().unwrap(),
            &[],
            "/x/phantombot",
        );
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].id, "claude");
        assert_eq!(results[0].bin, "sh");
        assert_eq!(results[0].resolved.as_deref(), Some(sh.to_str().unwrap()));
        assert_eq!(results[0].source, Some(HarnessSource::Path));
        assert_eq!(results[1].id, "pi");
        assert_eq!(results[1].bin, "definitely-missing-pi");
        assert_eq!(results[1].resolved, None);
        // Legacy routing-less pi runs the HOST pi, persisted under `pi`.
        assert_eq!(results[1].state_key, StateKey::Key("pi".into()));
    }

    #[test]
    fn check_configured_harnesses_resolves_named_pi_instances_through_pi_bin() {
        let dir = tempfile::tempdir().unwrap();
        let pi = dir.path().join("pi");
        make_executable(&pi);
        let mut config = base_config(&["pi-primary", "pi-fallback"]);
        config.harnesses.pi.bin = "pi".into();
        config.harnesses.instances = Some(BTreeMap::from([
            (
                "pi-primary".to_string(),
                HarnessInstance {
                    kind: "pi-host".into(),
                    bin: "pi".into(),
                    routing: None,
                    max_old_space_mb: None,
                },
            ),
            (
                "pi-fallback".to_string(),
                HarnessInstance {
                    kind: "pi-host".into(),
                    bin: "pi".into(),
                    routing: None,
                    max_old_space_mb: None,
                },
            ),
        ]));
        let results = check_configured_harnesses_with(
            &config,
            dir.path().to_str().unwrap(),
            &[],
            "/x/phantombot",
        );
        let got: Vec<(&str, Option<&str>)> = results
            .iter()
            .map(|r| (r.id.as_str(), r.resolved.as_deref()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("pi-primary", Some(pi.to_str().unwrap())),
                ("pi-fallback", Some(pi.to_str().unwrap())),
            ]
        );
    }

    #[test]
    fn check_configured_harnesses_checks_persona_override_harnesses() {
        let mut config = base_config(&["claude"]);
        config.harnesses.claude.bin = "definitely-missing-claude".into();
        config.harnesses.pi.bin = "pi".into();
        config.harnesses.codex = Some(CodexHarness {
            bin: "definitely-missing-codex".into(),
            model: String::new(),
        });
        config.harnesses.personas = Some(BTreeMap::from([(
            "amanda".to_string(),
            vec!["codex".to_string(), "claude".to_string()],
        )]));
        let results = check_configured_harnesses_with(&config, "", &[], "/x/phantombot");
        let ids: Vec<&str> = results.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["claude", "codex"]);
    }

    #[test]
    fn check_configured_harnesses_falls_back_to_discovery_for_stale_absolute_bin() {
        let dir = tempfile::tempdir().unwrap();
        let pi = dir.path().join("pi");
        make_executable(&pi);
        let mut config = base_config(&["pi"]);
        config.harnesses.pi.bin = dir
            .path()
            .join("old")
            .join("pi")
            .to_string_lossy()
            .into_owned();
        let results = check_configured_harnesses_with(
            &config,
            dir.path().to_str().unwrap(),
            &[],
            "/x/phantombot",
        );
        assert_eq!(results.len(), 1);
        let got = &results[0];
        assert_eq!(got.id, "pi");
        assert_eq!(got.bin, config.harnesses.pi.bin);
        assert_eq!(got.state_key, StateKey::Key("pi".into()));
        assert_eq!(got.resolved.as_deref(), Some(pi.to_str().unwrap()));
        assert_eq!(got.source, Some(HarnessSource::Path));
    }

    #[test]
    fn native_is_never_persisted_and_uses_the_embedded_executable() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("phantombot");
        make_executable(&exe);
        let exe_str = exe.to_string_lossy().into_owned();
        let config = base_config(&["native"]);
        let results = check_configured_harnesses_with(&config, "", &[], &exe_str);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].bin, exe_str);
        assert_eq!(results[0].resolved.as_deref(), Some(exe_str.as_str()));
        assert_eq!(results[0].state_key, StateKey::Never);
        assert!(resolved_harness_bins(&results).is_empty());
    }

    #[test]
    fn resolve_harness_bins_rewrites_config_bins_copy_on_write() {
        let base = base_config(&["claude", "pi"]);
        let check = vec![
            HarnessAvailability {
                id: "claude".into(),
                bin: "claude".into(),
                resolved: Some("/abs/claude".into()),
                source: Some(HarnessSource::Path),
                state_key: StateKey::Id,
            },
            HarnessAvailability {
                id: "pi".into(),
                bin: "pi".into(),
                resolved: Some("/abs/pi".into()),
                source: Some(HarnessSource::Search),
                state_key: StateKey::Key("pi".into()),
            },
        ];
        let resolved = resolve_harness_bins_from_checks(&base, &check);
        assert_eq!(resolved.config.harnesses.claude.bin, "/abs/claude");
        assert_eq!(resolved.config.harnesses.pi.bin, "/abs/pi");
        assert!(resolved.missing.is_empty());
        // copy-on-write — the input config is never mutated
        assert_eq!(base.harnesses.pi.bin, "pi");
        assert_eq!(resolved.bins.get("pi").map(String::as_str), Some("/abs/pi"));
    }

    #[test]
    fn resolve_harness_bins_reports_missing_and_leaves_its_bin_alone() {
        let base = base_config(&["claude", "pi"]);
        let check = vec![
            HarnessAvailability {
                id: "claude".into(),
                bin: "claude".into(),
                resolved: Some("/abs/claude".into()),
                source: Some(HarnessSource::Path),
                state_key: StateKey::Id,
            },
            HarnessAvailability {
                id: "pi".into(),
                bin: "pi".into(),
                resolved: None,
                source: None,
                state_key: StateKey::Key("pi".into()),
            },
        ];
        let resolved = resolve_harness_bins_from_checks(&base, &check);
        assert_eq!(resolved.config.harnesses.claude.bin, "/abs/claude");
        assert_eq!(resolved.config.harnesses.pi.bin, "pi");
        let missing: Vec<&str> = resolved.missing.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(missing, vec!["pi"]);
        assert_eq!(
            missing_warning(&resolved.missing).as_deref(),
            Some("warning: configured harness binary not found:\n  pi: 'pi'\n")
        );
    }

    #[test]
    fn resolve_harness_bins_walks_the_search_path_when_path_misses() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("bins");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let pi = bin_dir.join("pi");
        make_executable(&pi);
        let mut config = base_config(&["pi"]);
        config.harnesses.pi.bin = "pi".into();
        let resolved = resolve_harness_bins_from_checks(
            &config,
            &[resolve_harness_availability_with(
                &config,
                "pi",
                "",
                std::slice::from_ref(&bin_dir),
                "/x/phantombot",
            )
            .unwrap()],
        );
        assert_eq!(resolved.config.harnesses.pi.bin, pi.to_str().unwrap());
        let result = resolve_harness_availability_with(
            &config,
            "pi",
            "",
            std::slice::from_ref(&bin_dir),
            "/x/phantombot",
        )
        .unwrap();
        assert_eq!(result.source, Some(HarnessSource::Search));
    }

    #[test]
    fn harness_search_path_includes_package_manager_bins_and_dedupes() {
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path();
        std::fs::create_dir_all(home_path.join(".nvm/versions/node/v20/bin")).unwrap();
        std::fs::create_dir_all(home_path.join(".fnm/node-versions/v18/installation/bin")).unwrap();
        std::fs::create_dir_all(home_path.join(".local/share/pi-node/node-v22/bin")).unwrap();
        let path = harness_search_path(home_path, "linux", "/usr/bin:/usr/bin", None);
        let strs: Vec<String> = path
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let count_usr = strs.iter().filter(|s| *s == "/usr/bin").count();
        assert_eq!(count_usr, 1);
        for expected in [
            home_path.join(".local/bin"),
            home_path.join(".bun/bin"),
            home_path.join(".nvm/versions/node/v20/bin"),
            home_path.join(".fnm/node-versions/v18/installation/bin"),
            home_path.join(".local/share/pi-node/node-v22/bin"),
        ] {
            assert!(
                strs.contains(&expected.to_string_lossy().into_owned()),
                "missing {}",
                expected.display()
            );
        }
        let darwin = harness_search_path(home_path, "darwin", "", None);
        let darwin_strs: Vec<String> = darwin
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert!(darwin_strs.contains(&"/opt/homebrew/bin".to_string()));
        assert!(darwin_strs.contains(&"/usr/local/bin".to_string()));
    }
}
