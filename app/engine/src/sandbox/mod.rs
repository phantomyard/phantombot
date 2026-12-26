//! The untrusted-command sandbox (src/security/sandbox.ts and
//! src/security/workspace.ts): the OS boundary is the only thing that makes
//! arbitrary repository code safe to run.
//!
//! The owner's model (GHSA-w7w8): the turn's scratch workspace is the ONLY
//! writable directory. Read-only: tool dirs (`~/.local/bin`), SSH PUBLIC keys,
//! the tool logins (`~/.gitconfig`, `~/.git-credentials`, `~/.config` minus the
//! runtime's own folders and browser profiles). Everything else in the home
//! folder — every persona folder (identity.json, the vault, prompts, config,
//! policy) — stays unreachable. Untrusted turns get the whole vault (the
//! judge is the guard), but a secret may never take a fixed or loader name.
//!
//! This module holds the platform-neutral half: host paths, the seatbelt
//! profile, the clean environment and the secret/context filters. The Linux
//! launcher (Landlock + seccomp) and the process runner follow.

pub mod broker;
pub mod host;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
pub mod linux_notify;
pub mod mcp_server;
pub mod policy;
pub mod runner;
pub mod sandbox_cli;
pub mod session;
pub mod task_capability;
pub mod windows;
pub mod windows_scratch;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;

use crate::paths;
use crate::turn::env::process_env;

/// The clean self-exec subcommand that confines and execs the command.
pub const SANDBOX_SUBCOMMAND: &str = "__sandbox_exec";

/// Runtime-set (PHANTOMBOT_ is a reserved secret prefix): host read-only paths.
pub const ENV_SANDBOX_READ: &str = "PHANTOMBOT_SANDBOX_READ";

/// The user's own tool logins, read-only, so `gh` and `git` authenticate in a
/// sandboxed turn exactly as they do in a trusted one (no extra vault names).
/// `~/.config` is mirrored too, per child: see [`sandbox_config_entries`].
pub const SANDBOX_TOOL_LOGINS: [[&str; 1]; 2] = [[".gitconfig"], [".git-credentials"]];

/// `~/.config` children that are never mirrored: the runtime's own state.
pub const SANDBOX_HIDDEN_CONFIG: [&str; 2] = ["phantombot", "phantomchat"];

/// Files only a Chromium/Electron profile has (cookies, web storage).
const BROWSER_MARKERS: [&str; 5] = [
    "Local State",
    "Cookies",
    "Network/Cookies",
    "Local Storage",
    "Session Storage",
];

/// Host paths a sandboxed command may READ (never write).
#[derive(Debug, Clone, Default)]
pub struct SandboxHostPaths {
    /// Files or directories, absolute. Missing ones are skipped.
    pub read: Vec<String>,
    /// Directories appended to PATH (each must also be in `read`).
    pub path: Vec<String>,
    /// The real home. `read` entries below it are linked at the same relative
    /// path in the sandbox's neutral HOME, so `~/.ssh/id.pub` works inside.
    pub home: Option<String>,
}

/// The fixed variable names for the turn context a trusted turn's tools see.
pub const SANDBOX_CONTEXT_ENV: [(&str, &str); 4] = [
    ("persona", "PHANTOMBOT_PERSONA"),
    ("conversation", "PHANTOMBOT_CONVERSATION"),
    ("turnId", "PHANTOMBOT_TURN_ID"),
    ("session", "PHANTOMBOT_SECURITY_SESSION"),
];

/// The turn context (persona, conversation, turn, session), runtime-supplied,
/// never model input. `session` lets `phantombot` inside the sandbox reach
/// memory and notify through the session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxContext {
    pub persona: Option<String>,
    pub conversation: Option<String>,
    pub turn_id: Option<String>,
    pub session: Option<String>,
}

impl SandboxContext {
    fn from_env_map(env: &BTreeMap<String, String>) -> Self {
        let get = |name: &str| env.get(name).filter(|v| !v.is_empty()).cloned();
        SandboxContext {
            persona: get("PHANTOMBOT_PERSONA"),
            conversation: get("PHANTOMBOT_CONVERSATION"),
            turn_id: get("PHANTOMBOT_TURN_ID"),
            session: get("PHANTOMBOT_SECURITY_SESSION"),
        }
    }
}

/// `sandboxContextFromEnv`.
pub fn sandbox_context_from_env(env: &BTreeMap<String, String>) -> SandboxContext {
    SandboxContext::from_env_map(env)
}

/// The persona secrets a sandboxed command may see, runtime-supplied.
pub type SandboxSecrets = BTreeMap<String, String>;

