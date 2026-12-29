//! `phantombot install | uninstall` (src/cli/{install,uninstall}.ts, R7): the
//! HOST SERVICE command trees and their actions.
//!
//! `install` validates the binary name, resolves the served personas and
//! writes the host-appropriate service-manager units (systemd --user on
//! Linux, launchd plists on macOS, Task Scheduler tasks on Windows), starts
//! them and prints the manage hints. On Windows it also asks (or takes from
//! `--run-logged-off` / the vault) for the account password for boot start,
//! validating it first. `uninstall` stops, disables and removes the units —
//! best-effort, missing units are not errors.
//!
//! Both actions also keep the S-last `phantombot` alias current: when the
//! installed binary is `phantomyard-ai`, [`crate::migrate::alias::ensure_alias`]
//! runs after a successful install, exactly as the update path does.

use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::cli_prompt::{LinePrompter, Prompter, ValuePrompt};
use crate::services::launchd::{
    self, InstallLaunchdOptions, LaunchctlRunner, ProcessLaunchctlRunner, UninstallLaunchdOptions,
};
use crate::services::systemd::{
    self, InstallOptions, PhantombotUnitPathOverrides, ProcessSystemctlRunner, SystemctlRunner,
    UninstallOptions, UserSystemdEnv,
};
use crate::services::task_scheduler::{
    self, InstallTaskSchedulerOptions, SchtasksRunner, TaskLogon, TaskLogonMode,
    TaskLogonWithPassword, UninstallTaskSchedulerOptions,
};
use crate::version;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Vault key under which the Windows account password is stored so a later
/// reinstall / boot-schema migration can reuse it without re-prompting.
pub const WINDOWS_PASSWORD_VAULT_KEY: &str = "WINDOWS_PASSWORD";

const INSTALL_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "run-logged-off",
        kind: ArgKind::Boolean,
        required: false,
        description: "Windows / Linux: run whether or not anyone is logged on (stores the Windows password / enables linger). Skips the prompt.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "boot",
        kind: ArgKind::Boolean,
        required: false,
        description: "Alias for --run-logged-off (start at boot, before login).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "interactive",
        kind: ArgKind::Boolean,
        required: false,
        description: "Run only while the user is logged on (skips the prompt; the default).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "login",
        kind: ArgKind::Boolean,
        required: false,
        description: "Alias for --interactive (start at login).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "windows-password",
        kind: ArgKind::String,
        required: false,
        description: "Windows: account password for --run-logged-off. Prefer the PHANTOMBOT_WINDOWS_PASSWORD env var to keep it out of shell history.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "dryrun",
        kind: ArgKind::Boolean,
        required: false,
        description: "Skip side effects (service installation).",
        default: None,
        alias: Some("dry-run"),
    },
];

/// The trailing "here's how to manage it" block shown after a successful
/// install, identical on every OS.
pub fn manage_hints() -> &'static str {
    concat!(
        "\nmanage phantombot:\n",
        "  phantombot start      start the service\n",
        "  phantombot stop       stop the service\n",
        "  phantombot restart    restart the service\n",
        "  phantombot logs       tail the service logs\n",
        "  phantombot uninstall  remove the service\n"
    )
}

#[derive(Debug, Clone, Default)]
pub struct RunInstallInput {
    pub bin_path: Option<String>,
    pub unit_path: Option<PathBuf>,
    pub heartbeat_service_path: Option<PathBuf>,
    pub heartbeat_timer_path: Option<PathBuf>,
    pub legacy_heartbeat_service_path: Option<PathBuf>,
    pub legacy_heartbeat_timer_path: Option<PathBuf>,
    pub nightly_service_path: Option<PathBuf>,
    pub nightly_timer_path: Option<PathBuf>,
    pub tick_service_path: Option<PathBuf>,
    pub tick_timer_path: Option<PathBuf>,
    /// Explicit served personas (tests); production derives them from config.
    pub personas: Option<Vec<String>>,
    pub plist_path: Option<PathBuf>,
    pub heartbeat_plist_path: Option<PathBuf>,
    pub nightly_plist_path: Option<PathBuf>,
    pub tick_plist_path: Option<PathBuf>,
    pub domain: Option<String>,
    /// "linux" | "darwin" | "windows" | "unsupported"; defaults to this host.
    pub platform: Option<String>,
    pub dry_run: bool,
    pub run_logged_off: Option<bool>,
    pub windows_password: Option<String>,
    pub xml_dir: Option<PathBuf>,
    pub sid: Option<String>,
    pub persona: Option<String>,
    /// Home override for tests (default unit/plist locations).
    pub home: Option<PathBuf>,
}

pub type PersonasFn<'a> = &'a dyn Fn() -> Option<Vec<String>>;
pub type WhoamiFn<'a> = &'a dyn Fn() -> Result<String, String>;
pub type ValidateCredentialFn<'a> = &'a dyn Fn(&str, &str) -> Result<bool, String>;
pub type ReadVaultPasswordFn<'a> = &'a dyn Fn(&str) -> Option<String>;
pub type SaveVaultPasswordFn<'a> = &'a dyn Fn(&str, &str) -> Result<(), String>;
pub type PersistedLogonModeFn<'a> = &'a dyn Fn(&str) -> TaskLogonMode;
pub type PromptRunLoggedOffFn<'a> = &'a dyn Fn(bool) -> Option<bool>;
pub type PromptPasswordFn<'a> = &'a dyn Fn(&str, Option<&str>) -> Option<String>;

/// Test/production seams for [`run_install`]. Every field is `None` in
/// production, where the platform implementations are used.
#[derive(Default)]
pub struct InstallSeams<'a> {
    pub systemd_env: Option<UserSystemdEnv>,
    pub systemctl: Option<&'a mut dyn SystemctlRunner>,
    pub launchctl: Option<&'a mut dyn LaunchctlRunner>,
    pub schtasks: Option<&'a mut dyn SchtasksRunner>,
    pub personas: Option<PersonasFn<'a>>,
    pub whoami: Option<WhoamiFn<'a>>,
    pub validate_windows_credential: Option<ValidateCredentialFn<'a>>,
    pub read_vault_windows_password: Option<ReadVaultPasswordFn<'a>>,
    pub save_vault_windows_password: Option<SaveVaultPasswordFn<'a>>,
    pub read_persisted_logon_mode: Option<PersistedLogonModeFn<'a>>,
    pub prompt_run_logged_off: Option<PromptRunLoggedOffFn<'a>>,
    pub prompt_password: Option<PromptPasswordFn<'a>>,
}

#[derive(Debug, Clone, Default)]
pub struct RunUninstallInput {
    pub unit_path: Option<PathBuf>,
    pub plist_path: Option<PathBuf>,
    pub heartbeat_plist_path: Option<PathBuf>,
    pub nightly_plist_path: Option<PathBuf>,
    pub tick_plist_path: Option<PathBuf>,
    pub domain: Option<String>,
    pub persona: Option<String>,
    pub sid: Option<String>,
    pub platform: Option<String>,
    pub home: Option<PathBuf>,
}

#[derive(Default)]
pub struct UninstallSeams<'a> {
    pub systemd_env: Option<UserSystemdEnv>,
    pub systemctl: Option<&'a mut dyn SystemctlRunner>,
    pub launchctl: Option<&'a mut dyn LaunchctlRunner>,
    pub schtasks: Option<&'a mut dyn SchtasksRunner>,
}

/// The host platform in the install platform vocabulary.
fn host_platform() -> &'static str {
    match std::env::consts::OS {
        "linux" => "linux",
        "macos" => "darwin",
        "windows" => "windows",
        _ => "unsupported",
    }
}

fn resolve_platform(input: Option<&str>) -> String {
    input
        .map(str::to_string)
        .unwrap_or_else(|| host_platform().to_string())
}

fn last_path_segment(p: &str) -> &str {
    p.rsplit(['/', '\\']).next().unwrap_or(p)
}

fn strip_exe(name: &str) -> &str {
    // Compare the last four BYTES: a byte-index slice at `len - 4` is not a
    // char boundary for a non-ASCII basename and would panic. When the bytes
    // are ASCII `.exe` (case-insensitive) `len - 4` IS a char boundary.
    // `.com` is the Windows console name of the same binary after the first
    // run (bin\phantombot.com is the alias, bin\phantomyard-ai.com the
    // launcher; item 15 point 4).
    let bytes = name.as_bytes();
    if bytes.len() >= 4
        && (bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".exe")
            || bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".com"))
    {
        &name[..name.len() - 4]
    } else {
        name
    }
}

