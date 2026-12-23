//! Boot-start setup for the TUI's Autostart selector — the "survives
//! logged-off" half of autostart, ported from `src/lib/autostartBoot.ts`.
//!
//! Login-level autostart is the historical behaviour (user units /
//! LaunchAgents / logon tasks, no credentials needed); Boot needs platform
//! privileges, so it lives behind this module with every subprocess and secret
//! read injected for tests.
//!
//!   - Linux   → enable-only linger doctrine (Andrew/Robbie, 2026-08-31):
//!     Boot = linger ON (a one-way prerequisite — enabled if
//!     missing, NEVER disabled by phantombot) + the daemon unit
//!     enabled (`systemctl --user enable phantombot.service` — no
//!     sudo). Login = unit disabled + a marked, idempotent start
//!     line in ~/.profile. Off = unit disabled + line removed.
//!     The unit, not linger, is what phantombot stops booting.
//!     Runs as the USER, never root; sudo only ever touches
//!     enable-linger.
//!   - Windows → re-register the persona's task set in password mode via the
//!     same `installPhantombotTasks` machinery `phantombot install`
//!     uses, with the credential validated first.
//!
//! macOS is deliberately NOT here yet: a boot start there means a root-owned
//! LaunchDaemon set (label collisions with the gui agent, duplicate
//! instances, root-owned file writes) — real installer territory. The TUI
//! offers Boot only where it is actually implemented, so the menu never lies.
//!
//! Credential doctrine:
//!   - Linux: the sudo password is used IN MEMORY for the single
//!     `enable-linger` call and NEVER persisted. Vault rows are exported into
//!     every agent turn's environment at daemon start (`loadVaultIntoEnv` has
//!     no allow-list, and `filterAuthEnv` only strips ANTHROPIC- and
//!     CLAUDE_CODE-prefixed keys), so a stored SUDO_PASSWORD would put a
//!     root-escalating credential within reach of anything an agent shells
//!     out to. Nothing on Linux re-reads it — linger is one-shot persistent
//!     state.
//!   - Windows: the account password IS stored (WINDOWS_PASSWORD, default
//!     persona's vault) — task re-registration genuinely re-reads it, and
//!     cli/install.ts already stores it under the same key. If Default moves,
//!     the new default's vault has no credential → the TUI re-prompts;
//!     nothing is silently reused across a default move.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::js;
use crate::paths;
use crate::services::task_scheduler::{
    self, SchtasksRunner, TaskLogon, TaskLogonMode, TaskLogonWithPassword,
};
use crate::vault::store::Vault;

/// How a platform operation turned out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootSetupOutcome {
    Ok,
    /// The credential was explicitly rejected — the caller must re-prompt.
    InvalidCredential(String),
    Failed(String),
}

impl BootSetupOutcome {
    pub fn is_ok(&self) -> bool {
        matches!(self, BootSetupOutcome::Ok)
    }
    pub fn error(&self) -> Option<&str> {
        match self {
            BootSetupOutcome::Ok => None,
            BootSetupOutcome::InvalidCredential(e) | BootSetupOutcome::Failed(e) => Some(e),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnResult {
    pub exit: i32,
    pub stdout: String,
    pub stderr: String,
}

/// The subprocess seam: every sudo/systemctl/loginctl call goes through here so
/// tests inject a fake instead of running commands.
pub trait SpawnRunner {
    fn run(&mut self, argv: &[&str], input: Option<&str>) -> SpawnResult;
}

/// The real subprocess runner (`Bun.spawn`) as a [`SpawnRunner`]. Lives here
/// so every sudo touchpoint in the TUI shares one implementation.
pub struct ProcessSpawnRunner;

impl SpawnRunner for ProcessSpawnRunner {
    fn run(&mut self, argv: &[&str], input: Option<&str>) -> SpawnResult {
        if argv.is_empty() {
            return SpawnResult {
                exit: 127,
                stdout: String::new(),
                stderr: "empty argv".to_string(),
            };
        }
        let mut cmd = std::process::Command::new(argv[0]);
        cmd.args(&argv[1..]);
        cmd.stdin(if input.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        });
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        match cmd.spawn() {
            Ok(mut child) => {
                if let Some(text) = input {
                    if let Some(mut stdin) = child.stdin.take() {
                        let _ = stdin.write_all(text.as_bytes());
                    }
                }
                match child.wait_with_output() {
                    Ok(out) => SpawnResult {
                        exit: out.status.code().unwrap_or(-1),
                        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                    },
                    Err(e) => SpawnResult {
                        exit: 127,
                        stdout: String::new(),
                        stderr: e.to_string(),
                    },
                }
            }
            Err(e) => SpawnResult {
                exit: 127,
                stdout: String::new(),
                stderr: e.to_string(),
            },
        }
    }
}

/// `currentPlatform()` from `lib/platform.ts`, as far as autostart cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Linux,
    Darwin,
    Windows,
    Unsupported,
}

pub fn current_platform() -> Platform {
    if cfg!(target_os = "linux") {
        Platform::Linux
    } else if cfg!(target_os = "macos") {
        Platform::Darwin
    } else if cfg!(target_os = "windows") {
        Platform::Windows
    } else {
        Platform::Unsupported
    }
}

/// Test seam type for the Windows logon-marker reader.
pub type LogonReader = dyn FnMut(&str) -> Option<TaskLogon>;

/// Where boot-level state lives per platform (test seams override).
#[derive(Default)]
pub struct BootStatePaths<'a> {
    pub linger_dir: Option<PathBuf>,
    pub daemon_dir: Option<PathBuf>,
    /// Test seam — override the Linux unit-enabled probe.
    /// Test seam — override the platform branch (default: real host).
    pub platform: Option<Platform>,
    /// Test seam — override the Windows logon-marker reader.
    pub logon_reader: Option<&'a mut LogonReader>,
}

/// Read-only boot-state probe — does the platform ACTUALLY start this persona
/// (or, on Linux/macOS, the host) without a login? No sudo, no elevation
/// anywhere.
///
/// ENABLE-ONLY NOTE: on Linux there is NOTHING to probe. The daemon unit is
/// enabled unconditionally by the installer (`phantombot install`), so an
/// enabled unit is the always-run default state, not a Boot choice. On Linux,
/// boot is RECORD-expressed only: a `boot` record is written when Boot is
/// selected and is the sole source for display and for teardown.
pub fn probe_boot_state(persona: &str, opts: &mut BootStatePaths<'_>) -> bool {
    let platform = opts.platform.unwrap_or_else(current_platform);
    match platform {
        Platform::Linux => false,
        Platform::Darwin => {
            let dir = opts
                .daemon_dir
                .clone()
                .unwrap_or_else(|| PathBuf::from("/Library/LaunchDaemons"));
            if !dir.exists() {
                return false;
            }
            match std::fs::read_dir(&dir) {
                Ok(entries) => entries.flatten().any(|e| {
                    let f = e.file_name().to_string_lossy().into_owned();
                    f.starts_with("dev.phantombot.") && f.ends_with(".plist")
                }),
                Err(_) => false,
            }
        }
        Platform::Windows => {
            // The per-persona marker is the same source the heartbeat
            // self-heal reads — mode "password" means the task set runs
            // logged-off (boot).
            let logon = match opts.logon_reader.as_mut() {
                Some(reader) => reader(persona),
                None => Some(task_scheduler::read_task_logon(persona)),
            };
            matches!(logon, Some(l) if l.mode == TaskLogonMode::Password)
        }
        Platform::Unsupported => false,
    }
}