fn browser_marker_paths(dir: &Path) -> [PathBuf; 5] {
    let mut out: [PathBuf; 5] = Default::default();
    for (i, m) in BROWSER_MARKERS.iter().enumerate() {
        let mut parts = m.split('/');
        let mut p = dir.to_path_buf();
        if let Some(first) = parts.next() {
            p.push(first);
        }
        for rest in parts {
            p.push(rest);
        }
        out[i] = p;
    }
    out
}

/// A Chromium/Electron profile (browsers, Electron apps), at the folder itself
/// or one level down (`BraveSoftware/Brave-Browser`): cookies are live web
/// sessions, which are not in the vault, so they stay hidden.
fn is_browser_profile(dir: &Path) -> bool {
    let marked = |d: &Path| browser_marker_paths(d).iter().any(|p| p.exists());
    if marked(dir) {
        return true;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false; // a file, or unreadable: nothing to hide inside
    };
    entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .any(|e| marked(&e.path()))
}

/// Every child of `~/.config`, read-only, except the runtime's own folders and
/// browser profiles. Enumerated rather than listed, so a new tool's login
/// (gog, gcloud, helm, ...) works without anyone maintaining a list. Each
/// child is its own read rule because Landlock cannot hide a folder inside an
/// allowed one.
pub fn sandbox_config_entries(home: &Path) -> Vec<String> {
    let config = home.join(".config");
    let Ok(entries) = std::fs::read_dir(&config) else {
        return Vec::new();
    };
    let hidden: Vec<String> = SANDBOX_HIDDEN_CONFIG
        .iter()
        .map(|n| n.to_string())
        .collect();
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !hidden.iter().any(|h| h.eq_ignore_ascii_case(n)))
        .map(|n| config.join(n).to_string_lossy().into_owned())
        .filter(|p| !is_browser_profile(Path::new(p)))
        .collect();
    names.sort();
    names
}

/// The owner's model (GHSA-w7w8): the only WRITABLE directory is the turn's
/// scratch workspace. Read-only: ~/.local/bin, SSH PUBLIC keys, the tool
/// logins above and ~/.config (minus the runtime's own folders and browser
/// profiles). Everything else in the home folder, including every persona
/// folder (so identity.json, the vault, prompts, config and policy), stays
/// unreachable.
pub fn default_sandbox_host_paths(home: &Path) -> SandboxHostPaths {
    let bin = home.join(".local").join("bin");
    let ssh = home.join(".ssh");
    let mut pub_keys: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&ssh) {
        for e in entries.filter_map(|e| e.ok()) {
            if let Some(name) = e.file_name().to_str() {
                if name.ends_with(".pub") {
                    pub_keys.push(e.path().to_string_lossy().into_owned());
                }
            }
        }
    }
    let mut read: Vec<String> = vec![bin.to_string_lossy().into_owned()];
    read.extend(pub_keys);
    for entry in SANDBOX_TOOL_LOGINS {
        let mut p = home.to_path_buf();
        for part in entry {
            p.push(part);
        }
        read.push(p.to_string_lossy().into_owned());
    }
    read.extend(sandbox_config_entries(home));
    SandboxHostPaths {
        read,
        path: vec![bin.to_string_lossy().into_owned()],
        home: Some(home.to_string_lossy().into_owned()),
    }
}

/// `encodeReadPaths`: the runtime passes resolved read paths to the launcher
/// through the environment, newline separated.
pub fn encode_read_paths(paths_list: &[String]) -> Result<String, &'static str> {
    for p in paths_list {
        let abs = Path::new(p).is_absolute();
        let ctrl = p.chars().any(|c| (c as u32) <= 0x1f);
        if !abs || ctrl {
            return Err("invalid sandbox read path");
        }
    }
    Ok(paths_list.join("\n"))
}

fn seatbelt_string(s: &str) -> Result<String, &'static str> {
    if s.chars().any(|c| (c as u32) <= 0x1f) {
        return Err("invalid sandbox path");
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c => out.push(c),
        }
    }
    out.push('"');
    Ok(out)
}

