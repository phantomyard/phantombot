//! `lib/launchd.ts`, ported: launchd plist generation and install/uninstall
//! logic for phantombot on macOS.
//!
//! Mirrors the shape of `services/systemd.rs` so the per-platform dispatch in
//! `maintenance_heal` can call either backend with the same surface area. The
//! [`LaunchctlRunner`] indirection keeps this testable: tests inject a fake
//! runner instead of actually invoking `launchctl`.
//!
//! Path layout (per-user LaunchAgents — equivalent of systemd --user):
//!
//!   ~/Library/LaunchAgents/dev.phantombot.phantombot.plist
//!   ~/Library/LaunchAgents/dev.phantombot.heartbeat.<persona>.plist  (one per served persona, #491)
//!   ~/Library/LaunchAgents/dev.phantombot.tick.plist
//!
//! Logs go to ~/Library/Logs/phantombot/<unit>.{out,err}.log. launchd appends
//! to them forever with no size cap, so the heartbeat rotates them itself.
//!
//! Note on credentials: launchd's `EnvironmentVariables` plist key only
//! accepts inline static values, and since #452 no platform sources a
//! plaintext env file anyway — phantombot decrypts the active persona's
//! vault at startup, so the agent finds credentials in `process.env` on every
//! platform without per-plist env entries here.

use crate::binary_identity::{is_current_phantombot_binary, is_phantombot_binary};
use crate::paths;
use std::path::{Path, PathBuf};

pub const PHANTOMBOT_PLIST_LABEL: &str = "dev.phantombot.phantombot";
/// LEGACY single-persona heartbeat label (pre-#491). Served-persona rigs use
/// one `dev.phantombot.heartbeat.<persona>` plist per persona instead; this
/// label survives so installs/heals/uninstalls can boot out and delete what
/// an older install left behind.
pub const HEARTBEAT_PLIST_LABEL: &str = "dev.phantombot.heartbeat";
/// RETIRED label. The nightly no longer runs on a clock (startup + the
/// heartbeat's day-rollover check trigger it now), so this plist is never
/// generated. The label survives only so an upgrade can bootout and delete
/// what an older install left in the gui domain.
pub const NIGHTLY_PLIST_LABEL: &str = "dev.phantombot.nightly";
pub const TICK_PLIST_LABEL: &str = "dev.phantombot.tick";

/// Per-persona heartbeat label (#491): `dev.phantombot.heartbeat.<persona>`.
pub fn heartbeat_plist_label_for(persona: &str) -> String {
    format!("{HEARTBEAT_PLIST_LABEL}.{persona}")
}

fn launch_agents_dir_in(home: &Path) -> PathBuf {
    home.join("Library").join("LaunchAgents")
}

fn launch_agents_dir() -> PathBuf {
    launch_agents_dir_in(&paths::home())
}

/// Directory launchd writes every unit's stdout/stderr into. Exported so the
/// log-rotation pass (#428) can cap the files launchd itself never rotates.
pub fn launchd_logs_dir_in(home: &Path) -> PathBuf {
    home.join("Library").join("Logs").join("phantombot")
}

pub fn launchd_logs_dir() -> PathBuf {
    launchd_logs_dir_in(&paths::home())
}

pub fn default_plist_path_in(home: &Path) -> PathBuf {
    launch_agents_dir_in(home).join(format!("{PHANTOMBOT_PLIST_LABEL}.plist"))
}

pub fn default_plist_path() -> PathBuf {
    default_plist_path_in(&paths::home())
}

/// Absolute paths of the main agent's stdout/stderr logs on macOS
/// (~/Library/Logs/phantombot/<label>.{out,err}.log). Mirrors the paths
/// baked into the plist's StandardOutPath/StandardErrorPath, so `phantombot
/// logs` tails the same files launchd writes.
pub fn launchd_log_paths_in(home: &Path) -> (String, String) {
    let base = launchd_logs_dir_in(home)
        .join(PHANTOMBOT_PLIST_LABEL)
        .display()
        .to_string();
    (format!("{base}.out.log"), format!("{base}.err.log"))
}

pub fn launchd_log_paths() -> (String, String) {
    launchd_log_paths_in(&paths::home())
}

/// Path of the LEGACY single-persona heartbeat plist (kept for cleanup).
pub fn heartbeat_plist_path_in(home: &Path) -> PathBuf {
    launch_agents_dir_in(home).join(format!("{HEARTBEAT_PLIST_LABEL}.plist"))
}

pub fn heartbeat_plist_path() -> PathBuf {
    heartbeat_plist_path_in(&paths::home())
}

/// Path of a per-persona heartbeat plist (#491).
pub fn heartbeat_plist_path_for(persona: &str, dir: Option<&Path>) -> PathBuf {
    let d = match dir {
        Some(d) => d.to_path_buf(),
        None => launch_agents_dir(),
    };
    d.join(format!("{}.plist", heartbeat_plist_label_for(persona)))
}

/// Persona names with an on-disk per-persona heartbeat plist, discovered by
/// listing the LaunchAgents dir — the launchd analogue of systemd's
/// `list-unit-files phantombot-heartbeat@*.timer`. File-based (not
/// `launchctl list`) so it also finds plists that failed to bootstrap.
pub fn list_heartbeat_instance_plists(dir: &Path) -> Vec<String> {
    if !dir.exists() {
        return Vec::new();
    }
    let prefix = format!("{HEARTBEAT_PLIST_LABEL}.");
    let mut personas: Vec<String> = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        // `/^dev\.phantombot\.heartbeat\.(.+)\.plist$/` — a single `.plist`
        // suffix and a non-empty persona between the prefix and it.
        if let Some(rest) = name.strip_prefix(&prefix) {
            if let Some(persona) = rest.strip_suffix(".plist") {
                if !persona.is_empty() {
                    personas.push(persona.to_string());
                }
            }
        }
    }
    personas.sort();
    personas
}

/// Path of the retired nightly plist (kept for cleanup only).
pub fn nightly_plist_path_in(home: &Path) -> PathBuf {
    launch_agents_dir_in(home).join(format!("{NIGHTLY_PLIST_LABEL}.plist"))
}

pub fn nightly_plist_path() -> PathBuf {
    nightly_plist_path_in(&paths::home())
}

pub fn tick_plist_path_in(home: &Path) -> PathBuf {
    launch_agents_dir_in(home).join(format!("{TICK_PLIST_LABEL}.plist"))
}

pub fn tick_plist_path() -> PathBuf {
    tick_plist_path_in(&paths::home())
}

/// XML-escape a value for inclusion in a plist string. Plists are XML, so
/// `&`, `<`, `>` need entities — the rest survive intact.
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

const PLIST_HEADER: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
\"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n";
const PLIST_FOOTER: &str = "</plist>\n";

/// `StartCalendarInterval` keys, in the order they are emitted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartCalendar {
    pub hour: Option<i64>,
    pub minute: Option<i64>,
    pub weekday: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct BasePlistOptions<'a> {
    pub label: &'a str,
    pub bin_path: &'a str,
    pub args: &'a [String],
    /// When true, KeepAlive=true + RunAtLoad=true (long-running daemon).
    pub keep_alive: Option<bool>,
    /// Seconds between firings (StartInterval). Mutually exclusive with calendar.
    pub start_interval_sec: Option<i64>,
    /// Calendar firing (e.g. {Hour: 2, Minute: 0}).
    pub start_calendar: Option<StartCalendar>,
    /// When true, sets RunAtLoad=true so the unit fires once on load (and again per StartInterval).
    pub run_at_load: Option<bool>,
}

