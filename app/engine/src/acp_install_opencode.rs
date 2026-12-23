//! `phantombot acp install opencode` backend — register Phantombot as a
//! selectable model inside OpenCode (CLI + Desktop) on Linux, macOS and Windows
//! (src/connectors/acp/installOpencode.ts, R6 of #861).
//!
//! OpenCode does not consume external ACP agents, so the integration goes the
//! other way: phantombot ships a tiny provider package (embedded in the binary,
//! [`crate::acp_opencode_asset`]) and registers it as an OpenCode provider in
//! `opencode.json`/`opencode.jsonc`. The package spawns `phantombot acp` per
//! conversation over stdio — no daemon, no port, no token.
//!
//! What lands in the user's config:
//!
//! ```jsonc
//! { "providers": { "phantombot": {
//!     "name": "Phantombot",
//!     "package": "aisdk:file:///…/connectors/opencode/index.mjs",
//!     "settings": { "command": "<abs path to this binary>" },
//!     "models": { "omar": { "name": "Phantombot — omar",
//!                           "capabilities": { … } } } } } }
//! ```
//!
//! The `capabilities` block is not decoration: OpenCode decides which
//! attachments it hands a model from `capabilities.input`, and an `aisdk:`
//! provider that declares nothing gets `["text","image"]` — so a PDF is
//! replaced with an error before this provider ever sees it.
//!
//! JSONC-safe merge, data-loss-proof: parse (comments + trailing commas, BOM
//! split off and restored), abort without writing on a malformed file, back
//! the original up, write atomically. Every other key — comments, providers,
//! formatting — survives untouched.

use std::cmp::Ordering;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::acp_opencode_asset::{
    OPENCODE_PROVIDER_FILENAME, OPENCODE_PROVIDER_SHA256, OPENCODE_PROVIDER_SOURCE,
};

/// Total time the `debug paths config` probe loop may spend across all candidates.
const OPENCODE_PROBE_BUDGET_MS: i64 = 30_000;

/// Provider id under `providers` — also the `-m phantombot/<model>` prefix.
pub const OPENCODE_PROVIDER_ID: &str = "phantombot";

/// How long one probe invocation may run (`spawnSync` timeout in the TS).
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// Result of one `opencode <args>` probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutput {
    pub code: i32,
    pub stdout: String,
}

/// Injected impure seams; production uses [`DefaultOpencodeDeps`].
pub trait OpencodeDeps {
    /// Target platform string: `linux`, `darwin`, `win32`, …
    fn platform(&self) -> String;
    /// Environment variable lookup (the `env` map in tests).
    fn env(&self, key: &str) -> Option<String>;
    fn homedir(&self) -> String;
    fn exists(&self, path: &str) -> bool;
    fn read_file(&self, path: &str) -> Option<String>;
    fn write_file(&self, path: &str, data: &str) -> Result<(), String>;
    fn mkdirp(&self, path: &str) -> Result<(), String>;
    fn rename(&self, from: &str, to: &str) -> Result<(), String>;
    /// Run `opencode <args>` (or `<exe> <args>`), capturing stdout. `None` when
    /// the CLI is absent or the run fails — the probe is a convenience, never a
    /// hard requirement.
    fn run_opencode(&self, args: &[&str], exe: &str) -> Option<RunOutput>;
    /// Names of the DIRECTORIES directly under `path`; empty when unreadable.
    fn list_dir(&self, path: &str) -> Vec<String>;
    /// Names of ALL entries under `path` (files included); empty when unreadable.
    fn list_files(&self, path: &str) -> Vec<String>;
    /// Clock, injectable so the probe budget can be tested (unix millis).
    fn now(&self) -> i64;
}

/// Host platform in the shape Node's `process.platform` uses.
fn host_platform() -> String {
    match std::env::consts::OS {
        "macos" => "darwin".to_string(),
        "windows" => "win32".to_string(),
        other => other.to_string(),
    }
}

/// Whether a probe executable must be launched through `cmd.exe`.
///
/// On Windows a bare `opencode` may be an npm `.cmd` shim, which only runs
/// through the shell. An absolute path to a real `.exe` must NOT: `shell: true`
/// does not quote the command, so a profile directory with a space would split
/// the path and the probe would fail silently. `platform` is the HOST platform
/// (mirrors `process.platform` in the TS).
pub fn needs_windows_shell(platform: &str, exe: &str) -> bool {
    platform == "win32" && exe == "opencode"
}

fn run_opencode_blocking(exe: &str, args: &[&str], shell: bool) -> Option<RunOutput> {
    let mut command = if shell {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(exe).args(args);
        c
    } else {
        let mut c = Command::new(exe);
        c.args(args);
        c
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // The editor is a GUI process, so a console child flashes a window.
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = command.spawn().ok()?;
    let mut stdout_pipe = child.stdout.take()?;
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stdout_pipe, &mut buf);
        buf
    });
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {}
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let stdout = out_thread.join().unwrap_or_default();
    let s = status?;
    Some(RunOutput {
        code: s.code().unwrap_or(1),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
    })
}

/// Production seams.
pub struct DefaultOpencodeDeps;

impl OpencodeDeps for DefaultOpencodeDeps {
    fn platform(&self) -> String {
        host_platform()
    }

    fn env(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }

    fn homedir(&self) -> String {
        crate::paths::home().to_string_lossy().into_owned()
    }

    fn exists(&self, path: &str) -> bool {
        Path::new(path).exists()
    }

    fn read_file(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn write_file(&self, path: &str, data: &str) -> Result<(), String> {
        std::fs::write(path, data).map_err(|e| e.to_string())
    }

    fn mkdirp(&self, path: &str) -> Result<(), String> {
        std::fs::create_dir_all(path).map_err(|e| e.to_string())
    }

    fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        std::fs::rename(from, to).map_err(|e| e.to_string())
    }

    fn run_opencode(&self, args: &[&str], exe: &str) -> Option<RunOutput> {
        let host = host_platform();
        run_opencode_blocking(exe, args, needs_windows_shell(&host, exe))
    }

    fn list_dir(&self, path: &str) -> Vec<String> {
        let Ok(rd) = std::fs::read_dir(path) else {
            return Vec::new();
        };
        rd.flatten()
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect()
    }

    fn list_files(&self, path: &str) -> Vec<String> {
        let Ok(rd) = std::fs::read_dir(path) else {
            return Vec::new();
        };
        rd.flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect()
    }

    fn now(&self) -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }
}

/// Env lookup treating the empty string as unset (JS truthiness of `||`).
fn env_nonempty(deps: &dyn OpencodeDeps, key: &str) -> Option<String> {
    deps.env(key).filter(|v| !v.is_empty())
}