/// The macOS seatbelt profile: default deny, the system runtime paths, the
/// workspace read+write, the extra read paths, the network and the dyld/git
/// shims.
pub fn seatbelt_profile(workspace: &str, read_paths: &[String]) -> Result<String, &'static str> {
    let system = [
        "/System/Library",
        "/System/Cryptexes",
        "/System/Volumes/Preboot/Cryptexes",
        "/usr/bin",
        "/usr/sbin",
        "/usr/lib",
        "/usr/libexec",
        "/usr/share",
        "/bin",
        "/sbin",
        "/Library/Apple",
        "/private/var/db/dyld",
    ];
    let mut runtime_paths = Vec::new();
    for p in system {
        runtime_paths.push(format!("(subpath {})", seatbelt_string(p)?));
    }
    let runtime_paths = runtime_paths.join(" ");
    let extra: String = read_paths
        .iter()
        .map(|p| {
            seatbelt_string(p)
                .map(|s| format!("\n(allow file-read* file-map-executable (subpath {s}))"))
        })
        .collect::<Result<String, &'static str>>()?;
    Ok(format!(
        "(version 1)(deny default)\n\
(allow process-exec process-fork sysctl-read)\n\
(allow process-info-pidinfo (target self))\n\
(allow file-read-metadata)\n\
; dyld ignition opens the root directory before resolving its system cache.\n\
; A literal directory grant does not allow reading any of its children.\n\
(allow file-read* (literal \"/\"))\n\
(allow signal (target self))\n\
(allow mach-lookup (global-name \"com.apple.logd\") (global-name \"com.apple.system.logger\") (global-name \"com.apple.system.opendirectoryd.libinfo\"))\n\
(allow file-read* file-map-executable {runtime_paths})\n\
(allow file-read* (literal \"/dev/random\") (literal \"/dev/urandom\") (literal \"/private/etc/localtime\") (literal \"/private/etc/passwd\"))\n\
(allow file-read* file-write* (literal \"/dev/null\"))\n\
(allow file* (subpath {workspace})){extra}\n\
; GHSA-w7w8: untrusted turns need the network (git, gh, APIs) and DNS/TLS.\n\
(allow network*)\n\
(allow mach-lookup (global-name \"com.apple.dnssd.service\") (global-name \"com.apple.trustd\") (global-name \"com.apple.trustd.agent\") (global-name \"com.apple.SecurityServer\") (global-name \"com.apple.SystemConfiguration.configd\") (global-name \"com.apple.SystemConfiguration.DNSConfiguration\"))\n\
(allow file-read* (literal \"/private/etc/hosts\") (literal \"/private/etc/resolv.conf\") (literal \"/private/var/run/resolv.conf\") (literal \"/private/etc/services\") (literal \"/private/etc/protocols\") (literal \"/private/etc/group\") (subpath \"/private/etc/ssl\") (subpath \"/Library/Keychains\") (subpath \"/usr/local\") (subpath \"/opt/homebrew\"))\n\
; /usr/bin/git and friends are xcrun shims into the developer tools.\n\
(allow file-read* file-map-executable (subpath \"/Library/Developer/CommandLineTools\") (regex #\"^/Applications/Xcode[^/]*\\.app/\") (literal \"/private/var/db/xcode_select_link\") (subpath \"/private/var/select\"))",
        workspace = seatbelt_string(workspace)?,
        extra = extra,
    ))
}

/// Neutral launcher home outside the workspace. The launcher resolves global
/// runtime config (bunfig from HOME and XDG_CONFIG_HOME) before confinement,
/// so a model-planted config must not be reachable through those lookups; the
/// confined child cannot write here either, so it holds no cross-run state.
///
/// `mkdtemp(join(tmpdir(), "pb-sandbox-home-"))`: a fresh 0700 directory.
pub fn neutral_sandbox_home() -> std::io::Result<PathBuf> {
    use rand::Rng;
    let base = std::env::temp_dir();
    for _ in 0..1000 {
        let suffix: String = (0..10)
            .map(|_| {
                let n: u8 = rand::rng().random_range(0..36);
                (if n < 10 { b'0' + n } else { b'a' + n - 10 }) as char
            })
            .collect();
        let dir = base.join(format!("pb-sandbox-home-{suffix}"));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not create a neutral sandbox home",
    ))
}

/// `discardSandboxHome`: remove the neutral home tree, ignoring errors.
pub fn discard_sandbox_home(home: &Path) {
    let _ = std::fs::remove_dir_all(home);
}

/// Names a secret may NOT take inside the sandbox: the fixed variables below,
/// and anything a loader or runtime acts on. The Linux/Windows launcher runs
/// before confinement with this env, so a loader variable would act outside
/// the boundary. Everything else in the persona vault passes (GHSA-w7w8:
/// untrusted turns get the whole vault; the judge is the guard).
fn secret_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").unwrap())
}

fn reserved_secret_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(?:LD_|DYLD_|BUN_|NODE_|PHANTOMBOT_|GIT_CONFIG|XDG_)|^(?:PATH|HOME|USERPROFILE|TMPDIR|TMP|TEMP|OPENSSL_CONF|CI|GIT_TERMINAL_PROMPT|LANG|LOCALAPPDATA|APPDATA|SystemRoot|ComSpec|PATHEXT|BASH_ENV|ENV|SHELLOPTS|PS4|IFS)$").unwrap()
    })
}