fn generate_plist_in(opts: &BasePlistOptions, home: &Path) -> String {
    let mut argv: Vec<&str> = vec![opts.bin_path];
    argv.extend(opts.args.iter().map(String::as_str));
    let argv_xml = argv
        .iter()
        .map(|a| format!("    <string>{}</string>", xml_escape(a)))
        .collect::<Vec<_>>()
        .join("\n");

    let mut lines: Vec<String> = Vec::new();
    lines.push(format!("{PLIST_HEADER}<dict>"));
    lines.push("  <key>Label</key>".to_string());
    lines.push(format!("  <string>{}</string>", xml_escape(opts.label)));
    lines.push("  <key>ProgramArguments</key>".to_string());
    lines.push("  <array>".to_string());
    lines.push(argv_xml);
    lines.push("  </array>".to_string());

    let keep_alive = opts.keep_alive.unwrap_or(false);
    if opts.run_at_load.unwrap_or(keep_alive) {
        lines.push("  <key>RunAtLoad</key>".to_string());
        lines.push("  <true/>".to_string());
    }
    if keep_alive {
        // Restart on crash. The boolean form matches the systemd
        // Restart=on-failure semantics closely enough.
        lines.push("  <key>KeepAlive</key>".to_string());
        lines.push("  <true/>".to_string());
        lines.push("  <key>ThrottleInterval</key>".to_string());
        lines.push("  <integer>5</integer>".to_string());
    }
    if let Some(sec) = opts.start_interval_sec {
        lines.push("  <key>StartInterval</key>".to_string());
        lines.push(format!("  <integer>{sec}</integer>"));
    }
    if let Some(cal) = &opts.start_calendar {
        lines.push("  <key>StartCalendarInterval</key>".to_string());
        lines.push("  <dict>".to_string());
        for (key, value) in [
            ("Hour", cal.hour),
            ("Minute", cal.minute),
            ("Weekday", cal.weekday),
        ] {
            if let Some(v) = value {
                lines.push(format!("    <key>{key}</key>"));
                lines.push(format!("    <integer>{v}</integer>"));
            }
        }
        lines.push("  </dict>".to_string());
    }

    // PATH: include ~/.pi/agent/bin and ~/.local/bin so the harness's Bash
    // tool finds `phantombot` and `pi` when the agent invokes them. Mac
    // default PATH is narrow (/usr/bin:/bin:/usr/sbin:/sbin), so we have to
    // be explicit. $HOME interpolation isn't supported in plist values, so
    // it is resolved eagerly at install time.
    let home_str = home.display().to_string();
    let path_value = format!(
        "{home_str}/.pi/agent/bin:{home_str}/.local/bin:/opt/homebrew/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
    );
    lines.push("  <key>EnvironmentVariables</key>".to_string());
    lines.push("  <dict>".to_string());
    lines.push("    <key>PATH</key>".to_string());
    lines.push(format!("    <string>{}</string>", xml_escape(&path_value)));
    lines.push("  </dict>".to_string());

    // Logs: ~/Library/Logs/phantombot/<label>.{out,err}.log. Created on demand
    // by launchd; we just point at them.
    let log_base = launchd_logs_dir_in(home)
        .join(opts.label)
        .display()
        .to_string();
    lines.push("  <key>StandardOutPath</key>".to_string());
    lines.push(format!(
        "  <string>{}</string>",
        xml_escape(&format!("{log_base}.out.log"))
    ));
    lines.push("  <key>StandardErrorPath</key>".to_string());
    lines.push(format!(
        "  <string>{}</string>",
        xml_escape(&format!("{log_base}.err.log"))
    ));

    // Working dir: the user's home, mirroring how systemd starts a user unit
    // with HOME-cwd. Some phantombot subcommands resolve relative paths
    // against cwd, so this matters.
    lines.push("  <key>WorkingDirectory</key>".to_string());
    lines.push(format!("  <string>{}</string>", xml_escape(&home_str)));

    lines.push("</dict>".to_string());
    lines.push(PLIST_FOOTER.to_string());
    format!("{}\n", lines.join("\n"))
}

#[derive(Debug, Clone)]
pub struct LaunchdUnitParams {
    pub bin_path: String,
    pub args: Vec<String>,
}

/// Generate the always-on phantombot agent plist (Label dev.phantombot.phantombot).
pub fn generate_phantombot_plist(params: &LaunchdUnitParams) -> String {
    generate_phantombot_plist_in(params, &paths::home())
}

pub fn generate_phantombot_plist_in(params: &LaunchdUnitParams, home: &Path) -> String {
    generate_plist_in(
        &BasePlistOptions {
            label: PHANTOMBOT_PLIST_LABEL,
            bin_path: &params.bin_path,
            args: &params.args,
            keep_alive: Some(true),
            start_interval_sec: None,
            start_calendar: None,
            run_at_load: Some(true),
        },
        home,
    )
}

/// Generate a heartbeat plist — fires every 30 minutes. With `persona` the
/// plist is per-persona (#491): own label, `heartbeat --persona <name>` args.
/// Without it the LEGACY single-persona plist is generated (kept so pre-init
/// installs with no roster still get a heartbeat, and so tests/cleanup can
/// reproduce the old unit).
pub fn generate_heartbeat_plist(bin_path: &str, persona: Option<&str>) -> String {
    generate_heartbeat_plist_in(bin_path, persona, &paths::home())
}

pub fn generate_heartbeat_plist_in(bin_path: &str, persona: Option<&str>, home: &Path) -> String {
    let label = match persona {
        Some(p) => heartbeat_plist_label_for(p),
        None => HEARTBEAT_PLIST_LABEL.to_string(),
    };
    let args = match persona {
        Some(p) => vec![
            "heartbeat".to_string(),
            "--persona".to_string(),
            p.to_string(),
        ],
        None => vec!["heartbeat".to_string()],
    };
    generate_plist_in(
        &BasePlistOptions {
            label: &label,
            bin_path,
            args: &args,
            keep_alive: None,
            start_interval_sec: Some(30 * 60),
            start_calendar: None,
            run_at_load: None,
        },
        home,
    )
}

/// Generate the tick plist — fires every 60 seconds.
///
/// launchd's minimum reliable StartInterval is roughly 10s; 60s matches
/// the systemd timer cadence exactly so cron-style schedules behave the
/// same on both platforms.
pub fn generate_tick_plist(bin_path: &str) -> String {
    generate_tick_plist_in(bin_path, &paths::home())
}

pub fn generate_tick_plist_in(bin_path: &str, home: &Path) -> String {
    generate_plist_in(
        &BasePlistOptions {
            label: TICK_PLIST_LABEL,
            bin_path,
            args: &["tick".to_string()],
            keep_alive: None,
            start_interval_sec: Some(60),
            start_calendar: None,
            run_at_load: None,
        },
        home,
    )
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchctlResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl LaunchctlResult {
    pub fn ok(stdout: &str) -> Self {
        LaunchctlResult {
            exit_code: 0,
            stdout: stdout.to_string(),
            stderr: String::new(),
        }
    }
    pub fn fail(code: i32, stderr: &str) -> Self {
        LaunchctlResult {
            exit_code: code,
            stdout: String::new(),
            stderr: stderr.to_string(),
        }
    }
}

pub trait LaunchctlRunner {
    fn run(&mut self, args: &[&str]) -> LaunchctlResult;
}

/// Real `launchctl`, inheriting the process environment.
pub struct ProcessLaunchctlRunner;

impl LaunchctlRunner for ProcessLaunchctlRunner {
    fn run(&mut self, args: &[&str]) -> LaunchctlResult {
        match std::process::Command::new("launchctl").args(args).output() {
            Ok(out) => LaunchctlResult {
                exit_code: out.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&out.stdout).to_string(),
                stderr: String::from_utf8_lossy(&out.stderr).to_string(),
            },
            Err(e) => LaunchctlResult {
                exit_code: -1,
                stdout: String::new(),
                stderr: e.to_string(),
            },
        }
    }
}