fn join_path(dir: &str, name: &str) -> String {
    if dir.ends_with('/') || dir.ends_with('\\') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// The daemon unit the enable-only doctrine toggles.
pub const SYSTEMD_UNIT: &str = "phantombot.service";

/// `(r.stderr || r.stdout).trim() || fallback`.
fn error_or(r: &SpawnResult, fallback: impl FnOnce() -> String) -> String {
    let raw = if !r.stderr.is_empty() {
        &r.stderr
    } else {
        &r.stdout
    };
    let trimmed = js::trim(raw);
    if trimmed.is_empty() {
        fallback()
    } else {
        trimmed.to_string()
    }
}

pub(crate) fn current_username() -> String {
    match std::env::var("USER") {
        Ok(u) if !u.is_empty() => u,
        _ => crate::file_permissions::current_user_name().unwrap_or_default(),
    }
}

/// Is linger ON for this user? Read-only fs check — linger is a one-way
/// prerequisite under the enable-only doctrine: phantombot enables it when
/// a Boot start needs it and NEVER disables it.
pub fn probe_linger_linux(user: Option<&str>, linger_dir: Option<&Path>) -> bool {
    let name = match user {
        Some(u) => u.to_string(),
        None => current_username(),
    };
    let dir = linger_dir
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("/var/lib/systemd/linger"));
    Path::new(&join_path(&dir.to_string_lossy(), &name)).exists()
}

/// Is the daemon unit currently enabled? Read-only probe (exit 0 = enabled).
pub fn probe_daemon_unit_enabled(runner: &mut dyn SpawnRunner) -> bool {
    let r = runner.run(&["systemctl", "--user", "is-enabled", SYSTEMD_UNIT], None);
    r.exit == 0
}

/// Enable the daemon unit — THE boot start on Linux. No sudo, no linger
/// touch: with linger on (a prerequisite this module enables when missing)
/// the user manager starts the unit at boot.
pub fn enable_daemon_unit(runner: &mut dyn SpawnRunner) -> BootSetupOutcome {
    let r = runner.run(&["systemctl", "--user", "enable", SYSTEMD_UNIT], None);
    if r.exit == 0 {
        return BootSetupOutcome::Ok;
    }
    BootSetupOutcome::Failed(error_or(&r, || {
        format!("systemctl --user enable exited {}", r.exit)
    }))
}

/// Disable the daemon unit — the Boot teardown under the enable-only doctrine:
/// phantombot stops booting by disabling ITS OWN unit, never by touching host
/// linger. No sudo. Does not stop a running daemon.
pub fn disable_daemon_unit(runner: &mut dyn SpawnRunner) -> BootSetupOutcome {
    let r = runner.run(&["systemctl", "--user", "disable", SYSTEMD_UNIT], None);
    if r.exit == 0 {
        return BootSetupOutcome::Ok;
    }
    BootSetupOutcome::Failed(error_or(&r, || {
        format!("systemctl --user disable exited {}", r.exit)
    }))
}

/// The marked login-start block we own inside the hook file.
pub const LOGIN_HOOK_MARKER: &str = "# phantombot login-start (managed — do not edit)";
/// Closing marker of the managed block.
pub const LOGIN_HOOK_CLOSER: &str = "# <<< phantombot login-start <<<";
/// The login hook phantombot manages. ~/.profile is sourced by login bash
/// shells (console and most SSH logins); GUI-session coverage varies by
/// distro, which is an accepted v1 caveat.
pub const LOGIN_HOOK_PATH: &str = ".profile";

/// Resolve the login hook path. Returns None when HOME is unset — a relative
/// `.profile` written into the process cwd would be a silent mis-write.
fn login_hook_path(home: Option<&str>) -> Option<String> {
    let dir = match home {
        Some(h) => h.to_string(),
        None => std::env::var("HOME").unwrap_or_default(),
    };
    if dir.is_empty() {
        return None;
    }
    Some(join_path(&dir, LOGIN_HOOK_PATH))
}

/// Does the hook file currently carry our marked start line?
pub fn probe_login_hook(home: Option<&str>) -> bool {
    let p = match login_hook_path(home) {
        Some(p) => p,
        None => return false,
    };
    let path = Path::new(&p);
    if !path.exists() {
        return false;
    }
    match std::fs::read_to_string(path) {
        Ok(body) => body.contains(LOGIN_HOOK_MARKER),
        Err(_) => false,
    }
}

fn unix_mode(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .ok()
            .map(|m| m.permissions().mode() & 0o777)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Add or remove OUR marked login-start block in the hook file — idempotent,
/// and it only ever touches lines between our marker comments; anything the
/// user (or another tool) wrote is untouched. `present=false` removes the
/// block; a file left empty by that is left as an empty file, not deleted.
pub fn write_login_hook(present: bool, home: Option<&str>) -> BootSetupOutcome {
    let p = match login_hook_path(home) {
        Some(p) => p,
        None => {
            return BootSetupOutcome::Failed(
                "HOME is not set — cannot locate the login hook file".to_string(),
            )
        }
    };
    let block = if present {
        Some(format!(
            "{LOGIN_HOOK_MARKER}\nsystemctl --user start {SYSTEMD_UNIT} >/dev/null 2>&1 || true\n{LOGIN_HOOK_CLOSER}\n"
        ))
    } else {
        None
    };
    let path = Path::new(&p);
    let mut body = String::new();
    let mut mode: Option<u32> = None;
    if path.exists() {
        match std::fs::read_to_string(path) {
            Ok(b) => {
                body = b;
                // Preserve the file's permissions — a plain write would
                // otherwise apply the umask default and silently widen a
                // restrictive .profile.
                mode = unix_mode(path);
            }
            Err(e) => return BootSetupOutcome::Failed(format!("reading {LOGIN_HOOK_PATH}: {e}")),
        }
    }
    // Strip any existing block (marker line, start line, closing marker) so a
    // re-write never duplicates. Only OUR marker-delimited lines are removed.
    let mut kept: Vec<&str> = Vec::new();
    let mut in_block = false;
    for line in body.split('\n') {
        if line == LOGIN_HOOK_MARKER {
            in_block = true;
            continue;
        }
        if in_block {
            if line == LOGIN_HOOK_CLOSER {
                in_block = false;
            }
            continue;
        }
        kept.push(line);
    }
    // FAIL CLOSED: a marker with no closing marker means the file was
    // hand-edited or truncated mid-block. Skipping to EOF would discard every
    // user line after the marker, so we refuse to write and report it.
    if in_block {
        return BootSetupOutcome::Failed(format!(
            "{LOGIN_HOOK_PATH} has an unterminated phantombot block (missing \"{LOGIN_HOOK_CLOSER}\") — fix or remove it by hand; nothing was changed"
        ));
    }
    while kept.last() == Some(&"") {
        kept.pop();
    }
    let next = match block {
        Some(b) => {
            let mut all = kept;
            all.push(b.as_str());
            all.join("\n")
        }
        None if !kept.is_empty() => format!("{}\n", kept.join("\n")),
        None => String::new(),
    };
    if let Err(e) = std::fs::write(path, &next) {
        return BootSetupOutcome::Failed(format!("writing {LOGIN_HOOK_PATH}: {e}"));
    }
    // On a new file the mode came back None; on an existing file std::fs::write
    // keeps its permissions. Re-assert the captured mode defensively.
    #[cfg(unix)]
    if let Some(m) = mode {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(m));
    }
    #[cfg(not(unix))]
    let _ = mode;
    BootSetupOutcome::Ok
}