/// `sandboxSecretEnv`: only well-named, non-reserved, NUL-free secrets survive.
pub fn sandbox_secret_env(secrets: Option<&SandboxSecrets>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in secrets.into_iter().flatten() {
        if !v.contains('\0') && secret_name_re().is_match(k) && !reserved_secret_re().is_match(k) {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

fn exec_bit_ok(p: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(p) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// `Bun.which(name) ?? (basename(process.execPath) == name ? process.execPath)`.
pub fn which_or_self(name: &str) -> Option<PathBuf> {
    let env = process_env();
    let path_var = env.get("PATH").or_else(|| env.get("Path"))?;
    let sep = if cfg!(windows) { ';' } else { ':' };
    for dir in path_var.split(sep).filter(|d| !d.is_empty()) {
        let candidate = Path::new(dir).join(name);
        if exec_bit_ok(&candidate) {
            return Some(candidate);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let stem = exe
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if stem == name {
            return Some(exe);
        }
    }
    None
}

/// Called once on a fresh runtime-owned directory, before any model tool:
/// copies the runtime's own bun/node into `<workspace>/.tools`.
pub fn prepare_sandbox_tools(workspace: &Path) -> std::io::Result<()> {
    let directory = workspace.join(".tools");
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&directory)?;
    for name in ["bun", "node"] {
        if let Some(source) = which_or_self(name) {
            let ext = if cfg!(windows) { ".exe" } else { "" };
            std::fs::copy(&source, directory.join(format!("{name}{ext}")))?;
        }
    }
    Ok(())
}

/// `windowsSystemPath`: System32, Windows PowerShell, and the host PATH entries
/// under the Windows or Program Files folders (git, gh, pwsh, node installs).
/// The launcher recomputes this from the PATH it was given, so it must be
/// idempotent.
pub fn windows_system_path(env: &BTreeMap<String, String>) -> Vec<String> {
    let root = env
        .get("SystemRoot")
        .cloned()
        .unwrap_or_else(|| "C:\\Windows".to_string());
    let bases: Vec<String> = [
        "SystemRoot",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
    ]
    .iter()
    .filter_map(|k| {
        env.get(*k).or(if *k == "SystemRoot" {
            Some(&root)
        } else {
            None
        })
    })
    .map(|b| format!("{}\\", b.trim_end_matches(['\\', '/']).to_ascii_lowercase()))
    .collect();
    let mut out = vec![
        format!("{root}\\System32"),
        format!("{root}\\System32\\WindowsPowerShell\\v1.0"),
    ];
    let mut seen: Vec<String> = out.iter().map(|p| p.to_ascii_lowercase()).collect();
    let path_var = env
        .get("PATH")
        .or_else(|| env.get("Path"))
        .cloned()
        .unwrap_or_default();
    for raw in path_var.split(';') {
        let entry = raw.trim().trim_end_matches(['\\', '/']).to_string();
        let key = entry.to_ascii_lowercase();
        if entry.is_empty() || seen.contains(&key) {
            continue;
        }
        if entry.contains(['%', '"', '\n', '\r']) {
            continue;
        }
        if !bases.iter().any(|b| key.starts_with(b.as_str())) {
            continue;
        }
        seen.push(key);
        out.push(entry);
    }
    out
}

/// Windows PowerShell's built-in and machine-wide module folders only.
pub fn windows_module_path(env: &BTreeMap<String, String>) -> String {
    let root = env
        .get("SystemRoot")
        .cloned()
        .unwrap_or_else(|| "C:\\Windows".to_string());
    let mut out = vec![format!(
        "{root}\\System32\\WindowsPowerShell\\v1.0\\Modules"
    )];
    if let Some(pf) = env.get("ProgramFiles").filter(|v| !v.is_empty()) {
        out.push(format!("{pf}\\WindowsPowerShell\\Modules"));
    }
    out.join(";")
}

const WINDOWS_MACHINE_ENV: [&str; 19] = [
    "SystemDrive",
    "windir",
    "ProgramData",
    "ALLUSERSPROFILE",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "CommonProgramFiles",
    "CommonProgramFiles(x86)",
    "CommonProgramW6432",
    "PUBLIC",
    "COMPUTERNAME",
    "OS",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_IDENTIFIER",
    "PROCESSOR_LEVEL",
    "PROCESSOR_REVISION",
    "PATHEXT",
];

fn windows_machine_env(env: &BTreeMap<String, String>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for key in WINDOWS_MACHINE_ENV {
        if let Some(v) = env.get(key) {
            if !v.is_empty() && !v.contains(['\0', '\n', '\r']) {
                out.push((key.to_string(), v.clone()));
            }
        }
    }
    out
}

fn context_value_ok(v: &str) -> bool {
    !v.contains(['\0', '\n', '\r'])
}

/// The fixed variables, plus the persona's secrets when the runtime passes
/// them. No ambient proxy, loader, shell-startup or engine variable survives,
/// and no secret can override a fixed variable.
pub fn sandbox_environment(
    workspace: &str,
    home: &str,
    secrets: Option<&SandboxSecrets>,
    extra_path: &[String],
    context: &SandboxContext,
) -> BTreeMap<String, String> {
    let proc = process_env();
    let sep = if cfg!(windows) { ";" } else { ":" };
    let mut env = sandbox_secret_env(secrets);

    let ctx: [(&str, Option<&String>); 4] = [
        ("PHANTOMBOT_PERSONA", context.persona.as_ref()),
        ("PHANTOMBOT_CONVERSATION", context.conversation.as_ref()),
        ("PHANTOMBOT_TURN_ID", context.turn_id.as_ref()),
        ("PHANTOMBOT_SECURITY_SESSION", context.session.as_ref()),
    ];
    for (name, value) in ctx {
        if let Some(v) = value.filter(|v| !v.is_empty() && context_value_ok(v)) {
            env.insert(name.to_string(), v.clone());
        }
    }

    let extra = if extra_path.is_empty() {
        String::new()
    } else {
        format!("{sep}{}", extra_path.join(sep))
    };
    let ws_tools = length_join(workspace, ".tools");
    let path = if cfg!(windows) {
        format!("{};{ws_tools}{extra}", windows_system_path(&proc).join(";"))
    } else {
        format!(
            "{}/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin:{ws_tools}{extra}",
            if cfg!(target_os = "macos") {
                "/opt/homebrew/bin:"
            } else {
                ""
            }
        )
    };
    let tmp = length_join(workspace, ".tmp");
    let git_global = Path::new(home).join(".gitconfig");
    let git_config_global = if git_global.exists() {
        git_global.to_string_lossy().into_owned()
    } else if cfg!(windows) {
        "NUL".to_string()
    } else {
        "/dev/null".to_string()
    };

    env.insert("PHANTOMBOT_SCRATCH".to_string(), workspace.to_string());
    env.insert("PATH".to_string(), path);
    env.insert("HOME".to_string(), home.to_string());
    env.insert("USERPROFILE".to_string(), home.to_string());
    env.insert("TMPDIR".to_string(), tmp.clone());
    env.insert("TMP".to_string(), tmp.clone());
    env.insert("TEMP".to_string(), tmp);
    env.insert(
        "BUN_INSTALL_CACHE_DIR".to_string(),
        length_join(
            &length_join(&length_join(workspace, ".bun"), "install"),
            "cache",
        ),
    );
    env.insert("XDG_CACHE_HOME".to_string(), length_join(home, ".cache"));
    env.insert("XDG_CONFIG_HOME".to_string(), length_join(home, ".config"));
    env.insert(
        "OPENSSL_CONF".to_string(),
        if cfg!(windows) { "NUL" } else { "/dev/null" }.to_string(),
    );
    env.insert("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string());
    env.insert("GIT_CONFIG_GLOBAL".to_string(), git_config_global);
    env.insert("CI".to_string(), "1".to_string());
    env.insert("GIT_TERMINAL_PROMPT".to_string(), "0".to_string());
    env.insert("LANG".to_string(), "C.UTF-8".to_string());
    if cfg!(windows) {
        let system_root = proc
            .get("SystemRoot")
            .cloned()
            .unwrap_or_else(|| "C:\\Windows".to_string());
        env.insert(
            "LOCALAPPDATA".to_string(),
            proc.get("LOCALAPPDATA")
                .cloned()
                .unwrap_or_else(|| length_join(home, ".local")),
        );
        env.insert("APPDATA".to_string(), length_join(home, ".config"));
        env.insert("SystemRoot".to_string(), system_root.clone());
        env.insert(
            "ComSpec".to_string(),
            format!("{system_root}\\System32\\cmd.exe"),
        );
        for (k, v) in windows_machine_env(&proc) {
            env.insert(k, v);
        }
        env.insert("PSModulePath".to_string(), windows_module_path(&proc));
        env.insert("GIT_CONFIG_COUNT".to_string(), "1".to_string());
        env.insert("GIT_CONFIG_KEY_0".to_string(), "safe.directory".to_string());
        env.insert("GIT_CONFIG_VALUE_0".to_string(), "*".to_string());
        env.insert(
            "GIT_DISCOVERY_ACROSS_FILESYSTEM".to_string(),
            "1".to_string(),
        );
    }
    env
}

/// `join(base, name)` as a string with the platform separator.
pub fn length_join(base: &str, name: &str) -> String {
    paths::join(Path::new(base), name)
        .to_string_lossy()
        .into_owned()
}

/// `realpathSync`: the path without links. On Windows also without the `\\?\`
/// that `canonicalize` puts in front, which no program accepts as its working
/// folder.
pub fn real_path(path: impl AsRef<Path>) -> std::io::Result<PathBuf> {
    let real = std::fs::canonicalize(path)?;
    if cfg!(windows) {
        let plain = windows::strip_verbatim_prefix(&real.to_string_lossy());
        return Ok(PathBuf::from(plain));
    }
    Ok(real)
}

/// Resolved, existing, absolute paths only (a symlink grants its target).
pub fn resolve_read_paths(paths_list: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in paths_list {
        let path = Path::new(p);
        if !path.is_absolute() {
            continue;
        }
        if std::fs::metadata(path).is_err() {
            continue;
        }
        if let Ok(r) = std::fs::canonicalize(path) {
            let s = r.to_string_lossy().into_owned();
            if !out.contains(&s) {
                out.push(s);
            }
        }
    }
    out
}

/// `~/x` inside = the granted host path; only for paths below the real home.
pub fn link_home_paths(neutral: &Path, real_home: &Path, paths_list: &[String]) {
    for p in paths_list {
        let path = Path::new(p);
        let Ok(rel) = path.strip_prefix(real_home) else {
            continue;
        };
        if rel.as_os_str().is_empty() || rel.starts_with("..") || rel.is_absolute() {
            continue;
        }
        if std::fs::metadata(path).is_err() {
            continue;
        }
        let at = neutral.join(rel);
        if let Some(parent) = at.parent() {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            if builder.create(parent).is_err() {
                continue;
            }
        }
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(path, &at).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(path, &at)
            .or_else(|_| std::os::windows::fs::symlink_dir(path, &at))
            .is_ok();
        let _ = linked;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn secrets(pairs: &[(&str, &str)]) -> SandboxSecrets {
        map(pairs)
    }

    #[test]
    fn sandbox_has_only_an_explicit_clean_environment() {
        let env = sandbox_environment("/work", "/neutral", None, &[], &SandboxContext::default());
        for k in [
            "GITHUB_TOKEN",
            "PHANTOMBOT_ESCORT",
            "NODE_OPTIONS",
            "HTTP_PROXY",
        ] {
            assert!(!env.contains_key(k), "{k} must not leak");
        }
        assert_eq!(env["HOME"], "/neutral");
        assert_eq!(env["XDG_CONFIG_HOME"], "/neutral/.config");
        assert_eq!(env["XDG_CACHE_HOME"], "/neutral/.cache");
        assert_eq!(env["PHANTOMBOT_SCRATCH"], "/work");
        assert_eq!(env["CI"], "1");
        assert_eq!(env["GIT_TERMINAL_PROMPT"], "0");
        assert_eq!(env["LANG"], "C.UTF-8");
    }

    #[test]
    fn sandbox_env_carries_secrets_but_never_reserved_names() {
        let s = secrets(&[
            ("GH_TOKEN", "gh-secret"),
            ("LD_PRELOAD", "/evil.so"),
            ("NODE_OPTIONS", "--require /evil"),
            ("BUN_OPTIONS", "--preload /evil"),
            ("PATH", "/evil"),
            ("HOME", "/evil"),
            ("PHANTOMBOT_SECURITY_SESSION", "x"),
            ("BAD-NAME", "x"),
        ]);
        let env = sandbox_environment(
            "/work",
            "/neutral",
            Some(&s),
            &[],
            &SandboxContext::default(),
        );
        assert_eq!(env["GH_TOKEN"], "gh-secret");
        for k in [
            "LD_PRELOAD",
            "NODE_OPTIONS",
            "BUN_OPTIONS",
            "PHANTOMBOT_SECURITY_SESSION",
            "BAD-NAME",
        ] {
            assert!(!env.contains_key(k), "{k} must be refused");
        }
        assert_eq!(env["HOME"], "/neutral");
        assert!(!env["PATH"].contains("/evil"));
    }

    #[cfg(not(windows))]
    #[test]
    fn sandbox_path_includes_usr_local_bin() {
        let env = sandbox_environment("/work", "/neutral", None, &[], &SandboxContext::default());
        let parts: Vec<&str> = env["PATH"].split(':').collect();
        assert!(parts.contains(&"/usr/local/bin"));
        assert!(parts.contains(&"/work/.tools"));
    }

    #[test]
    fn sandbox_env_carries_trusted_turn_context() {
        let s = secrets(&[("PHANTOMBOT_PERSONA", "evil")]);
        let ctx = SandboxContext {
            persona: Some("robbie".into()),
            conversation: Some("tick:1".into()),
            turn_id: Some("t-1".into()),
            session: Some("{\"url\":\"x\"}".into()),
        };
        let env = sandbox_environment("/work", "/neutral", Some(&s), &[], &ctx);
        assert_eq!(env["PHANTOMBOT_PERSONA"], "robbie");
        assert_eq!(env["PHANTOMBOT_CONVERSATION"], "tick:1");
        assert_eq!(env["PHANTOMBOT_TURN_ID"], "t-1");
        assert_eq!(env["PHANTOMBOT_SECURITY_SESSION"], "{\"url\":\"x\"}");
        assert_eq!(env["PHANTOMBOT_SCRATCH"], "/work");
        assert_eq!(
            env["GIT_CONFIG_GLOBAL"],
            if cfg!(windows) { "NUL" } else { "/dev/null" }
        );
        // A secret cannot pose as context.
        let env = sandbox_environment(
            "/work",
            "/neutral",
            Some(&s),
            &[],
            &SandboxContext::default(),
        );
        assert!(!env.contains_key("PHANTOMBOT_PERSONA"));
    }

    #[test]
    fn context_from_env_reads_only_the_fixed_names() {
        let env = map(&[
            ("PHANTOMBOT_PERSONA", "p1"),
            ("PHANTOMBOT_TURN_ID", "t9"),
            ("OTHER", "x"),
        ]);
        let ctx = sandbox_context_from_env(&env);
        assert_eq!(ctx.persona.as_deref(), Some("p1"));
        assert_eq!(ctx.turn_id.as_deref(), Some("t9"));
        assert_eq!(ctx.conversation, None);
        assert_eq!(ctx.session, None);
    }

    #[test]
    fn config_entries_mirror_minus_runtime_and_browser_profiles() {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join(".config");
        for d in [
            "gogcli",
            "gh/sub",
            "phantombot",
            "PhantomChat",
            "chromium",
            "obsidian",
            "Electron/Local Storage",
            "BraveSoftware/Brave-Browser",
        ] {
            std::fs::create_dir_all(config.join(d)).unwrap();
        }
        std::fs::write(config.join("chromium").join("Local State"), "{}").unwrap();
        std::fs::write(config.join("obsidian").join("obsidian.json"), "{}").unwrap();
        std::fs::write(
            config
                .join("BraveSoftware/Brave-Browser")
                .join("Local State"),
            "{}",
        )
        .unwrap();
        std::fs::write(config.join("mimeapps.list"), "").unwrap();
        let prefix = config.to_string_lossy().len() + 1;
        let names: Vec<String> = sandbox_config_entries(home.path())
            .iter()
            .map(|p| p[prefix..].to_string())
            .collect();
        assert_eq!(names, vec!["gh", "gogcli", "mimeapps.list", "obsidian"]);
        let host = default_sandbox_host_paths(home.path());
        assert!(host
            .read
            .contains(&config.join("gogcli").to_string_lossy().into_owned()));
        // A missing ~/.config is an empty list, not an error.
        let fresh = tempfile::tempdir().unwrap();
        assert!(sandbox_config_entries(fresh.path()).is_empty());
    }

    #[test]
    fn default_host_paths_grant_local_bin_and_only_public_ssh_keys() {
        let home = tempfile::tempdir().unwrap();
        let ssh = home.path().join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(ssh.join("id_ed25519"), "PRIVATE").unwrap();
        std::fs::write(ssh.join("id_ed25519.pub"), "ssh-ed25519 PUB").unwrap();
        let paths = default_sandbox_host_paths(home.path());
        assert_eq!(
            paths.read,
            vec![
                home.path()
                    .join(".local/bin")
                    .to_string_lossy()
                    .into_owned(),
                ssh.join("id_ed25519.pub").to_string_lossy().into_owned(),
                home.path()
                    .join(".gitconfig")
                    .to_string_lossy()
                    .into_owned(),
                home.path()
                    .join(".git-credentials")
                    .to_string_lossy()
                    .into_owned(),
            ]
        );
        assert_eq!(
            paths.path,
            vec![home
                .path()
                .join(".local/bin")
                .to_string_lossy()
                .into_owned()]
        );
    }

    #[test]
    fn encode_read_paths_requires_absolute_control_free_paths() {
        assert_eq!(
            encode_read_paths(&["/a".into(), "/b".into()]).unwrap(),
            "/a\n/b"
        );
        assert!(encode_read_paths(&["relative".into()]).is_err());
        assert!(encode_read_paths(&["/a\nb".into()]).is_err());
    }

    #[test]
    fn seatbelt_profile_denies_by_default_and_grants_workspace_and_reads() {
        let p = seatbelt_profile("/work", &["/home/u/.local/bin".into()]).unwrap();
        assert!(p.starts_with("(version 1)(deny default)"));
        assert!(p.contains("(allow file* (subpath \"/work\"))"));
        assert!(
            p.contains("\n(allow file-read* file-map-executable (subpath \"/home/u/.local/bin\"))")
        );
        assert!(p.contains("(allow network*)"));
        // A control character in a path is impossible to express safely.
        assert!(seatbelt_profile("/wo\nrk", &[]).is_err());
        // No extra reads: no extra rule lines.
        let plain = seatbelt_profile("/work", &[]).unwrap();
        assert!(!plain.contains("\n(allow file-read* file-map-executable (subpath \"/h"));
    }

    #[test]
    fn neutral_home_is_fresh_private_and_discardable() {
        let home = neutral_sandbox_home().unwrap();
        assert!(home.exists());
        let name = home.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("pb-sandbox-home-"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&home).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
        let second = neutral_sandbox_home().unwrap();
        assert_ne!(home, second);
        discard_sandbox_home(&home);
        discard_sandbox_home(&second);
        assert!(!home.exists());
    }

    #[test]
    fn link_home_paths_links_only_below_the_real_home() {
        let real = tempfile::tempdir().unwrap();
        let neutral = tempfile::tempdir().unwrap();
        let pubkey = real.path().join("ssh").join("id.pub");
        std::fs::create_dir_all(pubkey.parent().unwrap()).unwrap();
        std::fs::write(&pubkey, "PUB").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("x");
        std::fs::write(&outside_file, "X").unwrap();
        link_home_paths(
            neutral.path(),
            real.path(),
            &[
                pubkey.to_string_lossy().into_owned(),
                outside_file.to_string_lossy().into_owned(),
            ],
        );
        let linked = neutral.path().join("ssh").join("id.pub");
        assert!(linked.exists());
        assert_eq!(std::fs::read_to_string(&linked).unwrap(), "PUB");
        assert!(!neutral.path().join("x").exists());
    }

    #[test]
    fn resolve_read_paths_skips_missing_and_relative_and_dedupes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        std::fs::write(&file, "x").unwrap();
        let p = file.to_string_lossy().into_owned();
        let resolved = resolve_read_paths(&[
            p.clone(),
            p.clone(),
            "relative".into(),
            dir.path().join("missing").to_string_lossy().into_owned(),
        ]);
        assert_eq!(resolved.len(), 1);
        assert_eq!(
            resolved[0],
            std::fs::canonicalize(&file).unwrap().to_string_lossy()
        );
    }

    #[test]
    fn windows_module_path_lists_only_builtin_and_machine_folders() {
        let env = map(&[
            ("SystemRoot", "C:\\Windows"),
            ("ProgramFiles", "C:\\Program Files"),
        ]);
        assert_eq!(
            windows_module_path(&env),
            "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\Modules;C:\\Program Files\\WindowsPowerShell\\Modules"
        );
        let only_root = map(&[("SystemRoot", "C:\\Windows")]);
        assert_eq!(
            windows_module_path(&only_root),
            "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\Modules"
        );
    }

    #[test]
    fn windows_system_path_keeps_only_windows_and_program_files_entries() {
        let env = map(&[
            ("SystemRoot", "C:\\Windows"),
            ("ProgramFiles", "C:\\Program Files"),
            (
                "PATH",
                "C:\\Windows\\System32;C:\\Program Files\\Git\\cmd\\;C:\\Users\\me\\AppData\\Local\\bin;C:\\Program Files\\nodejs;%USERPROFILE%\\x;D:\\tools",
            ),
        ]);
        let path = windows_system_path(&env);
        assert_eq!(
            path,
            vec![
                "C:\\Windows\\System32",
                "C:\\Windows\\System32\\WindowsPowerShell\\v1.0",
                "C:\\Program Files\\Git\\cmd",
                "C:\\Program Files\\nodejs",
            ]
        );
        // Idempotent: the launcher recomputes it from the PATH it was given.
        let mut again = env.clone();
        again.insert("PATH".into(), path.join(";"));
        assert_eq!(windows_system_path(&again), path);
    }

    #[test]
    fn reserved_secret_names_cover_loaders_and_fixed_vars() {
        let re = reserved_secret_re();
        for name in [
            "LD_PRELOAD",
            "ld_library_path",
            "DYLD_INSERT_LIBRARIES",
            "BUN_OPTIONS",
            "NODE_OPTIONS",
            "PHANTOMBOT_SCRATCH",
            "GIT_CONFIG_GLOBAL",
            "XDG_CONFIG_HOME",
            "PATH",
            "HOME",
            "TMPDIR",
            "IFS",
            "BASH_ENV",
        ] {
            assert!(re.is_match(name), "{name} must be reserved");
        }
        for name in ["GH_TOKEN", "OPENROUTER_API_KEY", "MY_VAR"] {
            assert!(!re.is_match(name), "{name} must be allowed");
        }
    }
}