fn current_uid() -> Option<u32> {
    #[cfg(unix)]
    {
        Some(unsafe { libc::getuid() })
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Resolve the gui domain target for the current user. launchd's modern
/// (10.10+) command surface is domain-scoped: `gui/<uid>` is the user's
/// graphical session, the closest analogue to systemd --user.
pub fn gui_domain(uid: Option<u32>) -> Result<String, String> {
    let u = uid.or_else(current_uid);
    match u {
        Some(u) => Ok(format!("gui/{u}")),
        None => Err("cannot determine current uid for launchd gui domain".to_string()),
    }
}

#[derive(Debug, Clone, Default)]
pub struct InstallLaunchdOptions {
    pub bin_path: String,
    /// Personas to install per-persona heartbeat plists for (#491) — default
    /// persona FIRST, same contract as systemd's `installPhantombotUnit`.
    /// `None` (no config on a pre-init box) installs the LEGACY single-persona
    /// heartbeat plist instead.
    pub personas: Option<Vec<String>>,
    /// Path overrides — tests use these to keep writes inside a tmpdir.
    pub plist_path: Option<PathBuf>,
    pub heartbeat_plist_path: Option<PathBuf>,
    pub nightly_plist_path: Option<PathBuf>,
    pub tick_plist_path: Option<PathBuf>,
    /// Override the LaunchAgents dir for per-persona plists (tests).
    pub agents_dir: Option<PathBuf>,
    /// Override the home whose Library dirs are used (tests).
    pub home: Option<PathBuf>,
    /// Override gui domain (e.g. gui/501). Defaults to gui/<current uid>.
    pub domain: Option<String>,
}

/// Write the live plists, then bootstrap each into the user's gui domain.
///
/// `bootstrap` is the modern install verb (replaces `load`): it both loads the
/// unit and starts it (KeepAlive=true) or schedules it (StartInterval). If a
/// unit with the same Label is already loaded, bootstrap fails with EBUSY — we
/// bootout first to make the operation idempotent for upgrade scenarios.
pub fn install_phantombot_plists(
    launchctl: &mut dyn LaunchctlRunner,
    opts: &InstallLaunchdOptions,
    out: &mut dyn FnMut(&str),
    err: &mut dyn FnMut(&str),
) -> std::io::Result<bool> {
    let home = opts.home.clone().unwrap_or_else(paths::home);
    let domain = match &opts.domain {
        Some(d) => d.clone(),
        None => match gui_domain(None) {
            Ok(d) => d,
            Err(e) => {
                err(&format!("{e}\n"));
                return Ok(false);
            }
        },
    };
    let main_path = opts
        .plist_path
        .clone()
        .unwrap_or_else(|| default_plist_path_in(&home));
    let hb_path = opts
        .heartbeat_plist_path
        .clone()
        .unwrap_or_else(|| heartbeat_plist_path_in(&home));
    let ng_path = opts
        .nightly_plist_path
        .clone()
        .unwrap_or_else(|| nightly_plist_path_in(&home));
    let tk_path = opts
        .tick_plist_path
        .clone()
        .unwrap_or_else(|| tick_plist_path_in(&home));

    let mut plists: Vec<(PathBuf, String, String)> = vec![(
        main_path,
        PHANTOMBOT_PLIST_LABEL.to_string(),
        generate_phantombot_plist_in(
            &LaunchdUnitParams {
                bin_path: opts.bin_path.clone(),
                args: vec!["run".to_string()],
            },
            &home,
        ),
    )];
    // One heartbeat plist per served persona (#491) when the roster is known;
    // the legacy single-persona plist when it isn't (pre-init box).
    match &opts.personas {
        None => plists.push((
            hb_path.clone(),
            HEARTBEAT_PLIST_LABEL.to_string(),
            generate_heartbeat_plist_in(&opts.bin_path, None, &home),
        )),
        Some(personas) => {
            let agents_dir = opts
                .agents_dir
                .clone()
                .unwrap_or_else(|| launch_agents_dir_in(&home));
            for persona in personas {
                plists.push((
                    heartbeat_plist_path_for(persona, Some(&agents_dir)),
                    heartbeat_plist_label_for(persona),
                    generate_heartbeat_plist_in(&opts.bin_path, Some(persona), &home),
                ));
            }
        }
    }
    plists.push((
        tk_path,
        TICK_PLIST_LABEL.to_string(),
        generate_tick_plist_in(&opts.bin_path, &home),
    ));

    // Make sure the logs dir exists — launchd will refuse to start the
    // service if StandardOutPath/StandardErrorPath point at a non-existent
    // directory.
    std::fs::create_dir_all(launchd_logs_dir_in(&home))?;

    for (path, _label, body) in &plists {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, body)?;
        out(&format!("wrote plist: {}\n", path.display()));
    }

    // Idempotent install: bootout any pre-existing target (best-effort,
    // don't fail if it isn't loaded), then bootstrap fresh.
    for (_path, label, _body) in &plists {
        let target = format!("{domain}/{label}");
        launchctl.run(&["bootout", &target]);
    }

    // Track whether the default persona's heartbeat plist loaded — the
    // legacy single-persona plist is only retired once its replacement is
    // verifiably in the domain (same migration rule as the systemd heal).
    let default_label: Option<String> = match &opts.personas {
        Some(p) if !p.is_empty() => Some(heartbeat_plist_label_for(&p[0])),
        _ => None,
    };
    let mut default_instance_ready = opts.personas.is_none();
    for (path, label, _body) in &plists {
        let path_str = path.display().to_string();
        let r = launchctl.run(&["bootstrap", &domain, &path_str]);
        if r.exit_code != 0 {
            let detail = if r.stderr.trim().is_empty() {
                r.stdout.trim()
            } else {
                r.stderr.trim()
            };
            err(&format!(
                "launchctl bootstrap {domain} {path_str} failed ({}): {detail}\n",
                r.exit_code
            ));
            return Ok(false);
        }
        if default_label.as_deref() == Some(label.as_str()) {
            default_instance_ready = true;
        }
    }

    // Migration: boot out + delete the legacy single-persona heartbeat plist
    // once the default persona's per-persona replacement is loaded. Only
    // after a CONFIRMED unload — a transient bootout failure must keep the
    // plist on disk so a later heal/install can retry the unload.
    if opts.personas.is_some()
        && default_instance_ready
        && hb_path.exists()
        && confirmed_unload(launchctl, &domain, HEARTBEAT_PLIST_LABEL)
    {
        std::fs::remove_file(&hb_path)?;
        out(&format!("removed retired plist: {}\n", hb_path.display()));
    }

    // Upgrade cleanup: an install from before the nightly timer was retired
    // still has the 02:00 agent loaded. Bootout + delete it so it can't fire a
    // duplicate sweep. Guarded on the plist existing, so a fresh Mac issues no
    // extra launchctl call at all.
    if ng_path.exists() && confirmed_unload(launchctl, &domain, NIGHTLY_PLIST_LABEL) {
        std::fs::remove_file(&ng_path)?;
        out(&format!("removed retired plist: {}\n", ng_path.display()));
    }
    out(&format!(
        "bootstrapped {PHANTOMBOT_PLIST_LABEL} + {} heartbeat plist(s) + tick into {domain}\n",
        opts.personas.as_ref().map(|p| p.len()).unwrap_or(1)
    ));
    Ok(true)
}

#[derive(Debug, Clone, Default)]
pub struct UninstallLaunchdOptions {
    pub plist_path: Option<PathBuf>,
    pub heartbeat_plist_path: Option<PathBuf>,
    pub nightly_plist_path: Option<PathBuf>,
    pub tick_plist_path: Option<PathBuf>,
    /// Override the LaunchAgents dir for per-persona plist discovery (tests).
    pub agents_dir: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub domain: Option<String>,
}

pub fn uninstall_phantombot_plists(
    launchctl: &mut dyn LaunchctlRunner,
    opts: &UninstallLaunchdOptions,
    out: &mut dyn FnMut(&str),
) -> std::io::Result<bool> {
    let home = opts.home.clone().unwrap_or_else(paths::home);
    let domain = match &opts.domain {
        Some(d) => d.clone(),
        None => match gui_domain(None) {
            Ok(d) => d,
            Err(e) => {
                out(&format!("{e}\n"));
                return Ok(false);
            }
        },
    };
    let main_path = opts
        .plist_path
        .clone()
        .unwrap_or_else(|| default_plist_path_in(&home));
    let hb_path = opts
        .heartbeat_plist_path
        .clone()
        .unwrap_or_else(|| heartbeat_plist_path_in(&home));
    let ng_path = opts
        .nightly_plist_path
        .clone()
        .unwrap_or_else(|| nightly_plist_path_in(&home));
    let tk_path = opts
        .tick_plist_path
        .clone()
        .unwrap_or_else(|| tick_plist_path_in(&home));

    // Every per-persona heartbeat plist on disk (#491), then the retired
    // labels, then the main agent. Discovery defaults to the resolved
    // heartbeat plist's own directory so test path overrides stay hermetic.
    let agents_dir = opts.agents_dir.clone().unwrap_or_else(|| {
        hb_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(launch_agents_dir)
    });
    let instance_personas = list_heartbeat_instance_plists(&agents_dir);
    let mut labels: Vec<String> = vec![
        TICK_PLIST_LABEL.to_string(),
        NIGHTLY_PLIST_LABEL.to_string(),
    ];
    labels.extend(
        instance_personas
            .iter()
            .map(|p| heartbeat_plist_label_for(p)),
    );
    labels.push(HEARTBEAT_PLIST_LABEL.to_string());
    labels.push(PHANTOMBOT_PLIST_LABEL.to_string());
    // bootout each label (best-effort). A missing target returns non-zero
    // — that's fine, we just want it gone from the domain.
    for label in &labels {
        let target = format!("{domain}/{label}");
        let r = launchctl.run(&["bootout", &target]);
        if r.exit_code != 0 {
            out(&format!(
                "launchctl bootout {target} returned {} (continuing)\n",
                r.exit_code
            ));
        }
    }

    // Main plist gets a "(no plist at …)" log if absent so the user can tell
    // whether they ever installed; companion plists are silent if absent.
    if main_path.exists() {
        std::fs::remove_file(&main_path)?;
        out(&format!("removed {}\n", main_path.display()));
    } else {
        out(&format!("(no plist at {})\n", main_path.display()));
    }
    for p in [&hb_path, &ng_path, &tk_path] {
        if p.exists() {
            std::fs::remove_file(p)?;
            out(&format!("removed {}\n", p.display()));
        }
    }
    for persona in &instance_personas {
        let p = heartbeat_plist_path_for(persona, Some(&agents_dir));
        if p.exists() {
            std::fs::remove_file(&p)?;
            out(&format!("removed {}\n", p.display()));
        }
    }
    Ok(true)
}

#[derive(Debug, Clone, Default)]
pub struct EnsureLaunchdHeartbeatOptions {
    pub bin_path: String,
    /// Served personas — default FIRST (servedPersonasOf contract).
    pub personas: Vec<String>,
    pub domain: String,
    /// Override the home whose Library dirs are used (tests).
    pub home: Option<PathBuf>,
    /// Override the LaunchAgents dir (tests).
    pub agents_dir: Option<PathBuf>,
    /// Override the legacy heartbeat plist path (tests).
    pub legacy_heartbeat_path: Option<PathBuf>,
    /// Override the retired nightly plist path (tests).
    pub legacy_nightly_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnsureLaunchdHeartbeatResult {
    /// Plist files (re)written because content drifted.
    pub rewrote: Vec<String>,
    pub backups: Vec<String>,
    /// Labels (re)bootstrapped into the gui domain this pass.
    pub bootstrapped: Vec<String>,
    /// Per-persona labels removed because their persona is no longer served.
    pub removed: Vec<String>,
    /// Per-persona labels whose reload was skipped: a stale job stayed loaded
    /// because bootout failed. The on-disk body still matches the loaded job,
    /// so the next heal retries.
    pub reload_failed: Vec<String>,
    /// Per-persona labels whose plist was left in place because bootout
    /// failed and launchd still has the job loaded.
    pub remove_failed: Vec<String>,
    /// True when the legacy single-persona heartbeat plist was retired.
    pub retired_legacy: bool,
    /// True when the retired `dev.phantombot.nightly` plist was booted out
    /// and deleted this pass (#510).
    pub retired_nightly: bool,
}

/// Boot a label out of the domain and confirm the unload before any caller
/// removes the backing plist. Returns true only when the job is verifiably
/// NOT loaded afterwards — bootout succeeded, or a `print` probe confirms
/// the job is absent. Deleting a plist without this check turns a transient
/// bootout failure into an unrecoverable state (#494 review).
fn confirmed_unload(launchctl: &mut dyn LaunchctlRunner, domain: &str, label: &str) -> bool {
    let target = format!("{domain}/{label}");
    let out = launchctl.run(&["bootout", &target]);
    if out.exit_code == 0 {
        return true;
    }
    let probe = launchctl.run(&["print", &target]);
    probe.exit_code != 0
}

/// Reconcile per-persona heartbeat plists with the served-persona roster
/// (#491) — the launchd analogue of the systemd heal's instance
/// reconciliation. Idempotent; called by `phantombot install`, the persona
/// lifecycle sync, and the heartbeat's own periodic heal.
///
/// The legacy single-persona plist is retired only AFTER the default
/// persona's plist is verifiably loaded — a failed bootstrap keeps the legacy
/// heartbeat rather than leaving the host with none.
pub fn ensure_launchd_heartbeat_instances(
    launchctl: &mut dyn LaunchctlRunner,
    opts: &EnsureLaunchdHeartbeatOptions,
) -> std::io::Result<EnsureLaunchdHeartbeatResult> {
    let home = opts.home.clone().unwrap_or_else(paths::home);
    let dir = opts
        .agents_dir
        .clone()
        .unwrap_or_else(|| launch_agents_dir_in(&home));
    let legacy_path = opts
        .legacy_heartbeat_path
        .clone()
        .unwrap_or_else(|| heartbeat_plist_path_in(&home));
    let nightly_path = opts
        .legacy_nightly_path
        .clone()
        .unwrap_or_else(|| nightly_plist_path_in(&home));
    let mut result = EnsureLaunchdHeartbeatResult::default();
    std::fs::create_dir_all(&dir)?;
    std::fs::create_dir_all(launchd_logs_dir_in(&home))?;

    let mut default_ready = false;
    for (i, persona) in opts.personas.iter().enumerate() {
        let label = heartbeat_plist_label_for(persona);
        let path = heartbeat_plist_path_for(persona, Some(&dir));
        let expected = generate_heartbeat_plist_in(&opts.bin_path, Some(persona), &home);
        let current: Option<String> = if path.exists() {
            Some(std::fs::read_to_string(&path)?)
        } else {
            None
        };
        let dirty = current.as_deref() != Some(expected.as_str());
        let target = format!("{}/{}", opts.domain, label);
        let loaded = launchctl.run(&["print", &target]);
        let was_loaded = loaded.exit_code == 0;
        if was_loaded && !dirty {
            if i == 0 {
                default_ready = true;
            }
            continue;
        }
        // Missing, stale, or not loaded: reload from disk. When a stale job
        // is still loaded, bootout must succeed BEFORE the plist is rewritten
        // — a failed bootout would otherwise leave the on-disk body matching
        // `expected` while launchd keeps running the old job (#494 review).
        if was_loaded && dirty {
            let out = launchctl.run(&["bootout", &target]);
            if out.exit_code != 0 {
                result.reload_failed.push(label);
                continue;
            }
        }
        if dirty {
            if let Some(cur) = &current {
                let bak = PathBuf::from(format!("{}.bak", path.display()));
                std::fs::write(&bak, cur)?;
                result.backups.push(bak.display().to_string());
            }
            std::fs::write(&path, &expected)?;
            result.rewrote.push(label.clone());
        }
        let path_str = path.display().to_string();
        let r = launchctl.run(&["bootstrap", &opts.domain, &path_str]);
        if r.exit_code == 0 {
            result.bootstrapped.push(label);
            if i == 0 {
                default_ready = true;
            }
        }
    }

    // Retire plists whose persona is no longer served. The plist file is the
    // only handle a later heal has to find/retry the unload, so it is deleted
    // only after the job is verifiably gone from the domain.
    for persona in list_heartbeat_instance_plists(&dir) {
        if opts.personas.iter().any(|p| p == &persona) {
            continue;
        }
        let label = heartbeat_plist_label_for(&persona);
        let p = heartbeat_plist_path_for(&persona, Some(&dir));
        if confirmed_unload(launchctl, &opts.domain, &label) {
            if p.exists() {
                std::fs::remove_file(&p)?;
            }
            result.removed.push(label);
        } else {
            result.remove_failed.push(label);
        }
    }

    // Retire the legacy single-persona heartbeat only once its replacement
    // (the default persona's plist) is loaded and the legacy job itself is
    // verifiably unloaded — same retry-handle rule as above.
    if default_ready
        && legacy_path.exists()
        && confirmed_unload(launchctl, &opts.domain, HEARTBEAT_PLIST_LABEL)
    {
        std::fs::remove_file(&legacy_path)?;
        result.retired_legacy = true;
    }

    // Retire the nightly plist too (#510): nothing depends on this label, so
    // no replacement to wait for.
    if nightly_path.exists() && confirmed_unload(launchctl, &opts.domain, NIGHTLY_PLIST_LABEL) {
        std::fs::remove_file(&nightly_path)?;
        result.retired_nightly = true;
    }
    Ok(result)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncHeartbeatInstancesResult {
    pub armed: Vec<String>,
    pub disabled: Vec<String>,
}

/// `defaultSyncLaunchdHeartbeatInstances`: provision/tear down heartbeat
/// plists to match the served persona set. `None` when instance management
/// isn't possible here (not macOS, not the installed binary, or no gui
/// domain).
pub fn default_sync_launchd_heartbeat_instances(
    personas: &[String],
) -> Option<SyncHeartbeatInstancesResult> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    if !is_current_phantombot_binary() {
        return None;
    }
    let domain = gui_domain(None).ok()?;
    let bin_path = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_owned))
        .unwrap_or_default();
    let mut launchctl = ProcessLaunchctlRunner;
    let r = ensure_launchd_heartbeat_instances(
        &mut launchctl,
        &EnsureLaunchdHeartbeatOptions {
            bin_path,
            personas: personas.to_vec(),
            domain,
            ..Default::default()
        },
    )
    .ok()?;
    Some(SyncHeartbeatInstancesResult {
        armed: r.bootstrapped,
        disabled: r.removed,
    })
}