const SUDO: &str = "sudo";

/// Probe whether sudo NEEDS NO PASSWORD right now (`sudo -n true`).
pub fn probe_sudo_passwordless(runner: &mut dyn SpawnRunner) -> bool {
    let r = runner.run(&[SUDO, "-n", "true"], None);
    r.exit == 0
}

/// Linux boot start via passwordless sudo — no credential involved. Fails
/// closed: any non-zero exit is "failed".
pub fn enable_boot_linux_passwordless(
    user: &str,
    runner: &mut dyn SpawnRunner,
) -> BootSetupOutcome {
    let r = runner.run(&[SUDO, "-n", "loginctl", "enable-linger", user], None);
    if r.exit == 0 {
        return BootSetupOutcome::Ok;
    }
    BootSetupOutcome::Failed(error_or(&r, || {
        format!("loginctl enable-linger exited {}", r.exit)
    }))
}

/// Validate a sudo password WITHOUT caching a timestamp (-k) — probe only.
pub fn validate_sudo_password(password: &str, runner: &mut dyn SpawnRunner) -> BootSetupOutcome {
    let input = format!("{password}\n");
    let r = runner.run(&[SUDO, "-S", "-k", "-v"], Some(&input));
    if r.exit == 0 {
        return BootSetupOutcome::Ok;
    }
    let raw = if !r.stderr.is_empty() {
        &r.stderr
    } else {
        &r.stdout
    };
    let err = js::trim(raw).to_string();
    let error = if err.is_empty() {
        format!("sudo exited {}", r.exit)
    } else {
        err.clone()
    };
    let lower = err.to_lowercase();
    if lower.contains("incorrect password") || err.contains("no password was provided") {
        BootSetupOutcome::InvalidCredential(error)
    } else {
        BootSetupOutcome::Failed(error)
    }
}

/// Our daemon plists in /Library/LaunchDaemons (macOS boot state).
fn mac_daemon_plists(daemon_dir: Option<&Path>) -> Vec<String> {
    let dir = daemon_dir
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("/Library/LaunchDaemons"));
    if !dir.exists() {
        return Vec::new();
    }
    let dir_str = dir.to_string_lossy().into_owned();
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let f = e.file_name().to_string_lossy().into_owned();
            if f.starts_with("dev.phantombot.") && f.ends_with(".plist") {
                out.push(join_path(&dir_str, &f));
            }
        }
    }
    out
}

/// Regex `/not loaded|no such process/i` on the trimmed error.
fn bootout_tolerable(err: &str) -> bool {
    let lower = err.to_lowercase();
    lower.contains("not loaded") || lower.contains("no such process")
}

/// macOS: bootout + remove our /Library/LaunchDaemons plists. Passwordless
/// path. Only touches plists whose name starts with our label prefix.
pub fn teardown_boot_mac_passwordless(
    runner: &mut dyn SpawnRunner,
    opts: Option<&BootStatePaths<'_>>,
) -> BootSetupOutcome {
    let daemon_dir = opts.and_then(|o| o.daemon_dir.as_deref());
    let plists = mac_daemon_plists(daemon_dir);
    if plists.is_empty() {
        return BootSetupOutcome::Ok;
    }
    for plist in &plists {
        let b = runner.run(&[SUDO, "-n", "launchctl", "bootout", "system", plist], None);
        let b_err = error_or(&b, String::new);
        // Only the "not loaded" failure is tolerable — the daemon is already
        // down. Any other bootout failure must ABORT before the rm.
        if b.exit != 0 && !bootout_tolerable(&b_err) {
            return BootSetupOutcome::Failed(error_or(&b, || {
                format!("bootout {plist} exited {} — plist left in place", b.exit)
            }));
        }
        let r = runner.run(&[SUDO, "-n", "rm", "-f", plist], None);
        if r.exit != 0 {
            return BootSetupOutcome::Failed(error_or(&r, || {
                format!("removing {plist} exited {}", r.exit)
            }));
        }
    }
    BootSetupOutcome::Ok
}

/// macOS: teardown with a validated password — validate first (-k), then run
/// the bootout+remove sequence with -S -k per command.
pub fn teardown_boot_mac(
    password: &str,
    runner: &mut dyn SpawnRunner,
    opts: Option<&BootStatePaths<'_>>,
) -> BootSetupOutcome {
    let v = validate_sudo_password(password, runner);
    if !v.is_ok() {
        return v;
    }
    let daemon_dir = opts.and_then(|o| o.daemon_dir.as_deref());
    let plists = mac_daemon_plists(daemon_dir);
    if plists.is_empty() {
        return BootSetupOutcome::Ok;
    }
    let input = format!("{password}\n");
    for plist in &plists {
        let b = runner.run(
            &[SUDO, "-S", "-k", "launchctl", "bootout", "system", plist],
            Some(&input),
        );
        let b_err = error_or(&b, String::new);
        // Same abort-before-rm doctrine — and a wrong password surfaces here
        // as invalid-credential, not "failed".
        if b.exit != 0 && !bootout_tolerable(&b_err) {
            let error = if b_err.is_empty() {
                format!("bootout {plist} exited {} — plist left in place", b.exit)
            } else {
                b_err.clone()
            };
            return if b_err.to_lowercase().contains("incorrect password") {
                BootSetupOutcome::InvalidCredential(error)
            } else {
                BootSetupOutcome::Failed(error)
            };
        }
        let r = runner.run(&[SUDO, "-S", "-k", "rm", "-f", plist], Some(&input));
        if r.exit != 0 {
            let raw = if !r.stderr.is_empty() {
                &r.stderr
            } else {
                &r.stdout
            };
            let err = js::trim(raw).to_string();
            let error = if err.is_empty() {
                format!("removing {plist} exited {}", r.exit)
            } else {
                err.clone()
            };
            return if err.to_lowercase().contains("incorrect password") {
                BootSetupOutcome::InvalidCredential(error)
            } else {
                BootSetupOutcome::Failed(error)
            };
        }
    }
    BootSetupOutcome::Ok
}

/// After a Boot persona leaves (Off/Login), does any REMAINING persona still
/// need the boot-level host start? Records-only by design.
pub fn boot_hook_still_needed(list: &[String], recorded: Option<&HashMap<String, String>>) -> bool {
    list.iter().any(|p| {
        recorded
            .and_then(|r| r.get(p))
            .map(|m| m == "boot")
            .unwrap_or(false)
    })
}