/// Env lookup that also requires a non-blank value after trimming.
fn env_trimmed(deps: &dyn OpencodeDeps, key: &str) -> Option<String> {
    deps.env(key)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpencodeInstallAction {
    /// OpenCode is not installed on this machine — nothing done.
    NotDetected,
    /// Our block already matches this binary and persona set — no write.
    Current,
    /// Provider block was absent; we wrote it.
    Registered,
    /// Provider block existed but differed; we rewrote it.
    Updated,
    /// The config file is not parseable — left untouched.
    Error,
}

impl OpencodeInstallAction {
    pub fn as_str(self) -> &'static str {
        match self {
            OpencodeInstallAction::NotDetected => "not-detected",
            OpencodeInstallAction::Current => "current",
            OpencodeInstallAction::Registered => "registered",
            OpencodeInstallAction::Updated => "updated",
            OpencodeInstallAction::Error => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallOpencodeResult {
    /// 0 success/no-op, 1 a real failure.
    pub code: i32,
    pub action: OpencodeInstallAction,
    /// Resolved OpenCode config path ("" when OpenCode was not detected).
    pub config_path: String,
    /// Where the provider module was staged.
    pub module_path: String,
    /// Human-readable detail (the doctor/log line).
    pub message: String,
    /// Set when the legacy v1 `provider` block was seen and ignored by v2.
    pub legacy_key_warning: Option<String>,
}

#[derive(Default)]
pub struct InstallOpencodeOptions<'a> {
    /// Absolute path to the phantombot binary OpenCode should spawn.
    pub binary_path: &'a str,
    /// Personas to expose as models. Empty ⇒ we still write the provider.
    pub personas: Option<&'a [String]>,
    /// The persona the user explicitly asked for, if any — an id that matches
    /// nothing is a hard error.
    pub requested_persona: Option<&'a str>,
    /// Override the config file (tests).
    pub config_path: Option<&'a str>,
    /// Override the staged module path (tests).
    pub module_path: Option<&'a str>,
    /// Write when the block is missing/stale. `Some(false)` = report only.
    pub repair: Option<bool>,
    pub deps: Option<&'a dyn OpencodeDeps>,
}

/// Persona names to expose as OpenCode models — every subdirectory of the
/// personas root, sorted. A missing directory means "no personas yet".
pub fn persona_model_names(personas_dir: &str) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(personas_dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = rd
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Descending numeric-then-lexical version compare for OpenCode's staged CLI
/// dirs (`2.10.0-x64` vs `2.9.0-x64`). Lexicographic order would rank 2.9 above
/// 2.10, so an in-place upgrade would keep probing the stale bundled CLI.
/// `Ordering::Less` means `a` sorts FIRST (is the newer version).
pub fn compare_versions_desc(a: &str, b: &str) -> Ordering {
    fn parts(value: &str) -> Vec<Part> {
        value
            .split(['.', '-', '_', '+'])
            .map(|part| {
                if !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()) {
                    Part::Num(part.parse::<i64>().unwrap_or(i64::MAX))
                } else {
                    Part::Text(part.to_string())
                }
            })
            .collect()
    }
    #[derive(PartialEq)]
    enum Part {
        Num(i64),
        Text(String),
    }
    let left = parts(a);
    let right = parts(b);
    let len = left.len().max(right.len());
    for i in 0..len {
        let x = left.get(i);
        let y = right.get(i);
        match (x, y) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Greater,
            (Some(_), None) => return Ordering::Less,
            (Some(Part::Num(x)), Some(Part::Num(y))) => {
                if x == y {
                    continue;
                }
                return y.cmp(x);
            }
            (Some(Part::Text(x)), Some(Part::Text(y))) => {
                if x == y {
                    continue;
                }
                return y.cmp(x);
            }
            // Mixed number/text: both stringified (JS `===` fails, falls to
            // String(y).localeCompare(String(x))).
            (Some(x), Some(y)) => {
                let xs = match x {
                    Part::Num(v) => v.to_string(),
                    Part::Text(v) => v.clone(),
                };
                let ys = match y {
                    Part::Num(v) => v.to_string(),
                    Part::Text(v) => v.clone(),
                };
                if xs == ys {
                    continue;
                }
                return ys.cmp(&xs);
            }
        }
    }
    Ordering::Equal
}

/// Join path segments using the TARGET platform's rules (not the host's).
fn join_for(platform: &str, segments: &[&str]) -> String {
    if platform == "win32" {
        let mut out = String::new();
        for seg in segments {
            if seg.is_empty() {
                continue;
            }
            if out.is_empty() {
                out.push_str(seg);
            } else {
                if !out.ends_with('\\') && !out.ends_with('/') {
                    out.push('\\');
                }
                out.push_str(seg.trim_start_matches(['\\', '/']));
            }
        }
        return out;
    }
    let joined = segments
        .iter()
        .filter(|s| !s.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("/");
    let mut out = String::with_capacity(joined.len());
    let mut prev_slash = false;
    for c in joined.chars() {
        if c == '/' {
            if !prev_slash {
                out.push('/');
            }
            prev_slash = true;
        } else {
            out.push(c);
            prev_slash = false;
        }
    }
    while out.len() > 1 && out.ends_with('/') {
        out.pop();
    }
    if out.is_empty() {
        ".".to_string()
    } else {
        out
    }
}

/// Separator-agnostic `dirname` (handles POSIX and Windows paths on any host).
fn path_dirname(path: &str) -> String {
    let trimmed = path.trim_end_matches(['/', '\\']);
    let trimmed = if trimmed.is_empty() && path.starts_with('/') {
        "/"
    } else if trimmed.is_empty() {
        path
    } else {
        trimmed
    };
    match trimmed.rfind(['/', '\\']) {
        None => ".".to_string(),
        Some(0) => "/".to_string(),
        Some(pos) => trimmed[..pos].to_string(),
    }
}

/// Where the provider module is staged for OpenCode to import.
pub fn default_opencode_module_path(deps: Option<&dyn OpencodeDeps>) -> String {
    let default = DefaultOpencodeDeps;
    let d = deps.unwrap_or(&default);
    let platform = d.platform();
    if platform == "win32" {
        let local = env_trimmed(d, "LOCALAPPDATA")
            .unwrap_or_else(|| join_for("win32", &[&d.homedir(), "AppData", "Local"]));
        return join_for(
            "win32",
            &[
                &local,
                "phantombot",
                "connectors",
                "opencode",
                OPENCODE_PROVIDER_FILENAME,
            ],
        );
    }
    let data = env_trimmed(d, "XDG_DATA_HOME")
        .unwrap_or_else(|| join_for(&platform, &[&d.homedir(), ".local", "share"]));
    join_for(
        &platform,
        &[
            &data,
            "phantombot",
            "connectors",
            "opencode",
            OPENCODE_PROVIDER_FILENAME,
        ],
    )
}

/// Default location for OpenCode's user config file, per platform.
pub fn fallback_opencode_config_path(deps: Option<&dyn OpencodeDeps>) -> String {
    let default = DefaultOpencodeDeps;
    let d = deps.unwrap_or(&default);
    let platform = d.platform();
    let file = |dir: &str| -> String {
        // OpenCode reads BOTH names; prefer whichever the user already has.
        for name in ["opencode.jsonc", "opencode.json"] {
            let candidate = join_for(&platform, &[dir, name]);
            if d.exists(&candidate) {
                return candidate;
            }
        }
        join_for(&platform, &[dir, "opencode.json"])
    };
    // OpenCode resolves its USER config as `$XDG_CONFIG_HOME || ~/.config` +
    // "opencode" on EVERY platform — there is no win32/darwin branch. Windows
    // therefore uses ~/.config/opencode, NOT %APPDATA%\opencode.
    let xdg = env_trimmed(d, "XDG_CONFIG_HOME")
        .unwrap_or_else(|| join_for(&platform, &[&d.homedir(), ".config"]));
    file(&join_for(&platform, &[&xdg, "opencode"]))
}

/// Executables worth trying for `opencode debug paths config`, best first.
pub fn opencode_cli_candidates(deps: Option<&dyn OpencodeDeps>) -> Vec<String> {
    let default = DefaultOpencodeDeps;
    let d = deps.unwrap_or(&default);
    let platform = d.platform();
    let mut candidates: Vec<String> = vec!["opencode".to_string()];
    let add_if_exists = |candidates: &mut Vec<String>, path: String| {
        if !path.is_empty() && d.exists(&path) && !candidates.contains(&path) {
            candidates.push(path);
        }
    };
    // Newest staged version first: `2.10.0` must beat `2.9.0`.
    let list_dirs = |root: &str| -> Vec<String> {
        let mut dirs = d.list_dir(root);
        dirs.sort_by(|a, b| compare_versions_desc(a, b));
        dirs
    };

    if platform == "win32" {
        let app_data = env_nonempty(d, "APPDATA")
            .unwrap_or_else(|| join_for("win32", &[&d.homedir(), "AppData", "Roaming"]));
        let cli_root = join_for("win32", &[&app_data, "ai.opencode.desktop", "cli"]);
        for version in list_dirs(&cli_root) {
            let p = join_for("win32", &[&cli_root, &version, "opencode-cli.exe"]);
            add_if_exists(&mut candidates, p);
        }
        let local = env_nonempty(d, "LOCALAPPDATA")
            .unwrap_or_else(|| join_for("win32", &[&d.homedir(), "AppData", "Local"]));
        add_if_exists(
            &mut candidates,
            join_for("win32", &[&local, "Programs", "opencode", "opencode.exe"]),
        );
        return candidates;
    }

    if platform == "darwin" {
        for app in [
            "/Applications/OpenCode.app".to_string(),
            join_for("darwin", &[&d.homedir(), "Applications", "OpenCode.app"]),
        ] {
            add_if_exists(
                &mut candidates,
                join_for("darwin", &[&app, "Contents", "Resources", "opencode-cli"]),
            );
        }
        add_if_exists(
            &mut candidates,
            join_for("darwin", &[&d.homedir(), ".opencode", "bin", "opencode"]),
        );
        return candidates;
    }

    for path in [
        join_for("linux", &[&d.homedir(), ".opencode", "bin", "opencode"]),
        "/usr/bin/opencode".to_string(),
        "/usr/local/bin/opencode".to_string(),
        "/snap/bin/opencode".to_string(),
        "/opt/opencode/opencode".to_string(),
        "/opt/OpenCode/opencode".to_string(),
        "/opt/opencode/resources/opencode-cli".to_string(),
        "/opt/OpenCode/resources/opencode-cli".to_string(),
        "/usr/lib/opencode/resources/opencode-cli".to_string(),
        "/usr/share/opencode/resources/opencode-cli".to_string(),
    ] {
        add_if_exists(&mut candidates, path);
    }
    for app_dir in linux_opencode_app_dirs(d) {
        add_if_exists(
            &mut candidates,
            join_for("linux", &[&app_dir, "resources", "opencode-cli"]),
        );
    }
    candidates
}

/// First real token of a desktop entry's `Exec=` line: quoted paths survive
/// intact, field codes (`%U`, `%F`, …) are skipped, a trailing argument list
/// is dropped.
fn first_exec_token(exec: &str) -> String {
    if let Some(rest) = exec.strip_prefix('"') {
        if let Some(end) = rest.find('"') {
            return rest[..end].trim().to_string();
        }
    }
    for token in exec.split_whitespace() {
        if token.is_empty() || token.starts_with('%') {
            continue;
        }
        // `Exec=env FOO=bar /opt/OpenCode/ai.opencode %U` is legal and does
        // occur: skip the wrapper and its assignments rather than returning
        // "env".
        if token == "env" || is_env_assignment(token) {
            continue;
        }
        return token.trim_matches('"').to_string();
    }
    String::new()
}

fn is_env_assignment(token: &str) -> bool {
    let Some(eq) = token.find('=') else {
        return false;
    };
    let name = &token[..eq];
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// App directories named by OpenCode's Linux desktop entries, newest lookup
/// first.
fn linux_opencode_app_dirs(d: &dyn OpencodeDeps) -> Vec<String> {
    let mut data_dirs = vec![join_for("linux", &[&d.homedir(), ".local", "share"])];
    match deps_env_xdg_data_dirs(d) {
        Some(dirs) => data_dirs.extend(dirs),
        None => data_dirs.extend(["/usr/local/share".to_string(), "/usr/share".to_string()]),
    }
    let data_dirs: Vec<String> = data_dirs
        .into_iter()
        .filter(|dir| !dir.trim().is_empty())
        .collect();
    let mut seen: Vec<String> = Vec::new();
    for data_dir in data_dirs {
        let applications = join_for("linux", &[&data_dir, "applications"]);
        // Snap installs name their entry `<snap>_<app>.desktop`, so the three
        // fixed names below are not enough.
        let mut entries: Vec<String> = Vec::new();
        for fixed in [
            "ai.opencode.desktop.desktop",
            "opencode-desktop.desktop",
            "opencode.desktop",
        ] {
            if !entries.iter().any(|e| e == fixed) {
                entries.push(fixed.to_string());
            }
        }
        for name in d.list_files(&applications) {
            if name.ends_with(".desktop") && name.contains("opencode") && !entries.contains(&name) {
                entries.push(name);
            }
        }
        for entry in entries {
            let Some(text) = d.read_file(&join_for("linux", &[&applications, &entry])) else {
                continue;
            };
            if text.is_empty() {
                continue;
            }
            for line in text.lines() {
                if !line.starts_with("Exec=") {
                    continue;
                }
                // Strip field codes and honour quoting: an installed path can
                // contain spaces.
                let exe = first_exec_token(line["Exec=".len()..].trim());
                if exe.is_empty() || !exe.starts_with('/') {
                    continue;
                }
                // A stale entry (uninstalled app, unmounted AppImage) must not
                // count as installed: require the Exec target itself to exist.
                if !d.exists(&exe) {
                    continue;
                }
                let app_dir = path_dirname(&exe);
                if !seen.contains(&app_dir) {
                    seen.push(app_dir);
                }
            }
        }
    }
    seen
}

fn deps_env_xdg_data_dirs(d: &dyn OpencodeDeps) -> Option<Vec<String>> {
    env_trimmed(d, "XDG_DATA_DIRS").map(|v| v.split(':').map(|s| s.to_string()).collect())
}

/// Files/dirs whose presence proves the OpenCode **Desktop** app is installed
/// even when it has never been launched (so no config dir exists yet).
pub fn opencode_desktop_markers(deps: Option<&dyn OpencodeDeps>) -> Vec<String> {
    let default = DefaultOpencodeDeps;
    let d = deps.unwrap_or(&default);
    let platform = d.platform();
    if platform == "win32" {
        let app_data = env_nonempty(d, "APPDATA")
            .unwrap_or_else(|| join_for("win32", &[&d.homedir(), "AppData", "Roaming"]));
        let local = env_nonempty(d, "LOCALAPPDATA")
            .unwrap_or_else(|| join_for("win32", &[&d.homedir(), "AppData", "Local"]));
        return vec![
            join_for("win32", &[&app_data, "ai.opencode.desktop"]),
            join_for("win32", &[&local, "Programs", "ai.opencode.desktop"]),
        ];
    }
    if platform == "darwin" {
        return vec![
            "/Applications/OpenCode.app".to_string(),
            join_for("darwin", &[&d.homedir(), "Applications", "OpenCode.app"]),
        ];
    }
    let mut out = vec![
        "/opt/OpenCode".to_string(),
        "/opt/opencode".to_string(),
        "/usr/lib/opencode".to_string(),
        "/usr/share/opencode".to_string(),
        "/snap/opencode/current".to_string(),
        "/snap/bin/opencode".to_string(),
        join_for("linux", &[&d.homedir(), ".local", "share", "opencode"]),
    ];
    out.extend(linux_opencode_app_dirs(d));
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedOpencodeConfig {
    pub config_path: String,
    pub detected: bool,
}

/// Resolve the config file OpenCode will actually read.
///
/// `$OPENCODE_CONFIG` wins; otherwise ask OpenCode itself (`opencode debug
/// paths config` prints the canonical CONFIG DIRECTORY on all three
/// platforms); only then fall back to the documented location.
pub fn resolve_opencode_config_path(deps: Option<&dyn OpencodeDeps>) -> ResolvedOpencodeConfig {
    let default = DefaultOpencodeDeps;
    let d = deps.unwrap_or(&default);
    let platform = d.platform();
    if let Some(explicit) = env_trimmed(d, "OPENCODE_CONFIG") {
        return ResolvedOpencodeConfig {
            config_path: explicit,
            detected: true,
        };
    }
    let mut dir = String::new();
    // A shared deadline: each candidate has its own 20s timeout, so a machine
    // with several hung CLIs would otherwise stall the install for minutes.
    let deadline = d.now() + OPENCODE_PROBE_BUDGET_MS;
    for exe in opencode_cli_candidates(Some(d)) {
        if d.now() > deadline {
            break;
        }
        let probe = d.run_opencode(&["debug", "paths", "config"], &exe);
        let candidate = match probe {
            Some(p) if p.code == 0 => p.stdout.trim().lines().last().unwrap_or("").to_string(),
            _ => String::new(),
        };
        if !candidate.is_empty() {
            dir = candidate;
            break;
        }
    }
    if !dir.is_empty() {
        if dir.ends_with(".json") || dir.ends_with(".jsonc") {
            return ResolvedOpencodeConfig {
                config_path: dir,
                detected: true,
            };
        }
        for name in ["opencode.jsonc", "opencode.json"] {
            let candidate = join_for(&platform, &[&dir, name]);
            if d.exists(&candidate) {
                return ResolvedOpencodeConfig {
                    config_path: candidate,
                    detected: true,
                };
            }
        }
        // OpenCode itself just answered, so it IS installed and this is where
        // it will look — even if the directory has not been created yet.
        return ResolvedOpencodeConfig {
            config_path: join_for(&platform, &[&dir, "opencode.json"]),
            detected: true,
        };
    }
    let fallback = fallback_opencode_config_path(Some(d));
    let detected = d.exists(&path_dirname(&fallback))
        || opencode_desktop_markers(Some(d))
            .iter()
            .any(|marker| d.exists(marker));
    ResolvedOpencodeConfig {
        config_path: fallback,
        detected,
    }
}

/// Percent-encode as JavaScript's `encodeURIComponent` does.
fn encode_uri_component(segment: &str) -> String {
    let mut out = String::new();
    for b in segment.bytes() {
        let c = b as char;
        let unreserved = b.is_ascii_alphanumeric()
            || matches!(c, '-' | '_' | '.' | '!' | '~' | '*' | '\'' | '(' | ')');
        if unreserved {
            out.push(c);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `file://` URL for a module path, on the TARGET platform.
///
/// Windows needs `file:///C:/…`: backslashes normalised, each segment
/// percent-encoded, the drive letter left alone. UNC paths keep their host.
pub fn file_url_for_path(module_path: &str, platform: &str) -> String {
    let bytes = module_path.as_bytes();
    let is_windows_path = (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/'))
        || module_path.starts_with("\\\\");
    let encode = |segment: &str| -> String { encode_uri_component(segment).replace("%3A", ":") };
    if platform != "win32" && !is_windows_path {
        let absolute = if module_path.starts_with('/') {
            module_path.to_string()
        } else {
            let cwd = std::env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| "/".to_string());
            format!("{cwd}/{module_path}")
        };
        let segments: Vec<String> = absolute
            .split('/')
            .filter(|s| !s.is_empty())
            .map(encode)
            .collect();
        return format!("file:///{}", segments.join("/"));
    }
    let normalised = module_path.replace('\\', "/");
    if let Some(rest) = normalised.strip_prefix("//") {
        // UNC: the first segment is the host and must not be encoded.
        let mut parts = rest.split('/');
        let host = parts.next().unwrap_or("");
        let rest: Vec<String> = parts.map(encode).collect();
        return format!("file://{host}/{}", rest.join("/"));
    }
    let segments: Vec<String> = normalised.split('/').map(encode).collect();
    format!("file:///{}", segments.join("/"))
}

/// The `providers.phantombot` subtree this installer owns.
pub fn phantombot_opencode_provider_block(
    binary_path: &str,
    module_path: &str,
    personas: &[String],
    platform: &str,
) -> Value {
    let mut models = serde_json::Map::new();
    for persona in personas {
        models.insert(
            persona.clone(),
            serde_json::json!({
                "name": format!("Phantombot — {persona}"),
                // Without this, OpenCode refuses to hand a PDF to the model at
                // all. `tools: true` matches OpenCode's own default.
                "capabilities": { "tools": true, "input": ["text", "image", "pdf"], "output": ["text"] },
            }),
        );
    }
    serde_json::json!({
        "name": "Phantombot",
        "package": format!("aisdk:{}", file_url_for_path(module_path, platform)),
        "settings": { "command": binary_path },
        "models": Value::Object(models),
    })
}

/// The exact text of the provider module (the embedded asset).
pub fn opencode_provider_source() -> &'static str {
    OPENCODE_PROVIDER_SOURCE
}

/// sha256 embedded in this build, for diagnostics/tests.
pub fn opencode_provider_sha256() -> &'static str {
    OPENCODE_PROVIDER_SHA256
}

/// True when the file on disk is already this exact module.
fn module_is_current(path: &str, deps: &dyn OpencodeDeps) -> bool {
    match deps.read_file(path) {
        Some(existing) => existing == opencode_provider_source(),
        None => false,
    }
}

/// Stable JSON comparison (key order independent) for the idempotency check.
fn same_json(a: Option<&Value>, b: &Value) -> bool {
    match a {
        None => false,
        Some(a) => canonical(a) == canonical(b),
    }
}

fn canonical(value: &Value) -> String {
    // serde_json's default map is a BTreeMap (keys sorted), so serialising is
    // already canonical.
    match value {
        Value::Object(map) => {
            let mut out = String::from("{");
            let mut first = true;
            for (k, v) in map {
                if !first {
                    out.push(',');
                }
                first = false;
                out.push_str(&json_string(k));
                out.push(':');
                out.push_str(&canonical(v));
            }
            out.push('}');
            out
        }
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(canonical).collect();
            format!("[{}]", parts.join(","))
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

// ---------------------------------------------------------------------------
// JSONC parse — a faithful port of `jsonc-parser`'s scanner + visitor
// (`lib/umd/impl/scanner.js` + `parser.js`) as `installOpencode.ts` drives
// them: `parse(body, errors, { allowTrailingComma: true, disallowComments:
// false })` for the data, and `modify(body, ["providers", "phantombot"],
// block)` (`parseTree` + `setProperty`) to splice the provider block in.
//
// `jsonc-parser` reports errors as a `printParseErrorCode` name at the
// offending token's UTF-16 offset, and `installOpencode` prints the FIRST one:
//   `OpenCode config is not parseable (<code> at offset <n>) — left untouched`
// so the scanner runs over UTF-16 code units exactly as JavaScript does and
// `JsoncParseError.offset` is a UTF-16 code-unit offset. Node spans stay byte
// offsets (`utf16_to_byte_map`), because splicing edits the Rust `&str`.

#[derive(Debug, Clone)]
struct MemberNode {
    key: String,
    key_start: usize,
    value: Node,
}

#[derive(Debug, Clone)]
struct Node {
    start: usize,
    end: usize,
    kind: NodeKind,
}

#[derive(Debug, Clone)]
enum NodeKind {
    Object(Vec<MemberNode>),
    Array(Vec<Node>),
    Scalar(ScalarKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScalarKind {
    String,
    Number,
    Boolean,
    Null,
}

impl Node {
    /// `jsonc-parser`'s node `type` string, as `setProperty`'s error names it.
    fn type_name(&self) -> &'static str {
        match &self.kind {
            NodeKind::Object(_) => "object",
            NodeKind::Array(_) => "array",
            NodeKind::Scalar(ScalarKind::String) => "string",
            NodeKind::Scalar(ScalarKind::Number) => "number",
            NodeKind::Scalar(ScalarKind::Boolean) => "boolean",
            NodeKind::Scalar(ScalarKind::Null) => "null",
        }
    }
}

/// `SyntaxKind` — only the tokens the visitor distinguishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Token {
    OpenBrace,
    CloseBrace,
    OpenBracket,
    CloseBracket,
    Comma,
    Colon,
    NullKeyword,
    TrueKeyword,
    FalseKeyword,
    StringLiteral,
    NumericLiteral,
    LineComment,
    BlockComment,
    Trivia,
    LineBreakTrivia,
    Unknown,
    Eof,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanError {
    None,
    UnexpectedEndOfComment,
    UnexpectedEndOfString,
    UnexpectedEndOfNumber,
    InvalidUnicode,
    InvalidEscapeCharacter,
    InvalidCharacter,
}

fn is_white_space(ch: u32) -> bool {
    ch == 32 || ch == 9
}

fn is_line_break(ch: u32) -> bool {
    ch == 10 || ch == 13
}

fn is_digit(ch: u32) -> bool {
    (48..=57).contains(&ch)
}

fn is_unknown_content(ch: u32) -> bool {
    if is_white_space(ch) || is_line_break(ch) {
        return false;
    }
    !matches!(ch, 125 | 93 | 123 | 91 | 34 | 58 | 44 | 47)
}

struct Scanner {
    text: Vec<u16>,
    len: usize,
    pos: usize,
    token_offset: usize,
    token: Token,
    scan_error: ScanError,
}

impl Scanner {
    fn new(text: Vec<u16>) -> Self {
        let len = text.len();
        Self {
            text,
            len,
            pos: 0,
            token_offset: 0,
            token: Token::Eof,
            scan_error: ScanError::None,
        }
    }

    fn scan_hex_digits(&mut self, count: usize, exact: bool) -> i32 {
        let mut digits = 0usize;
        let mut value = 0i32;
        while digits < count || !exact {
            let ch = self.text.get(self.pos).map(|c| *c as u32).unwrap_or(0);
            if (48..=57).contains(&ch) {
                value = value * 16 + ch as i32 - 48;
            } else if (65..=70).contains(&ch) {
                value = value * 16 + ch as i32 - 65 + 10;
            } else if (97..=102).contains(&ch) {
                value = value * 16 + ch as i32 - 97 + 10;
            } else {
                break;
            }
            self.pos += 1;
            digits += 1;
        }
        if digits < count {
            value = -1;
        }
        value
    }

    /// `scanNumber`: a leading `0` is a whole number on its own, so `01`
    /// scans as `0` then `1` (`CommaExpected` at the `1`), as in jsonc-parser.
    fn scan_number(&mut self) -> ScanError {
        if self.text.get(self.pos).copied() == Some(48) {
            self.pos += 1;
        } else {
            self.pos += 1;
            while self.pos < self.len && is_digit(self.text[self.pos] as u32) {
                self.pos += 1;
            }
        }
        if self.pos < self.len && self.text[self.pos] == 46 {
            self.pos += 1;
            if self.pos < self.len && is_digit(self.text[self.pos] as u32) {
                self.pos += 1;
                while self.pos < self.len && is_digit(self.text[self.pos] as u32) {
                    self.pos += 1;
                }
            } else {
                return ScanError::UnexpectedEndOfNumber;
            }
        }
        if self.pos < self.len && (self.text[self.pos] == 69 || self.text[self.pos] == 101) {
            self.pos += 1;
            if self.pos < self.len && (self.text[self.pos] == 43 || self.text[self.pos] == 45) {
                self.pos += 1;
            }
            if self.pos < self.len && is_digit(self.text[self.pos] as u32) {
                self.pos += 1;
                while self.pos < self.len && is_digit(self.text[self.pos] as u32) {
                    self.pos += 1;
                }
            } else {
                return ScanError::UnexpectedEndOfNumber;
            }
        }
        ScanError::None
    }

    /// `scanString` — `self.pos` sits just past the opening quote. Returns the
    /// last scan error, as the JS scanner's single `scanError` slot does.
    fn scan_string(&mut self) -> ScanError {
        let mut scan_error = ScanError::None;
        loop {
            if self.pos >= self.len {
                return ScanError::UnexpectedEndOfString;
            }
            let ch = self.text[self.pos] as u32;
            if ch == 34 {
                self.pos += 1;
                return scan_error;
            }
            if ch == 92 {
                self.pos += 1;
                if self.pos >= self.len {
                    return ScanError::UnexpectedEndOfString;
                }
                let ch2 = self.text[self.pos] as u32;
                self.pos += 1;
                match ch2 {
                    34 | 92 | 47 | 98 | 102 | 110 | 114 | 116 => {}
                    117 => {
                        if self.scan_hex_digits(4, true) < 0 {
                            scan_error = ScanError::InvalidUnicode;
                        }
                    }
                    _ => scan_error = ScanError::InvalidEscapeCharacter,
                }
                continue;
            }
            if ch <= 0x1f {
                if is_line_break(ch) {
                    return ScanError::UnexpectedEndOfString;
                }
                scan_error = ScanError::InvalidCharacter;
            }
            self.pos += 1;
        }
    }

    fn scan(&mut self) -> Token {
        self.scan_error = ScanError::None;
        self.token_offset = self.pos;
        if self.pos >= self.len {
            self.token_offset = self.len;
            self.token = Token::Eof;
            return self.token;
        }
        let code = self.text[self.pos] as u32;
        if is_white_space(code) {
            self.pos += 1;
            while self.pos < self.len && is_white_space(self.text[self.pos] as u32) {
                self.pos += 1;
            }
            self.token = Token::Trivia;
            return self.token;
        }
        if is_line_break(code) {
            self.pos += 1;
            if code == 13 && self.text.get(self.pos).copied() == Some(10) {
                self.pos += 1;
            }
            self.token = Token::LineBreakTrivia;
            return self.token;
        }
        match code {
            123 => {
                self.pos += 1;
                self.token = Token::OpenBrace;
            }
            125 => {
                self.pos += 1;
                self.token = Token::CloseBrace;
            }
            91 => {
                self.pos += 1;
                self.token = Token::OpenBracket;
            }
            93 => {
                self.pos += 1;
                self.token = Token::CloseBracket;
            }
            58 => {
                self.pos += 1;
                self.token = Token::Colon;
            }
            44 => {
                self.pos += 1;
                self.token = Token::Comma;
            }
            34 => {
                self.pos += 1;
                self.scan_error = self.scan_string();
                self.token = Token::StringLiteral;
            }
            47 => {
                if self.text.get(self.pos + 1).copied() == Some(47) {
                    self.pos += 2;
                    while self.pos < self.len && !is_line_break(self.text[self.pos] as u32) {
                        self.pos += 1;
                    }
                    self.token = Token::LineComment;
                } else if self.text.get(self.pos + 1).copied() == Some(42) {
                    self.pos += 2;
                    let safe_length = self.len.saturating_sub(1);
                    let mut comment_closed = false;
                    while self.pos < safe_length {
                        let ch = self.text[self.pos] as u32;
                        if ch == 42 && self.text.get(self.pos + 1).copied() == Some(47) {
                            self.pos += 2;
                            comment_closed = true;
                            break;
                        }
                        self.pos += 1;
                    }
                    if !comment_closed {
                        self.pos += 1;
                        self.scan_error = ScanError::UnexpectedEndOfComment;
                    }
                    self.token = Token::BlockComment;
                } else {
                    self.pos += 1;
                    self.token = Token::Unknown;
                }
            }
            45 => {
                self.pos += 1;
                let digit = self
                    .text
                    .get(self.pos)
                    .map(|c| is_digit(*c as u32))
                    .unwrap_or(false);
                if self.pos == self.len || !digit {
                    self.token = Token::Unknown;
                } else {
                    self.scan_error = self.scan_number();
                    self.token = Token::NumericLiteral;
                }
            }
            c if is_digit(c) => {
                self.scan_error = self.scan_number();
                self.token = Token::NumericLiteral;
            }
            _ => {
                while self.pos < self.len && is_unknown_content(self.text[self.pos] as u32) {
                    self.pos += 1;
                }
                if self.token_offset != self.pos {
                    let word = &self.text[self.token_offset..self.pos];
                    self.token = if word == &[116u16, 114, 117, 101][..] {
                        Token::TrueKeyword
                    } else if word == &[102u16, 97, 108, 115, 101][..] {
                        Token::FalseKeyword
                    } else if word == &[110u16, 117, 108, 108][..] {
                        Token::NullKeyword
                    } else {
                        Token::Unknown
                    };
                } else {
                    self.pos += 1;
                    self.token = Token::Unknown;
                }
            }
        }
        self.token
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct JsoncParseError {
    code: String,
    /// UTF-16 code-unit offset, exactly what `jsonc-parser` reports.
    offset: usize,
}

/// Map every UTF-16 code-unit boundary of `text` to its byte offset.
fn utf16_to_byte_map(text: &str) -> Vec<usize> {
    let mut map = Vec::with_capacity(text.len() + 1);
    for (byte_idx, ch) in text.char_indices() {
        for _ in 0..ch.len_utf16() {
            map.push(byte_idx);
        }
    }
    map.push(text.len());
    map
}

struct Parser<'a> {
    sc: Scanner,
    text: &'a str,
    byte_at: Vec<usize>,
}

impl<'a> Parser<'a> {
    fn byte(&self, utf16_offset: usize) -> usize {
        self.byte_at
            .get(utf16_offset)
            .copied()
            .unwrap_or(self.text.len())
    }

    fn err(&self, code: &str) -> JsoncParseError {
        JsoncParseError {
            code: code.to_string(),
            offset: self.sc.token_offset,
        }
    }

    /// `visit`'s `scanNext`: drop trivia and comments, report scanner errors at
    /// the token's own offset (as jsonc-parser does), reject unknown symbols.
    fn next(&mut self) -> Result<Token, JsoncParseError> {
        loop {
            let token = self.sc.scan();
            match self.sc.scan_error {
                ScanError::None => {}
                ScanError::UnexpectedEndOfComment => {
                    return Err(self.err("UnexpectedEndOfComment"));
                }
                ScanError::UnexpectedEndOfString => return Err(self.err("UnexpectedEndOfString")),
                ScanError::UnexpectedEndOfNumber => return Err(self.err("UnexpectedEndOfNumber")),
                ScanError::InvalidUnicode => return Err(self.err("InvalidUnicode")),
                ScanError::InvalidEscapeCharacter => {
                    return Err(self.err("InvalidEscapeCharacter"));
                }
                ScanError::InvalidCharacter => return Err(self.err("InvalidCharacter")),
            }
            match token {
                Token::LineComment
                | Token::BlockComment
                | Token::Trivia
                | Token::LineBreakTrivia => continue,
                Token::Unknown => return Err(self.err("InvalidSymbol")),
                other => return Ok(other),
            }
        }
    }

    fn parse_document(&mut self) -> Result<Node, JsoncParseError> {
        self.next()?;
        if self.sc.token == Token::Eof {
            return Err(self.err("ValueExpected"));
        }
        let root = self.parse_value()?;
        if self.sc.token != Token::Eof {
            return Err(self.err("EndOfFileExpected"));
        }
        Ok(root)
    }

    fn parse_value(&mut self) -> Result<Node, JsoncParseError> {
        match self.sc.token {
            Token::OpenBracket => self.parse_array(),
            Token::OpenBrace => self.parse_object(),
            Token::StringLiteral => self.literal(ScalarKind::String),
            Token::NumericLiteral => self.literal(ScalarKind::Number),
            Token::TrueKeyword | Token::FalseKeyword => self.literal(ScalarKind::Boolean),
            Token::NullKeyword => self.literal(ScalarKind::Null),
            _ => Err(self.err("ValueExpected")),
        }
    }

    fn literal(&mut self, kind: ScalarKind) -> Result<Node, JsoncParseError> {
        let start = self.byte(self.sc.token_offset);
        let end = self.byte(self.sc.pos);
        self.next()?;
        Ok(Node {
            start,
            end,
            kind: NodeKind::Scalar(kind),
        })
    }

    fn parse_array(&mut self) -> Result<Node, JsoncParseError> {
        let start = self.byte(self.sc.token_offset);
        self.next()?; // [
        let mut items = Vec::new();
        let mut needs_comma = false;
        while self.sc.token != Token::CloseBracket && self.sc.token != Token::Eof {
            if self.sc.token == Token::Comma {
                if !needs_comma {
                    return Err(self.err("ValueExpected"));
                }
                self.next()?; // ,
                if self.sc.token == Token::CloseBracket {
                    break; // allowTrailingComma
                }
            } else if needs_comma {
                return Err(self.err("CommaExpected"));
            }
            items.push(self.parse_value()?);
            needs_comma = true;
        }
        if self.sc.token != Token::CloseBracket {
            return Err(self.err("CloseBracketExpected"));
        }
        let end = self.byte(self.sc.pos);
        self.next()?; // ]
        Ok(Node {
            start,
            end,
            kind: NodeKind::Array(items),
        })
    }

    fn parse_object(&mut self) -> Result<Node, JsoncParseError> {
        let start = self.byte(self.sc.token_offset);
        self.next()?; // {
        let mut members = Vec::new();
        let mut needs_comma = false;
        while self.sc.token != Token::CloseBrace && self.sc.token != Token::Eof {
            if self.sc.token == Token::Comma {
                if !needs_comma {
                    return Err(self.err("ValueExpected"));
                }
                self.next()?; // ,
                if self.sc.token == Token::CloseBrace {
                    break; // allowTrailingComma
                }
            } else if needs_comma {
                return Err(self.err("CommaExpected"));
            }
            self.parse_property(&mut members)?;
            needs_comma = true;
        }
        if self.sc.token != Token::CloseBrace {
            return Err(self.err("CloseBraceExpected"));
        }
        let end = self.byte(self.sc.pos);
        self.next()?; // }
        Ok(Node {
            start,
            end,
            kind: NodeKind::Object(members),
        })
    }

    fn parse_property(&mut self, members: &mut Vec<MemberNode>) -> Result<(), JsoncParseError> {
        if self.sc.token != Token::StringLiteral {
            return Err(self.err("PropertyNameExpected"));
        }
        let key_start_u16 = self.sc.token_offset;
        let key_end_u16 = self.sc.pos;
        let raw_key = &self.text[self.byte(key_start_u16)..self.byte(key_end_u16)];
        let key: String = serde_json::from_str(raw_key).unwrap_or_else(|_| raw_key.to_string());
        let key_start = self.byte(key_start_u16);
        self.next()?;
        if self.sc.token != Token::Colon {
            return Err(self.err("ColonExpected"));
        }
        self.next()?; // :
        let value = self.parse_value()?;
        members.push(MemberNode {
            key,
            key_start,
            value,
        });
        Ok(())
    }
}

fn parse_document(text: &str) -> Result<Node, JsoncParseError> {
    let mut p = Parser {
        sc: Scanner::new(text.encode_utf16().collect()),
        text,
        byte_at: utf16_to_byte_map(text),
    };
    p.parse_document()
}

fn node_to_value(body: &str, node: &Node) -> Option<Value> {
    match &node.kind {
        NodeKind::Scalar(_) => serde_json::from_str(&body[node.start..node.end]).ok(),
        NodeKind::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(node_to_value(body, item)?);
            }
            Some(Value::Array(out))
        }
        NodeKind::Object(members) => {
            let mut map = serde_json::Map::new();
            for m in members {
                map.insert(m.key.clone(), node_to_value(body, &m.value)?);
            }
            Some(Value::Object(map))
        }
    }
}

fn json_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

/// Indentation (spaces/tabs) before the line containing `offset`.
fn line_indent(text: &str, offset: usize) -> String {
    let upto = &text[..offset.min(text.len())];
    let line_start = upto.rfind('\n').map(|p| p + 1).unwrap_or(0);
    let line = &text[line_start..];
    line.chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

/// Next significant byte (skipping whitespace and comments) from `from`.
fn next_significant(b: &[u8], mut j: usize) -> Option<usize> {
    loop {
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
        if j + 1 < b.len() && b[j] == b'/' && b[j + 1] == b'/' {
            j += 2;
            while j < b.len() && b[j] != b'\n' {
                j += 1;
            }
            continue;
        }
        if j + 1 < b.len() && b[j] == b'/' && b[j + 1] == b'*' {
            j += 2;
            while j + 1 < b.len() && !(b[j] == b'*' && b[j + 1] == b'/') {
                j += 1;
            }
            j = (j + 2).min(b.len());
            continue;
        }
        break;
    }
    if j < b.len() {
        Some(j)
    } else {
        None
    }
}

fn splice(body: &str, start: usize, end: usize, replacement: &str) -> String {
    let mut out = String::with_capacity(body.len() + replacement.len());
    out.push_str(&body[..start]);
    out.push_str(replacement);
    out.push_str(&body[end..]);
    out
}

/// Render a JSON value at `indent` (2-space steps, the configured EOL).
fn render_value(value: &Value, indent: &str, eol: &str) -> String {
    match value {
        Value::Object(map) => {
            if map.is_empty() {
                return "{}".to_string();
            }
            let inner = format!("{indent}  ");
            let mut out = String::from("{");
            out.push_str(eol);
            let mut first = true;
            for (k, v) in map {
                if !first {
                    out.push(',');
                    out.push_str(eol);
                }
                first = false;
                out.push_str(&inner);
                out.push_str(&json_string(k));
                out.push_str(": ");
                out.push_str(&render_value(v, &inner, eol));
            }
            out.push_str(eol);
            out.push_str(indent);
            out.push('}');
            out
        }
        Value::Array(items) => {
            if items.is_empty() {
                return "[]".to_string();
            }
            let scalar_only = items.iter().all(|i| !i.is_object() && !i.is_array());
            if scalar_only {
                let parts: Vec<String> =
                    items.iter().map(|v| render_value(v, indent, eol)).collect();
                return format!("[{}]", parts.join(", "));
            }
            let inner = format!("{indent}  ");
            let mut out = String::from("[");
            out.push_str(eol);
            let mut first = true;
            for item in items {
                if !first {
                    out.push(',');
                    out.push_str(eol);
                }
                first = false;
                out.push_str(&inner);
                out.push_str(&render_value(item, &inner, eol));
            }
            out.push_str(eol);
            out.push_str(indent);
            out.push(']');
            out
        }
        other => serde_json::to_string(other).unwrap_or_else(|_| "null".to_string()),
    }
}

/// Render the object carrying the rest of a path, e.g.
/// `{ "phantombot": <block> }` for the remaining path `["phantombot"]`.
fn render_container(rest: &[&str], block: &Value, indent: &str, eol: &str) -> String {
    let inner = format!("{indent}  ");
    let mut out = String::from("{");
    out.push_str(eol);
    out.push_str(&inner);
    out.push_str(&json_string(rest[0]));
    out.push_str(": ");
    if rest.len() == 1 {
        out.push_str(&render_value(block, &inner, eol));
    } else {
        out.push_str(&render_container(&rest[1..], block, &inner, eol));
    }
    out.push_str(eol);
    out.push_str(indent);
    out.push('}');
    out
}

fn member_indent(body: &str, open: usize, members: &[MemberNode]) -> String {
    match members.first() {
        Some(first) => line_indent(body, first.key_start),
        None => format!("{}  ", line_indent(body, open)),
    }
}

/// The span of one JSON object: its braces and parsed members.
struct ObjectSpan<'a> {
    body: &'a str,
    open: usize,
    close: usize,
    members: &'a [MemberNode],
}

fn insert_member(
    obj: &ObjectSpan<'_>,
    key: &str,
    rendered_value: &str,
    indent: &str,
    eol: &str,
) -> String {
    let body = obj.body;
    let rendered = format!("{}: {rendered_value}", json_string(key));
    if obj.members.is_empty() {
        let close_indent = line_indent(body, obj.close);
        let mut out = String::with_capacity(body.len() + rendered.len() + 16);
        out.push_str(&body[..obj.open + 1]);
        out.push_str(eol);
        out.push_str(indent);
        out.push_str(&rendered);
        out.push_str(eol);
        out.push_str(&close_indent);
        out.push_str(&body[obj.close..]);
        return out;
    }
    let last = obj.members.last().unwrap();
    match next_significant(body.as_bytes(), last.value.end) {
        Some(pos) if body.as_bytes()[pos] == b',' => {
            let mut out = String::with_capacity(body.len() + rendered.len() + 16);
            out.push_str(&body[..pos + 1]);
            out.push_str(eol);
            out.push_str(indent);
            out.push_str(&rendered);
            out.push_str(&body[pos + 1..]);
            out
        }
        _ => {
            let mut out = String::with_capacity(body.len() + rendered.len() + 16);
            out.push_str(&body[..last.value.end]);
            out.push(',');
            out.push_str(eol);
            out.push_str(indent);
            out.push_str(&rendered);
            out.push_str(&body[last.value.end..]);
            out
        }
    }
}

/// Set `path` (relative to this object) to the provider block, editing the
/// text surgically so every other member, comment and indentation survives.
fn set_in_object(
    body: &str,
    open: usize,
    close: usize,
    members: &[MemberNode],
    path: &[&str],
    block: &Value,
    eol: &str,
) -> String {
    let key = path[0];
    let leaf = path.len() == 1;
    if let Some(m) = members.iter().find(|m| m.key == key) {
        let key_indent = line_indent(body, m.key_start);
        if leaf {
            let rendered = render_value(block, &key_indent, eol);
            splice(body, m.value.start, m.value.end, &rendered)
        } else if let NodeKind::Object(inner) = &m.value.kind {
            set_in_object(
                body,
                m.value.start,
                m.value.end - 1,
                inner,
                &path[1..],
                block,
                eol,
            )
        } else {
            // Existing non-object value: replace with the object carrying the
            // rest of the path.
            let rendered = render_container(&path[1..], block, &key_indent, eol);
            splice(body, m.value.start, m.value.end, &rendered)
        }
    } else {
        let indent = member_indent(body, open, members);
        let rendered_value = if leaf {
            render_value(block, &indent, eol)
        } else {
            render_container(&path[1..], block, &indent, eol)
        };
        let obj = ObjectSpan {
            body,
            open,
            close,
            members,
        };
        insert_member(&obj, key, &rendered_value, &indent, eol)
    }
}

/// JSONC-safe equivalent of `jsonc-parser`'s `modify(body, ["providers",
/// "phantombot"], block)`: comments, other keys and formatting survive.
/// `setProperty` throws when the node that must receive the next path segment
/// is not an object (a string key cannot be added to an array or a scalar):
/// `Can not add index to parent of type <type>`.
fn modify_parent_error(node: &Node) -> String {
    format!("Can not add index to parent of type {}", node.type_name())
}

/// JSONC-safe equivalent of `jsonc-parser`'s `modify(body, ["providers",
/// "phantombot"], block)`: comments, other keys and formatting survive. A
/// non-object root or `providers` value fails with jsonc-parser's throw
/// message, which `installOpencode` catches as an error result.
fn modify_provider_block(body: &str, root: &Node, block: &Value) -> Result<String, String> {
    let eol = if body.contains("\r\n") { "\r\n" } else { "\n" };
    let members = match &root.kind {
        NodeKind::Object(members) => members,
        _ => return Err(modify_parent_error(root)),
    };
    if let Some(providers) = members.iter().find(|m| m.key == "providers") {
        if !matches!(providers.value.kind, NodeKind::Object(_)) {
            return Err(modify_parent_error(&providers.value));
        }
    }
    Ok(set_in_object(
        body,
        root.start,
        root.end - 1,
        members,
        &["providers", OPENCODE_PROVIDER_ID],
        block,
        eol,
    ))
}

fn split_bom(text: &str) -> (&'static str, &str) {
    match text.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", text),
    }
}

/// Minimal write sink so the outcome lines can be captured in tests.
pub trait WriteSink {
    fn write(&self, chunk: &str);
}

struct InstallOutcome {
    action: OpencodeInstallAction,
    message: String,
    legacy_key_warning: Option<String>,
}

/// Install / refresh the OpenCode provider registration.
///
/// Never throws: every failure is returned as `{ code: 1, action: Error }`, so
/// the startup reconcile loop can call it fire-and-forget.
pub fn install_opencode(options: InstallOpencodeOptions<'_>) -> InstallOpencodeResult {
    let default = DefaultOpencodeDeps;
    let deps = options.deps.unwrap_or(&default);
    let module_path = match options.module_path {
        Some(p) => p.to_string(),
        None => default_opencode_module_path(Some(deps)),
    };
    let all_personas: Vec<String> = options.personas.map(|p| p.to_vec()).unwrap_or_default();
    match install_opencode_inner(&options, deps, &module_path, &all_personas) {
        Ok((config_path, outcome)) => InstallOpencodeResult {
            code: 0,
            action: outcome.action,
            config_path,
            module_path,
            message: outcome.message,
            legacy_key_warning: outcome.legacy_key_warning,
        },
        Err((config_path, message)) => InstallOpencodeResult {
            code: 1,
            action: OpencodeInstallAction::Error,
            config_path,
            module_path,
            message,
            legacy_key_warning: None,
        },
    }
}

fn install_opencode_inner(
    options: &InstallOpencodeOptions<'_>,
    deps: &dyn OpencodeDeps,
    module_path: &str,
    all_personas: &[String],
) -> Result<(String, InstallOutcome), (String, String)> {
    let resolved = match options.config_path {
        Some(p) => ResolvedOpencodeConfig {
            config_path: p.to_string(),
            detected: true,
        },
        None => resolve_opencode_config_path(Some(deps)),
    };
    let config_path = resolved.config_path;

    // Detection: never provision a config for an editor the user doesn't have.
    if !resolved.detected {
        return Ok((
            String::new(),
            InstallOutcome {
                action: OpencodeInstallAction::NotDetected,
                message:
                    "OpenCode not detected (no config directory and no `opencode` CLI on PATH)"
                        .to_string(),
                legacy_key_warning: None,
            },
        ));
    }

    let personas: Vec<String> = if let Some(requested) = options.requested_persona {
        if !all_personas.iter().any(|p| p == requested) {
            let available = if all_personas.is_empty() {
                "none".to_string()
            } else {
                all_personas.join(", ")
            };
            return Err((
                config_path,
                format!(
                    "no persona named \"{requested}\" (available: {available}) — nothing written"
                ),
            ));
        }
        vec![requested.to_string()]
    } else {
        all_personas.to_vec()
    };

    let block = phantombot_opencode_provider_block(
        options.binary_path,
        module_path,
        &personas,
        &deps.platform(),
    );

    // Read + parse BEFORE writing anything, so a malformed file aborts the
    // whole install rather than leaving a new module on disk with no
    // registration.
    let raw = deps.read_file(&config_path);
    let text = raw.clone().unwrap_or_else(|| "{}\n".to_string());
    // A config this installer has to update can legitimately start with a
    // UTF-8 BOM (OpenCode Desktop rewrites opencode.json itself on Windows).
    // Strip it for parsing/editing and restore it on write.
    let (bom, body) = split_bom(&text);
    let root = parse_document(body).map_err(|e| {
        (
            config_path.clone(),
            format!(
                "OpenCode config is not parseable ({} at offset {}) — left untouched",
                e.code, e.offset
            ),
        )
    })?;
    let parsed = node_to_value(body, &root).ok_or_else(|| {
        (
            config_path.clone(),
            "OpenCode config is not parseable (InvalidSymbol at offset 0) — left untouched"
                .to_string(),
        )
    })?;

    let legacy = if parsed.is_object() {
        let obj = parsed.as_object().unwrap();
        if obj.contains_key("provider") && !obj.contains_key("providers") {
            Some(
                "config has a v1 `provider` block; OpenCode v2 only reads `providers` (plural) and silently drops the old one"
                    .to_string(),
            )
        } else {
            None
        }
    } else {
        None
    };

    let existing = parsed
        .get("providers")
        .and_then(|p| p.get(OPENCODE_PROVIDER_ID))
        .cloned();
    let already_current =
        same_json(existing.as_ref(), &block) && module_is_current(module_path, deps);

    if already_current {
        return Ok((
            config_path.clone(),
            InstallOutcome {
                action: OpencodeInstallAction::Current,
                message: format!("already registered in {config_path}"),
                legacy_key_warning: legacy,
            },
        ));
    }

    if options.repair == Some(false) {
        return Ok((
            config_path,
            InstallOutcome {
                action: if existing.is_none() {
                    OpencodeInstallAction::Registered
                } else {
                    OpencodeInstallAction::Updated
                },
                message: "needs (re)registration; repair is off".to_string(),
                legacy_key_warning: legacy,
            },
        ));
    }

    // Stage the module first: a registration pointing at a missing file is
    // worse than no registration.
    if !module_is_current(module_path, deps) {
        deps.mkdirp(&path_dirname(module_path))
            .map_err(|e| (config_path.clone(), e))?;
        deps.write_file(module_path, opencode_provider_source())
            .map_err(|e| (config_path.clone(), e))?;
    }

    // A Desktop-only install has the app but no config directory yet — the
    // first run of this installer is what creates it.
    deps.mkdirp(&path_dirname(&config_path))
        .map_err(|e| (config_path.clone(), e))?;

    // `modify` throws in jsonc-parser on a non-object root or `providers`;
    // `installOpencode` catches that as an error result with an empty
    // configPath and the config untouched (the module is already staged).
    let next_body =
        modify_provider_block(body, &root, &block).map_err(|message| (String::new(), message))?;
    let next = format!("{bom}{next_body}");

    if let Some(raw_text) = &raw {
        deps.write_file(&format!("{config_path}.phantombot-bak"), raw_text)
            .map_err(|e| (config_path.clone(), e))?;
    }
    let temp = format!("{config_path}.phantombot-tmp-{}", std::process::id());
    deps.write_file(&temp, &next)
        .map_err(|e| (config_path.clone(), e))?;
    deps.rename(&temp, &config_path)
        .map_err(|e| (config_path.clone(), e))?;

    let label = if existing.is_none() {
        "registered"
    } else {
        "updated"
    };
    let models_note = if !all_personas.is_empty() {
        format!(" (models: {})", all_personas.join(", "))
    } else {
        " (no personas found — no models added)".to_string()
    };
    Ok((
        config_path.clone(),
        InstallOutcome {
            action: if existing.is_none() {
                OpencodeInstallAction::Registered
            } else {
                OpencodeInstallAction::Updated
            },
            message: format!("{label} in {config_path}{models_note}"),
            legacy_key_warning: legacy,
        },
    ))
}

/// Human-readable outcome line for the CLI.
pub fn describe_opencode_install(result: &InstallOpencodeResult) -> String {
    match result.action {
        OpencodeInstallAction::NotDetected => {
            "OpenCode not detected — nothing to do. Install OpenCode, then re-run `phantombot acp install opencode`.".to_string()
        }
        OpencodeInstallAction::Current => {
            format!("OpenCode: already registered ({}).", result.config_path)
        }
        OpencodeInstallAction::Registered | OpencodeInstallAction::Updated => format!(
            "OpenCode: {}. Restart OpenCode (or reload the window) to pick it up.",
            result.message
        ),
        OpencodeInstallAction::Error => format!("OpenCode: {}", result.message),
    }
}

/// Write the human-readable outcome to a sink (CLI default: stdout/stderr).
pub fn print_opencode_install(
    result: &InstallOpencodeResult,
    out: &dyn WriteSink,
    err: &dyn WriteSink,
) {
    let sink = if result.code == 0 { out } else { err };
    sink.write(&format!("{}\n", describe_opencode_install(result)));
    if let Some(warning) = &result.legacy_key_warning {
        err.write(&format!("  warning: {warning}\n"));
    }
}

/// Write sink for the process stdout (CLI default).
pub struct StdoutSink;

impl WriteSink for StdoutSink {
    fn write(&self, chunk: &str) {
        use std::io::Write as _;
        let _ = std::io::stdout().write_all(chunk.as_bytes());
    }
}

/// Write sink for the process stderr (CLI default).
pub struct StderrSink;

impl WriteSink for StderrSink {
    fn write(&self, chunk: &str) {
        use std::io::Write as _;
        let _ = std::io::stderr().write_all(chunk.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::{HashMap, HashSet};
    use std::rc::Rc;

    type ExistsOverride = Box<dyn Fn(&str) -> bool>;
    type RunOverride = Box<dyn Fn(&[&str], &str) -> Option<RunOutput>>;

    const MODULE: &str = "/home/tester/.local/share/phantombot/connectors/opencode/index.mjs";
    const CONFIG: &str = "/home/tester/.config/opencode/opencode.json";

    #[derive(Default)]
    struct FakeDeps {
        platform: String,
        env: HashMap<String, String>,
        homedir: String,
        files: RefCell<HashMap<String, String>>,
        dirs: RefCell<HashSet<String>>,
        writes: RefCell<Vec<String>>,
        renames: RefCell<Vec<(String, String)>>,
        exists_override: Option<ExistsOverride>,
        run_override: Option<RunOverride>,
        list_dir: RefCell<Vec<String>>,
        list_files: RefCell<Vec<String>>,
        clock: RefCell<i64>,
    }

    impl FakeDeps {
        fn new() -> Self {
            FakeDeps {
                platform: "linux".to_string(),
                homedir: "/home/tester".to_string(),
                ..Default::default()
            }
        }

        fn with_files(initial: &[(&str, &str)], dirs: &[&str]) -> Self {
            let d = Self::new();
            for (k, v) in initial {
                d.files.borrow_mut().insert(k.to_string(), v.to_string());
            }
            for dir in dirs {
                d.dirs.borrow_mut().insert(dir.to_string());
            }
            d
        }

        fn file(&self, path: &str) -> Option<String> {
            self.files.borrow().get(path).cloned()
        }

        fn writes(&self) -> Vec<String> {
            self.writes.borrow().clone()
        }
    }

    impl OpencodeDeps for FakeDeps {
        fn platform(&self) -> String {
            self.platform.clone()
        }
        fn env(&self, key: &str) -> Option<String> {
            self.env.get(key).cloned()
        }
        fn homedir(&self) -> String {
            self.homedir.clone()
        }
        fn exists(&self, path: &str) -> bool {
            if let Some(f) = &self.exists_override {
                return f(path);
            }
            self.files.borrow().contains_key(path) || self.dirs.borrow().contains(path)
        }
        fn read_file(&self, path: &str) -> Option<String> {
            self.files.borrow().get(path).cloned()
        }
        fn write_file(&self, path: &str, data: &str) -> Result<(), String> {
            self.writes.borrow_mut().push(path.to_string());
            self.files
                .borrow_mut()
                .insert(path.to_string(), data.to_string());
            Ok(())
        }
        fn mkdirp(&self, path: &str) -> Result<(), String> {
            self.dirs.borrow_mut().insert(path.to_string());
            Ok(())
        }
        fn rename(&self, from: &str, to: &str) -> Result<(), String> {
            let data = self
                .files
                .borrow()
                .get(from)
                .cloned()
                .ok_or_else(|| format!("rename: missing {from}"))?;
            self.renames
                .borrow_mut()
                .push((from.to_string(), to.to_string()));
            self.files.borrow_mut().insert(to.to_string(), data);
            self.files.borrow_mut().remove(from);
            Ok(())
        }
        fn run_opencode(&self, args: &[&str], exe: &str) -> Option<RunOutput> {
            if let Some(f) = &self.run_override {
                return f(args, exe);
            }
            None
        }
        fn list_dir(&self, _path: &str) -> Vec<String> {
            self.list_dir.borrow().clone()
        }
        fn list_files(&self, _path: &str) -> Vec<String> {
            self.list_files.borrow().clone()
        }
        fn now(&self) -> i64 {
            *self.clock.borrow()
        }
    }

    fn parse_json(text: &str) -> Value {
        let root = parse_document(text).expect("valid jsonc");
        node_to_value(text, &root).expect("value")
    }

    fn opts<'a>(
        deps: &'a FakeDeps,
        binary: &'a str,
        personas: &'a [String],
    ) -> InstallOpencodeOptions<'a> {
        InstallOpencodeOptions {
            binary_path: binary,
            personas: Some(personas),
            deps: Some(deps),
            ..Default::default()
        }
    }

    // -- config path resolution -------------------------------------------------

    #[test]
    fn opencode_config_env_wins() {
        let mut d = FakeDeps::with_files(&[], &["/custom"]);
        d.env.insert(
            "OPENCODE_CONFIG".to_string(),
            "/custom/opencode.jsonc".to_string(),
        );
        let r = resolve_opencode_config_path(Some(&d));
        assert_eq!(r.config_path, "/custom/opencode.jsonc");
        assert!(r.detected);
    }

    #[test]
    fn debug_paths_config_supplies_directory_and_existing_name_is_picked() {
        let d = FakeDeps::with_files(&[("/opt/oc/opencode.jsonc", "{}")], &["/opt/oc"]);
        let tried = Rc::new(RefCell::new(Vec::<Vec<String>>::new()));
        let tried_c = Rc::clone(&tried);
        let deps = FakeDeps {
            run_override: Some(Box::new(move |args, _exe| {
                tried_c
                    .borrow_mut()
                    .push(args.iter().map(|s| s.to_string()).collect());
                Some(RunOutput {
                    code: 0,
                    stdout: "/opt/oc\n".to_string(),
                })
            })),
            ..d
        };
        let r = resolve_opencode_config_path(Some(&deps));
        assert_eq!(r.config_path, "/opt/oc/opencode.jsonc");
        assert_eq!(
            tried.borrow().first().unwrap(),
            &vec![
                "debug".to_string(),
                "paths".to_string(),
                "config".to_string()
            ]
        );
    }

    #[test]
    fn falls_back_to_default_and_reports_not_detected() {
        let d = FakeDeps::new();
        let r = resolve_opencode_config_path(Some(&d));
        assert_eq!(r.config_path, CONFIG);
        assert!(!r.detected);
    }

    #[test]
    fn windows_default_is_dot_config_not_appdata() {
        let mut d = FakeDeps::new();
        d.platform = "win32".to_string();
        d.homedir = "C:\\Users\\tester".to_string();
        d.env.insert(
            "APPDATA".to_string(),
            "C:\\Users\\tester\\AppData\\Roaming".to_string(),
        );
        assert_eq!(
            fallback_opencode_config_path(Some(&d)),
            "C:\\Users\\tester\\.config\\opencode\\opencode.json"
        );
    }

    #[test]
    fn windows_default_honours_xdg_config_home() {
        let mut d = FakeDeps::new();
        d.platform = "win32".to_string();
        d.env
            .insert("XDG_CONFIG_HOME".to_string(), "D:\\xdg".to_string());
        assert_eq!(
            fallback_opencode_config_path(Some(&d)),
            "D:\\xdg\\opencode\\opencode.json"
        );
    }

    #[test]
    fn windows_bundled_desktop_cli_is_probed_when_opencode_not_on_path() {
        let cli = "C:\\Users\\tester\\AppData\\Roaming\\ai.opencode.desktop\\cli\\2.2.1-x64\\opencode-cli.exe";
        let mut d = FakeDeps::with_files(
            &[(cli, "")],
            &["C:\\Users\\tester\\AppData\\Roaming\\ai.opencode.desktop\\cli"],
        );
        d.platform = "win32".to_string();
        d.homedir = "C:\\Users\\tester".to_string();
        d.env.insert(
            "APPDATA".to_string(),
            "C:\\Users\\tester\\AppData\\Roaming".to_string(),
        );
        *d.list_dir.borrow_mut() = vec!["2.2.1-x64".to_string()];
        let tried = Rc::new(RefCell::new(Vec::<String>::new()));
        let tried_c = Rc::clone(&tried);
        let deps = FakeDeps {
            run_override: Some(Box::new(move |_args, exe| {
                tried_c.borrow_mut().push(exe.to_string());
                if exe == "opencode" {
                    Some(RunOutput {
                        code: 1,
                        stdout: String::new(),
                    })
                } else {
                    Some(RunOutput {
                        code: 0,
                        stdout: "C:\\Users\\tester\\.config\\opencode\r\n".to_string(),
                    })
                }
            })),
            ..d
        };
        let r = resolve_opencode_config_path(Some(&deps));
        assert_eq!(
            r.config_path,
            "C:\\Users\\tester\\.config\\opencode\\opencode.json"
        );
        assert_eq!(tried.borrow()[0], "opencode");
        assert!(tried.borrow().iter().any(|t| t == cli));
    }

    #[test]
    fn macos_desktop_only_install_counts_as_detected() {
        let mut d = FakeDeps::new();
        d.platform = "darwin".to_string();
        d.homedir = "/Users/tester".to_string();
        d.exists_override = Some(Box::new(|path| path == "/Applications/OpenCode.app"));
        let r = resolve_opencode_config_path(Some(&d));
        assert!(r.detected);
        assert_eq!(
            r.config_path,
            "/Users/tester/.config/opencode/opencode.json"
        );
    }

    #[test]
    fn macos_bundled_cli_inside_app_bundle_is_probe_candidate() {
        let cli = "/Applications/OpenCode.app/Contents/Resources/opencode-cli";
        let mut d = FakeDeps::new();
        d.platform = "darwin".to_string();
        d.homedir = "/Users/tester".to_string();
        let cli_owned = cli.to_string();
        let cli_exists = cli_owned.clone();
        d.exists_override = Some(Box::new(move |path| path == cli_exists));
        let probed = Rc::new(RefCell::new(Vec::<String>::new()));
        let probed_c = Rc::clone(&probed);
        let deps = FakeDeps {
            run_override: Some(Box::new(move |_args, exe| {
                probed_c.borrow_mut().push(exe.to_string());
                if exe == cli_owned {
                    Some(RunOutput {
                        code: 0,
                        stdout: "/Users/tester/.config/opencode\n".to_string(),
                    })
                } else {
                    None
                }
            })),
            ..d
        };
        assert!(resolve_opencode_config_path(Some(&deps)).detected);
        assert!(probed.borrow().iter().any(|p| p == cli));
    }

    #[test]
    fn linux_opt_opencode_resources_cli_is_probe_candidate() {
        let cli = "/opt/OpenCode/resources/opencode-cli";
        let mut d = FakeDeps::new();
        d.exists_override = Some(Box::new(move |path| path == cli || path == "/opt/OpenCode"));
        assert!(opencode_cli_candidates(Some(&d)).iter().any(|c| c == cli));
        let probed = Rc::new(RefCell::new(Vec::<String>::new()));
        let probed_c = Rc::clone(&probed);
        let cli_owned = cli.to_string();
        let deps = FakeDeps {
            run_override: Some(Box::new(move |_args, exe| {
                probed_c.borrow_mut().push(exe.to_string());
                if exe == cli_owned {
                    Some(RunOutput {
                        code: 0,
                        stdout: "/home/tester/.config/opencode\n".to_string(),
                    })
                } else {
                    None
                }
            })),
            ..d
        };
        let r = resolve_opencode_config_path(Some(&deps));
        assert_eq!(r.config_path, "/home/tester/.config/opencode/opencode.json");
        assert!(r.detected);
        assert!(probed.borrow().iter().any(|p| p == cli));
    }

    #[test]
    fn linux_non_standard_app_dir_found_via_desktop_entry_exec() {
        let entry = "[Desktop Entry]\nName=OpenCode\nExec=/usr/local/opt/OpenCode/ai.opencode %U\nType=Application";
        let desktop_file = "/usr/share/applications/ai.opencode.desktop.desktop";
        let cli = "/usr/local/opt/OpenCode/resources/opencode-cli";
        let mut d = FakeDeps::with_files(&[(desktop_file, entry)], &[]);
        d.exists_override = Some(Box::new(move |path| {
            path == cli || path == "/usr/local/opt/OpenCode/ai.opencode"
        }));
        assert!(opencode_cli_candidates(Some(&d)).iter().any(|c| c == cli));
    }

    #[test]
    fn linux_xdg_data_dirs_desktop_entries_are_searched() {
        let desktop_file = "/opt/share/applications/ai.opencode.desktop.desktop";
        let cli = "/opt/OpenCode-test/resources/opencode-cli";
        let mut d = FakeDeps::with_files(
            &[(
                desktop_file,
                "[Desktop Entry]\nExec=\"/opt/OpenCode-test/ai.opencode\" %F\n",
            )],
            &[],
        );
        d.env
            .insert("XDG_DATA_DIRS".to_string(), "/opt/share".to_string());
        d.exists_override = Some(Box::new(move |path| {
            path == cli || path == "/opt/OpenCode-test/ai.opencode"
        }));
        assert!(opencode_cli_candidates(Some(&d)).iter().any(|c| c == cli));
    }

    #[test]
    fn linux_relative_exec_is_not_mistaken_for_an_app_dir() {
        let d = FakeDeps::with_files(
            &[(
                "/usr/share/applications/ai.opencode.desktop.desktop",
                "[Desktop Entry]\nExec=opencode %U\n",
            )],
            &[],
        );
        let d = FakeDeps {
            exists_override: Some(Box::new(|_| true)),
            ..d
        };
        for candidate in opencode_cli_candidates(Some(&d)) {
            if candidate == "opencode" {
                continue;
            }
            assert!(
                candidate.starts_with('/'),
                "relative candidate leaked: {candidate}"
            );
        }
    }

    #[test]
    fn linux_exec_quote_and_field_code_handling() {
        let spaced = "/opt/My Apps/OpenCode";
        let spaced_entry = format!("[Desktop Entry]\nExec=\"{spaced}/ai.opencode\" %U\n");
        let mut d = FakeDeps::with_files(
            &[
                (
                    "/usr/share/applications/ai.opencode.desktop.desktop",
                    &spaced_entry,
                ),
                (
                    "/usr/local/share/applications/opencode-desktop.desktop",
                    "[Desktop Entry]\nExec=%U /opt/OpenCode2/ai.opencode\n",
                ),
            ],
            &[],
        );
        let spaced_cli = format!("{spaced}/resources/opencode-cli");
        let spaced_app = format!("{spaced}/ai.opencode");
        let spaced_cli_c = spaced_cli.clone();
        let spaced_app_c = spaced_app.clone();
        d.exists_override = Some(Box::new(move |path| {
            path == spaced_cli_c
                || path == "/opt/OpenCode2/resources/opencode-cli"
                || path == spaced_app_c
                || path == "/opt/OpenCode2/ai.opencode"
        }));
        let candidates = opencode_cli_candidates(Some(&d));
        assert!(candidates.contains(&spaced_cli));
        assert!(candidates.contains(&"/opt/OpenCode2/resources/opencode-cli".to_string()));
    }

    #[test]
    fn linux_desktop_app_dir_counts_installed_before_first_launch() {
        let d = FakeDeps::with_files(
            &[(
                "/usr/share/applications/ai.opencode.desktop.desktop",
                "[Desktop Entry]\nExec=/data/OpenCode/ai.opencode %U\n",
            )],
            &[],
        );
        let d = FakeDeps {
            exists_override: Some(Box::new(|path| {
                path == "/data/OpenCode" || path == "/data/OpenCode/ai.opencode"
            })),
            ..d
        };
        assert!(opencode_desktop_markers(Some(&d))
            .iter()
            .any(|m| m == "/opt/OpenCode"));
        assert!(resolve_opencode_config_path(Some(&d)).detected);
    }

    #[test]
    fn staged_cli_versions_are_ranked_numerically_not_lexicographically() {
        let mut d = FakeDeps::new();
        d.platform = "win32".to_string();
        d.homedir = "C:\\Users\\tester".to_string();
        d.env.insert(
            "APPDATA".to_string(),
            "C:\\Users\\tester\\AppData\\Roaming".to_string(),
        );
        *d.list_dir.borrow_mut() = vec!["2.9.0-x64".to_string(), "2.10.0-x64".to_string()];
        let d = FakeDeps {
            exists_override: Some(Box::new(|path| path.ends_with("opencode-cli.exe"))),
            ..d
        };
        let candidates = opencode_cli_candidates(Some(&d));
        let staged: Vec<&String> = candidates.iter().filter(|c| c.contains("2.")).collect();
        assert!(staged[0].contains("2.10.0-x64"), "got {:?}", staged);
    }

    #[test]
    fn probe_loop_honours_a_shared_deadline() {
        struct DeadlineDeps {
            clock: RefCell<i64>,
            probed: RefCell<usize>,
        }
        impl OpencodeDeps for DeadlineDeps {
            fn platform(&self) -> String {
                "linux".to_string()
            }
            fn env(&self, _key: &str) -> Option<String> {
                None
            }
            fn homedir(&self) -> String {
                "/home/tester".to_string()
            }
            fn exists(&self, path: &str) -> bool {
                path.starts_with("/opt/") || path.starts_with("/usr/")
            }
            fn read_file(&self, _path: &str) -> Option<String> {
                None
            }
            fn write_file(&self, _path: &str, _data: &str) -> Result<(), String> {
                Ok(())
            }
            fn mkdirp(&self, _path: &str) -> Result<(), String> {
                Ok(())
            }
            fn rename(&self, _from: &str, _to: &str) -> Result<(), String> {
                Ok(())
            }
            fn run_opencode(&self, _args: &[&str], _exe: &str) -> Option<RunOutput> {
                *self.probed.borrow_mut() += 1;
                *self.clock.borrow_mut() += 20_000;
                None
            }
            fn list_dir(&self, _path: &str) -> Vec<String> {
                Vec::new()
            }
            fn list_files(&self, _path: &str) -> Vec<String> {
                Vec::new()
            }
            fn now(&self) -> i64 {
                *self.clock.borrow()
            }
        }
        let deps = DeadlineDeps {
            clock: RefCell::new(0),
            probed: RefCell::new(0),
        };
        resolve_opencode_config_path(Some(&deps));
        assert!(
            *deps.probed.borrow() <= 2,
            "probed {}",
            *deps.probed.borrow()
        );
    }

    #[test]
    fn bare_opencode_is_the_only_probe_routed_through_a_windows_shell() {
        assert!(needs_windows_shell("win32", "opencode"));
        assert!(!needs_windows_shell(
            "win32",
            "C:\\Users\\Andrew Hodges\\AppData\\Roaming\\ai.opencode.desktop\\cli\\2.2.1-x64\\opencode-cli.exe"
        ));
        assert!(!needs_windows_shell("linux", "opencode"));
    }

    #[test]
    fn a_stale_desktop_entry_does_not_fake_an_install() {
        let d = FakeDeps::with_files(
            &[(
                "/usr/share/applications/opencode.desktop",
                "[Desktop Entry]\nExec=/usr/bin/opencode %U\n",
            )],
            &[],
        );
        let d = FakeDeps {
            exists_override: Some(Box::new(|path| path == "/usr/bin")),
            ..d
        };
        let r = resolve_opencode_config_path(Some(&d));
        assert!(!r.detected);
        assert!(!opencode_desktop_markers(Some(&d))
            .iter()
            .any(|m| m == "/usr/bin"));
        let personas = vec!["kai".to_string()];
        let result = install_opencode(opts(&d, "/usr/local/bin/phantombot", &personas));
        assert_eq!(result.action, OpencodeInstallAction::NotDetected);
    }

    #[test]
    fn linux_env_prefixed_exec_resolves_the_app_dir() {
        let desktop_file = "/usr/share/applications/ai.opencode.desktop.desktop";
        let app = "/data/OC-env/ai.opencode";
        let d = FakeDeps::with_files(
            &[(
                desktop_file,
                "[Desktop Entry]\nExec=env FOO=bar /data/OC-env/ai.opencode %U\n",
            )],
            &[],
        );
        let d = FakeDeps {
            exists_override: Some(Box::new(move |path| {
                path == app || path == "/data/OC-env/resources/opencode-cli"
            })),
            ..d
        };
        assert!(opencode_cli_candidates(Some(&d))
            .iter()
            .any(|c| c == "/data/OC-env/resources/opencode-cli"));
    }

    #[test]
    fn linux_snap_entry_named_snap_app_desktop_is_followed() {
        let desktop_file = "/var/lib/snapd/desktop/applications/opencode_opencode.desktop";
        let cli = "/snap/opencode/42/resources/opencode-cli";
        let mut d = FakeDeps::with_files(
            &[(
                desktop_file,
                "[Desktop Entry]\nExec=/snap/opencode/42/opencode %U\n",
            )],
            &[],
        );
        d.env.insert(
            "XDG_DATA_DIRS".to_string(),
            "/var/lib/snapd/desktop".to_string(),
        );
        let d = FakeDeps {
            list_files: RefCell::new(vec!["opencode_opencode.desktop".to_string()]),
            exists_override: Some(Box::new(move |path| {
                path == "/snap/opencode/42/opencode" || path == cli
            })),
            ..d
        };
        assert!(opencode_cli_candidates(Some(&d)).iter().any(|c| c == cli));
    }

    #[test]
    fn module_path_honours_xdg_data_home() {
        let mut d = FakeDeps::new();
        d.env
            .insert("XDG_DATA_HOME".to_string(), "/xdg/data".to_string());
        assert_eq!(
            default_opencode_module_path(Some(&d)),
            "/xdg/data/phantombot/connectors/opencode/index.mjs"
        );
    }

    #[test]
    fn default_module_path_uses_home_share() {
        let d = FakeDeps::new();
        assert_eq!(default_opencode_module_path(Some(&d)), MODULE);
    }

    // -- provider block ---------------------------------------------------------

    #[test]
    fn provider_block_uses_aisdk_prefix_and_one_model_per_persona() {
        let block = phantombot_opencode_provider_block(
            "/usr/local/bin/phantombot",
            MODULE,
            &["kai".to_string(), "omar".to_string()],
            "linux",
        );
        assert_eq!(
            block["package"].as_str().unwrap(),
            format!("aisdk:file://{MODULE}")
        );
        assert_eq!(
            block["settings"],
            serde_json::json!({ "command": "/usr/local/bin/phantombot" })
        );
        let models = block["models"].as_object().unwrap();
        let mut keys: Vec<&String> = models.keys().collect();
        keys.sort();
        assert_eq!(keys, vec!["kai", "omar"]);
    }

    #[test]
    fn every_model_declares_pdf_input() {
        let block = phantombot_opencode_provider_block(
            "/usr/local/bin/phantombot",
            MODULE,
            &["omar".to_string()],
            "linux",
        );
        assert_eq!(
            block["models"]["omar"],
            serde_json::json!({
                "name": "Phantombot — omar",
                "capabilities": { "tools": true, "input": ["text", "image", "pdf"], "output": ["text"] },
            })
        );
    }

    #[test]
    fn file_url_encodes_windows_paths() {
        let block = phantombot_opencode_provider_block(
            "C:\\pb\\phantombot.exe",
            "C:\\Users\\t e s t e r\\opencode\\index.mjs",
            &[],
            "win32",
        );
        assert_eq!(
            block["package"].as_str().unwrap(),
            "aisdk:file:///C:/Users/t%20e%20s%20t%20e%20r/opencode/index.mjs"
        );
    }

    #[test]
    fn file_url_keeps_posix_paths_and_unc_hosts() {
        assert_eq!(
            file_url_for_path("/home/tester/opencode/index.mjs", "linux"),
            "file:///home/tester/opencode/index.mjs"
        );
        assert_eq!(
            file_url_for_path("\\\\server\\share\\index.mjs", "win32"),
            "file://server/share/index.mjs"
        );
    }

    #[test]
    fn persona_model_names_lists_sorted_subdirectories_only() {
        let root = std::env::temp_dir().join(format!("pb-oc-personas-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("omar")).unwrap();
        std::fs::create_dir_all(root.join("kai")).unwrap();
        std::fs::write(root.join("not-a-dir.txt"), "x").unwrap();
        let names = persona_model_names(root.to_str().unwrap());
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(names, vec!["kai".to_string(), "omar".to_string()]);
    }

    #[test]
    fn persona_model_names_missing_dir_yields_no_models() {
        assert!(persona_model_names("/definitely/not/here").is_empty());
    }

    // -- installOpencode --------------------------------------------------------

    #[test]
    fn does_nothing_when_opencode_is_not_installed() {
        let d = FakeDeps::new();
        let personas = vec!["omar".to_string()];
        let result = install_opencode(opts(&d, "/usr/local/bin/phantombot", &personas));
        assert_eq!(result.action, OpencodeInstallAction::NotDetected);
        assert_eq!(result.code, 0);
        assert!(d.writes().is_empty());
    }

    #[test]
    fn explicit_persona_that_matches_nothing_fails_without_writing() {
        let d = FakeDeps::with_files(&[], &["/home/tester/.config/opencode"]);
        let personas = vec!["kai".to_string(), "lena".to_string()];
        let mut options = opts(&d, "/usr/local/bin/phantombot", &personas);
        options.requested_persona = Some("typo");
        let result = install_opencode(options);
        assert_eq!(result.code, 1);
        assert_eq!(result.action, OpencodeInstallAction::Error);
        assert!(result.message.contains("no persona named \"typo\""));
        assert!(result.message.contains("available: kai, lena"));
        assert!(d.writes().is_empty());
    }

    #[test]
    fn registers_a_fresh_config_staging_the_module_first() {
        let d = FakeDeps::with_files(&[], &["/home/tester/.config/opencode"]);
        let personas = vec!["omar".to_string(), "kai".to_string()];
        let result = install_opencode(opts(&d, "/usr/local/bin/phantombot", &personas));
        assert_eq!(result.action, OpencodeInstallAction::Registered);
        assert_eq!(result.code, 0);
        assert_eq!(d.writes()[0], MODULE);
        let config = parse_json(&d.file(CONFIG).unwrap());
        assert_eq!(
            config["providers"]["phantombot"]["package"]
                .as_str()
                .unwrap(),
            format!("aisdk:file://{MODULE}")
        );
        assert_eq!(
            config["providers"]["phantombot"]["settings"]["command"]
                .as_str()
                .unwrap(),
            "/usr/local/bin/phantombot"
        );
        assert!(config["providers"]["phantombot"]["models"]["omar"]["name"]
            .as_str()
            .unwrap()
            .contains("omar"));
        assert!(config["providers"]["phantombot"]["models"]["kai"]["name"]
            .as_str()
            .unwrap()
            .contains("kai"));
    }

    #[test]
    fn creates_the_config_dir_on_a_desktop_only_install() {
        let mut d = FakeDeps::with_files(&[], &["/Applications/OpenCode.app"]);
        d.platform = "darwin".to_string();
        d.homedir = "/Users/tester".to_string();
        d.exists_override = Some(Box::new(|path| path == "/Applications/OpenCode.app"));
        let made = RefCell::new(Vec::<String>::new());
        let deps_ref = RefCell::new(d);
        struct RecordingDeps<'a>(&'a RefCell<FakeDeps>, &'a RefCell<Vec<String>>);
        impl<'a> OpencodeDeps for RecordingDeps<'a> {
            fn platform(&self) -> String {
                self.0.borrow().platform()
            }
            fn env(&self, key: &str) -> Option<String> {
                self.0.borrow().env(key)
            }
            fn homedir(&self) -> String {
                self.0.borrow().homedir()
            }
            fn exists(&self, path: &str) -> bool {
                path == "/Applications/OpenCode.app"
            }
            fn read_file(&self, path: &str) -> Option<String> {
                self.0.borrow().read_file(path)
            }
            fn write_file(&self, path: &str, data: &str) -> Result<(), String> {
                self.0.borrow().write_file(path, data)
            }
            fn mkdirp(&self, path: &str) -> Result<(), String> {
                self.1.borrow_mut().push(path.to_string());
                Ok(())
            }
            fn rename(&self, from: &str, to: &str) -> Result<(), String> {
                self.0.borrow().rename(from, to)
            }
            fn run_opencode(&self, args: &[&str], exe: &str) -> Option<RunOutput> {
                self.0.borrow().run_opencode(args, exe)
            }
            fn list_dir(&self, path: &str) -> Vec<String> {
                self.0.borrow().list_dir(path)
            }
            fn list_files(&self, path: &str) -> Vec<String> {
                self.0.borrow().list_files(path)
            }
            fn now(&self) -> i64 {
                0
            }
        }
        let personas = vec!["matt".to_string()];
        let result = install_opencode(InstallOpencodeOptions {
            binary_path: "/Users/tester/.local/bin/phantombot",
            personas: Some(&personas),
            deps: Some(&RecordingDeps(&deps_ref, &made)),
            ..Default::default()
        });
        assert_eq!(result.action, OpencodeInstallAction::Registered);
        assert!(made
            .borrow()
            .iter()
            .any(|p| p == "/Users/tester/.config/opencode"));
        assert_eq!(
            result.config_path,
            "/Users/tester/.config/opencode/opencode.json"
        );
    }

    #[test]
    fn preserves_comments_other_keys_and_other_providers() {
        let original = r#"{
  // my settings
  "theme": "system",
  "providers": {
    "other": { "package": "npm:whatever", "settings": { "apiKey": "k" } }
  }
}
"#;
        let d = FakeDeps::with_files(&[(CONFIG, original)], &["/home/tester/.config/opencode"]);
        let personas = vec!["omar".to_string()];
        let result = install_opencode(opts(&d, "/usr/local/bin/phantombot", &personas));
        assert_eq!(result.action, OpencodeInstallAction::Registered);
        let written = d.file(CONFIG).unwrap();
        assert!(written.contains("// my settings"));
        assert!(written.contains("\"theme\": \"system\""));
        let parsed = parse_json(&written);
        assert_eq!(
            parsed["providers"]["other"],
            serde_json::json!({ "package": "npm:whatever", "settings": { "apiKey": "k" } })
        );
        assert!(parsed["providers"]["phantombot"]["models"]["omar"].is_object());
    }

    #[test]
    fn second_run_is_byte_identical_noop() {
        let d = FakeDeps::with_files(&[], &["/home/tester/.config/opencode"]);
        let personas = vec!["omar".to_string()];
        install_opencode(opts(&d, "/usr/local/bin/phantombot", &personas));
        let after_first = d.file(CONFIG).unwrap();
        let writes_after_first = d.writes().len();
        let second = install_opencode(opts(&d, "/usr/local/bin/phantombot", &personas));
        assert_eq!(second.action, OpencodeInstallAction::Current);
        assert_eq!(d.file(CONFIG).unwrap(), after_first);
        assert_eq!(d.writes().len(), writes_after_first);
    }

    #[test]
    fn rewrites_and_backs_up_when_binary_or_personas_change() {
        let d = FakeDeps::with_files(&[], &["/home/tester/.config/opencode"]);
        let p1 = vec!["omar".to_string()];
        install_opencode(opts(&d, "/old/phantombot", &p1));
        let before = d.file(CONFIG).unwrap();
        let p2 = vec!["omar".to_string(), "kai".to_string()];
        let result = install_opencode(opts(&d, "/new/phantombot", &p2));
        assert_eq!(result.action, OpencodeInstallAction::Updated);
        assert_eq!(d.file(&format!("{CONFIG}.phantombot-bak")).unwrap(), before);
        let parsed = parse_json(&d.file(CONFIG).unwrap());
        assert_eq!(
            parsed["providers"]["phantombot"]["settings"]["command"]
                .as_str()
                .unwrap(),
            "/new/phantombot"
        );
        assert!(parsed["providers"]["phantombot"]["models"]["kai"].is_object());
    }

    #[test]
    fn aborts_without_writing_when_config_is_unparseable() {
        let broken = "{ \"providers\": { \"phantombot\": { } ";
        let d = FakeDeps::with_files(&[(CONFIG, broken)], &["/home/tester/.config/opencode"]);
        let personas = vec!["omar".to_string()];
        let result = install_opencode(opts(&d, "/usr/local/bin/phantombot", &personas));
        assert_eq!(result.action, OpencodeInstallAction::Error);
        assert_eq!(result.code, 1);
        assert_eq!(d.file(CONFIG).unwrap(), broken);
        assert!(d.writes().is_empty());
    }

    #[test]
    fn updates_a_bom_prefixed_config_and_preserves_the_bom() {
        let with_bom = format!(
            "\u{feff}{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "providers": { "other": { "name": "Other" } }
            }))
            .unwrap()
        );
        let d = FakeDeps::with_files(&[(CONFIG, &with_bom)], &["/home/tester/.config/opencode"]);
        let personas = vec!["omar".to_string()];
        let result = install_opencode(opts(&d, "/usr/local/bin/phantombot", &personas));
        assert_eq!(result.action, OpencodeInstallAction::Registered);
        let written = d.file(CONFIG).unwrap();
        assert!(written.starts_with('\u{feff}'));
        let parsed = parse_json(&written[3..]);
        assert_eq!(
            parsed["providers"]["other"]["name"].as_str().unwrap(),
            "Other"
        );
        assert!(parsed["providers"]["phantombot"]["models"]["omar"].is_object());
    }

    #[test]
    fn bom_prefixed_config_that_is_current_reports_current() {
        let d = FakeDeps::with_files(&[], &["/home/tester/.config/opencode"]);
        let personas = vec!["omar".to_string()];
        let first = install_opencode(opts(&d, "/usr/local/bin/phantombot", &personas));
        assert_eq!(first.action, OpencodeInstallAction::Registered);
        let without_bom = d.file(CONFIG).unwrap();
        d.files
            .borrow_mut()
            .insert(CONFIG.to_string(), format!("\u{feff}{without_bom}"));
        let second = install_opencode(opts(&d, "/usr/local/bin/phantombot", &personas));
        assert_eq!(second.action, OpencodeInstallAction::Current);
    }

    #[test]
    fn warns_about_v1_singular_provider_block() {
        let d = FakeDeps::with_files(
            &[(
                CONFIG,
                r#"{ "provider": { "phantombot": { "npm": "x" } } }"#,
            )],
            &["/home/tester/.config/opencode"],
        );
        let personas = vec!["omar".to_string()];
        let result = install_opencode(opts(&d, "/usr/local/bin/phantombot", &personas));
        assert_eq!(result.action, OpencodeInstallAction::Registered);
        assert!(result
            .legacy_key_warning
            .as_ref()
            .unwrap()
            .contains("providers"));
        let parsed = parse_json(&d.file(CONFIG).unwrap());
        assert_eq!(
            parsed["provider"]["phantombot"]["npm"].as_str().unwrap(),
            "x"
        );
        assert!(parsed["providers"]["phantombot"]["models"]["omar"].is_object());
    }

    #[test]
    fn repair_false_reports_drift_without_writing() {
        let d = FakeDeps::with_files(&[], &["/home/tester/.config/opencode"]);
        let personas = vec!["omar".to_string()];
        let mut options = opts(&d, "/usr/local/bin/phantombot", &personas);
        options.repair = Some(false);
        let result = install_opencode(options);
        assert_eq!(result.action, OpencodeInstallAction::Registered);
        assert!(result.message.contains("repair is off"));
        assert!(d.writes().is_empty());
        assert!(d.file(CONFIG).is_none());
    }

    #[test]
    fn describe_and_print_map_outcomes_to_lines() {
        struct Capture(RefCell<String>);
        impl WriteSink for Capture {
            fn write(&self, chunk: &str) {
                self.0.borrow_mut().push_str(chunk);
            }
        }
        let out = Capture(RefCell::new(String::new()));
        let err = Capture(RefCell::new(String::new()));
        let result = InstallOpencodeResult {
            code: 0,
            action: OpencodeInstallAction::Current,
            config_path: CONFIG.to_string(),
            module_path: MODULE.to_string(),
            message: "already registered in x".to_string(),
            legacy_key_warning: Some("legacy".to_string()),
        };
        print_opencode_install(&result, &out, &err);
        assert_eq!(
            out.0.borrow().as_str(),
            format!("OpenCode: already registered ({CONFIG}).\n")
        );
        assert_eq!(err.0.borrow().as_str(), "  warning: legacy\n");

        let not_detected = InstallOpencodeResult {
            code: 0,
            action: OpencodeInstallAction::NotDetected,
            config_path: String::new(),
            module_path: MODULE.to_string(),
            message: String::new(),
            legacy_key_warning: None,
        };
        assert!(describe_opencode_install(&not_detected).contains("OpenCode not detected"));
    }

    #[test]
    fn provider_asset_matches_the_ts_sha256() {
        use sha2::{Digest, Sha256};
        let digest = format!("{:x}", Sha256::digest(OPENCODE_PROVIDER_SOURCE.as_bytes()));
        assert_eq!(digest, OPENCODE_PROVIDER_SHA256);
        assert_eq!(opencode_provider_sha256(), OPENCODE_PROVIDER_SHA256);
        assert_eq!(opencode_provider_source(), OPENCODE_PROVIDER_SOURCE);
        assert_eq!(OPENCODE_PROVIDER_FILENAME, "index.mjs");
    }

    #[test]
    fn crlf_config_keeps_crlf_on_insert() {
        let original = "{\r\n  \"theme\": \"system\"\r\n}\r\n";
        let d = FakeDeps::with_files(&[(CONFIG, original)], &["/home/tester/.config/opencode"]);
        let personas = vec!["omar".to_string()];
        let result = install_opencode(opts(&d, "/usr/local/bin/phantombot", &personas));
        assert_eq!(result.action, OpencodeInstallAction::Registered);
        let written = d.file(CONFIG).unwrap();
        assert!(written.contains("\r\n"));
        assert!(!written.replace("\r\n", "").contains('\n'));
        let parsed = parse_json(&written);
        assert!(parsed["providers"]["phantombot"].is_object());
        assert_eq!(parsed["theme"].as_str().unwrap(), "system");
    }

    #[test]
    fn non_object_providers_or_root_is_an_error_like_jsonc_modify() {
        // jsonc-parser's `modify` throws for every one of these; installOpencode
        // catches the throw as `{ code: 1, action: "error", configPath: "" }`
        // after the module is staged and the config dir is created, with the
        // config file left untouched.
        let cases = [
            (
                r#"{ "providers": [] }"#,
                "Can not add index to parent of type array",
            ),
            (
                r#"{ "providers": "x" }"#,
                "Can not add index to parent of type string",
            ),
            (
                r#"{ "providers": 5 }"#,
                "Can not add index to parent of type number",
            ),
            (
                r#"{ "providers": null }"#,
                "Can not add index to parent of type null",
            ),
            (
                r#"{ "providers": true }"#,
                "Can not add index to parent of type boolean",
            ),
            ("[]", "Can not add index to parent of type array"),
            ("123", "Can not add index to parent of type number"),
            (r#""str""#, "Can not add index to parent of type string"),
            ("null", "Can not add index to parent of type null"),
        ];
        for (body, message) in cases {
            let d = FakeDeps::with_files(&[(CONFIG, body)], &["/home/tester/.config/opencode"]);
            let personas = vec!["omar".to_string()];
            let result = install_opencode(opts(&d, "/usr/local/bin/phantombot", &personas));
            assert_eq!(result.action, OpencodeInstallAction::Error, "body: {body}");
            assert_eq!(result.code, 1, "body: {body}");
            assert_eq!(result.config_path, "", "body: {body}");
            assert_eq!(result.message, message, "body: {body}");
            assert_eq!(d.file(CONFIG).unwrap(), body, "body: {body}");
            assert_eq!(d.writes(), vec![MODULE.to_string()], "body: {body}");
        }
    }

    #[test]
    fn parse_errors_match_jsonc_parser_codes_and_offsets() {
        // Every row was computed with the repo's `jsonc-parser`:
        //   parse(body, errors, { allowTrailingComma: true, disallowComments: false })
        //   printParseErrorCode(errors[0].error) + '@' + errors[0].offset
        let cases: [(&str, &str, usize); 34] = [
            (r#"{ "a": }"#, "ValueExpected", 7),
            (r#"{ "a": 1. }"#, "UnexpectedEndOfNumber", 7),
            (r#"{ "a": 1e }"#, "UnexpectedEndOfNumber", 7),
            (r#"{ "a": 1e+ }"#, "UnexpectedEndOfNumber", 7),
            (r#"{ "a": 0. }"#, "UnexpectedEndOfNumber", 7),
            (r#"{ "a": - }"#, "InvalidSymbol", 7),
            (r#"{ "a": "unterminated }"#, "UnexpectedEndOfString", 7),
            ("{ \"a\": \"line\nbreak\"}", "UnexpectedEndOfString", 7),
            (r#"{ "a": 1 "b": 2 }"#, "CommaExpected", 9),
            ("{ \"a\": 1 } trailing", "InvalidSymbol", 11),
            ("", "ValueExpected", 0),
            ("  \n  ", "ValueExpected", 5),
            ("{\"a\": \"\u{1}\"}", "InvalidCharacter", 6),
            (r#"{ "a": 01 }"#, "CommaExpected", 8),
            (r#"{ a: 1 }"#, "InvalidSymbol", 2),
            (r#"{ "a": tru }"#, "InvalidSymbol", 7),
            (r#"{ "a": truefalse }"#, "InvalidSymbol", 7),
            (r#"[1, 2"#, "CloseBracketExpected", 5),
            (r#"{ "a": /* unclosed }"#, "UnexpectedEndOfComment", 7),
            (
                r#"{ "providers": { "phantombot": { } "#,
                "CloseBraceExpected",
                35,
            ),
            (r#"{ "a": 1,, }"#, "PropertyNameExpected", 9),
            (r#"{ "a": [1,,] }"#, "ValueExpected", 10),
            (r#"{"a":"\q"}"#, "InvalidEscapeCharacter", 5),
            (r#"{"a":"\u12"}"#, "InvalidUnicode", 5),
            // UTF-16 offsets, as JavaScript counts them
            ("// 😀 comment\n{ \"a\": }", "ValueExpected", 21),
            ("{\"é\": tru }", "InvalidSymbol", 6),
            ("{\"a\": \"éé\" \"b\": 1}", "CommaExpected", 11),
            (r#"{"a": tru"#, "InvalidSymbol", 6),
            ("{ \"a\": 1 } /* unclosed", "UnexpectedEndOfComment", 11),
            (r#"{ "a": 1 ]"#, "CommaExpected", 9),
            (r#"{ "a" 1 }"#, "ColonExpected", 6),
            (r#"{ "a": 1, } x"#, "InvalidSymbol", 12),
            ("-", "InvalidSymbol", 0),
            ("\"x", "UnexpectedEndOfString", 0),
        ];
        for (body, code, offset) in cases {
            let err = parse_document(body).expect_err("must fail like jsonc-parser");
            assert_eq!(
                (err.code.as_str(), err.offset),
                (code, offset),
                "body: {body:?}"
            );
        }
    }

    #[test]
    fn parse_accepts_comments_trailing_commas_and_clean_documents() {
        let commented = r#"{ "a": 1 } // ok"#;
        let v = parse_json(commented);
        assert_eq!(v["a"], serde_json::json!(1));

        let trailing = "{ \"a\": 1, }";
        assert_eq!(parse_json(trailing)["a"], serde_json::json!(1));

        let both = "{\n  // comment\n  /* block */\n  \"providers\": { \"phantombot\": { } },\n}";
        assert!(parse_json(both)["providers"]["phantombot"].is_object());

        assert_eq!(parse_json("{}"), serde_json::json!({}));
        assert_eq!(parse_json("[]"), serde_json::json!([]));
        assert_eq!(parse_json("true"), serde_json::json!(true));
        assert_eq!(
            parse_json(r#""escaped \u0041""#),
            serde_json::json!("escaped A")
        );

        for body in [
            r#"["😀", ]"#,
            "{ \"a\": [1, 2,] }",
            r#"{ "a": -0 }"#,
            r#"{ "a": 1e+2 }"#,
            r#"{ "a": 1E2 }"#,
            r#"{ "a": 1e-2 }"#,
            r#"{ "a": "\"" }"#,
            r#"{ "a": 1, /* x */ "b": 2 }"#,
            r#"{"a": "\uD83D\uDE00" }"#,
            "0",
        ] {
            parse_document(body).unwrap_or_else(|e| panic!("{body}: {}@{}", e.code, e.offset));
        }
    }

    #[test]
    fn trailing_comma_config_is_accepted() {
        let d = FakeDeps::with_files(
            &[(CONFIG, "{\n  \"theme\": \"system\",\n}\n")],
            &["/home/tester/.config/opencode"],
        );
        let personas = vec!["omar".to_string()];
        let result = install_opencode(opts(&d, "/usr/local/bin/phantombot", &personas));
        assert_eq!(result.action, OpencodeInstallAction::Registered);
        let parsed = parse_json(&d.file(CONFIG).unwrap());
        assert!(parsed["providers"]["phantombot"].is_object());
    }
}