fn accepted_binary_name(bin_path: &str) -> bool {
    let stem = strip_exe(last_path_segment(bin_path));
    stem == "phantombot" || stem == crate::migrate::alias::TARGET_NAME
}

fn current_exe_path() -> String {
    std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The AppImage runtime names the folder it mounted in `APPDIR`; a program
/// started FROM an AppImage inherits that name but does not live there.
fn runs_from_appimage(exe: &str, env: &dyn Fn(&str) -> Result<String, std::env::VarError>) -> bool {
    env("APPIMAGE").is_ok()
        && env("APPDIR").is_ok_and(|dir| !dir.is_empty() && Path::new(exe).starts_with(dir))
}

fn sandbox_env_set() -> bool {
    matches!(std::env::var("PHANTOMBOT_SANDBOX"), Ok(v) if !v.is_empty() && v != "0")
}

fn resolve_install_personas(
    input: &RunInstallInput,
    seam: Option<&dyn Fn() -> Option<Vec<String>>>,
) -> Option<Vec<String>> {
    if let Some(p) = &input.personas {
        return Some(p.clone());
    }
    if let Some(f) = seam {
        return f();
    }
    // A config that cannot be loaded yet (pre-init box, or an unported
    // loader) must not fail the install: the backend keeps its
    // single-persona fallback and the startup heal provisions later.
    let config = crate::config::load(None).ok()?;
    let served = crate::maintenance_heal::served_personas(
        &config.default_persona,
        config.autostart_personas.as_deref().unwrap_or(&[]),
    );
    Some(
        served
            .into_iter()
            .filter(|name| config.personas_dir.join(name).exists())
            .collect(),
    )
}

/// The S-last alias hook: after a successful install, make sure the
/// permanent `phantombot` alias points at the installed `phantomyard-ai`
/// binary. Best-effort — the install itself succeeded.
fn ensure_install_alias(bin_path: &str, out: &mut dyn FnMut(&str), err: &mut dyn FnMut(&str)) {
    let path = Path::new(bin_path);
    if !crate::migrate::alias::is_alias_target(path) {
        return;
    }
    match crate::migrate::alias::ensure_alias(path) {
        Ok(crate::migrate::alias::AliasState::Present) => {}
        Ok(crate::migrate::alias::AliasState::Created) => out(&format!(
            "created the phantombot alias: {}\n",
            crate::migrate::alias::alias_path(path).display()
        )),
        Ok(crate::migrate::alias::AliasState::Repaired) => out(&format!(
            "repaired the phantombot alias: {}\n",
            crate::migrate::alias::alias_path(path).display()
        )),
        Err(crate::migrate::alias::AliasError::Conflict(p)) => err(&format!(
            "warning: {} exists and is not the phantombot alias; left untouched\n",
            p.display()
        )),
        Err(crate::migrate::alias::AliasError::Io(p, e)) => err(&format!(
            "warning: could not create the phantombot alias at {}: {e}\n",
            p.display()
        )),
    }
}

/// `phantombot install` (the action). Returns the exit code.
pub fn run_install(
    input: &RunInstallInput,
    seams: &mut InstallSeams<'_>,
    out: &mut dyn FnMut(&str),
    err: &mut dyn FnMut(&str),
) -> i32 {
    if input.dry_run || sandbox_env_set() {
        out("phantombot: [dryrun] skipping background service installation\n");
        return 0;
    }
    // An AppImage runs from a folder that is gone when it stops.
    if input.bin_path.is_none() && runs_from_appimage(&current_exe_path(), &|n| std::env::var(n)) {
        err("phantombot: a background service cannot run from an AppImage. Install the .deb or the phantombot command line first: https://github.com/phantomyard/phantombot\n");
        return 1;
    }
    let bin_path = input.bin_path.clone().unwrap_or_else(current_exe_path);
    if !accepted_binary_name(&bin_path) {
        err(&format!(
            "phantombot install needs the compiled binary, not '{}'. \
             Build it with `cargo build --release -p phantomyard-engine` in app/, copy it to a file named `phantombot` and run install from there.\n",
            last_path_segment(&bin_path)
        ));
        return 2;
    }
    let platform = resolve_platform(input.platform.as_deref());
    let code = match platform.as_str() {
        "linux" => run_install_linux(input, seams, &bin_path, out, err),
        "darwin" => run_install_darwin(input, seams, &bin_path, out, err),
        "windows" => run_install_windows(input, seams, &bin_path, out, err),
        _ => {
            err(&format!(
                "phantombot install supports linux, darwin and windows only; this host reports platform={}\n",
                std::env::consts::OS
            ));
            2
        }
    };
    if code == 0 {
        ensure_install_alias(&bin_path, out, err);
    }
    code
}

fn run_install_linux(
    input: &RunInstallInput,
    seams: &mut InstallSeams<'_>,
    bin_path: &str,
    out: &mut dyn FnMut(&str),
    err: &mut dyn FnMut(&str),
) -> i32 {
    let sys_env = match seams.systemd_env.clone() {
        Some(e) => e,
        None => systemd::ensure_user_systemd_env_process(None),
    };
    if !sys_env.ready {
        err(&format!(
            "no user-level systemd bus available: {}\n",
            sys_env.reason.as_deref().unwrap_or("")
        ));
        return 2;
    }
    if sys_env.auto_set {
        out(&format!(
            "auto-detected XDG_RUNTIME_DIR={} (linger is enabled)\n",
            sys_env.runtime_dir.as_deref().unwrap_or("")
        ));
    }

    let home = input.home.clone().unwrap_or_else(crate::paths::home);
    let personas = resolve_install_personas(input, seams.personas);
    let overrides = PhantombotUnitPathOverrides {
        unit_path: Some(
            input
                .unit_path
                .clone()
                .unwrap_or_else(|| systemd::default_unit_path_in(&home)),
        ),
        heartbeat_service_path: Some(
            input
                .heartbeat_service_path
                .clone()
                .unwrap_or_else(|| systemd::heartbeat_service_path_in(&home)),
        ),
        heartbeat_timer_path: Some(
            input
                .heartbeat_timer_path
                .clone()
                .unwrap_or_else(|| systemd::heartbeat_timer_path_in(&home)),
        ),
        tick_service_path: Some(
            input
                .tick_service_path
                .clone()
                .unwrap_or_else(|| systemd::tick_service_path_in(&home)),
        ),
        tick_timer_path: Some(
            input
                .tick_timer_path
                .clone()
                .unwrap_or_else(|| systemd::tick_timer_path_in(&home)),
        ),
        nightly_service_path: Some(
            input
                .nightly_service_path
                .clone()
                .unwrap_or_else(|| systemd::nightly_service_path_in(&home)),
        ),
        nightly_timer_path: Some(
            input
                .nightly_timer_path
                .clone()
                .unwrap_or_else(|| systemd::nightly_timer_path_in(&home)),
        ),
    };

    let ambient: BTreeMap<String, String> = std::env::vars().collect();
    let mut owned_runner = ProcessSystemctlRunner {
        env: systemd::build_systemctl_env(&sys_env, &ambient),
    };
    let runner: &mut dyn SystemctlRunner = match seams.systemctl.as_mut() {
        Some(r) => &mut **r,
        None => &mut owned_runner,
    };
    let opts = InstallOptions {
        bin_path: bin_path.to_string(),
        overrides,
        personas,
        legacy_heartbeat_service_path: input.legacy_heartbeat_service_path.clone(),
        legacy_heartbeat_timer_path: input.legacy_heartbeat_timer_path.clone(),
    };
    match systemd::install_phantombot_unit(runner, &opts, out, err) {
        Ok(true) => {
            out(manage_hints());
            0
        }
        Ok(false) => 1,
        Err(e) => {
            err(&format!("could not write the systemd units: {e}\n"));
            1
        }
    }
}

fn run_install_darwin(
    input: &RunInstallInput,
    seams: &mut InstallSeams<'_>,
    bin_path: &str,
    out: &mut dyn FnMut(&str),
    err: &mut dyn FnMut(&str),
) -> i32 {
    let domain = match &input.domain {
        Some(d) => d.clone(),
        None => match launchd::gui_domain(None) {
            Ok(d) => d,
            Err(e) => {
                err(&format!("cannot determine launchd gui domain: {e}\n"));
                return 2;
            }
        },
    };
    let home = input.home.clone().unwrap_or_else(crate::paths::home);
    let hb_path = input
        .heartbeat_plist_path
        .clone()
        .unwrap_or_else(|| launchd::heartbeat_plist_path_in(&home));
    let agents_dir = hb_path.parent().map(Path::to_path_buf);
    let personas = resolve_install_personas(input, seams.personas);
    let opts = InstallLaunchdOptions {
        bin_path: bin_path.to_string(),
        personas,
        plist_path: Some(
            input
                .plist_path
                .clone()
                .unwrap_or_else(|| launchd::default_plist_path_in(&home)),
        ),
        heartbeat_plist_path: Some(hb_path),
        nightly_plist_path: Some(
            input
                .nightly_plist_path
                .clone()
                .unwrap_or_else(|| launchd::nightly_plist_path_in(&home)),
        ),
        tick_plist_path: Some(
            input
                .tick_plist_path
                .clone()
                .unwrap_or_else(|| launchd::tick_plist_path_in(&home)),
        ),
        agents_dir,
        home: Some(home),
        domain: Some(domain),
    };
    let mut owned_runner = ProcessLaunchctlRunner;
    let runner: &mut dyn LaunchctlRunner = match seams.launchctl.as_mut() {
        Some(r) => &mut **r,
        None => &mut owned_runner,
    };
    match launchd::install_phantombot_plists(runner, &opts, out, err) {
        Ok(true) => {
            out(manage_hints());
            0
        }
        Ok(false) => 1,
        Err(e) => {
            err(&format!("could not write the launchd plists: {e}\n"));
            1
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WindowsLogonChoice {
    Interactive,
    Password { username: String, password: String },
}

struct LogonSeams<'a> {
    whoami: Option<WhoamiFn<'a>>,
    validate: Option<ValidateCredentialFn<'a>>,
    read_vault: Option<ReadVaultPasswordFn<'a>>,
    persisted: Option<PersistedLogonModeFn<'a>>,
    prompt_run_logged_off: Option<PromptRunLoggedOffFn<'a>>,
    prompt_password: Option<PromptPasswordFn<'a>>,
}

fn run_install_windows(
    input: &RunInstallInput,
    seams: &mut InstallSeams<'_>,
    bin_path: &str,
    out: &mut dyn FnMut(&str),
    err: &mut dyn FnMut(&str),
) -> i32 {
    let logon_seams = LogonSeams {
        whoami: seams.whoami,
        validate: seams.validate_windows_credential,
        read_vault: seams.read_vault_windows_password,
        persisted: seams.read_persisted_logon_mode,
        prompt_run_logged_off: seams.prompt_run_logged_off,
        prompt_password: seams.prompt_password,
    };
    let save_vault = seams.save_vault_windows_password;

    let persona = match &input.persona {
        Some(p) => p.clone(),
        None => match task_scheduler::current_persona_name() {
            Ok(p) => p,
            Err(e) => {
                err(&format!("could not resolve the persona: {e}\n"));
                return 2;
            }
        },
    };

    let Some(logon) = resolve_windows_logon(input, &persona, &logon_seams, out, err) else {
        return 2;
    };

    let mut owned_runner = task_scheduler::ProcessSchtasksRunner;
    let schtasks: &mut dyn SchtasksRunner = match seams.schtasks.as_mut() {
        Some(r) => &mut **r,
        None => &mut owned_runner,
    };
    let (sched_logon, password) = match &logon {
        WindowsLogonChoice::Interactive => (
            TaskLogon {
                mode: TaskLogonMode::Interactive,
                username: None,
            },
            None,
        ),
        WindowsLogonChoice::Password { username, password } => (
            TaskLogon {
                mode: TaskLogonMode::Password,
                username: Some(username.clone()),
            },
            Some(password.clone()),
        ),
    };
    let installed = task_scheduler::install_phantombot_tasks(InstallTaskSchedulerOptions {
        bin_path: bin_path.to_string(),
        persona: persona.clone(),
        sid: input.sid.clone(),
        account_name: None,
        xml_dir: input.xml_dir.clone(),
        logon: Some(TaskLogonWithPassword {
            logon: sched_logon.clone(),
            password: password.clone(),
        }),
        schtasks,
        out,
        err,
    });
    if !installed {
        return 1;
    }

    // Persist the validated password to the vault so a later reinstall or
    // boot-schema migration can reuse it without prompting.
    if sched_logon.mode == TaskLogonMode::Password {
        if let Some(pw) = &password {
            let result = match save_vault {
                Some(f) => f(&persona, pw),
                None => default_save_vault_windows_password(&persona, pw),
            };
            match result {
                Ok(()) => out(&format!(
                    "saved {WINDOWS_PASSWORD_VAULT_KEY} to the vault (press Enter to reuse it next install)\n"
                )),
                Err(e) => err(&format!(
                    "warning: could not save the Windows password to the vault: {e}\n"
                )),
            }
        }
    }

    let username = sched_logon
        .username
        .as_deref()
        .or(input.sid.as_deref())
        .unwrap_or("the current user");
    if sched_logon.mode == TaskLogonMode::Password {
        out(&format!(
            "\nThese tasks run as {username} whether or not anyone is logged on (starts at boot). \
             A login-fallback task also starts the agent at logon, so a later password change can't lock the agent out.\n"
        ));
    } else {
        out("\nThese tasks run for the current Windows user while logged in.\n");
    }
    out(manage_hints());
    0
}

fn whoami_with(seams: &LogonSeams<'_>) -> Result<String, String> {
    match seams.whoami {
        Some(f) => f(),
        None => crate::file_permissions::current_user_name(),
    }
}

fn validate_with(seams: &LogonSeams<'_>, username: &str, password: &str) -> Result<bool, String> {
    match seams.validate {
        Some(f) => f(username, password),
        None => default_validate_windows_credential(username, password),
    }
}

fn read_vault_with(seams: &LogonSeams<'_>, persona: &str) -> Option<String> {
    match seams.read_vault {
        Some(f) => f(persona),
        None => default_read_vault_windows_password(persona),
    }
}

fn persisted_with(seams: &LogonSeams<'_>, persona: &str) -> TaskLogonMode {
    match seams.persisted {
        Some(f) => f(persona),
        None => task_scheduler::read_task_logon(persona).mode,
    }
}

/// Validate the credential, then either commit to password mode or fall back
/// to interactive/login with a loud message. A validation ERROR (the probe
/// couldn't run) is not proof the password is wrong: proceed as requested
/// with a warning; only an explicit "invalid" downgrades.
fn commit_password(
    seams: &LogonSeams<'_>,
    username: &str,
    password: &str,
    out: &mut dyn FnMut(&str),
) -> WindowsLogonChoice {
    if password.is_empty() {
        out("no Windows password provided — installing interactive/login mode instead (runs while you are logged in)\n");
        return WindowsLogonChoice::Interactive;
    }
    match validate_with(seams, username, password) {
        Ok(true) => WindowsLogonChoice::Password {
            username: username.to_string(),
            password: password.to_string(),
        },
        Ok(false) => {
            out(&format!(
                "the Windows password for {username} did not validate — installing interactive/login mode instead \
                 (the agent will start when you log in, not at boot). Re-run `phantombot install` with the correct password to enable boot start.\n"
            ));
            WindowsLogonChoice::Interactive
        }
        Err(e) => {
            out(&format!(
                "warning: could not verify the Windows password ({e}); proceeding with run-logged-off as requested\n"
            ));
            WindowsLogonChoice::Password {
                username: username.to_string(),
                password: password.to_string(),
            }
        }
    }
}

fn stdin_is_tty() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// The install-time "run when logged off?" flow. Returns the chosen logon
/// config, or `None` when the user cancels.
fn resolve_windows_logon(
    input: &RunInstallInput,
    persona: &str,
    seams: &LogonSeams<'_>,
    out: &mut dyn FnMut(&str),
    err: &mut dyn FnMut(&str),
) -> Option<WindowsLogonChoice> {
    // Scripted mode: flags/env/vault decide, no prompts.
    if let Some(run_logged_off) = input.run_logged_off {
        if !run_logged_off {
            return Some(WindowsLogonChoice::Interactive);
        }
        let username = match whoami_with(seams) {
            Ok(u) => u,
            Err(e) => {
                err(&format!(
                    "could not resolve the current Windows user: {e}\n"
                ));
                return None;
            }
        };
        let password = input
            .windows_password
            .clone()
            .or_else(|| std::env::var("PHANTOMBOT_WINDOWS_PASSWORD").ok())
            .or_else(|| read_vault_with(seams, persona))
            // TS uses `??` then `if (!password)`: an empty string is picked as
            // the value (it does not fall through to the next source) and then
            // rejected. Filtering only after the chain reproduces that.
            .filter(|p| !p.is_empty());
        let Some(password) = password else {
            err("--run-logged-off needs the Windows password via --windows-password, PHANTOMBOT_WINDOWS_PASSWORD, or a saved vault value\n");
            return None;
        };
        return Some(commit_password(seams, &username, &password, out));
    }

    let default_logged_off = persisted_with(seams, persona) == TaskLogonMode::Password;
    let interactive = stdin_is_tty();
    let prompt_available = seams.prompt_run_logged_off.is_some() || interactive;

    // Unattended (no TTY, no prompt seam): honour the persisted choice. This
    // is the boot-schema migration / silent-reinstall path — it must not
    // silently downgrade a password-mode box to interactive.
    if !prompt_available {
        if !default_logged_off {
            return Some(WindowsLogonChoice::Interactive);
        }
        let username = match whoami_with(seams) {
            Ok(u) => u,
            Err(e) => {
                err(&format!(
                    "could not resolve the current Windows user: {e}\n"
                ));
                return None;
            }
        };
        let saved = read_vault_with(seams, persona).filter(|p| !p.is_empty());
        let Some(password) = saved else {
            out("run-logged-off was previously configured but no saved password is available; installing interactive/login mode instead\n");
            return Some(WindowsLogonChoice::Interactive);
        };
        return Some(commit_password(seams, &username, &password, out));
    }

    let wants = match seams.prompt_run_logged_off {
        Some(f) => f(default_logged_off),
        None => default_prompt_run_logged_off(default_logged_off),
    };
    let Some(wants_logged_off) = wants else {
        err("install cancelled\n");
        return None;
    };
    if !wants_logged_off {
        return Some(WindowsLogonChoice::Interactive);
    }

    let username = match whoami_with(seams) {
        Ok(u) => u,
        Err(e) => {
            err(&format!(
                "could not resolve the current Windows user: {e}\n"
            ));
            return None;
        }
    };
    let saved = read_vault_with(seams, persona).filter(|p| !p.is_empty());
    let typed = match seams.prompt_password {
        Some(f) => f(&username, saved.as_deref()),
        None => default_prompt_password(&username, saved.as_deref()),
    };
    let Some(typed) = typed else {
        err("install cancelled\n");
        return None;
    };
    let password = if typed.is_empty() && saved.is_some() {
        saved.unwrap_or_default()
    } else {
        typed
    };
    Some(commit_password(seams, &username, &password, out))
}

fn default_prompt_run_logged_off(default_logged_off: bool) -> Option<bool> {
    let hint = if default_logged_off { "[Y/n]" } else { "[y/N]" };
    print!(
        "Run phantombot when you are logged off? (survives reboots without login; requires your Windows password) {hint} "
    );
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).ok()?;
    let answer = crate::js::trim(&line).to_ascii_lowercase();
    if answer.is_empty() {
        return Some(default_logged_off);
    }
    match answer.as_str() {
        "y" | "yes" => Some(true),
        "n" | "no" => Some(false),
        _ => Some(default_logged_off),
    }
}

fn default_prompt_password(username: &str, saved: Option<&str>) -> Option<String> {
    let title = if saved.is_some() {
        format!("Windows password for {username} (press Enter to reuse the saved password):")
    } else {
        format!("Windows password for {username} (stored encrypted with the scheduled task):")
    };
    LinePrompter::stdin(std::io::stdout()).value(&ValuePrompt {
        title,
        hint: None,
        masked: true,
        initial: None,
        allow_empty: saved.is_some(),
    })
}

/// Read the saved Windows password from the persona vault, or `None`. Never
/// creates a vault: if none exists yet there's nothing to reuse.
pub(crate) fn default_read_vault_windows_password(persona: &str) -> Option<String> {
    let host = crate::vault::resolve::host()?;
    if !crate::vault::resolve::plain_name(persona) {
        return None;
    }
    let vault = crate::vault::resolve::open(&host.personas_dir.join(persona))?;
    vault.get(WINDOWS_PASSWORD_VAULT_KEY).ok()??.ok()
}

/// Persist the Windows password into the persona vault.
fn default_save_vault_windows_password(persona: &str, password: &str) -> Result<(), String> {
    let host = crate::vault::resolve::host()
        .ok_or_else(|| "could not resolve the persona vault".to_string())?;
    if !crate::vault::resolve::plain_name(persona) {
        return Err(format!("invalid persona name: {persona}"));
    }
    let vault = crate::vault::resolve::open_or_create(&host.personas_dir.join(persona))?;
    vault
        .set(WINDOWS_PASSWORD_VAULT_KEY, password)
        .map_err(|e| e.to_string())
}

/// Validate a Windows credential via a PowerShell ValidateCredentials probe,
/// so a blank/wrong password never registers a boot task that fails on
/// every reboot. The password is passed through the environment (not the
/// command line) to keep it out of process listings.
pub(crate) fn default_validate_windows_credential(
    username: &str,
    password: &str,
) -> Result<bool, String> {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let bare = username.rsplit('\\').next().unwrap_or(username);
        // Exit codes: 0 = valid, 1 = definitively invalid (a store answered
        // "no"), 2 = couldn't verify (no store reachable — no domain).
        let script = r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.DirectoryServices.AccountManagement
$u = $env:PB_VC_USER
$p = $env:PB_VC_PASS
$definitive = $false
foreach ($ctx in @('Machine','Domain')) {
  try {
    $pc = New-Object System.DirectoryServices.AccountManagement.PrincipalContext($ctx)
    if ($pc.ValidateCredentials($u, $p)) { Write-Output 'VALID'; exit 0 }
    $definitive = $true
  } catch { }
}
if ($definitive) { Write-Output 'INVALID'; exit 1 } else { Write-Output 'UNKNOWN'; exit 2 }
"#;
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new("powershell");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("PB_VC_USER", bare)
            .env("PB_VC_PASS", password)
            .creation_flags(CREATE_NO_WINDOW);
        let out = cmd
            .output()
            .map_err(|e| format!("could not run the Windows credential probe: {e}"))?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let code = out.status.code().unwrap_or(-1);
        if code == 0 && stdout.contains("VALID") {
            return Ok(true);
        }
        if code == 1 {
            return Ok(false);
        }
        Err("could not verify the Windows credential (no reachable account store)".to_string())
    }
    #[cfg(not(windows))]
    {
        let _ = (username, password);
        Err("could not verify the Windows credential (not on Windows)".to_string())
    }
}

/// `phantombot uninstall` (the action). Returns the exit code.
pub fn run_uninstall(
    input: &RunUninstallInput,
    seams: &mut UninstallSeams<'_>,
    out: &mut dyn FnMut(&str),
    err: &mut dyn FnMut(&str),
) -> i32 {
    let platform = resolve_platform(input.platform.as_deref());
    match platform.as_str() {
        "linux" => uninstall_linux(input, seams, out, err),
        "darwin" => uninstall_darwin(input, seams, out, err),
        "windows" => uninstall_windows(input, seams, out, err),
        _ => {
            err(&format!(
                "phantombot uninstall supports linux, darwin and windows only; this host reports platform={}\n",
                std::env::consts::OS
            ));
            2
        }
    }
}

fn uninstall_linux(
    input: &RunUninstallInput,
    seams: &mut UninstallSeams<'_>,
    out: &mut dyn FnMut(&str),
    err: &mut dyn FnMut(&str),
) -> i32 {
    let sys_env = match seams.systemd_env.clone() {
        Some(e) => e,
        None => systemd::ensure_user_systemd_env_process(None),
    };
    if !sys_env.ready {
        err(&format!(
            "no user-level systemd bus available: {}\nskipping systemctl calls and just removing the unit file (if any).\n",
            sys_env.reason.as_deref().unwrap_or("")
        ));
    } else if sys_env.auto_set {
        out(&format!(
            "auto-detected XDG_RUNTIME_DIR={}\n",
            sys_env.runtime_dir.as_deref().unwrap_or("")
        ));
    }
    let home = input.home.clone().unwrap_or_else(crate::paths::home);
    let unit_path = input
        .unit_path
        .clone()
        .unwrap_or_else(|| systemd::default_unit_path_in(&home));
    let ambient: BTreeMap<String, String> = std::env::vars().collect();
    let mut owned_runner = ProcessSystemctlRunner {
        env: systemd::build_systemctl_env(&sys_env, &ambient),
    };
    let runner: &mut dyn SystemctlRunner = match seams.systemctl.as_mut() {
        Some(r) => &mut **r,
        None => &mut owned_runner,
    };
    if let Err(e) =
        systemd::uninstall_phantombot_unit(runner, &UninstallOptions { unit_path, home }, out, err)
    {
        err(&format!("could not remove the systemd units: {e}\n"));
    }
    out("uninstall complete\n");
    0
}

fn uninstall_darwin(
    input: &RunUninstallInput,
    seams: &mut UninstallSeams<'_>,
    out: &mut dyn FnMut(&str),
    err: &mut dyn FnMut(&str),
) -> i32 {
    let domain = match &input.domain {
        Some(d) => d.clone(),
        None => match launchd::gui_domain(None) {
            Ok(d) => d,
            Err(e) => {
                err(&format!("cannot determine launchd gui domain: {e}\n"));
                return 2;
            }
        },
    };
    let home = input.home.clone().unwrap_or_else(crate::paths::home);
    let opts = UninstallLaunchdOptions {
        plist_path: Some(
            input
                .plist_path
                .clone()
                .unwrap_or_else(|| launchd::default_plist_path_in(&home)),
        ),
        heartbeat_plist_path: Some(
            input
                .heartbeat_plist_path
                .clone()
                .unwrap_or_else(|| launchd::heartbeat_plist_path_in(&home)),
        ),
        nightly_plist_path: Some(
            input
                .nightly_plist_path
                .clone()
                .unwrap_or_else(|| launchd::nightly_plist_path_in(&home)),
        ),
        tick_plist_path: Some(
            input
                .tick_plist_path
                .clone()
                .unwrap_or_else(|| launchd::tick_plist_path_in(&home)),
        ),
        agents_dir: None,
        home: Some(home),
        domain: Some(domain),
    };
    let mut owned_runner = ProcessLaunchctlRunner;
    let runner: &mut dyn LaunchctlRunner = match seams.launchctl.as_mut() {
        Some(r) => &mut **r,
        None => &mut owned_runner,
    };
    if let Err(e) = launchd::uninstall_phantombot_plists(runner, &opts, out) {
        err(&format!("could not remove the launchd plists: {e}\n"));
    }
    out("uninstall complete\n");
    0
}

fn uninstall_windows(
    input: &RunUninstallInput,
    seams: &mut UninstallSeams<'_>,
    out: &mut dyn FnMut(&str),
    err: &mut dyn FnMut(&str),
) -> i32 {
    let mut owned_runner = task_scheduler::ProcessSchtasksRunner;
    let schtasks: &mut dyn SchtasksRunner = match seams.schtasks.as_mut() {
        Some(r) => &mut **r,
        None => &mut owned_runner,
    };
    task_scheduler::uninstall_phantombot_tasks(UninstallTaskSchedulerOptions {
        persona: input.persona.clone(),
        sid: input.sid.clone(),
        account_name: None,
        schtasks,
        out,
        err,
    });
    out("uninstall complete\n");
    0
}

fn write_stdout(s: &str) {
    let mut o = std::io::stdout().lock();
    let _ = o.write_all(s.as_bytes());
}

fn write_stderr(s: &str) {
    let mut e = std::io::stderr().lock();
    let _ = e.write_all(s.as_bytes());
}

fn install_handler(parsed: &Parsed) -> i32 {
    let wants_logged_off = parsed.truthy("run-logged-off") || parsed.truthy("boot");
    let wants_interactive = parsed.truthy("interactive") || parsed.truthy("login");
    let run_logged_off = if wants_logged_off {
        Some(true)
    } else if wants_interactive {
        Some(false)
    } else {
        None
    };
    let input = RunInstallInput {
        run_logged_off,
        windows_password: parsed.text("windows-password"),
        dry_run: parsed.truthy("dryrun"),
        ..RunInstallInput::default()
    };
    let mut out = |s: &str| write_stdout(s);
    let mut err = |s: &str| write_stderr(s);
    let code = run_install(&input, &mut InstallSeams::default(), &mut out, &mut err);
    if code == 0 {
        let outcome = crate::completion_install::install_completions(
            &crate::completion_install::CompletionInstallOptions::default(),
        );
        for message in &outcome.messages {
            out(message);
        }
    }
    code
}

fn uninstall_handler(_parsed: &Parsed) -> i32 {
    let mut out = |s: &str| write_stdout(s);
    let mut err = |s: &str| write_stderr(s);
    let code = run_uninstall(
        &RunUninstallInput::default(),
        &mut UninstallSeams::default(),
        &mut out,
        &mut err,
    );
    crate::completion_install::uninstall_completions(
        &crate::completion_install::CompletionInstallOptions::default(),
    );
    code
}

pub(crate) const INSTALL: CommandDef = CommandDef {
    name: "install",
    description: "Install and start the host service unit — systemd, launchd or Task Scheduler.",
    args: INSTALL_ARGS,
    subcommands: &[],
    run: Some(install_handler),
};

pub(crate) const UNINSTALL: CommandDef = CommandDef {
    name: "uninstall",
    description: "Stop, disable and remove the phantombot service units on this host.",
    args: &[],
    subcommands: &[],
    run: Some(uninstall_handler),
};

/// `install | uninstall` (the command name, then its arguments).
pub fn run(command: &str, args: &[String]) -> Option<i32> {
    let cmd: &'static CommandDef = match command {
        "install" => &INSTALL,
        "uninstall" => &UNINSTALL,
        _ => return None,
    };
    let code = cli::run_command(
        cmd,
        args,
        Some(Parent {
            name: "phantombot",
            version: Some(version::VERSION),
        }),
    );
    Some(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_program_inside_an_appimage_is_refused() {
        let env = |name: &str| match name {
            "APPIMAGE" => Ok("/home/x/P.AppImage".to_string()),
            "APPDIR" => Ok("/tmp/.mount_P".to_string()),
            _ => Err(std::env::VarError::NotPresent),
        };
        assert!(runs_from_appimage(
            "/tmp/.mount_P/usr/bin/phantomyard-ai",
            &env
        ));
        assert!(!runs_from_appimage("/home/x/.local/bin/phantombot", &env));
        let none = |_: &str| Err(std::env::VarError::NotPresent);
        assert!(!runs_from_appimage(
            "/tmp/.mount_P/usr/bin/phantomyard-ai",
            &none
        ));
    }

    #[test]
    fn the_host_service_commands_are_install_and_uninstall() {
        assert_eq!(INSTALL.name, "install");
        assert_eq!(UNINSTALL.name, "uninstall");
        assert!(UNINSTALL.args.is_empty());
    }

    #[test]
    fn install_takes_five_switches_a_password_and_a_dryrun_alias() {
        assert_eq!(INSTALL_ARGS.len(), 6);
        assert_eq!(INSTALL_ARGS[4].kind, ArgKind::String);
        assert_eq!(INSTALL_ARGS[4].name, "windows-password");
        assert_eq!(INSTALL_ARGS[5].alias, Some("dry-run"));
        assert!(INSTALL_ARGS.iter().all(|a| a.default.is_none()));
    }

    #[test]
    fn a_dry_run_alias_parses_onto_dryrun() {
        let raw: Vec<String> = ["--dry-run"].iter().map(|s| s.to_string()).collect();
        let parsed = cli::parse_args(&raw, INSTALL_ARGS).unwrap();
        assert!(parsed.truthy("dryrun"));
        assert!(parsed.truthy("dry-run"));
    }

    #[test]
    fn a_dry_run_alias_rejects_a_following_word_and_keeps_it_positional() {
        let raw: Vec<String> = ["--dry-run", "false"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let parsed = cli::parse_args(&raw, INSTALL_ARGS).unwrap();
        assert!(!parsed.truthy("dryrun"));
        assert!(!parsed.truthy("dry-run"));
    }

    #[test]
    fn a_windows_password_takes_a_value() {
        let raw: Vec<String> = ["--windows-password", "s3cret"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let parsed = cli::parse_args(&raw, INSTALL_ARGS).unwrap();
        assert_eq!(parsed.text("windows-password").as_deref(), Some("s3cret"));
    }

    #[test]
    fn an_unknown_name_hands_over() {
        assert_eq!(run("bogus", &[]), None);
    }
}

#[cfg(test)]
mod action_tests {
    use super::*;
    use crate::services::launchd::LaunchctlResult;
    use crate::services::systemd::SystemctlResult;
    use crate::services::task_scheduler::SchtasksResult;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Default)]
    struct FakeSystemctl {
        calls: Rc<RefCell<Vec<Vec<String>>>>,
    }

    impl SystemctlRunner for FakeSystemctl {
        fn run(&mut self, args: &[&str]) -> SystemctlResult {
            self.calls
                .borrow_mut()
                .push(args.iter().map(|s| s.to_string()).collect());
            SystemctlResult {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
                signal: None,
            }
        }
    }

    #[derive(Default)]
    struct FakeLaunchctl {
        calls: Rc<RefCell<Vec<Vec<String>>>>,
    }

    impl LaunchctlRunner for FakeLaunchctl {
        fn run(&mut self, args: &[&str]) -> LaunchctlResult {
            self.calls
                .borrow_mut()
                .push(args.iter().map(|s| s.to_string()).collect());
            LaunchctlResult::ok("")
        }
    }

    #[derive(Default)]
    struct FakeSchtasks {
        calls: Rc<RefCell<Vec<Vec<String>>>>,
    }

    impl SchtasksRunner for FakeSchtasks {
        fn run(&mut self, args: &[&str]) -> SchtasksResult {
            self.calls
                .borrow_mut()
                .push(args.iter().map(|s| s.to_string()).collect());
            SchtasksResult::ok("")
        }
    }

    fn env_ready() -> UserSystemdEnv {
        UserSystemdEnv {
            ready: true,
            auto_set: false,
            runtime_dir: Some("/run/user/1000".into()),
            reason: None,
        }
    }

    fn env_autoset() -> UserSystemdEnv {
        UserSystemdEnv {
            ready: true,
            auto_set: true,
            runtime_dir: Some("/run/user/1003".into()),
            reason: None,
        }
    }

    fn env_missing() -> UserSystemdEnv {
        UserSystemdEnv {
            ready: false,
            auto_set: false,
            runtime_dir: None,
            reason: Some(
                "/run/user/1003 does not exist — enable linger first: sudo loginctl enable-linger kai"
                    .into(),
            ),
        }
    }

    fn linux_paths(dir: &Path) -> RunInstallInput {
        RunInstallInput {
            unit_path: Some(dir.join("phantombot.service")),
            heartbeat_service_path: Some(dir.join("phantombot-heartbeat@.service")),
            heartbeat_timer_path: Some(dir.join("phantombot-heartbeat@.timer")),
            legacy_heartbeat_service_path: Some(dir.join("phantombot-heartbeat.service")),
            legacy_heartbeat_timer_path: Some(dir.join("phantombot-heartbeat.timer")),
            nightly_service_path: Some(dir.join("phantombot-nightly.service")),
            nightly_timer_path: Some(dir.join("phantombot-nightly.timer")),
            tick_service_path: Some(dir.join("phantombot-tick.service")),
            tick_timer_path: Some(dir.join("phantombot-tick.timer")),
            ..RunInstallInput::default()
        }
    }

    fn run(input: &RunInstallInput, seams: &mut InstallSeams<'_>) -> (i32, String, String) {
        let mut out = String::new();
        let mut err = String::new();
        let code = run_install(input, seams, &mut |s| out.push_str(s), &mut |s| {
            err.push_str(s)
        });
        (code, out, err)
    }

    #[test]
    fn rejects_a_binary_that_is_not_phantombot() {
        let dir = tempfile::tempdir().unwrap();
        let mut sys = FakeSystemctl::default();
        let calls = sys.calls.clone();
        let mut seams = InstallSeams {
            systemd_env: Some(env_ready()),
            systemctl: Some(&mut sys),
            ..Default::default()
        };
        let input = RunInstallInput {
            bin_path: Some("/usr/bin/bun".into()),
            ..linux_paths(dir.path())
        };
        let (code, _out, err) = run(&input, &mut seams);
        assert_eq!(code, 2);
        assert!(err.contains("compiled binary"));
        assert!(calls.borrow().is_empty());
    }

    #[test]
    fn accepts_phantomyard_ai_as_well_as_phantombot() {
        assert!(accepted_binary_name("/opt/bin/phantombot"));
        assert!(accepted_binary_name("C:\\bin\\phantombot.EXE"));
        assert!(!accepted_binary_name("C:\\bin\\PHANTOMBOT.EXE"));
        assert!(accepted_binary_name("/opt/bin/phantomyard-ai"));
        assert!(accepted_binary_name("/opt/bin/phantomyard-ai.exe"));
        // Windows after the first run: `phantombot` is bin\phantombot.com,
        // `phantomyard-ai` bin\phantomyard-ai.com.
        assert!(accepted_binary_name(
            "C:\\Users\\x\\AppData\\Local\\Phantomyard Desktop\\bin\\phantombot.com"
        ));
        assert!(accepted_binary_name(
            "C:\\Users\\x\\AppData\\Local\\Phantomyard Desktop\\bin\\phantomyard-ai.com"
        ));
        assert!(!accepted_binary_name("/usr/bin/bun"));
        assert!(!accepted_binary_name("phantomyard-ai-old"));
    }

    #[test]
    fn non_ascii_basename_does_not_panic() {
        // Regression: a byte-index slice at len-4 is not a char boundary for a
        // non-ASCII basename; these must be rejected, never panic.
        assert!(!accepted_binary_name("/x/下载"));
        assert!(!accepted_binary_name("/x/phantobot-下载"));
        assert!(!accepted_binary_name("phantobót"));
        assert!(!accepted_binary_name("aé"));
        assert_eq!(strip_exe("下载"), "下载");
        assert_eq!(strip_exe("下载.exe"), "下载");
        assert_eq!(strip_exe("下载.EXE"), "下载");
    }

    #[test]
    fn rejects_when_systemd_env_detection_fails() {
        let dir = tempfile::tempdir().unwrap();
        let mut sys = FakeSystemctl::default();
        let mut seams = InstallSeams {
            systemd_env: Some(env_missing()),
            systemctl: Some(&mut sys),
            ..Default::default()
        };
        let input = RunInstallInput {
            bin_path: Some("/usr/local/bin/phantombot".into()),
            ..linux_paths(dir.path())
        };
        let (code, _out, err) = run(&input, &mut seams);
        assert_eq!(code, 2);
        assert!(err.contains("no user-level systemd bus available"));
        assert!(err.contains("loginctl enable-linger"));
    }

    #[test]
    fn auto_set_message_when_systemd_env_is_auto_detected() {
        let dir = tempfile::tempdir().unwrap();
        let mut sys = FakeSystemctl::default();
        let mut seams = InstallSeams {
            systemd_env: Some(env_autoset()),
            systemctl: Some(&mut sys),
            ..Default::default()
        };
        let mut input = linux_paths(dir.path());
        input.bin_path = Some("/usr/local/bin/phantombot".into());
        input.platform = Some("linux".into());
        input.personas = Some(vec![]);
        let (code, out, _err) = run(&input, &mut seams);
        assert_eq!(code, 0);
        assert!(out.contains("auto-detected XDG_RUNTIME_DIR=/run/user/1003"));
    }

    #[test]
    fn linux_happy_path_writes_units_and_runs_the_expected_systemctl_sequence() {
        let dir = tempfile::tempdir().unwrap();
        let mut sys = FakeSystemctl::default();
        let calls = sys.calls.clone();
        let mut seams = InstallSeams {
            systemd_env: Some(env_ready()),
            systemctl: Some(&mut sys),
            ..Default::default()
        };
        let mut input = linux_paths(dir.path());
        input.bin_path = Some("/usr/local/bin/phantombot".into());
        input.platform = Some("linux".into());
        input.personas = Some(vec!["testbot".into(), "helper".into()]);
        let (code, out, err) = run(&input, &mut seams);
        assert_eq!(code, 0, "err: {err}");
        let calls: Vec<String> = calls.borrow().iter().map(|a| a.join(" ")).collect();
        assert_eq!(
            calls,
            vec![
                "--user daemon-reload",
                "--user enable phantombot.service",
                "--user start phantombot.service",
                "--user enable phantombot-heartbeat@testbot.timer",
                "--user start phantombot-heartbeat@testbot.timer",
                "--user enable phantombot-heartbeat@helper.timer",
                "--user start phantombot-heartbeat@helper.timer",
                "--user enable phantombot-tick.timer",
                "--user start phantombot-tick.timer",
            ]
        );
        assert!(out.contains("manage phantombot:"));
        assert!(out.contains("phantombot restart"));
        assert!(out.contains("phantombot logs"));
        assert!(!out.contains("auto-detected"));
        assert!(dir.path().join("phantombot.service").exists());
        assert!(dir.path().join("phantombot-tick.timer").exists());
    }

    #[test]
    fn dry_run_skips_writing_and_returns_zero() {
        let dir = tempfile::tempdir().unwrap();
        let mut sys = FakeSystemctl::default();
        let calls = sys.calls.clone();
        let mut seams = InstallSeams {
            systemd_env: Some(env_ready()),
            systemctl: Some(&mut sys),
            ..Default::default()
        };
        let mut input = linux_paths(dir.path());
        input.bin_path = Some("/usr/local/bin/phantombot".into());
        input.platform = Some("linux".into());
        input.dry_run = true;
        let (code, out, _err) = run(&input, &mut seams);
        assert_eq!(code, 0);
        assert!(out.contains("[dryrun] skipping background service installation"));
        assert!(calls.borrow().is_empty());
        assert!(!dir.path().join("phantombot.service").exists());
    }

    #[test]
    fn darwin_happy_path_writes_plists_and_bootstraps_into_the_gui_domain() {
        let dir = tempfile::tempdir().unwrap();
        let mut launchctl = FakeLaunchctl::default();
        let calls = launchctl.calls.clone();
        // Hermetic: never let the test derive personas from the real config
        // (TS tests inject `personas` for the same reason). `None` = the
        // pre-init box, which installs the legacy single-persona heartbeat.
        let no_personas = || -> Option<Vec<String>> { None };
        let mut seams = InstallSeams {
            launchctl: Some(&mut launchctl),
            personas: Some(&no_personas),
            ..Default::default()
        };
        let mut input = RunInstallInput {
            bin_path: Some("/usr/local/bin/phantombot".into()),
            platform: Some("darwin".into()),
            domain: Some("gui/501".into()),
            home: Some(dir.path().to_path_buf()),
            plist_path: Some(dir.path().join("dev.phantombot.plist")),
            heartbeat_plist_path: Some(dir.path().join("heartbeat.plist")),
            nightly_plist_path: Some(dir.path().join("nightly.plist")),
            tick_plist_path: Some(dir.path().join("tick.plist")),
            ..Default::default()
        };
        input.platform = Some("darwin".into());
        let (code, out, err) = run(&input, &mut seams);
        assert_eq!(code, 0, "err: {err}");
        assert!(out.contains("manage phantombot:"));
        assert!(dir.path().join("dev.phantombot.plist").exists());
        assert!(dir.path().join("heartbeat.plist").exists());
        assert!(dir.path().join("tick.plist").exists());
        assert!(calls
            .borrow()
            .iter()
            .any(|c| c.first().map(String::as_str) == Some("bootstrap")
                && c.iter().any(|a| a == "gui/501")));
    }

    #[test]
    fn unsupported_platform_reports_the_host_platform_and_exits_two() {
        let mut seams = InstallSeams::default();
        let input = RunInstallInput {
            bin_path: Some("/usr/local/bin/phantombot".into()),
            platform: Some("unsupported".into()),
            ..Default::default()
        };
        let (code, _out, err) = run(&input, &mut seams);
        assert_eq!(code, 2);
        assert!(err.contains("supports linux, darwin and windows only"));
    }

    #[test]
    fn windows_scripted_mode_needs_a_password() {
        let seams = LogonSeams {
            whoami: None,
            validate: None,
            read_vault: None,
            persisted: None,
            prompt_run_logged_off: None,
            prompt_password: None,
        };
        let who = || -> Result<String, String> { Ok("PC\\kai".into()) };
        let seams = LogonSeams {
            whoami: Some(&who),
            ..seams
        };
        let input = RunInstallInput {
            run_logged_off: Some(true),
            ..Default::default()
        };
        let mut out = String::new();
        let mut err = String::new();
        let choice =
            resolve_windows_logon(&input, "kai", &seams, &mut |s| out.push_str(s), &mut |s| {
                err.push_str(s)
            });
        assert!(choice.is_none());
        assert!(err.contains("--run-logged-off needs the Windows password"));
    }

    #[test]
    fn windows_scripted_empty_password_is_rejected_even_with_a_saved_vault_value() {
        let who = || -> Result<String, String> { Ok("PC\\kai".into()) };
        let saved = |_: &str| -> Option<String> { Some("hunter2".into()) };
        let seams = LogonSeams {
            whoami: Some(&who),
            validate: None,
            read_vault: Some(&saved),
            persisted: None,
            prompt_run_logged_off: None,
            prompt_password: None,
        };
        let input = RunInstallInput {
            run_logged_off: Some(true),
            windows_password: Some(String::new()),
            ..Default::default()
        };
        let mut out = String::new();
        let mut err = String::new();
        let choice =
            resolve_windows_logon(&input, "kai", &seams, &mut |s| out.push_str(s), &mut |s| {
                err.push_str(s)
            });
        assert!(choice.is_none());
        assert!(err.contains("--run-logged-off needs the Windows password"));
    }

    #[test]
    fn windows_scripted_empty_vault_password_is_rejected() {
        let who = || -> Result<String, String> { Ok("PC\\kai".into()) };
        let saved = |_: &str| -> Option<String> { Some(String::new()) };
        let seams = LogonSeams {
            whoami: Some(&who),
            validate: None,
            read_vault: Some(&saved),
            persisted: None,
            prompt_run_logged_off: None,
            prompt_password: None,
        };
        let input = RunInstallInput {
            run_logged_off: Some(true),
            ..Default::default()
        };
        let mut out = String::new();
        let mut err = String::new();
        let choice =
            resolve_windows_logon(&input, "kai", &seams, &mut |s| out.push_str(s), &mut |s| {
                err.push_str(s)
            });
        assert!(choice.is_none());
        assert!(err.contains("--run-logged-off needs the Windows password"));
    }

    #[test]
    fn windows_enter_reuses_the_saved_vault_password() {
        let who = || -> Result<String, String> { Ok("PC\\kai".into()) };
        let saved = |_: &str| -> Option<String> { Some("hunter2".into()) };
        let validator = |_: &str, pw: &str| -> Result<bool, String> { Ok(pw == "hunter2") };
        let prompt = |_: bool| -> Option<bool> { Some(true) };
        let typed = |_: &str, _: Option<&str>| -> Option<String> { Some(String::new()) };
        let seams = LogonSeams {
            whoami: Some(&who),
            validate: Some(&validator),
            read_vault: Some(&saved),
            persisted: None,
            prompt_run_logged_off: Some(&prompt),
            prompt_password: Some(&typed),
        };
        let input = RunInstallInput::default();
        let mut out = String::new();
        let mut err = String::new();
        let choice =
            resolve_windows_logon(&input, "kai", &seams, &mut |s| out.push_str(s), &mut |s| {
                err.push_str(s)
            });
        assert_eq!(
            choice,
            Some(WindowsLogonChoice::Password {
                username: "PC\\kai".into(),
                password: "hunter2".into()
            })
        );
    }

    #[test]
    fn windows_a_wrong_password_falls_back_to_interactive() {
        let who = || -> Result<String, String> { Ok("PC\\kai".into()) };
        let validator = |_: &str, _: &str| -> Result<bool, String> { Ok(false) };
        let seams = LogonSeams {
            whoami: Some(&who),
            validate: Some(&validator),
            read_vault: None,
            persisted: None,
            prompt_run_logged_off: None,
            prompt_password: None,
        };
        let input = RunInstallInput {
            run_logged_off: Some(true),
            windows_password: Some("wrong".into()),
            ..Default::default()
        };
        let mut out = String::new();
        let mut err = String::new();
        let choice =
            resolve_windows_logon(&input, "kai", &seams, &mut |s| out.push_str(s), &mut |s| {
                err.push_str(s)
            });
        assert_eq!(choice, Some(WindowsLogonChoice::Interactive));
        assert!(out.contains("did not validate"));
    }

    #[test]
    fn windows_a_validation_error_proceeds_with_a_warning() {
        let who = || -> Result<String, String> { Ok("PC\\kai".into()) };
        let validator =
            |_: &str, _: &str| -> Result<bool, String> { Err("no reachable store".into()) };
        let seams = LogonSeams {
            whoami: Some(&who),
            validate: Some(&validator),
            read_vault: None,
            persisted: None,
            prompt_run_logged_off: None,
            prompt_password: None,
        };
        let input = RunInstallInput {
            run_logged_off: Some(true),
            windows_password: Some("pw".into()),
            ..Default::default()
        };
        let mut out = String::new();
        let mut err = String::new();
        let choice =
            resolve_windows_logon(&input, "kai", &seams, &mut |s| out.push_str(s), &mut |s| {
                err.push_str(s)
            });
        assert_eq!(
            choice,
            Some(WindowsLogonChoice::Password {
                username: "PC\\kai".into(),
                password: "pw".into()
            })
        );
        assert!(out.contains("could not verify the Windows password"));
    }

    #[test]
    fn windows_cancelling_the_prompt_aborts() {
        let who = || -> Result<String, String> { Ok("PC\\kai".into()) };
        let prompt = |_: bool| -> Option<bool> { None };
        let seams = LogonSeams {
            whoami: Some(&who),
            validate: None,
            read_vault: None,
            persisted: None,
            prompt_run_logged_off: Some(&prompt),
            prompt_password: None,
        };
        let mut out = String::new();
        let mut err = String::new();
        let choice = resolve_windows_logon(
            &RunInstallInput::default(),
            "kai",
            &seams,
            &mut |s| out.push_str(s),
            &mut |s| err.push_str(s),
        );
        assert!(choice.is_none());
        assert!(err.contains("install cancelled"));
    }

    #[test]
    fn windows_unattended_reinstall_honours_a_persisted_password_mode() {
        let who = || -> Result<String, String> { Ok("PC\\kai".into()) };
        let saved = |_: &str| -> Option<String> { Some("hunter2".into()) };
        let validator = |_: &str, pw: &str| -> Result<bool, String> { Ok(pw == "hunter2") };
        let persisted = |_: &str| -> TaskLogonMode { TaskLogonMode::Password };
        let seams = LogonSeams {
            whoami: Some(&who),
            validate: Some(&validator),
            read_vault: Some(&saved),
            persisted: Some(&persisted),
            prompt_run_logged_off: None,
            prompt_password: None,
        };
        // No TTY here (test harness) and no prompt seam → unattended.
        let mut out = String::new();
        let mut err = String::new();
        let choice = resolve_windows_logon(
            &RunInstallInput::default(),
            "kai",
            &seams,
            &mut |s| out.push_str(s),
            &mut |s| err.push_str(s),
        );
        assert_eq!(
            choice,
            Some(WindowsLogonChoice::Password {
                username: "PC\\kai".into(),
                password: "hunter2".into()
            })
        );
    }

    #[test]
    fn windows_unattended_with_no_saved_password_downgrades_loudly() {
        let who = || -> Result<String, String> { Ok("PC\\kai".into()) };
        let persisted = |_: &str| -> TaskLogonMode { TaskLogonMode::Password };
        let seams = LogonSeams {
            whoami: Some(&who),
            validate: None,
            read_vault: None,
            persisted: Some(&persisted),
            prompt_run_logged_off: None,
            prompt_password: None,
        };
        let mut out = String::new();
        let mut err = String::new();
        let choice = resolve_windows_logon(
            &RunInstallInput::default(),
            "kai",
            &seams,
            &mut |s| out.push_str(s),
            &mut |s| err.push_str(s),
        );
        assert_eq!(choice, Some(WindowsLogonChoice::Interactive));
        assert!(out.contains("no saved password is available"));
    }

    #[test]
    fn uninstall_linux_stops_disables_and_removes_the_unit() {
        let dir = tempfile::tempdir().unwrap();
        let unit = dir.path().join("phantombot.service");
        std::fs::write(&unit, "[Unit]\n").unwrap();
        let mut sys = FakeSystemctl::default();
        let calls = sys.calls.clone();
        let mut seams = UninstallSeams {
            systemd_env: Some(env_ready()),
            systemctl: Some(&mut sys),
            ..Default::default()
        };
        let input = RunUninstallInput {
            unit_path: Some(unit.clone()),
            home: Some(dir.path().to_path_buf()),
            platform: Some("linux".into()),
            ..Default::default()
        };
        let mut out = String::new();
        let mut err = String::new();
        let code = run_uninstall(&input, &mut seams, &mut |s| out.push_str(s), &mut |s| {
            err.push_str(s)
        });
        assert_eq!(code, 0);
        assert!(out.contains("uninstall complete"));
        assert!(!unit.exists());
        let calls = calls.borrow();
        assert!(calls
            .iter()
            .any(|c| c.join(" ") == "--user stop phantombot.service"));
        assert!(calls
            .iter()
            .any(|c| c.join(" ") == "--user disable phantombot.service"));
        assert!(calls.iter().any(|c| c.join(" ") == "--user daemon-reload"));
    }

    #[test]
    fn uninstall_reports_a_missing_systemd_bus_and_still_removes_the_unit() {
        let dir = tempfile::tempdir().unwrap();
        let unit = dir.path().join("phantombot.service");
        std::fs::write(&unit, "[Unit]\n").unwrap();
        let mut sys = FakeSystemctl::default();
        let mut seams = UninstallSeams {
            systemd_env: Some(env_missing()),
            systemctl: Some(&mut sys),
            ..Default::default()
        };
        let input = RunUninstallInput {
            unit_path: Some(unit.clone()),
            home: Some(dir.path().to_path_buf()),
            platform: Some("linux".into()),
            ..Default::default()
        };
        let mut out = String::new();
        let mut err = String::new();
        let code = run_uninstall(&input, &mut seams, &mut |s| out.push_str(s), &mut |s| {
            err.push_str(s)
        });
        assert_eq!(code, 0);
        assert!(err.contains("skipping systemctl calls and just removing the unit file"));
        assert!(!unit.exists());
        assert!(out.contains("uninstall complete"));
    }

    #[test]
    fn uninstall_windows_removes_the_current_users_tasks_and_reports_complete() {
        let mut schtasks = FakeSchtasks::default();
        let calls = schtasks.calls.clone();
        let mut seams = UninstallSeams {
            schtasks: Some(&mut schtasks),
            ..Default::default()
        };
        let input = RunUninstallInput {
            persona: Some("kai".into()),
            sid: Some("S-1-5-21-1".into()),
            platform: Some("windows".into()),
            ..Default::default()
        };
        let mut out = String::new();
        let mut err = String::new();
        let code = run_uninstall(&input, &mut seams, &mut |s| out.push_str(s), &mut |s| {
            err.push_str(s)
        });
        assert_eq!(code, 0);
        assert!(out.contains("uninstall complete"));
        assert!(calls
            .borrow()
            .iter()
            .any(|c| c.first().map(String::as_str) == Some("/Query")));
    }
}