/// After the change, do any remaining on-list personas need the LOGIN-level
/// start (the marked ~/.profile line on Linux)?
pub fn login_hook_needed(list: &[String], recorded: Option<&HashMap<String, String>>) -> bool {
    list.iter().any(|p| {
        recorded
            .and_then(|r| r.get(p))
            .map(|m| m == "login")
            .unwrap_or(true)
    })
}

/// Linux: enable linger for `user` — a ONE-WAY prerequisite for boot starts
/// under the enable-only doctrine. Runs as the user, never root.
pub fn enable_boot_linux(
    password: &str,
    user: &str,
    runner: &mut dyn SpawnRunner,
) -> BootSetupOutcome {
    let v = validate_sudo_password(password, runner);
    if !v.is_ok() {
        return v;
    }
    // The -v above validated WITHOUT caching; re-authenticate this invocation.
    let input = format!("{password}\n");
    let r = runner.run(
        &[SUDO, "-S", "-k", "loginctl", "enable-linger", user],
        Some(&input),
    );
    if r.exit == 0 {
        return BootSetupOutcome::Ok;
    }
    let raw = if !r.stderr.is_empty() {
        &r.stderr
    } else {
        &r.stdout
    };
    let err = js::trim(raw).to_string();
    let error = if err.is_empty() {
        format!("loginctl enable-linger exited {}", r.exit)
    } else {
        err.clone()
    };
    if err.to_lowercase().contains("incorrect password") {
        BootSetupOutcome::InvalidCredential(error)
    } else {
        BootSetupOutcome::Failed(error)
    }
}

/// Vault key for the Windows boot credential, stored in the DEFAULT persona's
/// vault: if Default moves, the new default's vault has no record → the TUI
/// re-prompts. The Linux sudo password has NO vault key by design.
pub const WINDOWS_PASSWORD_VAULT_KEY: &str = "WINDOWS_PASSWORD";

fn open_persona_vault(persona_dir: &Path) -> Option<Vault> {
    let secret = crate::vault::identity::read_secret(persona_dir)?;
    Vault::open_existing(persona_dir, &secret).ok()
}

/// Read a boot credential from `persona`'s vault; None when absent/unreadable.
pub fn read_boot_credential(persona_dir: &Path, key: &str) -> Option<String> {
    if !crate::vault::store::vault_path(persona_dir).exists() {
        return None;
    }
    let vault = open_persona_vault(persona_dir)?;
    match vault.get(key) {
        Ok(Some(Ok(v))) => Some(v),
        _ => None,
    }
}

/// Persist a boot credential into `persona`'s vault (encrypted at rest).
/// WINDOWS-ONLY: never call this with a sudo password.
pub fn save_boot_credential(persona_dir: &Path, key: &str, value: &str) -> Result<(), String> {
    let vault = open_persona_vault(persona_dir)
        .ok_or_else(|| "could not open persona vault".to_string())?;
    vault.set(key, value).map_err(|e| e.to_string())
}

/// Parameters for the Windows boot path: seams for tests and the task
/// principal identity (Windows resolves those live).
pub struct WindowsBootParams<'a> {
    /// Override the transient XML import dir (tests keep writes in a tmpdir).
    pub xml_dir: Option<PathBuf>,
    pub schtasks: &'a mut dyn SchtasksRunner,
    /// Test seams — task-principal identity (Windows resolves these live).
    pub sid: Option<String>,
    pub account_name: Option<String>,
    pub out: &'a mut dyn FnMut(&str),
    pub err: &'a mut dyn FnMut(&str),
}

pub struct WindowsTeardownParams<'a> {
    pub schtasks: &'a mut dyn SchtasksRunner,
    pub sid: Option<String>,
    pub account_name: Option<String>,
    pub out: &'a mut dyn FnMut(&str),
    pub err: &'a mut dyn FnMut(&str),
}

/// Windows: re-register a persona's task set in password (boot) mode through
/// the exact machinery `phantombot install` uses.
///
/// The caller has ALREADY validated the credential, matching install's own
/// ordering: a blank or wrong password never registers a boot task.
pub fn enable_boot_windows(
    bin_path: &str,
    persona: &str,
    username: &str,
    password: &str,
    params: WindowsBootParams<'_>,
) -> BootSetupOutcome {
    enable_boot_windows_in(
        &task_scheduler_base(),
        &paths::home(),
        bin_path,
        persona,
        username,
        password,
        params,
    )
}

pub fn enable_boot_windows_in(
    base: &Path,
    home: &Path,
    bin_path: &str,
    persona: &str,
    username: &str,
    password: &str,
    params: WindowsBootParams<'_>,
) -> BootSetupOutcome {
    let opts = task_scheduler::InstallTaskSchedulerOptions {
        bin_path: bin_path.to_string(),
        persona: persona.to_string(),
        sid: params.sid.clone(),
        account_name: params.account_name.clone(),
        xml_dir: params.xml_dir.clone(),
        logon: Some(TaskLogonWithPassword {
            logon: TaskLogon {
                mode: TaskLogonMode::Password,
                username: Some(username.to_string()),
            },
            password: Some(password.to_string()),
        }),
        schtasks: params.schtasks,
        out: params.out,
        err: params.err,
    };
    let installed = task_scheduler::install_phantombot_tasks_in(base, home, opts);
    if installed {
        BootSetupOutcome::Ok
    } else {
        BootSetupOutcome::Failed("task registration did not complete".to_string())
    }
}

/// Windows: re-register `persona`'s task set in INTERACTIVE (login) mode —
/// the downgrade half of a Boot → Login change.
pub fn register_login_tasks_windows(
    bin_path: &str,
    persona: &str,
    params: WindowsBootParams<'_>,
) -> BootSetupOutcome {
    register_login_tasks_windows_in(
        &task_scheduler_base(),
        &paths::home(),
        bin_path,
        persona,
        params,
    )
}

pub fn register_login_tasks_windows_in(
    base: &Path,
    home: &Path,
    bin_path: &str,
    persona: &str,
    params: WindowsBootParams<'_>,
) -> BootSetupOutcome {
    let opts = task_scheduler::InstallTaskSchedulerOptions {
        bin_path: bin_path.to_string(),
        persona: persona.to_string(),
        sid: params.sid.clone(),
        account_name: params.account_name.clone(),
        xml_dir: params.xml_dir.clone(),
        logon: Some(TaskLogonWithPassword {
            logon: TaskLogon {
                mode: TaskLogonMode::Interactive,
                username: None,
            },
            password: None,
        }),
        schtasks: params.schtasks,
        out: params.out,
        err: params.err,
    };
    let installed = task_scheduler::install_phantombot_tasks_in(base, home, opts);
    if installed {
        BootSetupOutcome::Ok
    } else {
        BootSetupOutcome::Failed("task registration did not complete".to_string())
    }
}

/// Windows: delete `persona`'s task set (password-mode = boot level). Uses the
/// same ownership-checked uninstall `phantombot uninstall` uses.
pub fn teardown_boot_windows(persona: &str, params: WindowsTeardownParams<'_>) -> BootSetupOutcome {
    teardown_boot_windows_in(&task_scheduler_base(), persona, params)
}