#[derive(Debug, Clone)]
pub struct EnsurePlistCurrentOptions {
    pub plist_path: PathBuf,
    pub bin_path: String,
    pub domain: String,
    pub home: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnsurePlistCurrentResult {
    pub rerendered: bool,
    pub backup_path: Option<PathBuf>,
}

/// Compare the on-disk plist at `plist_path` against the canonical template
/// for `bin_path`. If absent or different, write the canonical template and
/// `launchctl bootout` + `launchctl bootstrap` to reload.
pub fn ensure_plist_current(
    launchctl: &mut dyn LaunchctlRunner,
    opts: &EnsurePlistCurrentOptions,
) -> std::io::Result<EnsurePlistCurrentResult> {
    let home = opts.home.clone().unwrap_or_else(paths::home);
    let expected = generate_phantombot_plist_in(
        &LaunchdUnitParams {
            bin_path: opts.bin_path.clone(),
            args: vec!["run".to_string()],
        },
        &home,
    );
    let current: Option<String> = if opts.plist_path.exists() {
        Some(std::fs::read_to_string(&opts.plist_path)?)
    } else {
        None
    };
    if current.as_deref() == Some(expected.as_str()) {
        return Ok(EnsurePlistCurrentResult::default());
    }
    if let Some(parent) = opts.plist_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let backup_path = if let Some(cur) = &current {
        let bak = PathBuf::from(format!("{}.bak", opts.plist_path.display()));
        std::fs::write(&bak, cur)?;
        Some(bak)
    } else {
        None
    };
    std::fs::write(&opts.plist_path, &expected)?;
    let target = format!("{}/{}", opts.domain, PHANTOMBOT_PLIST_LABEL);
    launchctl.run(&["bootout", &target]);
    let path_str = opts.plist_path.display().to_string();
    launchctl.run(&["bootstrap", &opts.domain, &path_str]);
    Ok(EnsurePlistCurrentResult {
        rerendered: true,
        backup_path,
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServiceControlResult {
    pub ok: bool,
    pub stderr: Option<String>,
}

pub trait LaunchdServiceControl {
    fn is_active(&mut self) -> bool;
    fn start(&mut self) -> ServiceControlResult;
    fn stop(&mut self) -> ServiceControlResult;
    fn restart(&mut self) -> ServiceControlResult;
    fn rerender_unit_if_stale(&mut self) -> EnsurePlistCurrentResult;
}

/// Production LaunchdServiceControl backed by real launchctl. Reports
/// is_active=false on any error so callers can treat "service unknown" the
/// same as "not running".
pub struct DefaultLaunchdServiceControl {
    runner: ProcessLaunchctlRunner,
}

impl DefaultLaunchdServiceControl {
    pub fn new() -> Self {
        DefaultLaunchdServiceControl {
            runner: ProcessLaunchctlRunner,
        }
    }
}

impl Default for DefaultLaunchdServiceControl {
    fn default() -> Self {
        Self::new()
    }
}

fn fail_with(message: String) -> ServiceControlResult {
    ServiceControlResult {
        ok: false,
        stderr: Some(message),
    }
}

impl LaunchdServiceControl for DefaultLaunchdServiceControl {
    fn is_active(&mut self) -> bool {
        let Ok(domain) = gui_domain(None) else {
            return false;
        };
        let target = format!("{domain}/{PHANTOMBOT_PLIST_LABEL}");
        let r = self.runner.run(&["print", &target]);
        r.exit_code == 0
    }

    fn start(&mut self) -> ServiceControlResult {
        let domain = match gui_domain(None) {
            Ok(d) => d,
            Err(e) => return fail_with(e),
        };
        let target = format!("{domain}/{PHANTOMBOT_PLIST_LABEL}");
        // Our main agent is KeepAlive=true, so `stop()` fully unloads it with
        // `bootout`. `start` splits on load state: kickstart when loaded,
        // bootstrap from the plist when booted out, sidestepping bootstrap's
        // EBUSY-when-already-loaded error.
        let loaded = self.runner.run(&["print", &target]);
        if loaded.exit_code == 0 {
            let r = self.runner.run(&["kickstart", &target]);
            return if r.exit_code == 0 {
                ServiceControlResult {
                    ok: true,
                    stderr: None,
                }
            } else {
                ServiceControlResult {
                    ok: false,
                    stderr: Some(if r.stderr.trim().is_empty() {
                        format!("exit {}", r.exit_code)
                    } else {
                        r.stderr.trim().to_string()
                    }),
                }
            };
        }
        let plist_path = default_plist_path();
        if !plist_path.exists() {
            return fail_with(format!(
                "no LaunchAgent installed at {} — run 'phantombot install' first",
                plist_path.display()
            ));
        }
        let path_str = plist_path.display().to_string();
        let r = self.runner.run(&["bootstrap", &domain, &path_str]);
        if r.exit_code == 0 {
            ServiceControlResult {
                ok: true,
                stderr: None,
            }
        } else {
            ServiceControlResult {
                ok: false,
                stderr: Some(if r.stderr.trim().is_empty() {
                    format!("exit {}", r.exit_code)
                } else {
                    r.stderr.trim().to_string()
                }),
            }
        }
    }

    fn stop(&mut self) -> ServiceControlResult {
        let domain = match gui_domain(None) {
            Ok(d) => d,
            Err(e) => return fail_with(e),
        };
        let target = format!("{domain}/{PHANTOMBOT_PLIST_LABEL}");
        // KeepAlive=true means a plain `kill` would be relaunched immediately.
        let r = self.runner.run(&["bootout", &target]);
        if r.exit_code == 0 {
            return ServiceControlResult {
                ok: true,
                stderr: None,
            };
        }
        // bootout on a not-loaded agent exits non-zero; treat "already gone"
        // as success rather than surfacing a spurious error.
        let still_loaded = self.runner.run(&["print", &target]);
        if still_loaded.exit_code != 0 {
            return ServiceControlResult {
                ok: true,
                stderr: None,
            };
        }
        ServiceControlResult {
            ok: false,
            stderr: Some(if r.stderr.trim().is_empty() {
                format!("exit {}", r.exit_code)
            } else {
                r.stderr.trim().to_string()
            }),
        }
    }

    fn restart(&mut self) -> ServiceControlResult {
        let domain = match gui_domain(None) {
            Ok(d) => d,
            Err(e) => return fail_with(e),
        };
        let target = format!("{domain}/{PHANTOMBOT_PLIST_LABEL}");
        // `kickstart -k` stops the running instance (if any) and starts a
        // fresh one — the launchd analogue of `systemctl restart`.
        let r = self.runner.run(&["kickstart", "-k", &target]);
        if r.exit_code == 0 {
            ServiceControlResult {
                ok: true,
                stderr: None,
            }
        } else {
            ServiceControlResult {
                ok: false,
                stderr: Some(if r.stderr.trim().is_empty() {
                    format!("exit {}", r.exit_code)
                } else {
                    r.stderr.trim().to_string()
                }),
            }
        }
    }

    fn rerender_unit_if_stale(&mut self) -> EnsurePlistCurrentResult {
        let Some(bin_path) = std::env::current_exe()
            .ok()
            .and_then(|p| p.to_str().map(str::to_owned))
        else {
            return EnsurePlistCurrentResult::default();
        };
        if !is_phantombot_binary(&bin_path) {
            return EnsurePlistCurrentResult::default();
        }
        let plist_path = default_plist_path();
        if !plist_path.exists() {
            return EnsurePlistCurrentResult::default();
        }
        let Ok(domain) = gui_domain(None) else {
            return EnsurePlistCurrentResult::default();
        };
        ensure_plist_current(
            &mut self.runner,
            &EnsurePlistCurrentOptions {
                plist_path,
                bin_path,
                domain,
                home: None,
            },
        )
        .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeLaunchctl {
        calls: Vec<Vec<String>>,
        responses: std::collections::VecDeque<LaunchctlResult>,
    }

    impl FakeLaunchctl {
        fn new() -> Self {
            Self::default()
        }
        fn push(&mut self, r: LaunchctlResult) {
            self.responses.push_back(r);
        }
    }

    impl LaunchctlRunner for FakeLaunchctl {
        fn run(&mut self, args: &[&str]) -> LaunchctlResult {
            self.calls
                .push(args.iter().map(|s| s.to_string()).collect());
            self.responses
                .pop_front()
                .unwrap_or_else(|| LaunchctlResult::ok(""))
        }
    }

    struct Sink(std::cell::RefCell<String>);
    impl Sink {
        fn new() -> Self {
            Sink(std::cell::RefCell::new(String::new()))
        }
        fn text(&self) -> String {
            self.0.borrow().clone()
        }
    }

    struct TempHome {
        _tmp: tempfile::TempDir,
        home: PathBuf,
    }

    fn temp_home() -> TempHome {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        TempHome { _tmp: tmp, home }
    }

    fn paths_in(home: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        (
            default_plist_path_in(home),
            heartbeat_plist_path_in(home),
            nightly_plist_path_in(home),
            tick_plist_path_in(home),
        )
    }

    #[test]
    fn renders_a_launch_on_boot_keep_alive_plist_with_the_bin_path_as_program_arguments() {
        let home = temp_home();
        let plist = generate_phantombot_plist_in(
            &LaunchdUnitParams {
                bin_path: "/Users/andrew/.local/bin/phantombot".to_string(),
                args: vec!["run".to_string()],
            },
            &home.home,
        );
        assert!(plist.contains(&format!("<string>{PHANTOMBOT_PLIST_LABEL}</string>")));
        assert!(plist.contains("<string>/Users/andrew/.local/bin/phantombot</string>"));
        assert!(plist.contains("<string>run</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>"));
        assert!(plist.contains("<key>KeepAlive</key>"));
        assert!(plist.contains("<key>ThrottleInterval</key>"));
        // Always-on units don't get a fire schedule.
        assert!(!plist.contains("<key>StartInterval</key>"));
        assert!(!plist.contains("<key>StartCalendarInterval</key>"));
    }

    #[test]
    fn xml_escapes_ampersands_and_angle_brackets_in_bin_path() {
        let home = temp_home();
        let plist = generate_phantombot_plist_in(
            &LaunchdUnitParams {
                bin_path: "/usr/local/odd&path/<phantombot>".to_string(),
                args: vec!["run".to_string()],
            },
            &home.home,
        );
        assert!(plist.contains("<string>/usr/local/odd&amp;path/&lt;phantombot&gt;</string>"));
    }

    #[test]
    fn includes_a_usable_path_so_subprocess_agents_can_find_pi_phantombot() {
        let home = temp_home();
        let plist = generate_phantombot_plist_in(
            &LaunchdUnitParams {
                bin_path: "/Users/andrew/.local/bin/phantombot".to_string(),
                args: vec!["run".to_string()],
            },
            &home.home,
        );
        assert!(plist.contains("<key>PATH</key>"));
        assert!(plist.contains("/.local/bin"));
        assert!(plist.contains("/opt/homebrew/bin"));
    }

    #[test]
    fn logs_go_to_the_library_logs_phantombot_dir() {
        let home = temp_home();
        let plist = generate_phantombot_plist_in(
            &LaunchdUnitParams {
                bin_path: "/Users/andrew/.local/bin/phantombot".to_string(),
                args: vec!["run".to_string()],
            },
            &home.home,
        );
        assert!(plist.contains(&format!("{PHANTOMBOT_PLIST_LABEL}.out.log")));
        assert!(plist.contains(&format!("{PHANTOMBOT_PLIST_LABEL}.err.log")));
    }

    #[test]
    fn heartbeat_fires_every_30_minutes() {
        let home = temp_home();
        let plist = generate_heartbeat_plist_in("/usr/local/bin/phantombot", None, &home.home);
        assert!(plist.contains(&format!("<string>{HEARTBEAT_PLIST_LABEL}</string>")));
        assert!(plist.contains("<string>heartbeat</string>"));
        assert!(plist.contains("<key>StartInterval</key>"));
        assert!(plist.contains("<integer>1800</integer>"));
        assert!(!plist.contains("<key>KeepAlive</key>"));
    }

    #[test]
    fn tick_fires_every_60_seconds() {
        let home = temp_home();
        let plist = generate_tick_plist_in("/usr/local/bin/phantombot", &home.home);
        assert!(plist.contains(&format!("<string>{TICK_PLIST_LABEL}</string>")));
        assert!(plist.contains("<string>tick</string>"));
        assert!(plist.contains("<key>StartInterval</key>"));
        assert!(plist.contains("<integer>60</integer>"));
    }

    #[test]
    fn heartbeat_with_a_persona_gets_its_own_label_and_persona_args() {
        let home = temp_home();
        let plist =
            generate_heartbeat_plist_in("/usr/local/bin/phantombot", Some("omar"), &home.home);
        assert!(plist.contains("<string>dev.phantombot.heartbeat.omar</string>"));
        assert!(plist.contains("<string>heartbeat</string>"));
        assert!(plist.contains("<string>--persona</string>"));
        assert!(plist.contains("<string>omar</string>"));
    }

    #[test]
    fn list_heartbeat_instance_plists_discovers_persona_names_from_disk() {
        let home = temp_home();
        let dir = launch_agents_dir_in(&home.home);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("dev.phantombot.heartbeat.max.plist"), "x").unwrap();
        std::fs::write(dir.join("dev.phantombot.heartbeat.kai.plist"), "x").unwrap();
        std::fs::write(dir.join("dev.phantombot.heartbeat.plist"), "x").unwrap();
        std::fs::write(dir.join("dev.phantombot.tick.plist"), "x").unwrap();
        assert_eq!(
            list_heartbeat_instance_plists(&dir),
            vec!["kai".to_string(), "max".to_string()]
        );
    }

    #[test]
    fn install_writes_the_three_live_plists_then_bootstraps_each_into_the_gui_domain() {
        let home = temp_home();
        let (main_path, hb_path, ng_path, tk_path) = paths_in(&home.home);
        let mut lc = FakeLaunchctl::new();
        let out = Sink::new();
        let err = Sink::new();
        let mut out_f = |s: &str| out.0.borrow_mut().push_str(s);
        let mut err_f = |s: &str| err.0.borrow_mut().push_str(s);
        let ok = install_phantombot_plists(
            &mut lc,
            &InstallLaunchdOptions {
                bin_path: "/Users/andrew/.local/bin/phantombot".to_string(),
                plist_path: Some(main_path.clone()),
                heartbeat_plist_path: Some(hb_path.clone()),
                nightly_plist_path: Some(ng_path.clone()),
                tick_plist_path: Some(tk_path.clone()),
                domain: Some("gui/501".to_string()),
                home: Some(home.home.clone()),
                ..Default::default()
            },
            &mut out_f,
            &mut err_f,
        )
        .unwrap();
        assert!(ok);
        // The retired nightly plist is never written.
        assert!(!ng_path.exists());
        for path in [&main_path, &hb_path, &tk_path] {
            let body = std::fs::read_to_string(path).unwrap();
            assert!(body.contains("<?xml version=\"1.0\""));
            assert!(body.contains("<key>Label</key>"));
        }
        let sequence: Vec<String> = lc.calls.iter().map(|c| c.join(" ")).collect();
        assert_eq!(
            sequence,
            vec![
                format!("bootout gui/501/{PHANTOMBOT_PLIST_LABEL}"),
                format!("bootout gui/501/{HEARTBEAT_PLIST_LABEL}"),
                format!("bootout gui/501/{TICK_PLIST_LABEL}"),
                format!("bootstrap gui/501 {}", main_path.display()),
                format!("bootstrap gui/501 {}", hb_path.display()),
                format!("bootstrap gui/501 {}", tk_path.display()),
            ]
        );
        assert!(out.text().contains("bootstrapped"));
    }

    #[test]
    fn install_boots_out_and_deletes_a_nightly_plist_left_by_an_older_install() {
        let home = temp_home();
        let (main_path, hb_path, ng_path, tk_path) = paths_in(&home.home);
        std::fs::create_dir_all(ng_path.parent().unwrap()).unwrap();
        std::fs::write(&ng_path, "<plist>old nightly</plist>").unwrap();
        let mut lc = FakeLaunchctl::new();
        let out = Sink::new();
        let err = Sink::new();
        let mut out_f = |s: &str| out.0.borrow_mut().push_str(s);
        let mut err_f = |s: &str| err.0.borrow_mut().push_str(s);
        let ok = install_phantombot_plists(
            &mut lc,
            &InstallLaunchdOptions {
                bin_path: "/Users/andrew/.local/bin/phantombot".to_string(),
                plist_path: Some(main_path),
                heartbeat_plist_path: Some(hb_path),
                nightly_plist_path: Some(ng_path.clone()),
                tick_plist_path: Some(tk_path),
                domain: Some("gui/501".to_string()),
                home: Some(home.home.clone()),
                ..Default::default()
            },
            &mut out_f,
            &mut err_f,
        )
        .unwrap();
        assert!(ok);
        assert!(!ng_path.exists());
        assert!(lc
            .calls
            .iter()
            .any(|c| c.join(" ") == format!("bootout gui/501/{NIGHTLY_PLIST_LABEL}")));
        assert!(out.text().contains("removed retired plist"));
    }

    #[test]
    fn install_fails_and_reports_when_bootstrap_returns_non_zero() {
        let home = temp_home();
        let (main_path, hb_path, ng_path, tk_path) = paths_in(&home.home);
        let mut lc = FakeLaunchctl::new();
        for _ in 0..3 {
            lc.push(LaunchctlResult::ok(""));
        }
        lc.push(LaunchctlResult::fail(5, "Input/output error"));
        let out = Sink::new();
        let err = Sink::new();
        let mut out_f = |s: &str| out.0.borrow_mut().push_str(s);
        let mut err_f = |s: &str| err.0.borrow_mut().push_str(s);
        let ok = install_phantombot_plists(
            &mut lc,
            &InstallLaunchdOptions {
                bin_path: "/Users/andrew/.local/bin/phantombot".to_string(),
                plist_path: Some(main_path),
                heartbeat_plist_path: Some(hb_path),
                nightly_plist_path: Some(ng_path),
                tick_plist_path: Some(tk_path),
                domain: Some("gui/501".to_string()),
                home: Some(home.home.clone()),
                ..Default::default()
            },
            &mut out_f,
            &mut err_f,
        )
        .unwrap();
        assert!(!ok);
        assert!(err.text().contains("launchctl bootstrap"));
        assert!(err.text().contains("Input/output error"));
    }

    #[test]
    fn uninstall_boots_out_each_label_then_removes_the_plists_from_disk() {
        let home = temp_home();
        let (main_path, hb_path, ng_path, tk_path) = paths_in(&home.home);
        std::fs::create_dir_all(main_path.parent().unwrap()).unwrap();
        for p in [&main_path, &hb_path, &tk_path] {
            std::fs::write(p, "x").unwrap();
        }
        let mut lc = FakeLaunchctl::new();
        let out = Sink::new();
        let mut out_f = |s: &str| out.0.borrow_mut().push_str(s);
        let ok = uninstall_phantombot_plists(
            &mut lc,
            &UninstallLaunchdOptions {
                plist_path: Some(main_path.clone()),
                heartbeat_plist_path: Some(hb_path.clone()),
                nightly_plist_path: Some(ng_path),
                tick_plist_path: Some(tk_path.clone()),
                domain: Some("gui/501".to_string()),
                home: Some(home.home.clone()),
                ..Default::default()
            },
            &mut out_f,
        )
        .unwrap();
        assert!(ok);
        for p in [&main_path, &hb_path, &tk_path] {
            assert!(!p.exists());
        }
        assert!(out.text().contains("removed"));
    }

    #[test]
    fn uninstall_logs_no_plist_at_for_the_main_plist_when_nothing_was_installed() {
        let home = temp_home();
        let (main_path, hb_path, ng_path, tk_path) = paths_in(&home.home);
        let mut lc = FakeLaunchctl::new();
        let out = Sink::new();
        let mut out_f = |s: &str| out.0.borrow_mut().push_str(s);
        uninstall_phantombot_plists(
            &mut lc,
            &UninstallLaunchdOptions {
                plist_path: Some(main_path.clone()),
                heartbeat_plist_path: Some(hb_path),
                nightly_plist_path: Some(ng_path),
                tick_plist_path: Some(tk_path),
                domain: Some("gui/501".to_string()),
                home: Some(home.home.clone()),
                ..Default::default()
            },
            &mut out_f,
        )
        .unwrap();
        assert!(out.text().contains("(no plist at"));
    }

    fn ensure_opts(home: &Path, personas: &[&str], domain: &str) -> EnsureLaunchdHeartbeatOptions {
        EnsureLaunchdHeartbeatOptions {
            bin_path: "/Users/andrew/.local/bin/phantombot".to_string(),
            personas: personas.iter().map(|s| s.to_string()).collect(),
            domain: domain.to_string(),
            home: Some(home.to_path_buf()),
            ..Default::default()
        }
    }

    #[test]
    fn writes_and_bootstraps_missing_per_persona_plists_and_retires_legacy() {
        let home = temp_home();
        let dir = launch_agents_dir_in(&home.home);
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = heartbeat_plist_path_in(&home.home);
        std::fs::write(&legacy, "old").unwrap();
        let mut lc = FakeLaunchctl::new();
        // print(omar) not loaded; bootstrap ok; legacy confirmed unload ok.
        lc.push(LaunchctlResult::fail(113, "not loaded"));
        lc.push(LaunchctlResult::ok(""));
        let r = ensure_launchd_heartbeat_instances(
            &mut lc,
            &ensure_opts(&home.home, &["omar"], "gui/501"),
        )
        .unwrap();
        assert_eq!(
            r.bootstrapped,
            vec!["dev.phantombot.heartbeat.omar".to_string()]
        );
        assert!(r
            .rewrote
            .contains(&"dev.phantombot.heartbeat.omar".to_string()));
        assert!(r.retired_legacy);
        assert!(!legacy.exists());
        assert!(heartbeat_plist_path_for("omar", Some(&dir)).exists());
    }

    #[test]
    fn healthy_loaded_plists_are_left_alone() {
        let home = temp_home();
        let dir = launch_agents_dir_in(&home.home);
        std::fs::create_dir_all(&dir).unwrap();
        let expected = generate_heartbeat_plist_in(
            "/Users/andrew/.local/bin/phantombot",
            Some("omar"),
            &home.home,
        );
        std::fs::write(heartbeat_plist_path_for("omar", Some(&dir)), expected).unwrap();
        let mut lc = FakeLaunchctl::new();
        lc.push(LaunchctlResult::ok("")); // print loaded
        let r = ensure_launchd_heartbeat_instances(
            &mut lc,
            &ensure_opts(&home.home, &["omar"], "gui/501"),
        )
        .unwrap();
        assert!(r.rewrote.is_empty());
        assert!(r.bootstrapped.is_empty());
        assert_eq!(lc.calls.len(), 1);
    }

    #[test]
    fn stale_plist_is_backed_up_rewritten_and_reloaded() {
        let home = temp_home();
        let dir = launch_agents_dir_in(&home.home);
        std::fs::create_dir_all(&dir).unwrap();
        let path = heartbeat_plist_path_for("omar", Some(&dir));
        std::fs::write(&path, "stale").unwrap();
        let mut lc = FakeLaunchctl::new();
        lc.push(LaunchctlResult::ok("")); // print loaded
        lc.push(LaunchctlResult::ok("")); // bootout
        lc.push(LaunchctlResult::ok("")); // bootstrap
        let r = ensure_launchd_heartbeat_instances(
            &mut lc,
            &ensure_opts(&home.home, &["omar"], "gui/501"),
        )
        .unwrap();
        assert_eq!(r.rewrote, vec!["dev.phantombot.heartbeat.omar".to_string()]);
        assert_eq!(
            r.bootstrapped,
            vec!["dev.phantombot.heartbeat.omar".to_string()]
        );
        assert_eq!(r.backups.len(), 1);
        assert!(PathBuf::from(&r.backups[0]).exists());
        assert!(std::fs::read_to_string(&path).unwrap().contains("Label"));
    }

    #[test]
    fn bootout_failure_during_stale_reload_leaves_the_old_plist() {
        let home = temp_home();
        let dir = launch_agents_dir_in(&home.home);
        std::fs::create_dir_all(&dir).unwrap();
        let path = heartbeat_plist_path_for("omar", Some(&dir));
        std::fs::write(&path, "stale").unwrap();
        let mut lc = FakeLaunchctl::new();
        lc.push(LaunchctlResult::ok("")); // print loaded
        lc.push(LaunchctlResult::fail(1, "nope")); // bootout fails
        let r = ensure_launchd_heartbeat_instances(
            &mut lc,
            &ensure_opts(&home.home, &["omar"], "gui/501"),
        )
        .unwrap();
        assert_eq!(
            r.reload_failed,
            vec!["dev.phantombot.heartbeat.omar".to_string()]
        );
        assert!(r.rewrote.is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "stale");
    }

    #[test]
    fn unserved_personas_are_booted_out_and_deleted() {
        let home = temp_home();
        let dir = launch_agents_dir_in(&home.home);
        std::fs::create_dir_all(&dir).unwrap();
        let kai = heartbeat_plist_path_for("kai", Some(&dir));
        std::fs::write(&kai, "x").unwrap();
        // omar served: print not loaded then bootstrap ok; kai: bootout ok.
        let mut lc = FakeLaunchctl::new();
        lc.push(LaunchctlResult::fail(113, "")); // print omar
        lc.push(LaunchctlResult::ok("")); // bootstrap omar
        lc.push(LaunchctlResult::ok("")); // bootout kai
        let r = ensure_launchd_heartbeat_instances(
            &mut lc,
            &ensure_opts(&home.home, &["omar"], "gui/501"),
        )
        .unwrap();
        assert_eq!(r.removed, vec!["dev.phantombot.heartbeat.kai".to_string()]);
        assert!(!kai.exists());
    }

    #[test]
    fn unserved_plist_is_kept_when_bootout_fails_and_job_is_still_loaded() {
        let home = temp_home();
        let dir = launch_agents_dir_in(&home.home);
        std::fs::create_dir_all(&dir).unwrap();
        let kai = heartbeat_plist_path_for("kai", Some(&dir));
        std::fs::write(&kai, "x").unwrap();
        let mut lc = FakeLaunchctl::new();
        lc.push(LaunchctlResult::fail(113, "")); // print omar
        lc.push(LaunchctlResult::ok("")); // bootstrap omar
        lc.push(LaunchctlResult::fail(1, "nope")); // bootout kai
        lc.push(LaunchctlResult::ok("still loaded")); // print kai
        let r = ensure_launchd_heartbeat_instances(
            &mut lc,
            &ensure_opts(&home.home, &["omar"], "gui/501"),
        )
        .unwrap();
        assert_eq!(
            r.remove_failed,
            vec!["dev.phantombot.heartbeat.kai".to_string()]
        );
        assert!(kai.exists());
    }

    #[test]
    fn unserved_plist_is_removed_when_bootout_fails_but_job_is_confirmed_absent() {
        let home = temp_home();
        let dir = launch_agents_dir_in(&home.home);
        std::fs::create_dir_all(&dir).unwrap();
        let kai = heartbeat_plist_path_for("kai", Some(&dir));
        std::fs::write(&kai, "x").unwrap();
        let mut lc = FakeLaunchctl::new();
        lc.push(LaunchctlResult::fail(113, "")); // print omar
        lc.push(LaunchctlResult::ok("")); // bootstrap omar
        lc.push(LaunchctlResult::fail(1, "nope")); // bootout kai
        lc.push(LaunchctlResult::fail(113, "")); // print kai absent
        let r = ensure_launchd_heartbeat_instances(
            &mut lc,
            &ensure_opts(&home.home, &["omar"], "gui/501"),
        )
        .unwrap();
        assert_eq!(r.removed, vec!["dev.phantombot.heartbeat.kai".to_string()]);
        assert!(!kai.exists());
    }

    #[test]
    fn legacy_plist_is_kept_when_its_bootout_fails_during_retirement() {
        let home = temp_home();
        let dir = launch_agents_dir_in(&home.home);
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = heartbeat_plist_path_in(&home.home);
        std::fs::write(&legacy, "old").unwrap();
        let mut lc = FakeLaunchctl::new();
        lc.push(LaunchctlResult::fail(113, "")); // print omar
        lc.push(LaunchctlResult::ok("")); // bootstrap omar
        lc.push(LaunchctlResult::fail(1, "nope")); // bootout legacy
        lc.push(LaunchctlResult::ok("loaded")); // print legacy
        let r = ensure_launchd_heartbeat_instances(
            &mut lc,
            &ensure_opts(&home.home, &["omar"], "gui/501"),
        )
        .unwrap();
        assert!(!r.retired_legacy);
        assert!(legacy.exists());
    }

    #[test]
    fn legacy_plist_survives_when_the_default_persona_fails_to_bootstrap() {
        let home = temp_home();
        let dir = launch_agents_dir_in(&home.home);
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = heartbeat_plist_path_in(&home.home);
        std::fs::write(&legacy, "old").unwrap();
        let mut lc = FakeLaunchctl::new();
        lc.push(LaunchctlResult::fail(113, "")); // print omar
        lc.push(LaunchctlResult::fail(5, "bootstrap failed")); // bootstrap
        let r = ensure_launchd_heartbeat_instances(
            &mut lc,
            &ensure_opts(&home.home, &["omar"], "gui/501"),
        )
        .unwrap();
        assert!(!r.retired_legacy);
        assert!(legacy.exists());
    }

    #[test]
    fn retires_the_dead_nightly_plist() {
        let home = temp_home();
        let dir = launch_agents_dir_in(&home.home);
        std::fs::create_dir_all(&dir).unwrap();
        let nightly = nightly_plist_path_in(&home.home);
        std::fs::write(&nightly, "old").unwrap();
        let mut lc = FakeLaunchctl::new();
        lc.push(LaunchctlResult::fail(113, "")); // print omar
        lc.push(LaunchctlResult::ok("")); // bootstrap omar
        lc.push(LaunchctlResult::ok("")); // bootout nightly
        let r = ensure_launchd_heartbeat_instances(
            &mut lc,
            &ensure_opts(&home.home, &["omar"], "gui/501"),
        )
        .unwrap();
        assert!(r.retired_nightly);
        assert!(!nightly.exists());
    }

    #[test]
    fn keeps_the_nightly_plist_when_its_bootout_fails_and_the_job_is_still_loaded() {
        let home = temp_home();
        let dir = launch_agents_dir_in(&home.home);
        std::fs::create_dir_all(&dir).unwrap();
        let nightly = nightly_plist_path_in(&home.home);
        std::fs::write(&nightly, "old").unwrap();
        let mut lc = FakeLaunchctl::new();
        lc.push(LaunchctlResult::fail(113, "")); // print omar
        lc.push(LaunchctlResult::ok("")); // bootstrap omar
        lc.push(LaunchctlResult::fail(1, "nope")); // bootout nightly
        lc.push(LaunchctlResult::ok("loaded")); // print nightly
        let r = ensure_launchd_heartbeat_instances(
            &mut lc,
            &ensure_opts(&home.home, &["omar"], "gui/501"),
        )
        .unwrap();
        assert!(!r.retired_nightly);
        assert!(nightly.exists());
    }

    #[test]
    fn no_nightly_plist_on_disk_costs_no_launchctl_call() {
        let home = temp_home();
        let mut lc = FakeLaunchctl::new();
        lc.push(LaunchctlResult::fail(113, "")); // print omar
        lc.push(LaunchctlResult::ok("")); // bootstrap omar
        ensure_launchd_heartbeat_instances(&mut lc, &ensure_opts(&home.home, &["omar"], "gui/501"))
            .unwrap();
        assert_eq!(lc.calls.len(), 2);
    }

    #[test]
    fn install_with_personas_writes_one_plist_per_persona_and_retires_the_legacy_plist() {
        let home = temp_home();
        let (main_path, hb_path, ng_path, tk_path) = paths_in(&home.home);
        std::fs::create_dir_all(hb_path.parent().unwrap()).unwrap();
        std::fs::write(&hb_path, "old").unwrap();
        let mut lc = FakeLaunchctl::new();
        // 4 bootouts (main, max, omar, tick), 4 bootstraps, legacy bootout.
        for _ in 0..9 {
            lc.push(LaunchctlResult::ok(""));
        }
        let out = Sink::new();
        let err = Sink::new();
        let mut out_f = |s: &str| out.0.borrow_mut().push_str(s);
        let mut err_f = |s: &str| err.0.borrow_mut().push_str(s);
        let ok = install_phantombot_plists(
            &mut lc,
            &InstallLaunchdOptions {
                bin_path: "/Users/andrew/.local/bin/phantombot".to_string(),
                personas: Some(vec!["max".to_string(), "omar".to_string()]),
                plist_path: Some(main_path),
                heartbeat_plist_path: Some(hb_path.clone()),
                nightly_plist_path: Some(ng_path),
                tick_plist_path: Some(tk_path),
                domain: Some("gui/501".to_string()),
                home: Some(home.home.clone()),
                ..Default::default()
            },
            &mut out_f,
            &mut err_f,
        )
        .unwrap();
        assert!(ok);
        assert!(!hb_path.exists());
        let dir = launch_agents_dir_in(&home.home);
        assert_eq!(
            list_heartbeat_instance_plists(&dir),
            vec!["max".to_string(), "omar".to_string()]
        );
    }

    #[test]
    fn install_keeps_the_legacy_plist_when_the_default_persona_bootstrap_fails() {
        let home = temp_home();
        let (main_path, hb_path, ng_path, tk_path) = paths_in(&home.home);
        std::fs::create_dir_all(hb_path.parent().unwrap()).unwrap();
        std::fs::write(&hb_path, "old").unwrap();
        let mut lc = FakeLaunchctl::new();
        // 4 bootouts ok, main bootstrap ok, max bootstrap fails.
        for _ in 0..5 {
            lc.push(LaunchctlResult::ok(""));
        }
        lc.push(LaunchctlResult::fail(5, "nope"));
        let out = Sink::new();
        let err = Sink::new();
        let mut out_f = |s: &str| out.0.borrow_mut().push_str(s);
        let mut err_f = |s: &str| err.0.borrow_mut().push_str(s);
        let ok = install_phantombot_plists(
            &mut lc,
            &InstallLaunchdOptions {
                bin_path: "/Users/andrew/.local/bin/phantombot".to_string(),
                personas: Some(vec!["max".to_string(), "omar".to_string()]),
                plist_path: Some(main_path),
                heartbeat_plist_path: Some(hb_path.clone()),
                nightly_plist_path: Some(ng_path),
                tick_plist_path: Some(tk_path),
                domain: Some("gui/501".to_string()),
                home: Some(home.home.clone()),
                ..Default::default()
            },
            &mut out_f,
            &mut err_f,
        )
        .unwrap();
        assert!(!ok);
        assert!(hb_path.exists());
    }

    #[test]
    fn ensure_plist_current_rerenders_a_stale_plist_and_reloads() {
        let home = temp_home();
        let plist_path = default_plist_path_in(&home.home);
        std::fs::create_dir_all(plist_path.parent().unwrap()).unwrap();
        std::fs::write(&plist_path, "stale").unwrap();
        let mut lc = FakeLaunchctl::new();
        lc.push(LaunchctlResult::ok("")); // bootout
        lc.push(LaunchctlResult::ok("")); // bootstrap
        let r = ensure_plist_current(
            &mut lc,
            &EnsurePlistCurrentOptions {
                plist_path: plist_path.clone(),
                bin_path: "/Users/andrew/.local/bin/phantombot".to_string(),
                domain: "gui/501".to_string(),
                home: Some(home.home.clone()),
            },
        )
        .unwrap();
        assert!(r.rerendered);
        assert!(r.backup_path.as_ref().unwrap().exists());
        assert!(std::fs::read_to_string(&plist_path)
            .unwrap()
            .contains("<key>Label</key>"));
        assert_eq!(lc.calls.len(), 2);
    }

    #[test]
    fn ensure_plist_current_is_a_no_op_when_the_body_matches() {
        let home = temp_home();
        let plist_path = default_plist_path_in(&home.home);
        std::fs::create_dir_all(plist_path.parent().unwrap()).unwrap();
        let body = generate_phantombot_plist_in(
            &LaunchdUnitParams {
                bin_path: "/Users/andrew/.local/bin/phantombot".to_string(),
                args: vec!["run".to_string()],
            },
            &home.home,
        );
        std::fs::write(&plist_path, body).unwrap();
        let mut lc = FakeLaunchctl::new();
        let r = ensure_plist_current(
            &mut lc,
            &EnsurePlistCurrentOptions {
                plist_path,
                bin_path: "/Users/andrew/.local/bin/phantombot".to_string(),
                domain: "gui/501".to_string(),
                home: Some(home.home.clone()),
            },
        )
        .unwrap();
        assert!(!r.rerendered);
        assert!(lc.calls.is_empty());
    }

    #[test]
    fn gui_domain_uses_the_injected_uid() {
        assert_eq!(gui_domain(Some(501)).unwrap(), "gui/501");
    }

    #[test]
    fn install_keeps_the_legacy_and_nightly_plists_when_their_bootouts_fail() {
        let home = temp_home();
        let (main_path, hb_path, ng_path, tk_path) = paths_in(&home.home);
        std::fs::create_dir_all(hb_path.parent().unwrap()).unwrap();
        std::fs::write(&hb_path, "old").unwrap();
        std::fs::write(&ng_path, "old").unwrap();
        let mut lc = FakeLaunchctl::new();
        // 4 bootouts ok, 4 bootstraps ok; legacy bootout fails; probe loaded;
        // nightly bootout fails; probe loaded.
        for _ in 0..8 {
            lc.push(LaunchctlResult::ok(""));
        }
        lc.push(LaunchctlResult::fail(1, "nope"));
        lc.push(LaunchctlResult::ok("loaded"));
        lc.push(LaunchctlResult::fail(1, "nope"));
        lc.push(LaunchctlResult::ok("loaded"));
        let out = Sink::new();
        let err = Sink::new();
        let mut out_f = |s: &str| out.0.borrow_mut().push_str(s);
        let mut err_f = |s: &str| err.0.borrow_mut().push_str(s);
        let ok = install_phantombot_plists(
            &mut lc,
            &InstallLaunchdOptions {
                bin_path: "/Users/andrew/.local/bin/phantombot".to_string(),
                personas: Some(vec!["max".to_string(), "omar".to_string()]),
                plist_path: Some(main_path),
                heartbeat_plist_path: Some(hb_path.clone()),
                nightly_plist_path: Some(ng_path.clone()),
                tick_plist_path: Some(tk_path),
                domain: Some("gui/501".to_string()),
                home: Some(home.home.clone()),
                ..Default::default()
            },
            &mut out_f,
            &mut err_f,
        )
        .unwrap();
        assert!(ok);
        assert!(hb_path.exists());
        assert!(ng_path.exists());
    }

    #[test]
    fn boots_out_and_deletes_every_per_persona_heartbeat_plist() {
        let home = temp_home();
        let (main_path, hb_path, ng_path, tk_path) = paths_in(&home.home);
        let dir = launch_agents_dir_in(&home.home);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(heartbeat_plist_path_for("max", Some(&dir)), "x").unwrap();
        std::fs::write(heartbeat_plist_path_for("omar", Some(&dir)), "x").unwrap();
        let mut lc = FakeLaunchctl::new();
        let out = Sink::new();
        let mut out_f = |s: &str| out.0.borrow_mut().push_str(s);
        uninstall_phantombot_plists(
            &mut lc,
            &UninstallLaunchdOptions {
                plist_path: Some(main_path),
                heartbeat_plist_path: Some(hb_path),
                nightly_plist_path: Some(ng_path),
                tick_plist_path: Some(tk_path),
                domain: Some("gui/501".to_string()),
                home: Some(home.home.clone()),
                ..Default::default()
            },
            &mut out_f,
        )
        .unwrap();
        assert!(list_heartbeat_instance_plists(&dir).is_empty());
        let sequence: Vec<String> = lc.calls.iter().map(|c| c.join(" ")).collect();
        assert!(sequence.contains(&"bootout gui/501/dev.phantombot.heartbeat.max".to_string()));
        assert!(sequence.contains(&"bootout gui/501/dev.phantombot.heartbeat.omar".to_string()));
    }
}