pub fn teardown_boot_windows_in(
    base: &Path,
    persona: &str,
    params: WindowsTeardownParams<'_>,
) -> BootSetupOutcome {
    let opts = task_scheduler::UninstallTaskSchedulerOptions {
        persona: Some(persona.to_string()),
        sid: params.sid,
        account_name: params.account_name,
        schtasks: params.schtasks,
        out: params.out,
        err: params.err,
    };
    let _ = task_scheduler::uninstall_phantombot_tasks_in(base, opts);
    BootSetupOutcome::Ok
}

fn task_scheduler_base() -> PathBuf {
    paths::xdg_data_home().join("phantombot")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    type Calls = Rc<RefCell<Vec<(Vec<String>, Option<String>)>>>;

    struct FakeRunner {
        script: Vec<SpawnResult>,
        calls: Calls,
    }

    impl FakeRunner {
        fn new(script: Vec<SpawnResult>) -> (Self, Calls) {
            let calls = Rc::new(RefCell::new(Vec::new()));
            (
                FakeRunner {
                    script,
                    calls: calls.clone(),
                },
                calls,
            )
        }
    }

    impl SpawnRunner for FakeRunner {
        fn run(&mut self, argv: &[&str], input: Option<&str>) -> SpawnResult {
            self.calls.borrow_mut().push((
                argv.iter().map(|s| s.to_string()).collect(),
                input.map(|s| s.to_string()),
            ));
            if self.script.is_empty() {
                SpawnResult {
                    exit: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                }
            } else {
                self.script.remove(0)
            }
        }
    }

    fn ok() -> SpawnResult {
        SpawnResult {
            exit: 0,
            stdout: String::new(),
            stderr: String::new(),
        }
    }

    fn fail(exit: i32, stderr: &str, stdout: &str) -> SpawnResult {
        SpawnResult {
            exit,
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
        }
    }

    #[test]
    fn probe_boot_state_linux_is_always_false() {
        let mut opts = BootStatePaths {
            platform: Some(Platform::Linux),
            ..Default::default()
        };
        assert!(!probe_boot_state("omar", &mut opts));
    }

    #[test]
    fn probe_boot_state_darwin_reads_our_plists_only() {
        let t = tempfile::tempdir().unwrap();
        let mut opts = BootStatePaths {
            platform: Some(Platform::Darwin),
            daemon_dir: Some(t.path().to_path_buf()),
            ..Default::default()
        };
        assert!(!probe_boot_state("omar", &mut opts));
        std::fs::write(t.path().join("com.other.daemon.plist"), "x").unwrap();
        assert!(!probe_boot_state("omar", &mut opts));
        std::fs::write(t.path().join("dev.phantombot.heartbeat.plist"), "x").unwrap();
        assert!(probe_boot_state("omar", &mut opts));
        // Missing dir fails closed.
        let mut missing = BootStatePaths {
            platform: Some(Platform::Darwin),
            daemon_dir: Some(t.path().join("nope")),
            ..Default::default()
        };
        assert!(!probe_boot_state("omar", &mut missing));
    }

    #[test]
    fn probe_boot_state_windows_reads_the_logon_marker() {
        let mut password = |_: &str| {
            Some(TaskLogon {
                mode: TaskLogonMode::Password,
                username: Some("PC\\omar".into()),
            })
        };
        let mut opts = BootStatePaths {
            platform: Some(Platform::Windows),
            logon_reader: Some(&mut password),
            ..Default::default()
        };
        assert!(probe_boot_state("omar", &mut opts));

        let mut interactive = |_: &str| {
            Some(TaskLogon {
                mode: TaskLogonMode::Interactive,
                username: None,
            })
        };
        let mut opts = BootStatePaths {
            platform: Some(Platform::Windows),
            logon_reader: Some(&mut interactive),
            ..Default::default()
        };
        assert!(!probe_boot_state("omar", &mut opts));

        let mut none = |_: &str| None;
        let mut opts = BootStatePaths {
            platform: Some(Platform::Windows),
            logon_reader: Some(&mut none),
            ..Default::default()
        };
        assert!(!probe_boot_state("omar", &mut opts));

        let mut opts = BootStatePaths {
            platform: Some(Platform::Unsupported),
            ..Default::default()
        };
        assert!(!probe_boot_state("omar", &mut opts));
    }

    #[test]
    fn probe_linger_finds_the_user_file() {
        let t = tempfile::tempdir().unwrap();
        assert!(!probe_linger_linux(Some("omar"), Some(t.path())));
        std::fs::write(t.path().join("omar"), "").unwrap();
        assert!(probe_linger_linux(Some("omar"), Some(t.path())));
        // A trailing separator in lingerDir must not double the slash.
        let with_slash = PathBuf::from(format!("{}/", t.path().display()));
        assert!(probe_linger_linux(Some("omar"), Some(&with_slash)));
    }

    #[test]
    fn daemon_unit_probe_and_toggle() {
        let (mut r, calls) = FakeRunner::new(vec![ok()]);
        assert!(probe_daemon_unit_enabled(&mut r));
        assert_eq!(
            calls.borrow()[0].0,
            vec!["systemctl", "--user", "is-enabled", "phantombot.service"]
        );

        let (mut r, _) = FakeRunner::new(vec![fail(1, "", "")]);
        assert!(!probe_daemon_unit_enabled(&mut r));

        let (mut r, calls) = FakeRunner::new(vec![ok()]);
        assert_eq!(enable_daemon_unit(&mut r), BootSetupOutcome::Ok);
        assert_eq!(
            calls.borrow()[0].0,
            vec!["systemctl", "--user", "enable", "phantombot.service"]
        );

        let (mut r, _) = FakeRunner::new(vec![fail(1, "  boom \n", "")]);
        assert_eq!(
            enable_daemon_unit(&mut r),
            BootSetupOutcome::Failed("boom".into())
        );

        // Empty stderr falls back to stdout before the exit message.
        let (mut r, _) = FakeRunner::new(vec![fail(1, "", "out-err\n")]);
        assert_eq!(
            disable_daemon_unit(&mut r),
            BootSetupOutcome::Failed("out-err".into())
        );

        let (mut r, _) = FakeRunner::new(vec![fail(2, "  ", "")]);
        assert_eq!(
            disable_daemon_unit(&mut r),
            BootSetupOutcome::Failed("systemctl --user disable exited 2".into())
        );
    }

    #[test]
    fn login_hook_path_needs_home() {
        assert_eq!(login_hook_path(Some("")), None);
        assert_eq!(
            login_hook_path(Some("/home/omar")),
            Some("/home/omar/.profile".into())
        );
        assert_eq!(
            login_hook_path(Some("/home/omar/")),
            Some("/home/omar/.profile".into())
        );
    }

    #[test]
    fn write_login_hook_adds_and_removes_idempotently() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().to_str().unwrap();
        let profile = t.path().join(".profile");

        assert!(!probe_login_hook(Some(home)));
        assert_eq!(write_login_hook(true, Some(home)), BootSetupOutcome::Ok);
        let body = std::fs::read_to_string(&profile).unwrap();
        assert_eq!(
            body,
            format!(
                "{LOGIN_HOOK_MARKER}\nsystemctl --user start {SYSTEMD_UNIT} >/dev/null 2>&1 || true\n{LOGIN_HOOK_CLOSER}\n"
            )
        );
        assert!(probe_login_hook(Some(home)));

        // Second write must not duplicate.
        assert_eq!(write_login_hook(true, Some(home)), BootSetupOutcome::Ok);
        assert_eq!(std::fs::read_to_string(&profile).unwrap(), body);

        // Preserve user lines before and after the block.
        std::fs::write(&profile, format!("export A=1\n{body}export B=2\n")).unwrap();
        assert_eq!(write_login_hook(false, Some(home)), BootSetupOutcome::Ok);
        assert_eq!(
            std::fs::read_to_string(&profile).unwrap(),
            "export A=1\nexport B=2\n"
        );
        assert!(!probe_login_hook(Some(home)));

        // Removing from a hook that only had our block leaves an empty file.
        let t2 = tempfile::tempdir().unwrap();
        let home2 = t2.path().to_str().unwrap();
        let profile2 = t2.path().join(".profile");
        assert_eq!(write_login_hook(true, Some(home2)), BootSetupOutcome::Ok);
        assert_eq!(write_login_hook(false, Some(home2)), BootSetupOutcome::Ok);
        assert_eq!(std::fs::read_to_string(&profile2).unwrap(), "");
        assert!(profile2.exists());
    }

    #[test]
    fn login_hook_fails_closed_on_an_unterminated_block() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().to_str().unwrap();
        let profile = t.path().join(".profile");
        let damaged = format!("export A=1\n{LOGIN_HOOK_MARKER}\nsystemctl --user start {SYSTEMD_UNIT}\nexport KEEP=me\n");
        std::fs::write(&profile, &damaged).unwrap();
        let out = write_login_hook(true, Some(home));
        match &out {
            BootSetupOutcome::Failed(e) => {
                assert!(e.starts_with(".profile has an unterminated phantombot block"));
                assert!(e.contains(&format!("(missing \"{LOGIN_HOOK_CLOSER}\")")));
                assert!(e.ends_with("— fix or remove it by hand; nothing was changed"));
            }
            other => panic!("expected failure, got {other:?}"),
        }
        // File untouched.
        assert_eq!(std::fs::read_to_string(&profile).unwrap(), damaged);
    }

    #[test]
    fn login_hook_needs_home_error() {
        // Only when HOME is unset/empty.
        if std::env::var("HOME").map(|h| h.is_empty()).unwrap_or(true) {
            assert_eq!(
                write_login_hook(true, None),
                BootSetupOutcome::Failed(
                    "HOME is not set — cannot locate the login hook file".into()
                )
            );
        } else {
            assert_eq!(
                write_login_hook(true, Some("")),
                BootSetupOutcome::Failed(
                    "HOME is not set — cannot locate the login hook file".into()
                )
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn login_hook_preserves_file_mode() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let home = t.path().to_str().unwrap();
        let profile = t.path().join(".profile");
        std::fs::write(&profile, "export A=1\n").unwrap();
        std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(write_login_hook(true, Some(home)), BootSetupOutcome::Ok);
        let mode = std::fs::metadata(&profile).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn sudo_probes() {
        let (mut r, calls) = FakeRunner::new(vec![ok()]);
        assert!(probe_sudo_passwordless(&mut r));
        assert_eq!(calls.borrow()[0].0, vec!["sudo", "-n", "true"]);

        let (mut r, _) = FakeRunner::new(vec![fail(1, "", "")]);
        assert!(!probe_sudo_passwordless(&mut r));
    }

    #[test]
    fn validate_sudo_password_classifies_errors() {
        let (mut r, calls) = FakeRunner::new(vec![ok()]);
        assert_eq!(validate_sudo_password("pw", &mut r), BootSetupOutcome::Ok);
        assert_eq!(calls.borrow()[0].0, vec!["sudo", "-S", "-k", "-v"]);
        assert_eq!(calls.borrow()[0].1.as_deref(), Some("pw\n"));

        let (mut r, _) = FakeRunner::new(vec![fail(
            1,
            "[sudo] password for omar: Sorry, try again.\nsudo: 1 incorrect password attempt\n",
            "",
        )]);
        assert_eq!(
            validate_sudo_password("bad", &mut r),
            BootSetupOutcome::InvalidCredential(
                "[sudo] password for omar: Sorry, try again.\nsudo: 1 incorrect password attempt"
                    .into()
            )
        );

        let (mut r, _) = FakeRunner::new(vec![fail(1, "sudo: no password was provided", "")]);
        assert!(matches!(
            validate_sudo_password("", &mut r),
            BootSetupOutcome::InvalidCredential(_)
        ));

        let (mut r, _) = FakeRunner::new(vec![fail(1, "sudo: a terminal is required", "")]);
        assert_eq!(
            validate_sudo_password("pw", &mut r),
            BootSetupOutcome::Failed("sudo: a terminal is required".into())
        );

        let (mut r, _) = FakeRunner::new(vec![fail(3, "  ", "")]);
        assert_eq!(
            validate_sudo_password("pw", &mut r),
            BootSetupOutcome::Failed("sudo exited 3".into())
        );
    }

    #[test]
    fn linux_boot_paths() {
        let (mut r, calls) = FakeRunner::new(vec![ok()]);
        assert_eq!(
            enable_boot_linux_passwordless("omar", &mut r),
            BootSetupOutcome::Ok
        );
        assert_eq!(
            calls.borrow()[0].0,
            vec!["sudo", "-n", "loginctl", "enable-linger", "omar"]
        );

        let (mut r, _) = FakeRunner::new(vec![fail(1, "denied", "")]);
        assert_eq!(
            enable_boot_linux_passwordless("omar", &mut r),
            BootSetupOutcome::Failed("denied".into())
        );
        let (mut r, _) = FakeRunner::new(vec![fail(4, "", "")]);
        assert_eq!(
            enable_boot_linux_passwordless("omar", &mut r),
            BootSetupOutcome::Failed("loginctl enable-linger exited 4".into())
        );

        // enable_boot_linux: validate then loginctl with -S -k and password.
        let (mut r, calls) = FakeRunner::new(vec![ok(), ok()]);
        assert_eq!(
            enable_boot_linux("pw", "omar", &mut r),
            BootSetupOutcome::Ok
        );
        let c = calls.borrow();
        assert_eq!(c[0].0, vec!["sudo", "-S", "-k", "-v"]);
        assert_eq!(
            c[1].0,
            vec!["sudo", "-S", "-k", "loginctl", "enable-linger", "omar"]
        );
        assert_eq!(c[1].1.as_deref(), Some("pw\n"));

        // Validation failure returns before loginctl.
        let (mut r, calls) = FakeRunner::new(vec![fail(1, "incorrect password", "")]);
        assert!(matches!(
            enable_boot_linux("bad", "omar", &mut r),
            BootSetupOutcome::InvalidCredential(_)
        ));
        assert_eq!(calls.borrow().len(), 1);

        // Loginctl reports incorrect password → invalid-credential.
        let (mut r, _) = FakeRunner::new(vec![ok(), fail(1, "Sorry, incorrect password", "")]);
        assert!(matches!(
            enable_boot_linux("pw", "omar", &mut r),
            BootSetupOutcome::InvalidCredential(_)
        ));

        // Other loginctl failure → failed.
        let (mut r, _) = FakeRunner::new(vec![ok(), fail(1, "nope", "")]);
        assert_eq!(
            enable_boot_linux("pw", "omar", &mut r),
            BootSetupOutcome::Failed("nope".into())
        );
    }

    #[test]
    fn mac_teardown_passwordless_aborts_before_rm() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("dev.phantombot.heartbeat.plist"), "x").unwrap();
        std::fs::write(t.path().join("com.foreign.plist"), "x").unwrap();
        let opts = BootStatePaths {
            daemon_dir: Some(t.path().to_path_buf()),
            ..Default::default()
        };
        let plist = format!("{}/dev.phantombot.heartbeat.plist", t.path().display());

        // bootout fails with something other than "not loaded": no rm.
        let (mut r, calls) = FakeRunner::new(vec![fail(1, "job is busy", "")]);
        let out = teardown_boot_mac_passwordless(&mut r, Some(&opts));
        assert_eq!(out, BootSetupOutcome::Failed("job is busy".into()));
        assert_eq!(calls.borrow().len(), 1);
        assert_eq!(
            calls.borrow()[0].0,
            vec![
                "sudo",
                "-n",
                "launchctl",
                "bootout",
                "system",
                plist.as_str()
            ]
        );

        // Empty bootout stderr → composed message.
        let (mut r, _) = FakeRunner::new(vec![fail(1, "", "")]);
        assert_eq!(
            teardown_boot_mac_passwordless(&mut r, Some(&opts)),
            BootSetupOutcome::Failed(format!("bootout {plist} exited 1 — plist left in place"))
        );

        // "not loaded" is tolerated, then rm runs.
        let (mut r, calls) =
            FakeRunner::new(vec![fail(1, "Boot-out failed: No such process", ""), ok()]);
        assert_eq!(
            teardown_boot_mac_passwordless(&mut r, Some(&opts)),
            BootSetupOutcome::Ok
        );
        assert_eq!(calls.borrow().len(), 2);
        assert_eq!(
            calls.borrow()[1].0,
            vec!["sudo", "-n", "rm", "-f", plist.as_str()]
        );

        // rm failure surfaces.
        let (mut r, _) = FakeRunner::new(vec![fail(1, "not loaded", ""), fail(1, "EACCES", "")]);
        assert_eq!(
            teardown_boot_mac_passwordless(&mut r, Some(&opts)),
            BootSetupOutcome::Failed("EACCES".into())
        );

        // Empty dir (or none of ours) is a no-op.
        let empty = tempfile::tempdir().unwrap();
        let opts_empty = BootStatePaths {
            daemon_dir: Some(empty.path().to_path_buf()),
            ..Default::default()
        };
        let (mut r, calls) = FakeRunner::new(vec![]);
        assert_eq!(
            teardown_boot_mac_passwordless(&mut r, Some(&opts_empty)),
            BootSetupOutcome::Ok
        );
        assert!(calls.borrow().is_empty());
    }

    #[test]
    fn mac_teardown_password_validates_then_authenticates() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("dev.phantombot.daemon.plist"), "x").unwrap();
        let opts = BootStatePaths {
            daemon_dir: Some(t.path().to_path_buf()),
            ..Default::default()
        };
        let plist = format!("{}/dev.phantombot.daemon.plist", t.path().display());

        // Validation failure: nothing else runs.
        let (mut r, calls) = FakeRunner::new(vec![fail(1, "incorrect password", "")]);
        assert!(matches!(
            teardown_boot_mac("bad", &mut r, Some(&opts)),
            BootSetupOutcome::InvalidCredential(_)
        ));
        assert_eq!(calls.borrow().len(), 1);

        // Happy path: validate, bootout, rm — each with the password on stdin.
        let (mut r, calls) = FakeRunner::new(vec![ok(), ok(), ok()]);
        assert_eq!(
            teardown_boot_mac("pw", &mut r, Some(&opts)),
            BootSetupOutcome::Ok
        );
        let c = calls.borrow();
        assert_eq!(c.len(), 3);
        assert_eq!(
            c[1].0,
            vec![
                "sudo",
                "-S",
                "-k",
                "launchctl",
                "bootout",
                "system",
                plist.as_str()
            ]
        );
        assert_eq!(c[1].1.as_deref(), Some("pw\n"));
        assert_eq!(c[2].0, vec!["sudo", "-S", "-k", "rm", "-f", plist.as_str()]);
        assert_eq!(c[2].1.as_deref(), Some("pw\n"));

        // Bootout reports incorrect password → invalid-credential, no rm.
        let (mut r, calls) = FakeRunner::new(vec![ok(), fail(1, "Sorry, incorrect password", "")]);
        assert!(matches!(
            teardown_boot_mac("pw", &mut r, Some(&opts)),
            BootSetupOutcome::InvalidCredential(_)
        ));
        assert_eq!(calls.borrow().len(), 2);

        // "not loaded" tolerated, then rm's wrong-password → invalid-credential.
        let (mut r, _) = FakeRunner::new(vec![
            ok(),
            fail(1, "not loaded", ""),
            fail(1, "Sorry, incorrect password", ""),
        ]);
        assert!(matches!(
            teardown_boot_mac("pw", &mut r, Some(&opts)),
            BootSetupOutcome::InvalidCredential(_)
        ));

        // rm generic failure → failed with composed message.
        let (mut r, _) = FakeRunner::new(vec![ok(), ok(), fail(2, "", "")]);
        assert_eq!(
            teardown_boot_mac("pw", &mut r, Some(&opts)),
            BootSetupOutcome::Failed(format!("removing {plist} exited 2"))
        );
    }

    #[test]
    fn hook_needed_helpers() {
        let list = vec!["omar".to_string(), "kai".to_string()];
        let mut rec = HashMap::new();
        rec.insert("omar".to_string(), "login".to_string());
        assert!(!boot_hook_still_needed(&list, Some(&rec)));
        assert!(login_hook_needed(&list, Some(&rec)));
        rec.insert("kai".to_string(), "boot".to_string());
        assert!(boot_hook_still_needed(&list, Some(&rec)));
        assert!(login_hook_needed(&list, Some(&rec))); // omar still login
        rec.insert("omar".to_string(), "boot".to_string());
        assert!(!login_hook_needed(&list, Some(&rec)));
        // No recorded map: everyone defaults to login, nobody is boot.
        assert!(!boot_hook_still_needed(&list, None));
        assert!(login_hook_needed(&list, None));
        assert!(!login_hook_needed(&[], None));
        assert!(!boot_hook_still_needed(&[], Some(&rec)));
    }

    #[test]
    fn vault_boot_credential_round_trip() {
        // Build a persona dir with identity.json (nsec hex) and a vault table,
        // the way openVaultWithSecret leaves one.
        let t = tempfile::tempdir().unwrap();
        let dir = t.path();
        let mut key = [0u8; 32];
        for (i, b) in key.iter_mut().enumerate() {
            *b = (i as u8) + 1;
        }
        let nsec: String = key.iter().map(|b| format!("{b:02x}")).collect();
        std::fs::write(
            dir.join("identity.json"),
            format!("{{\"nsec\":\"{nsec}\"}}"),
        )
        .unwrap();
        // Vault file with the schema, created through Vault::open_existing
        // needs the file to exist.
        let vault_file = crate::vault::store::vault_path(dir);
        // Use the store's own opening path: create an empty sqlite db first.
        {
            let _conn = rusqlite::Connection::open(&vault_file).unwrap();
        }
        // read_boot_credential returns None when the key is absent.
        assert_eq!(read_boot_credential(dir, WINDOWS_PASSWORD_VAULT_KEY), None);
        save_boot_credential(dir, WINDOWS_PASSWORD_VAULT_KEY, "s3cret").unwrap();
        assert_eq!(
            read_boot_credential(dir, WINDOWS_PASSWORD_VAULT_KEY).as_deref(),
            Some("s3cret")
        );
        // Save overwrites.
        save_boot_credential(dir, WINDOWS_PASSWORD_VAULT_KEY, "next").unwrap();
        assert_eq!(
            read_boot_credential(dir, WINDOWS_PASSWORD_VAULT_KEY).as_deref(),
            Some("next")
        );
        // Missing vault file → None.
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(
            read_boot_credential(empty.path(), WINDOWS_PASSWORD_VAULT_KEY),
            None
        );
        assert_eq!(
            save_boot_credential(empty.path(), WINDOWS_PASSWORD_VAULT_KEY, "x"),
            Err("could not open persona vault".to_string())
        );
    }

    type SchtasksCalls = Rc<RefCell<Vec<Vec<String>>>>;

    struct RecordingSchtasks {
        fail_all: bool,
        calls: SchtasksCalls,
    }

    impl RecordingSchtasks {
        fn new(fail_all: bool) -> (Self, SchtasksCalls) {
            let calls = Rc::new(RefCell::new(Vec::new()));
            (
                RecordingSchtasks {
                    fail_all,
                    calls: calls.clone(),
                },
                calls,
            )
        }
    }

    impl SchtasksRunner for RecordingSchtasks {
        fn run(&mut self, args: &[&str]) -> task_scheduler::SchtasksResult {
            self.calls
                .borrow_mut()
                .push(args.iter().map(|s| s.to_string()).collect());
            if self.fail_all {
                return task_scheduler::SchtasksResult::fail(1, "denied");
            }
            // Every task looks missing on /Query, every /Create succeeds, /Run
            // succeeds — the "fresh persona, nothing registered yet" host.
            if args.first() == Some(&"/Query") {
                task_scheduler::SchtasksResult::fail(1, "not found")
            } else {
                task_scheduler::SchtasksResult::ok("")
            }
        }
    }

    #[test]
    fn windows_boot_registration_uses_password_mode_and_records_it() {
        let t = tempfile::tempdir().unwrap();
        let (mut schtasks, calls) = RecordingSchtasks::new(false);
        let mut out = String::new();
        let mut err = String::new();
        let mut out_fn = |s: &str| out.push_str(s);
        let mut err_fn = |s: &str| err.push_str(s);
        let outcome = enable_boot_windows_in(
            t.path(),
            t.path(),
            "C:\\bin\\phantombot.exe",
            "omar",
            "PC\\omar",
            "pw",
            WindowsBootParams {
                xml_dir: Some(t.path().join("xml")),
                schtasks: &mut schtasks,
                sid: Some("S-1-5-21-1".into()),
                account_name: Some("PC\\omar".into()),
                out: &mut out_fn,
                err: &mut err_fn,
            },
        );
        assert_eq!(outcome, BootSetupOutcome::Ok);
        let rec = task_scheduler::read_task_logon_record_in(t.path(), "omar");
        assert_eq!(rec.logon.mode, TaskLogonMode::Password);
        assert_eq!(rec.logon.username.as_deref(), Some("PC\\omar"));
        assert!(calls.borrow().iter().any(|a| a.iter().any(|s| s == "/RP")));
    }

    #[test]
    fn windows_login_registration_uses_interactive_mode() {
        let t = tempfile::tempdir().unwrap();
        let (mut schtasks, _calls) = RecordingSchtasks::new(false);
        let mut out = String::new();
        let mut err = String::new();
        let mut out_fn = |s: &str| out.push_str(s);
        let mut err_fn = |s: &str| err.push_str(s);
        let outcome = register_login_tasks_windows_in(
            t.path(),
            t.path(),
            "C:\\bin\\phantombot.exe",
            "omar",
            WindowsBootParams {
                xml_dir: Some(t.path().join("xml")),
                schtasks: &mut schtasks,
                sid: Some("S-1-5-21-1".into()),
                account_name: Some("PC\\omar".into()),
                out: &mut out_fn,
                err: &mut err_fn,
            },
        );
        assert_eq!(outcome, BootSetupOutcome::Ok);
        let rec = task_scheduler::read_task_logon_record_in(t.path(), "omar");
        assert_eq!(rec.logon.mode, TaskLogonMode::Interactive);
        assert!(rec.logon.username.is_none());
    }

    #[test]
    fn windows_boot_registration_reports_failure() {
        let t = tempfile::tempdir().unwrap();
        // Every schtasks call fails → install returns false.
        let (mut schtasks, _) = RecordingSchtasks::new(true);
        let mut out = String::new();
        let mut err = String::new();
        let mut out_fn = |s: &str| out.push_str(s);
        let mut err_fn = |s: &str| err.push_str(s);
        let outcome = enable_boot_windows_in(
            t.path(),
            t.path(),
            "C:\\bin\\phantombot.exe",
            "omar",
            "PC\\omar",
            "pw",
            WindowsBootParams {
                xml_dir: Some(t.path().join("xml")),
                schtasks: &mut schtasks,
                sid: Some("S-1-5-21-1".into()),
                account_name: Some("PC\\omar".into()),
                out: &mut out_fn,
                err: &mut err_fn,
            },
        );
        assert_eq!(
            outcome,
            BootSetupOutcome::Failed("task registration did not complete".into())
        );
    }

    #[test]
    fn windows_teardown_runs_uninstall() {
        let t = tempfile::tempdir().unwrap();
        let (mut schtasks, calls) = RecordingSchtasks::new(false);
        let mut out = String::new();
        let mut err = String::new();
        let mut out_fn = |s: &str| out.push_str(s);
        let mut err_fn = |s: &str| err.push_str(s);
        let outcome = teardown_boot_windows_in(
            t.path(),
            "omar",
            WindowsTeardownParams {
                schtasks: &mut schtasks,
                sid: Some("S-1-5-21-1".into()),
                account_name: Some("PC\\omar".into()),
                out: &mut out_fn,
                err: &mut err_fn,
            },
        );
        assert_eq!(outcome, BootSetupOutcome::Ok);
        assert!(!calls.borrow().is_empty());
    }
}
