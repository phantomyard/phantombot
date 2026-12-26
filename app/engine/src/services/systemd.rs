//! `lib/systemd.ts`, ported: systemd --user unit generation, install /
//! uninstall and the reconcile loop the maintenance heal and `doctor` run.
//!
//! The runner is a trait so tests inject a fake systemctl; production uses
//! [`ProcessSystemctlRunner`] with an explicit env (the caller passes the env
//! `ensure_user_systemd_env` prepared, since a child process does not see
//! runtime env mutations otherwise).

use super::lifecycle::{RerenderResult, ServiceControl, ServiceControlResult};
use crate::binary_identity::{is_current_phantombot_binary, is_phantombot_binary};
use crate::paths;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub const PHANTOMBOT_UNIT_NAME: &str = "phantombot.service";
pub const HEARTBEAT_SERVICE_NAME: &str = "phantombot-heartbeat@.service";
pub const HEARTBEAT_TIMER_NAME: &str = "phantombot-heartbeat@.timer";
pub const LEGACY_HEARTBEAT_SERVICE_NAME: &str = "phantombot-heartbeat.service";
pub const LEGACY_HEARTBEAT_TIMER_NAME: &str = "phantombot-heartbeat.timer";
pub const NIGHTLY_SERVICE_NAME: &str = "phantombot-nightly.service";
pub const NIGHTLY_TIMER_NAME: &str = "phantombot-nightly.timer";
pub const RETIRED_TIMER_NAMES: [&str; 1] = [NIGHTLY_TIMER_NAME];
pub const RETIRED_UNIT_NAMES: [&str; 2] = [NIGHTLY_TIMER_NAME, NIGHTLY_SERVICE_NAME];
pub const TICK_SERVICE_NAME: &str = "phantombot-tick.service";
pub const TICK_TIMER_NAME: &str = "phantombot-tick.timer";

pub const PHANTOMBOT_SERVICE_PATH: &str = "%h/.local/share/pi-node/bin:\
%h/.local/share/pi-node/current/bin:\
%h/.pi/agent/bin:\
%h/.local/bin:\
/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Name of the heartbeat timer instance serving one persona.
pub fn heartbeat_instance_timer(persona: &str) -> String {
    format!("phantombot-heartbeat@{persona}.timer")
}

/// Name of the heartbeat service instance serving one persona.
pub fn heartbeat_instance_service(persona: &str) -> String {
    format!("phantombot-heartbeat@{persona}.service")
}

fn user_unit_dir(home: &Path) -> PathBuf {
    home.join(".config").join("systemd").join("user")
}

pub fn default_unit_path_in(home: &Path) -> PathBuf {
    user_unit_dir(home).join(PHANTOMBOT_UNIT_NAME)
}
pub fn default_unit_path() -> PathBuf {
    default_unit_path_in(&paths::home())
}
pub fn heartbeat_service_path_in(home: &Path) -> PathBuf {
    user_unit_dir(home).join(HEARTBEAT_SERVICE_NAME)
}
pub fn heartbeat_service_path() -> PathBuf {
    heartbeat_service_path_in(&paths::home())
}
pub fn heartbeat_timer_path_in(home: &Path) -> PathBuf {
    user_unit_dir(home).join(HEARTBEAT_TIMER_NAME)
}
pub fn heartbeat_timer_path() -> PathBuf {
    heartbeat_timer_path_in(&paths::home())
}
pub fn legacy_heartbeat_service_path_in(home: &Path) -> PathBuf {
    user_unit_dir(home).join(LEGACY_HEARTBEAT_SERVICE_NAME)
}
pub fn legacy_heartbeat_service_path() -> PathBuf {
    legacy_heartbeat_service_path_in(&paths::home())
}
pub fn legacy_heartbeat_timer_path_in(home: &Path) -> PathBuf {
    user_unit_dir(home).join(LEGACY_HEARTBEAT_TIMER_NAME)
}
pub fn legacy_heartbeat_timer_path() -> PathBuf {
    legacy_heartbeat_timer_path_in(&paths::home())
}
pub fn nightly_service_path_in(home: &Path) -> PathBuf {
    user_unit_dir(home).join(NIGHTLY_SERVICE_NAME)
}
pub fn nightly_service_path() -> PathBuf {
    nightly_service_path_in(&paths::home())
}
pub fn nightly_timer_path_in(home: &Path) -> PathBuf {
    user_unit_dir(home).join(NIGHTLY_TIMER_NAME)
}
pub fn nightly_timer_path() -> PathBuf {
    nightly_timer_path_in(&paths::home())
}
pub fn tick_service_path_in(home: &Path) -> PathBuf {
    user_unit_dir(home).join(TICK_SERVICE_NAME)
}
pub fn tick_service_path() -> PathBuf {
    tick_service_path_in(&paths::home())
}
pub fn tick_timer_path_in(home: &Path) -> PathBuf {
    user_unit_dir(home).join(TICK_TIMER_NAME)
}
pub fn tick_timer_path() -> PathBuf {
    tick_timer_path_in(&paths::home())
}

/// `userBusAvailable(fallbackDir?)`: whether the calling account's systemd
/// USER manager bus socket exists. The fallback is `/run/user/<uid>`; tests
/// pass a temp dir. A stale or foreign `XDG_RUNTIME_DIR` must not mask a
/// healthy bus, so both candidates are probed.
pub fn user_bus_available(
    platform_linux: bool,
    xdg_runtime_dir: Option<&str>,
    uid: Option<u32>,
    fallback_dir: Option<&Path>,
) -> bool {
    if !platform_linux {
        return false;
    }
    let real_fallback: Option<PathBuf> = match fallback_dir {
        Some(d) => Some(d.to_path_buf()),
        None => uid.map(|u| PathBuf::from(format!("/run/user/{u}"))),
    };
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(x) = xdg_runtime_dir {
        if !x.is_empty() {
            candidates.push(PathBuf::from(x));
        }
    }
    if let Some(f) = real_fallback {
        if !candidates.iter().any(|c| c == &f) {
            candidates.push(f);
        }
    }
    candidates
        .iter()
        .any(|dir| dir.join("systemd").join("private").exists())
}

pub struct SystemdUnitParams<'a> {
    pub bin_path: &'a str,
    pub args: &'a [String],
    pub description: Option<&'a str>,
}

/// `generateSystemdUnit`: the [Unit]/[Service]/[Install] body. Pure.
pub fn generate_systemd_unit(params: &SystemdUnitParams) -> String {
    let mut exec_parts: Vec<String> = vec![quote_arg(params.bin_path)];
    for a in params.args {
        exec_parts.push(quote_arg(a));
    }
    let exec = exec_parts.join(" ");
    let desc = params
        .description
        .unwrap_or("Phantombot — Giving the harness a Soul");
    format!(
        "[Unit]
Description={desc}
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart={exec}
Restart=on-failure
RestartSec=5
# /restart and /update terminate the running process via systemctl restart,
# which sends SIGTERM. If the process exits with 143 (128+SIGTERM) before
# the in-process handler can swap that for a clean 0 — for example because
# the SIGTERM lands while we're still inside an async cleanup chain —
# systemd would otherwise log it as a failure and try Restart=on-failure.
# Declaring 143 a success exit status keeps self-restart journals quiet
# and stops a spurious Restart= cycle on top of the real one.
SuccessExitStatus=143
# Backstop to the in-process force-exit watchdog (see src/cli/run.ts): if the
# watchdog itself can't fire, cap systemd's stop wait at 15s instead of the
# 90s default so a hung relay socket can't stall a restart for a minute and a
# half. The code-level watchdog (~5s) is the primary fix; this is the floor.
TimeoutStopSec=15s
Environment=\"PATH={PHANTOMBOT_SERVICE_PATH}\"
StandardOutput=journal
StandardError=journal

[Install]
WantedBy=default.target
"
    )
}

/// `quoteArg`: bare when it matches `/^[A-Za-z0-9_/.\-]+$/`, else
/// double-quoted with `"`, `\`, `$` and backtick escaped.
pub fn quote_arg(s: &str) -> String {
    let bare = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '/' | '.' | '-'));
    if bare {
        return s.to_string();
    }
    let escaped: String = s
        .chars()
        .flat_map(|c| match c {
            '"' | '\\' | '$' | '`' => vec!['\\', c],
            c => vec![c],
        })
        .collect();
    format!("\"{escaped}\"")
}

/// `generateHeartbeatService`: the oneshot service TEMPLATE body (`%i` is
/// the persona instance).
pub fn generate_heartbeat_service(bin_path: &str) -> String {
    let exec = [
        quote_arg(bin_path),
        quote_arg("heartbeat"),
        quote_arg("--persona"),
        quote_arg("%i"),
    ]
    .join(" ");
    format!(
        "[Unit]
Description=Phantombot heartbeat — mechanical 30-minute maintenance pass (%i)

[Service]
Type=oneshot
ExecStart={exec}
Environment=\"PATH={PHANTOMBOT_SERVICE_PATH}\"
StandardOutput=journal
StandardError=journal
"
    )
}

pub fn generate_heartbeat_timer() -> String {
    "[Unit]
Description=Phantombot heartbeat timer (every 30 min, %i)

[Timer]
OnCalendar=*:0/30
AccuracySec=1min
Persistent=true

[Install]
WantedBy=timers.target
"
    .to_string()
}

pub fn generate_tick_service(bin_path: &str) -> String {
    let exec = [quote_arg(bin_path), quote_arg("tick")].join(" ");
    format!(
        "[Unit]
Description=Phantombot tick — fire any scheduled tasks that are due
After=network-online.target
Wants=network-online.target

[Service]
Type=oneshot
ExecStart={exec}
TimeoutStartSec=infinity
Environment=\"PATH={PHANTOMBOT_SERVICE_PATH}\"
StandardOutput=journal
StandardError=journal
"
    )
}

pub fn generate_tick_timer() -> String {
    "[Unit]
Description=Phantombot tick timer (every minute)

[Timer]
OnBootSec=30s
OnUnitActiveSec=1min
AccuracySec=1s
Persistent=false

[Install]
WantedBy=timers.target
"
    .to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemctlResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub signal: Option<String>,
}

pub trait SystemctlRunner {
    fn run(&mut self, args: &[&str]) -> SystemctlResult;
}

/// The real `systemctl` runner with an explicit env snapshot.
pub struct ProcessSystemctlRunner {
    pub env: BTreeMap<String, String>,
}

impl ProcessSystemctlRunner {
    pub fn from_current_env() -> Self {
        ProcessSystemctlRunner {
            env: std::env::vars().collect(),
        }
    }
}

impl SystemctlRunner for ProcessSystemctlRunner {
    fn run(&mut self, args: &[&str]) -> SystemctlResult {
        let mut cmd = std::process::Command::new("systemctl");
        cmd.args(args);
        cmd.env_clear();
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        match cmd.output() {
            Ok(out) => {
                #[cfg(unix)]
                let signal = {
                    use std::os::unix::process::ExitStatusExt;
                    out.status.signal().map(|s| match s {
                        libc::SIGTERM => "SIGTERM".to_string(),
                        libc::SIGKILL => "SIGKILL".to_string(),
                        n => format!("signal {n}"),
                    })
                };
                #[cfg(not(unix))]
                let signal = None;
                let exit_code = out.status.code().unwrap_or_else(|| {
                    #[cfg(unix)]
                    {
                        use std::os::unix::process::ExitStatusExt;
                        128 + out.status.signal().unwrap_or(0)
                    }
                    #[cfg(not(unix))]
                    {
                        -1
                    }
                });
                SystemctlResult {
                    exit_code,
                    stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                    signal,
                }
            }
            Err(e) => SystemctlResult {
                exit_code: 127,
                stdout: String::new(),
                stderr: e.to_string(),
                signal: None,
            },
        }
    }
}

/// `buildSystemctlEnv`: spread the ambient env, then overlay
/// `XDG_RUNTIME_DIR` / `DBUS_SESSION_BUS_ADDRESS` from the usystemd env.
pub fn build_systemctl_env(
    sys_env: &UserSystemdEnv,
    ambient: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut env = ambient.clone();
    if let Some(runtime_dir) = &sys_env.runtime_dir {
        env.insert("XDG_RUNTIME_DIR".to_string(), runtime_dir.clone());
        if env
            .get("DBUS_SESSION_BUS_ADDRESS")
            .map(|v| v.is_empty())
            .unwrap_or(true)
        {
            env.insert(
                "DBUS_SESSION_BUS_ADDRESS".to_string(),
                format!("unix:path={runtime_dir}/bus"),
            );
        }
    }
    env
}

/// `SELF_RESTART_ARGS`.
pub const SELF_RESTART_ARGS: [&str; 4] = ["--user", "--no-block", "restart", PHANTOMBOT_UNIT_NAME];

/// `isSelfRestartTeardown`: our own cgroup teardown (SIGTERM / exit 143),
/// never SIGKILL/137 or any other non-zero exit.
pub fn is_self_restart_teardown(r: &SystemctlResult) -> bool {
    r.signal.as_deref() == Some("SIGTERM") || r.exit_code == 128 + 15
}

/// `runSelfRestart`.
pub fn run_self_restart(systemctl: &mut dyn SystemctlRunner) -> Result<(), String> {
    let r = systemctl.run(&SELF_RESTART_ARGS);
    if r.exit_code == 0 || is_self_restart_teardown(&r) {
        Ok(())
    } else {
        let err = r.stderr.trim();
        Err(if err.is_empty() {
            format!("exit {}", r.exit_code)
        } else {
            err.to_string()
        })
    }
}

/// `ensureUnitCurrent`: rewrite the unit when absent or stale (backing up a
/// differing existing file to `<unit>.bak`) and `daemon-reload`.
pub fn ensure_unit_current(
    unit_path: &Path,
    bin_path: &str,
    systemctl: &mut dyn SystemctlRunner,
) -> std::io::Result<EnsureUnitCurrentResult> {
    let expected = generate_systemd_unit(&SystemdUnitParams {
        bin_path,
        args: &["run".to_string()],
        description: None,
    });
    let current: Option<String> = if unit_path.exists() {
        Some(std::fs::read_to_string(unit_path)?)
    } else {
        None
    };
    if current.as_deref() == Some(expected.as_str()) {
        return Ok(EnsureUnitCurrentResult {
            rerendered: false,
            backup_path: None,
        });
    }
    if let Some(parent) = unit_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut backup_path = None;
    if let Some(cur) = &current {
        let bak = PathBuf::from(format!("{}.bak", unit_path.display()));
        std::fs::write(&bak, cur)?;
        backup_path = Some(bak);
    }
    std::fs::write(unit_path, &expected)?;
    systemctl.run(&["--user", "daemon-reload"]);
    Ok(EnsureUnitCurrentResult {
        rerendered: true,
        backup_path,
    })
}

pub struct EnsureUnitCurrentResult {
    pub rerendered: bool,
    pub backup_path: Option<PathBuf>,
}

/// Builds the usystemd env + systemctl runner for one call. Production probes
/// the process env (`ensureUserSystemdEnv()` + `BunSystemctlRunner`); tests
/// substitute a fake.
pub type SystemdControlProbe = Box<dyn FnMut() -> (UserSystemdEnv, Box<dyn SystemctlRunner>)>;

/// `ensureUserSystemdEnv()` + `new BunSystemctlRunner(buildSystemctlEnv(sysEnv))`.
fn process_probe() -> (UserSystemdEnv, Box<dyn SystemctlRunner>) {
    let sys_env = ensure_user_systemd_env_process(None);
    let ambient: BTreeMap<String, String> = std::env::vars().collect();
    let env = build_systemctl_env(&sys_env, &ambient);
    (sys_env, Box::new(ProcessSystemctlRunner { env }))
}

/// `defaultSystemdServiceControl()`: `ServiceControl` backed by real
/// `systemctl --user`. Returns `is_active = false` when systemd isn't
/// reachable (no linger / no runtime dir) so callers can treat "service
/// unknown" the same as "service not running".
pub struct DefaultSystemdServiceControl {
    probe: SystemdControlProbe,
}

impl DefaultSystemdServiceControl {
    pub fn new() -> Self {
        DefaultSystemdServiceControl {
            probe: Box::new(process_probe),
        }
    }

    pub fn with_probe(probe: SystemdControlProbe) -> Self {
        DefaultSystemdServiceControl { probe }
    }
}

impl Default for DefaultSystemdServiceControl {
    fn default() -> Self {
        Self::new()
    }
}

/// `r.stderr.trim() || \`exit ${r.exitCode}\``.
fn failure_from(r: &SystemctlResult) -> super::lifecycle::ServiceControlResult {
    let stderr = crate::js::trim(&r.stderr);
    super::lifecycle::ServiceControlResult {
        ok: false,
        stderr: Some(if stderr.is_empty() {
            format!("exit {}", r.exit_code)
        } else {
            stderr.to_string()
        }),
    }
}

impl ServiceControl for DefaultSystemdServiceControl {
    fn is_active(&mut self) -> bool {
        let (sys_env, mut runner) = (self.probe)();
        if !sys_env.ready {
            return false;
        }
        let r = runner.run(&["--user", "is-active", PHANTOMBOT_UNIT_NAME]);
        r.exit_code == 0 && crate::js::trim(&r.stdout) == "active"
    }

    fn start(&mut self) -> ServiceControlResult {
        let (sys_env, mut runner) = (self.probe)();
        if !sys_env.ready {
            return ServiceControlResult {
                ok: false,
                stderr: sys_env.reason,
            };
        }
        let r = runner.run(&["--user", "start", PHANTOMBOT_UNIT_NAME]);
        if r.exit_code == 0 {
            ServiceControlResult {
                ok: true,
                stderr: None,
            }
        } else {
            failure_from(&r)
        }
    }

    fn stop(&mut self) -> ServiceControlResult {
        let (sys_env, mut runner) = (self.probe)();
        if !sys_env.ready {
            return ServiceControlResult {
                ok: false,
                stderr: sys_env.reason,
            };
        }
        let r = runner.run(&["--user", "stop", PHANTOMBOT_UNIT_NAME]);
        if r.exit_code == 0 {
            ServiceControlResult {
                ok: true,
                stderr: None,
            }
        } else {
            failure_from(&r)
        }
    }

    fn restart(&mut self) -> ServiceControlResult {
        let (sys_env, mut runner) = (self.probe)();
        if !sys_env.ready {
            return ServiceControlResult {
                ok: false,
                stderr: sys_env.reason,
            };
        }
        match run_self_restart(&mut *runner) {
            Ok(()) => ServiceControlResult {
                ok: true,
                stderr: None,
            },
            Err(e) => ServiceControlResult {
                ok: false,
                stderr: Some(e),
            },
        }
    }

    /// `defaultRerenderUnitIfStale`: only when the running binary is an
    /// installed `phantombot`, a unit exists on disk, and the user-systemd bus
    /// is reachable.
    fn rerender_unit_if_stale(&mut self) -> RerenderResult {
        let Some(bin_path) = std::env::current_exe()
            .ok()
            .and_then(|p| p.to_str().map(str::to_owned))
        else {
            return RerenderResult::default();
        };
        if !is_phantombot_binary(&bin_path) {
            return RerenderResult::default();
        }
        let unit_path = default_unit_path();
        if !unit_path.exists() {
            return RerenderResult::default();
        }
        let (sys_env, mut runner) = (self.probe)();
        if !sys_env.ready {
            return RerenderResult::default();
        }
        match ensure_unit_current(&unit_path, &bin_path, &mut *runner) {
            Ok(r) => RerenderResult {
                rerendered: r.rerendered,
                backup_path: r.backup_path.map(|p| p.to_string_lossy().into_owned()),
            },
            Err(e) => {
                crate::log::warn(
                    "systemd: unit re-render failed",
                    &[("error", serde_json::json!(e.to_string()))],
                );
                RerenderResult::default()
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct PhantombotUnitTarget {
    pub path: PathBuf,
    pub content: String,
    pub unit: String,
    pub is_timer: bool,
}

/// Per-unit path overrides; production callers leave these empty and pick up
/// the XDG defaults, tests override to keep writes inside a tmpdir.
#[derive(Debug, Default, Clone)]
pub struct PhantombotUnitPathOverrides {
    pub unit_path: Option<PathBuf>,
    pub heartbeat_service_path: Option<PathBuf>,
    pub heartbeat_timer_path: Option<PathBuf>,
    pub tick_service_path: Option<PathBuf>,
    pub tick_timer_path: Option<PathBuf>,
    pub nightly_service_path: Option<PathBuf>,
    pub nightly_timer_path: Option<PathBuf>,
}

/// `phantombotUnitTargets`: the 5 canonical unit files (main service, the
/// heartbeat template pair, the tick pair).
pub fn phantombot_unit_targets(
    bin_path: &str,
    overrides: &PhantombotUnitPathOverrides,
) -> Vec<PhantombotUnitTarget> {
    vec![
        PhantombotUnitTarget {
            path: overrides
                .unit_path
                .clone()
                .unwrap_or_else(default_unit_path),
            content: generate_systemd_unit(&SystemdUnitParams {
                bin_path,
                args: &["run".to_string()],
                description: None,
            }),
            unit: PHANTOMBOT_UNIT_NAME.to_string(),
            is_timer: false,
        },
        PhantombotUnitTarget {
            path: overrides
                .heartbeat_service_path
                .clone()
                .unwrap_or_else(heartbeat_service_path),
            content: generate_heartbeat_service(bin_path),
            unit: HEARTBEAT_SERVICE_NAME.to_string(),
            is_timer: false,
        },
        PhantombotUnitTarget {
            path: overrides
                .heartbeat_timer_path
                .clone()
                .unwrap_or_else(heartbeat_timer_path),
            content: generate_heartbeat_timer(),
            unit: HEARTBEAT_TIMER_NAME.to_string(),
            is_timer: true,
        },
        PhantombotUnitTarget {
            path: overrides
                .tick_service_path
                .clone()
                .unwrap_or_else(tick_service_path),
            content: generate_tick_service(bin_path),
            unit: TICK_SERVICE_NAME.to_string(),
            is_timer: false,
        },
        PhantombotUnitTarget {
            path: overrides
                .tick_timer_path
                .clone()
                .unwrap_or_else(tick_timer_path),
            content: generate_tick_timer(),
            unit: TICK_TIMER_NAME.to_string(),
            is_timer: true,
        },
    ]
}

fn basename(path: &Path) -> String {
    path.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `driftedUnitNames`: existing unit files whose content differs from the
/// template. A missing file is not drift.
pub fn drifted_unit_names(
    targets: &[PhantombotUnitTarget],
    read_unit: &dyn Fn(&Path) -> Option<String>,
) -> Vec<String> {
    let mut drifted = Vec::new();
    for t in targets {
        let Some(current) = read_unit(&t.path) else {
            continue;
        };
        if current != t.content {
            drifted.push(basename(&t.path));
        }
    }
    drifted
}

/// `removeRetiredUnits`: stop+disable the retired timers and delete the
/// present unit files. Zero systemctl calls when nothing is on disk.
pub fn remove_retired_units(
    systemctl: &mut dyn SystemctlRunner,
    paths: &[PathBuf],
    timers_to_stop: &[&str],
) -> Vec<String> {
    let present: Vec<&PathBuf> = paths.iter().filter(|p| p.exists()).collect();
    if present.is_empty() {
        return Vec::new();
    }
    for unit in timers_to_stop {
        systemctl.run(&["--user", "stop", unit]);
        systemctl.run(&["--user", "disable", unit]);
    }
    let mut removed = Vec::new();
    for path in present {
        if std::fs::remove_file(path).is_ok() {
            removed.push(basename(path));
        }
    }
    removed
}

#[derive(Debug, Clone, Default)]
pub struct EnsureUnitsCurrentOptions {
    pub overrides: PhantombotUnitPathOverrides,
    pub bin_path: String,
    /// Served personas, default first. `None` skips instance management.
    pub personas: Option<Vec<String>>,
    pub legacy_heartbeat_service_path: Option<PathBuf>,
    pub legacy_heartbeat_timer_path: Option<PathBuf>,
    pub force_rearm_timers: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnsureUnitsCurrentResult {
    pub rewrote: Vec<String>,
    pub backups: Vec<String>,
    pub repaired_timers: Vec<String>,
    pub removed_retired: Vec<String>,
    pub disabled_instances: Vec<String>,
}

/// `ensureSystemdUnitsCurrent`: the post-update healer / heal backend.
pub fn ensure_systemd_units_current(
    systemctl: &mut dyn SystemctlRunner,
    opts: &EnsureUnitsCurrentOptions,
) -> std::io::Result<EnsureUnitsCurrentResult> {
    let targets = phantombot_unit_targets(&opts.bin_path, &opts.overrides);

    let mut removed_retired = remove_retired_units(
        systemctl,
        &[
            opts.overrides
                .nightly_timer_path
                .clone()
                .unwrap_or_else(nightly_timer_path),
            opts.overrides
                .nightly_service_path
                .clone()
                .unwrap_or_else(nightly_service_path),
        ],
        &RETIRED_TIMER_NAMES,
    );

    let mut rewrote: Vec<String> = Vec::new();
    let mut backups: Vec<String> = Vec::new();
    let mut rewrote_timer_units: BTreeSet<String> = BTreeSet::new();
    for t in &targets {
        let current: Option<String> = if t.path.exists() {
            Some(std::fs::read_to_string(&t.path)?)
        } else {
            None
        };
        if current.as_deref() == Some(t.content.as_str()) {
            continue;
        }
        if let Some(parent) = t.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if let Some(cur) = &current {
            let bak = PathBuf::from(format!("{}.bak", t.path.display()));
            std::fs::write(&bak, cur)?;
            backups.push(bak.to_string_lossy().into_owned());
        }
        std::fs::write(&t.path, &t.content)?;
        rewrote.push(basename(&t.path));
        if t.is_timer {
            rewrote_timer_units.insert(t.unit.clone());
        }
    }
    if !rewrote.is_empty() || !removed_retired.is_empty() {
        systemctl.run(&["--user", "daemon-reload"]);
    }

    let force_rearm: BTreeSet<&str> = opts.force_rearm_timers.iter().map(String::as_str).collect();
    let mut repaired_timers: Vec<String> = Vec::new();
    for t in &targets {
        if !t.is_timer || t.unit.contains('@') {
            continue;
        }
        let enabled = systemctl.run(&["--user", "is-enabled", &t.unit]);
        let active = systemctl.run(&["--user", "is-active", &t.unit]);
        let is_enabled = enabled.exit_code == 0 && enabled.stdout.trim() == "enabled";
        let is_active = active.exit_code == 0 && active.stdout.trim() == "active";
        if is_enabled && is_active {
            if force_rearm.contains(t.unit.as_str()) || rewrote_timer_units.contains(&t.unit) {
                systemctl.run(&["--user", "restart", &t.unit]);
                repaired_timers.push(t.unit.clone());
            }
            continue;
        }
        systemctl.run(&["--user", "enable", "--now", &t.unit]);
        repaired_timers.push(t.unit.clone());
    }

    let mut disabled_instances: Vec<String> = Vec::new();
    if let Some(personas) = &opts.personas {
        let template_rewrote = rewrote_timer_units.contains(HEARTBEAT_TIMER_NAME);
        let mut default_instance_ready = false;
        for (i, persona) in personas.iter().enumerate() {
            let unit = heartbeat_instance_timer(persona);
            let enabled = systemctl.run(&["--user", "is-enabled", &unit]);
            let active = systemctl.run(&["--user", "is-active", &unit]);
            let is_enabled = enabled.exit_code == 0 && enabled.stdout.trim() == "enabled";
            let is_active = active.exit_code == 0 && active.stdout.trim() == "active";
            let mut ready = is_enabled && is_active;
            if ready {
                if force_rearm.contains(unit.as_str()) || template_rewrote {
                    let r = systemctl.run(&["--user", "restart", &unit]);
                    if r.exit_code == 0 {
                        let re = systemctl.run(&["--user", "is-active", &unit]);
                        ready = re.exit_code == 0 && re.stdout.trim() == "active";
                    } else {
                        ready = false;
                    }
                    if ready {
                        repaired_timers.push(unit.clone());
                    }
                }
            } else {
                let r = systemctl.run(&["--user", "enable", "--now", &unit]);
                if r.exit_code == 0 {
                    repaired_timers.push(unit.clone());
                    ready = true;
                }
            }
            if i == 0 {
                default_instance_ready = ready;
            }
        }

        disabled_instances = disable_unserved_heartbeat_instances(systemctl, personas);

        if default_instance_ready {
            let removed_legacy = remove_retired_units(
                systemctl,
                &[
                    opts.legacy_heartbeat_timer_path
                        .clone()
                        .unwrap_or_else(legacy_heartbeat_timer_path),
                    opts.legacy_heartbeat_service_path
                        .clone()
                        .unwrap_or_else(legacy_heartbeat_service_path),
                ],
                &[LEGACY_HEARTBEAT_TIMER_NAME],
            );
            if !removed_legacy.is_empty() {
                removed_retired.extend(removed_legacy);
                systemctl.run(&["--user", "daemon-reload"]);
            }
        }
    }

    Ok(EnsureUnitsCurrentResult {
        rewrote,
        backups,
        repaired_timers,
        removed_retired,
        disabled_instances,
    })
}

/// `listEnabledHeartbeatInstances`: personas with an ENABLED
/// `phantombot-heartbeat@<persona>.timer`, parsed from
/// `systemctl --user list-unit-files`. The template itself is never returned.
pub fn list_enabled_heartbeat_instances(systemctl: &mut dyn SystemctlRunner) -> Vec<String> {
    let r = systemctl.run(&[
        "--user",
        "list-unit-files",
        "--no-legend",
        "--no-pager",
        "phantombot-heartbeat@*.timer",
    ]);
    if r.exit_code != 0 {
        return Vec::new();
    }
    let mut personas = Vec::new();
    for line in r.stdout.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 2 {
            continue;
        }
        let (unit, state) = (cols[0], cols[1]);
        if !unit.starts_with("phantombot-heartbeat@") || !unit.ends_with(".timer") {
            continue;
        }
        if state != "enabled" && state != "enabled-runtime" {
            continue;
        }
        let persona = &unit["phantombot-heartbeat@".len()..unit.len() - ".timer".len()];
        if !persona.is_empty() {
            personas.push(persona.to_string());
        }
    }
    personas
}

/// `disableUnservedHeartbeatInstances`: disable+stop instances for personas
/// no longer served.
pub fn disable_unserved_heartbeat_instances(
    systemctl: &mut dyn SystemctlRunner,
    served: &[String],
) -> Vec<String> {
    let served_set: BTreeSet<&str> = served.iter().map(String::as_str).collect();
    let enabled = list_enabled_heartbeat_instances(systemctl);
    let mut disabled = Vec::new();
    for persona in enabled {
        if served_set.contains(persona.as_str()) {
            continue;
        }
        let unit = heartbeat_instance_timer(&persona);
        let r = systemctl.run(&["--user", "disable", "--now", &unit]);
        if r.exit_code == 0 {
            disabled.push(unit);
        }
    }
    disabled
}

#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub bin_path: String,
    pub overrides: PhantombotUnitPathOverrides,
    pub personas: Option<Vec<String>>,
    pub legacy_heartbeat_service_path: Option<PathBuf>,
    pub legacy_heartbeat_timer_path: Option<PathBuf>,
}

pub fn install_phantombot_unit(
    systemctl: &mut dyn SystemctlRunner,
    opts: &InstallOptions,
    out: &mut dyn FnMut(&str),
    err: &mut dyn FnMut(&str),
) -> std::io::Result<bool> {
    let targets = phantombot_unit_targets(&opts.bin_path, &opts.overrides);
    for t in &targets {
        if let Some(parent) = t.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&t.path, &t.content)?;
        out(&format!("wrote {}: {}\n", t.unit, t.path.display()));
    }

    let removed_retired = remove_retired_units(
        systemctl,
        &[
            opts.overrides
                .nightly_timer_path
                .clone()
                .unwrap_or_else(nightly_timer_path),
            opts.overrides
                .nightly_service_path
                .clone()
                .unwrap_or_else(nightly_service_path),
        ],
        &RETIRED_TIMER_NAMES,
    );
    for name in &removed_retired {
        out(&format!("removed retired unit: {name}\n"));
    }

    let mut enable_steps: Vec<Vec<String>> = vec![
        vec!["--user".into(), "daemon-reload".into()],
        vec![
            "--user".into(),
            "enable".into(),
            PHANTOMBOT_UNIT_NAME.into(),
        ],
        vec!["--user".into(), "start".into(), PHANTOMBOT_UNIT_NAME.into()],
    ];
    if let Some(personas) = &opts.personas {
        for persona in personas {
            enable_steps.push(vec![
                "--user".into(),
                "enable".into(),
                heartbeat_instance_timer(persona),
            ]);
            enable_steps.push(vec![
                "--user".into(),
                "start".into(),
                heartbeat_instance_timer(persona),
            ]);
        }
    }
    enable_steps.push(vec![
        "--user".into(),
        "enable".into(),
        TICK_TIMER_NAME.into(),
    ]);
    enable_steps.push(vec![
        "--user".into(),
        "start".into(),
        TICK_TIMER_NAME.into(),
    ]);

    let mut default_instance_ready = opts.personas.is_none();
    let first_instance_timer = opts
        .personas
        .as_ref()
        .and_then(|p| p.first())
        .map(|p| heartbeat_instance_timer(p));
    for args in &enable_steps {
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let r = systemctl.run(&arg_refs);
        if r.exit_code != 0 {
            let detail = if r.stderr.trim().is_empty() {
                r.stdout.trim()
            } else {
                r.stderr.trim()
            };
            err(&format!(
                "systemctl {} failed ({}): {}\n",
                args.join(" "),
                r.exit_code,
                detail
            ));
            return Ok(false);
        }
        if let Some(first) = &first_instance_timer {
            if args.len() >= 3
                && args[1] == "start"
                && &args[2] == first
                && opts
                    .personas
                    .as_ref()
                    .map(|p| !p.is_empty())
                    .unwrap_or(false)
            {
                default_instance_ready = true;
            }
        }
    }

    if default_instance_ready {
        let removed_legacy = remove_retired_units(
            systemctl,
            &[
                opts.legacy_heartbeat_timer_path
                    .clone()
                    .unwrap_or_else(legacy_heartbeat_timer_path),
                opts.legacy_heartbeat_service_path
                    .clone()
                    .unwrap_or_else(legacy_heartbeat_service_path),
            ],
            &[LEGACY_HEARTBEAT_TIMER_NAME],
        );
        for name in &removed_legacy {
            out(&format!("removed retired unit: {name}\n"));
        }
    }
    out(&format!(
        "enabled and started phantombot.service + {} heartbeat instance(s) + tick.timer\n",
        opts.personas.as_ref().map(|p| p.len()).unwrap_or(0)
    ));
    Ok(true)
}

#[derive(Debug, Clone)]
pub struct UninstallOptions {
    pub unit_path: PathBuf,
    pub home: PathBuf,
}

pub fn uninstall_phantombot_unit(
    systemctl: &mut dyn SystemctlRunner,
    opts: &UninstallOptions,
    out: &mut dyn FnMut(&str),
    err: &mut dyn FnMut(&str),
) -> std::io::Result<bool> {
    let mut stop_steps: Vec<Vec<String>> = vec![];
    for unit in [
        TICK_TIMER_NAME,
        NIGHTLY_TIMER_NAME,
        LEGACY_HEARTBEAT_TIMER_NAME,
        LEGACY_HEARTBEAT_SERVICE_NAME,
    ] {
        stop_steps.push(vec!["--user".into(), "stop".into(), unit.into()]);
        stop_steps.push(vec!["--user".into(), "disable".into(), unit.into()]);
    }
    for persona in list_enabled_heartbeat_instances(systemctl) {
        let unit = heartbeat_instance_timer(&persona);
        stop_steps.push(vec!["--user".into(), "stop".into(), unit.clone()]);
        stop_steps.push(vec!["--user".into(), "disable".into(), unit]);
    }
    stop_steps.push(vec![
        "--user".into(),
        "stop".into(),
        PHANTOMBOT_UNIT_NAME.into(),
    ]);
    stop_steps.push(vec![
        "--user".into(),
        "disable".into(),
        PHANTOMBOT_UNIT_NAME.into(),
    ]);
    for args in &stop_steps {
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let r = systemctl.run(&arg_refs);
        if r.exit_code != 0 {
            out(&format!(
                "systemctl {} returned {} (continuing)\n",
                args.join(" "),
                r.exit_code
            ));
        }
    }

    if opts.unit_path.exists() {
        std::fs::remove_file(&opts.unit_path)?;
        out(&format!("removed {}\n", opts.unit_path.display()));
    } else {
        out(&format!("(no unit file at {})\n", opts.unit_path.display()));
    }
    for path in [
        heartbeat_service_path_in(&opts.home),
        heartbeat_timer_path_in(&opts.home),
        legacy_heartbeat_service_path_in(&opts.home),
        legacy_heartbeat_timer_path_in(&opts.home),
        nightly_service_path_in(&opts.home),
        nightly_timer_path_in(&opts.home),
        tick_service_path_in(&opts.home),
        tick_timer_path_in(&opts.home),
    ] {
        if path.exists() {
            std::fs::remove_file(&path)?;
            out(&format!("removed {}\n", path.display()));
        }
    }
    let r = systemctl.run(&["--user", "daemon-reload"]);
    if r.exit_code != 0 {
        err(&format!(
            "systemctl --user daemon-reload failed: {}\n",
            r.stderr.trim()
        ));
    }
    Ok(true)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserSystemdEnv {
    pub ready: bool,
    pub auto_set: bool,
    pub runtime_dir: Option<String>,
    pub reason: Option<String>,
}

pub struct EnsureUserSystemdEnvOptions<'a> {
    pub uid: Option<u32>,
    pub runtime_dir: Option<String>,
    pub exists: &'a dyn Fn(&str) -> bool,
    pub env: &'a mut BTreeMap<String, String>,
}

/// `ensureUserSystemdEnv`: make the user-level systemd bus reachable for
/// subprocesses we spawn. Mutates `env` when it auto-sets the vars.
pub fn ensure_user_systemd_env(opts: &mut EnsureUserSystemdEnvOptions) -> UserSystemdEnv {
    if let Some(x) = opts.env.get("XDG_RUNTIME_DIR") {
        if !x.is_empty() {
            return UserSystemdEnv {
                ready: true,
                auto_set: false,
                runtime_dir: Some(x.clone()),
                reason: None,
            };
        }
    }
    let Some(uid) = opts.uid else {
        return UserSystemdEnv {
            ready: false,
            auto_set: false,
            runtime_dir: None,
            reason: Some("cannot determine current uid (process.getuid() unavailable)".into()),
        };
    };
    let runtime_dir = opts
        .runtime_dir
        .clone()
        .unwrap_or_else(|| format!("/run/user/{uid}"));
    if !(opts.exists)(&runtime_dir) {
        let user = opts
            .env
            .get("USER")
            .map(String::as_str)
            .unwrap_or("$USER")
            .to_string();
        return UserSystemdEnv {
            ready: false,
            auto_set: false,
            runtime_dir: None,
            reason: Some(format!(
                "{runtime_dir} does not exist — enable linger first: sudo loginctl enable-linger {user}"
            )),
        };
    }
    opts.env
        .insert("XDG_RUNTIME_DIR".to_string(), runtime_dir.clone());
    let has_dbus = opts
        .env
        .get("DBUS_SESSION_BUS_ADDRESS")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    if !has_dbus {
        opts.env.insert(
            "DBUS_SESSION_BUS_ADDRESS".to_string(),
            format!("unix:path={runtime_dir}/bus"),
        );
    }
    UserSystemdEnv {
        ready: true,
        auto_set: true,
        runtime_dir: Some(runtime_dir),
        reason: None,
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

/// Production `ensureUserSystemdEnv`: reads/writes the process env.
pub fn ensure_user_systemd_env_process(runtime_dir_override: Option<String>) -> UserSystemdEnv {
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    let before = env.clone();
    let exists = |p: &str| Path::new(p).exists();
    let mut opts = EnsureUserSystemdEnvOptions {
        uid: current_uid(),
        runtime_dir: runtime_dir_override,
        exists: &exists,
        env: &mut env,
    };
    let result = ensure_user_systemd_env(&mut opts);
    for (k, v) in &env {
        if before.get(k) != Some(v) {
            std::env::set_var(k, v);
        }
    }
    result
}

/// `defaultSyncHeartbeatInstances`: provision/tear down heartbeat timer
/// instances to match the served persona set. `None` when instance
/// management is not possible here (not Linux, not the installed binary, or
/// no user-systemd bus).
pub fn default_sync_heartbeat_instances(
    personas: &[String],
) -> Result<Option<SyncHeartbeatInstancesResult>, String> {
    if !cfg!(target_os = "linux") {
        return Ok(None);
    }
    if !is_current_phantombot_binary() {
        return Ok(None);
    }
    let sys_env = ensure_user_systemd_env_process(None);
    if !sys_env.ready {
        return Ok(None);
    }
    let ambient: BTreeMap<String, String> = std::env::vars().collect();
    let mut systemctl = ProcessSystemctlRunner {
        env: build_systemctl_env(&sys_env, &ambient),
    };
    let mut armed: Vec<String> = Vec::new();
    for persona in personas {
        let unit = heartbeat_instance_timer(persona);
        let enabled = systemctl.run(&["--user", "is-enabled", &unit]);
        if enabled.exit_code == 0 && enabled.stdout.trim() == "enabled" {
            continue;
        }
        let r = systemctl.run(&["--user", "enable", "--now", &unit]);
        if r.exit_code == 0 {
            armed.push(unit);
        } else {
            let detail = if r.stderr.trim().is_empty() {
                format!("exit {}", r.exit_code)
            } else {
                r.stderr.trim().to_string()
            };
            return Err(format!("systemctl enable --now {unit} failed: {detail}"));
        }
    }
    let disabled = disable_unserved_heartbeat_instances(&mut systemctl, personas);
    Ok(Some(SyncHeartbeatInstancesResult { armed, disabled }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncHeartbeatInstancesResult {
    pub armed: Vec<String>,
    pub disabled: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeSystemctl {
        replies: Vec<(Vec<String>, SystemctlResult)>,
        calls: Vec<Vec<String>>,
    }

    impl FakeSystemctl {
        fn new() -> Self {
            FakeSystemctl {
                replies: Vec::new(),
                calls: Vec::new(),
            }
        }
        fn with(mut self, args: &[&str], r: SystemctlResult) -> Self {
            self.replies
                .push((args.iter().map(|s| s.to_string()).collect(), r));
            self
        }
        fn ok(stdout: &str) -> SystemctlResult {
            SystemctlResult {
                exit_code: 0,
                stdout: stdout.to_string(),
                stderr: String::new(),
                signal: None,
            }
        }
        fn fail(code: i32, stderr: &str) -> SystemctlResult {
            SystemctlResult {
                exit_code: code,
                stdout: String::new(),
                stderr: stderr.to_string(),
                signal: None,
            }
        }
    }

    impl SystemctlRunner for FakeSystemctl {
        fn run(&mut self, args: &[&str]) -> SystemctlResult {
            let key: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            self.calls.push(key.clone());
            let pos = self.replies.iter().position(|(pattern, _)| pattern == &key);
            match pos {
                Some(i) => self.replies.remove(i).1,
                None => FakeSystemctl::ok(""),
            }
        }
    }

    #[test]
    fn renders_the_canonical_unit_body() {
        let u = generate_systemd_unit(&SystemdUnitParams {
            bin_path: "/usr/local/bin/phantombot",
            args: &["run".to_string()],
            description: None,
        });
        assert!(u.starts_with("[Unit]\nDescription=Phantombot — Giving the harness a Soul\n"));
        assert!(u.contains("\nExecStart=/usr/local/bin/phantombot run\n"));
        assert!(u.contains("SuccessExitStatus=143\n"));
        assert!(u.contains("TimeoutStopSec=15s\n"));
        assert!(u.contains(&format!("Environment=\"PATH={PHANTOMBOT_SERVICE_PATH}\"\n")));
        assert!(u.ends_with("[Install]\nWantedBy=default.target\n"));
    }

    #[test]
    fn quotes_bin_paths_with_spaces() {
        let u = generate_systemd_unit(&SystemdUnitParams {
            bin_path: "/Users/a b/phantombot",
            args: &["run".to_string()],
            description: None,
        });
        assert!(u.contains("ExecStart=\"/Users/a b/phantombot\" run\n"));
    }

    #[test]
    fn quote_arg_escapes_quotes_backslashes_dollars_and_backticks() {
        assert_eq!(quote_arg("plain-1.0_/x"), "plain-1.0_/x");
        assert_eq!(quote_arg("a b"), "\"a b\"");
        assert_eq!(quote_arg("a\"b"), "\"a\\\"b\"");
        assert_eq!(quote_arg("a$b`c\\d"), "\"a\\$b\\`c\\\\d\"");
        assert_eq!(quote_arg(""), "\"\"");
    }

    #[test]
    fn self_restart_args_pass_no_block() {
        assert_eq!(
            SELF_RESTART_ARGS,
            ["--user", "--no-block", "restart", "phantombot.service"]
        );
    }

    #[test]
    fn exit_143_and_sigterm_are_teardown_but_sigkill_is_not() {
        let r143 = SystemctlResult {
            exit_code: 143,
            stdout: String::new(),
            stderr: String::new(),
            signal: None,
        };
        assert!(is_self_restart_teardown(&r143));
        let sigterm = SystemctlResult {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
            signal: Some("SIGTERM".into()),
        };
        assert!(is_self_restart_teardown(&sigterm));
        let sigkill = SystemctlResult {
            exit_code: 137,
            stdout: String::new(),
            stderr: String::new(),
            signal: Some("SIGKILL".into()),
        };
        assert!(!is_self_restart_teardown(&sigkill));
        let ordinary = SystemctlResult {
            exit_code: 1,
            stdout: String::new(),
            stderr: "bad unit".into(),
            signal: None,
        };
        assert!(!is_self_restart_teardown(&ordinary));
    }

    #[test]
    fn run_self_restart_classifies_results() {
        let mut teardown =
            FakeSystemctl::new().with(&SELF_RESTART_ARGS, FakeSystemctl::fail(143, ""));
        assert_eq!(run_self_restart(&mut teardown), Ok(()));

        let mut ok = FakeSystemctl::new().with(&SELF_RESTART_ARGS, FakeSystemctl::ok(""));
        assert_eq!(run_self_restart(&mut ok), Ok(()));

        let mut bad =
            FakeSystemctl::new().with(&SELF_RESTART_ARGS, FakeSystemctl::fail(1, "  no bus \n"));
        assert_eq!(run_self_restart(&mut bad), Err("no bus".into()));

        let mut empty = FakeSystemctl::new().with(&SELF_RESTART_ARGS, FakeSystemctl::fail(5, ""));
        assert_eq!(run_self_restart(&mut empty), Err("exit 5".into()));
    }

    #[test]
    fn heartbeat_template_and_tick_units_match() {
        let svc = generate_heartbeat_service("/usr/bin/phantombot");
        assert!(svc.contains("ExecStart=/usr/bin/phantombot heartbeat --persona \"%i\"\n"));
        assert!(svc.contains("Type=oneshot\n"));
        assert!(svc.contains("(%i)\n"));
        let timer = generate_heartbeat_timer();
        assert!(timer.contains("OnCalendar=*:0/30\n"));
        assert!(timer.contains("Persistent=true\n"));
        let tick = generate_tick_service("/usr/bin/phantombot");
        assert!(tick.contains("ExecStart=/usr/bin/phantombot tick\n"));
        assert!(tick.contains("TimeoutStartSec=infinity\n"));
        let tick_timer = generate_tick_timer();
        assert!(tick_timer.contains("OnUnitActiveSec=1min\n"));
        assert!(tick_timer.contains("AccuracySec=1s\n"));
    }

    #[test]
    fn never_generates_retired_nightly_units() {
        let targets = phantombot_unit_targets("/bin/phantombot", &Default::default());
        let units: Vec<&str> = targets.iter().map(|t| t.unit.as_str()).collect();
        assert_eq!(
            units,
            [
                PHANTOMBOT_UNIT_NAME,
                HEARTBEAT_SERVICE_NAME,
                HEARTBEAT_TIMER_NAME,
                TICK_SERVICE_NAME,
                TICK_TIMER_NAME
            ]
        );
        assert!(!units.contains(&NIGHTLY_TIMER_NAME));
    }

    #[test]
    fn install_writes_units_and_runs_daemon_reload_enable_start() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let overrides = PhantombotUnitPathOverrides {
            unit_path: Some(default_unit_path_in(home)),
            heartbeat_service_path: Some(heartbeat_service_path_in(home)),
            heartbeat_timer_path: Some(heartbeat_timer_path_in(home)),
            tick_service_path: Some(tick_service_path_in(home)),
            tick_timer_path: Some(tick_timer_path_in(home)),
            nightly_service_path: Some(nightly_service_path_in(home)),
            nightly_timer_path: Some(nightly_timer_path_in(home)),
        };
        let mut sys = FakeSystemctl::new();
        let mut out_buf = String::new();
        let mut err_buf = String::new();
        let mut out = |s: &str| out_buf.push_str(s);
        let mut err = |s: &str| err_buf.push_str(s);
        let ok = install_phantombot_unit(
            &mut sys,
            &InstallOptions {
                bin_path: "/usr/local/bin/phantombot".into(),
                overrides,
                personas: None,
                legacy_heartbeat_service_path: None,
                legacy_heartbeat_timer_path: None,
            },
            &mut out,
            &mut err,
        )
        .unwrap();
        assert!(ok);
        assert!(default_unit_path_in(home).exists());
        assert!(install_tick_timer_exists(home));
        assert_eq!(err_buf, "");
        assert!(out_buf.contains("wrote phantombot.service: "));
        assert!(out_buf.contains(
            "enabled and started phantombot.service + 0 heartbeat instance(s) + tick.timer\n"
        ));
        assert_eq!(
            sys.calls[0],
            vec!["--user", "daemon-reload"],
            "daemon-reload first"
        );
        assert_eq!(sys.calls[1], vec!["--user", "enable", "phantombot.service"]);
        assert_eq!(sys.calls[2], vec!["--user", "start", "phantombot.service"]);
        assert_eq!(
            sys.calls[3],
            vec!["--user", "enable", "phantombot-tick.timer"]
        );
        assert_eq!(
            sys.calls[4],
            vec!["--user", "start", "phantombot-tick.timer"]
        );
    }

    fn install_tick_timer_exists(home: &Path) -> bool {
        tick_timer_path_in(home).exists()
    }

    #[test]
    fn arms_one_heartbeat_timer_instance_per_served_persona() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let overrides = PhantombotUnitPathOverrides {
            unit_path: Some(default_unit_path_in(home)),
            heartbeat_service_path: Some(heartbeat_service_path_in(home)),
            heartbeat_timer_path: Some(heartbeat_timer_path_in(home)),
            tick_service_path: Some(tick_service_path_in(home)),
            tick_timer_path: Some(tick_timer_path_in(home)),
            nightly_service_path: Some(nightly_service_path_in(home)),
            nightly_timer_path: Some(nightly_timer_path_in(home)),
        };
        let mut sys = FakeSystemctl::new();
        let mut out = |_s: &str| {};
        let mut err = |_s: &str| {};
        let ok = install_phantombot_unit(
            &mut sys,
            &InstallOptions {
                bin_path: "/usr/local/bin/phantombot".into(),
                overrides,
                personas: Some(vec!["omar".into(), "kai".into()]),
                legacy_heartbeat_service_path: None,
                legacy_heartbeat_timer_path: None,
            },
            &mut out,
            &mut err,
        )
        .unwrap();
        assert!(ok);
        assert!(sys.calls.contains(&vec![
            "--user".into(),
            "start".into(),
            "phantombot-heartbeat@omar.timer".into()
        ]));
        assert!(sys.calls.contains(&vec![
            "--user".into(),
            "enable".into(),
            "phantombot-heartbeat@kai.timer".into()
        ]));
    }

    #[test]
    fn install_aborts_on_systemctl_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let overrides = PhantombotUnitPathOverrides {
            unit_path: Some(default_unit_path_in(home)),
            heartbeat_service_path: Some(heartbeat_service_path_in(home)),
            heartbeat_timer_path: Some(heartbeat_timer_path_in(home)),
            tick_service_path: Some(tick_service_path_in(home)),
            tick_timer_path: Some(tick_timer_path_in(home)),
            nightly_service_path: Some(nightly_service_path_in(home)),
            nightly_timer_path: Some(nightly_timer_path_in(home)),
        };
        let mut sys = FakeSystemctl::new().with(
            &["--user", "start", "phantombot.service"],
            FakeSystemctl::fail(1, "unit failed"),
        );
        let mut out = |_s: &str| {};
        let mut err_buf = String::new();
        let mut err = |s: &str| err_buf.push_str(s);
        let ok = install_phantombot_unit(
            &mut sys,
            &InstallOptions {
                bin_path: "/usr/local/bin/phantombot".into(),
                overrides,
                personas: None,
                legacy_heartbeat_service_path: None,
                legacy_heartbeat_timer_path: None,
            },
            &mut out,
            &mut err,
        )
        .unwrap();
        assert!(!ok);
        assert!(
            err_buf.contains("systemctl --user start phantombot.service failed (1): unit failed\n")
        );
    }

    fn all_overrides(home: &Path) -> PhantombotUnitPathOverrides {
        PhantombotUnitPathOverrides {
            unit_path: Some(default_unit_path_in(home)),
            heartbeat_service_path: Some(heartbeat_service_path_in(home)),
            heartbeat_timer_path: Some(heartbeat_timer_path_in(home)),
            tick_service_path: Some(tick_service_path_in(home)),
            tick_timer_path: Some(tick_timer_path_in(home)),
            nightly_service_path: Some(nightly_service_path_in(home)),
            nightly_timer_path: Some(nightly_timer_path_in(home)),
        }
    }

    fn write_all_units(home: &Path, bin: &str, overrides: &PhantombotUnitPathOverrides) {
        std::fs::create_dir_all(user_unit_dir(home)).unwrap();
        for t in phantombot_unit_targets(bin, overrides) {
            std::fs::write(t.path, t.content).unwrap();
        }
    }

    #[test]
    fn nothing_to_do_when_units_match_and_timers_are_active() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let bin = "/usr/local/bin/phantombot";
        let overrides = all_overrides(home);
        write_all_units(home, bin, &overrides);
        let mut sys = FakeSystemctl::new()
            .with(
                &["--user", "is-enabled", HEARTBEAT_TIMER_NAME],
                FakeSystemctl::ok("enabled\n"),
            )
            .with(
                &["--user", "is-active", HEARTBEAT_TIMER_NAME],
                FakeSystemctl::ok("active\n"),
            )
            .with(
                &["--user", "is-enabled", TICK_TIMER_NAME],
                FakeSystemctl::ok("enabled\n"),
            )
            .with(
                &["--user", "is-active", TICK_TIMER_NAME],
                FakeSystemctl::ok("active\n"),
            );
        let r = ensure_systemd_units_current(
            &mut sys,
            &EnsureUnitsCurrentOptions {
                overrides,
                bin_path: bin.into(),
                personas: None,
                legacy_heartbeat_service_path: None,
                legacy_heartbeat_timer_path: None,
                force_rearm_timers: vec![],
            },
        )
        .unwrap();
        assert_eq!(r, EnsureUnitsCurrentResult::default());
        assert!(!sys.calls.iter().any(|c| c.contains(&"restart".to_string())));
        assert!(!sys.calls.iter().any(|c| c.contains(&"enable".to_string())));
    }

    #[test]
    fn rewrites_missing_units_runs_daemon_reload_once_and_enables_timers() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let bin = "/usr/local/bin/phantombot";
        let mut sys = FakeSystemctl::new()
            .with(
                &["--user", "is-enabled", HEARTBEAT_TIMER_NAME],
                FakeSystemctl::fail(1, ""),
            )
            .with(
                &["--user", "is-enabled", TICK_TIMER_NAME],
                FakeSystemctl::ok("disabled\n"),
            );
        let r = ensure_systemd_units_current(
            &mut sys,
            &EnsureUnitsCurrentOptions {
                overrides: all_overrides(home),
                bin_path: bin.into(),
                personas: None,
                legacy_heartbeat_service_path: None,
                legacy_heartbeat_timer_path: None,
                force_rearm_timers: vec![],
            },
        )
        .unwrap();
        assert_eq!(r.rewrote.len(), 5);
        assert!(r.rewrote.contains(&"phantombot.service".to_string()));
        assert!(r.rewrote.contains(&"phantombot-tick.timer".to_string()));
        let reloads = sys
            .calls
            .iter()
            .filter(|c| *c == &vec!["--user".to_string(), "daemon-reload".to_string()])
            .count();
        assert_eq!(reloads, 1);
        assert_eq!(r.repaired_timers, vec![TICK_TIMER_NAME.to_string()]);
        assert!(sys.calls.contains(&vec![
            "--user".into(),
            "enable".into(),
            "--now".into(),
            TICK_TIMER_NAME.into()
        ]));
    }

    #[test]
    fn backs_up_a_hand_edited_unit_before_overwriting() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let bin = "/usr/local/bin/phantombot";
        let overrides = all_overrides(home);
        write_all_units(home, bin, &overrides);
        std::fs::write(default_unit_path_in(home), "hand edited\n").unwrap();
        let mut sys = FakeSystemctl::new()
            .with(
                &["--user", "is-enabled", HEARTBEAT_TIMER_NAME],
                FakeSystemctl::ok("enabled\n"),
            )
            .with(
                &["--user", "is-active", HEARTBEAT_TIMER_NAME],
                FakeSystemctl::ok("active\n"),
            )
            .with(
                &["--user", "is-enabled", TICK_TIMER_NAME],
                FakeSystemctl::ok("enabled\n"),
            )
            .with(
                &["--user", "is-active", TICK_TIMER_NAME],
                FakeSystemctl::ok("active\n"),
            );
        let r = ensure_systemd_units_current(
            &mut sys,
            &EnsureUnitsCurrentOptions {
                overrides,
                bin_path: bin.into(),
                personas: None,
                legacy_heartbeat_service_path: None,
                legacy_heartbeat_timer_path: None,
                force_rearm_timers: vec![],
            },
        )
        .unwrap();
        assert_eq!(r.rewrote, vec!["phantombot.service".to_string()]);
        let bak = format!("{}.bak", default_unit_path_in(home).display());
        assert_eq!(std::fs::read_to_string(&bak).unwrap(), "hand edited\n");
        assert_eq!(r.backups, vec![bak]);
    }

    #[test]
    fn re_arms_an_inactive_timer_with_enable_now() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let bin = "/usr/local/bin/phantombot";
        let overrides = all_overrides(home);
        write_all_units(home, bin, &overrides);
        let mut sys = FakeSystemctl::new()
            .with(
                &["--user", "is-enabled", TICK_TIMER_NAME],
                FakeSystemctl::ok("enabled\n"),
            )
            .with(
                &["--user", "is-active", TICK_TIMER_NAME],
                FakeSystemctl::ok("inactive\n"),
            );
        let r = ensure_systemd_units_current(
            &mut sys,
            &EnsureUnitsCurrentOptions {
                overrides,
                bin_path: bin.into(),
                personas: None,
                legacy_heartbeat_service_path: None,
                legacy_heartbeat_timer_path: None,
                force_rearm_timers: vec![],
            },
        )
        .unwrap();
        assert_eq!(r.repaired_timers, vec![TICK_TIMER_NAME.to_string()]);
    }

    #[test]
    fn force_rearms_a_stale_but_active_timer_via_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let bin = "/usr/local/bin/phantombot";
        let overrides = all_overrides(home);
        write_all_units(home, bin, &overrides);
        let mut sys = FakeSystemctl::new()
            .with(
                &["--user", "is-enabled", TICK_TIMER_NAME],
                FakeSystemctl::ok("enabled\n"),
            )
            .with(
                &["--user", "is-active", TICK_TIMER_NAME],
                FakeSystemctl::ok("active\n"),
            );
        let r = ensure_systemd_units_current(
            &mut sys,
            &EnsureUnitsCurrentOptions {
                overrides,
                bin_path: bin.into(),
                personas: None,
                legacy_heartbeat_service_path: None,
                legacy_heartbeat_timer_path: None,
                force_rearm_timers: vec![TICK_TIMER_NAME.to_string()],
            },
        )
        .unwrap();
        assert_eq!(r.repaired_timers, vec![TICK_TIMER_NAME.to_string()]);
        assert!(sys.calls.contains(&vec![
            "--user".into(),
            "restart".into(),
            TICK_TIMER_NAME.into()
        ]));
    }

    #[test]
    fn rewriting_a_timer_content_restarts_it() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let bin = "/usr/local/bin/phantombot";
        let overrides = all_overrides(home);
        write_all_units(home, bin, &overrides);
        std::fs::write(tick_timer_path_in(home), "OnUnitActiveSec=30min\n").unwrap();
        let mut sys = FakeSystemctl::new()
            .with(
                &["--user", "is-enabled", TICK_TIMER_NAME],
                FakeSystemctl::ok("enabled\n"),
            )
            .with(
                &["--user", "is-active", TICK_TIMER_NAME],
                FakeSystemctl::ok("active\n"),
            );
        let r = ensure_systemd_units_current(
            &mut sys,
            &EnsureUnitsCurrentOptions {
                overrides,
                bin_path: bin.into(),
                personas: None,
                legacy_heartbeat_service_path: None,
                legacy_heartbeat_timer_path: None,
                force_rearm_timers: vec![],
            },
        )
        .unwrap();
        assert_eq!(r.rewrote, vec![TICK_TIMER_NAME.to_string()]);
        assert_eq!(r.repaired_timers, vec![TICK_TIMER_NAME.to_string()]);
        assert!(sys.calls.contains(&vec![
            "--user".into(),
            "restart".into(),
            TICK_TIMER_NAME.into()
        ]));
    }

    #[test]
    fn tears_down_a_retired_nightly_timer() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let bin = "/usr/local/bin/phantombot";
        let overrides = all_overrides(home);
        write_all_units(home, bin, &overrides);
        std::fs::write(nightly_timer_path_in(home), "old\n").unwrap();
        let mut sys = FakeSystemctl::new()
            .with(
                &["--user", "is-enabled", HEARTBEAT_TIMER_NAME],
                FakeSystemctl::ok("enabled\n"),
            )
            .with(
                &["--user", "is-active", HEARTBEAT_TIMER_NAME],
                FakeSystemctl::ok("active\n"),
            )
            .with(
                &["--user", "is-enabled", TICK_TIMER_NAME],
                FakeSystemctl::ok("enabled\n"),
            )
            .with(
                &["--user", "is-active", TICK_TIMER_NAME],
                FakeSystemctl::ok("active\n"),
            );
        let r = ensure_systemd_units_current(
            &mut sys,
            &EnsureUnitsCurrentOptions {
                overrides,
                bin_path: bin.into(),
                personas: None,
                legacy_heartbeat_service_path: None,
                legacy_heartbeat_timer_path: None,
                force_rearm_timers: vec![],
            },
        )
        .unwrap();
        assert_eq!(r.removed_retired, vec![NIGHTLY_TIMER_NAME.to_string()]);
        assert!(!nightly_timer_path_in(home).exists());
        assert!(sys.calls.contains(&vec![
            "--user".into(),
            "stop".into(),
            NIGHTLY_TIMER_NAME.into()
        ]));
        assert!(sys.calls.contains(&vec![
            "--user".into(),
            "disable".into(),
            NIGHTLY_TIMER_NAME.into()
        ]));
    }

    #[test]
    fn retired_units_cost_zero_systemctl_calls_when_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let mut sys = FakeSystemctl::new();
        let removed = remove_retired_units(
            &mut sys,
            &[nightly_timer_path_in(home), nightly_service_path_in(home)],
            &RETIRED_TIMER_NAMES,
        );
        assert!(removed.is_empty());
        assert!(sys.calls.is_empty());
    }

    #[test]
    fn enables_per_persona_instances_and_disables_unserved_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let bin = "/usr/local/bin/phantombot";
        let overrides = all_overrides(home);
        write_all_units(home, bin, &overrides);
        let mut sys = FakeSystemctl::new()
            .with(
                &["--user", "is-enabled", HEARTBEAT_TIMER_NAME],
                FakeSystemctl::ok("enabled\n"),
            )
            .with(
                &["--user", "is-active", HEARTBEAT_TIMER_NAME],
                FakeSystemctl::ok("active\n"),
            )
            .with(
                &["--user", "is-enabled", TICK_TIMER_NAME],
                FakeSystemctl::ok("enabled\n"),
            )
            .with(
                &["--user", "is-active", TICK_TIMER_NAME],
                FakeSystemctl::ok("active\n"),
            )
            .with(
                &["--user", "is-enabled", "phantombot-heartbeat@omar.timer"],
                FakeSystemctl::fail(1, ""),
            )
            .with(
                &["--user", "is-enabled", "phantombot-heartbeat@kai.timer"],
                FakeSystemctl::fail(1, ""),
            )
            .with(
                &[
                    "--user",
                    "list-unit-files",
                    "--no-legend",
                    "--no-pager",
                    "phantombot-heartbeat@*.timer",
                ],
                FakeSystemctl::ok(
                    "phantombot-heartbeat@omar.timer enabled\nphantombot-heartbeat@old.timer enabled\nphantombot-heartbeat@gone.timer disabled\nphantombot-heartbeat@.timer enabled\n",
                ),
            );
        let r = ensure_systemd_units_current(
            &mut sys,
            &EnsureUnitsCurrentOptions {
                overrides,
                bin_path: bin.into(),
                personas: Some(vec!["omar".into(), "kai".into()]),
                legacy_heartbeat_service_path: None,
                legacy_heartbeat_timer_path: None,
                force_rearm_timers: vec![],
            },
        )
        .unwrap();
        assert_eq!(
            r.repaired_timers,
            vec![
                "phantombot-heartbeat@omar.timer".to_string(),
                "phantombot-heartbeat@kai.timer".to_string()
            ]
        );
        assert_eq!(
            r.disabled_instances,
            vec!["phantombot-heartbeat@old.timer".to_string()]
        );
        assert!(sys.calls.contains(&vec![
            "--user".into(),
            "enable".into(),
            "--now".into(),
            "phantombot-heartbeat@kai.timer".into()
        ]));
        assert!(sys.calls.contains(&vec![
            "--user".into(),
            "disable".into(),
            "--now".into(),
            "phantombot-heartbeat@old.timer".into()
        ]));
    }

    #[test]
    fn retires_the_legacy_heartbeat_only_once_the_default_instance_is_active() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let bin = "/usr/local/bin/phantombot";
        let overrides = all_overrides(home);
        write_all_units(home, bin, &overrides);
        std::fs::write(legacy_heartbeat_timer_path_in(home), "old\n").unwrap();
        std::fs::write(legacy_heartbeat_service_path_in(home), "old\n").unwrap();
        let mut sys = FakeSystemctl::new()
            .with(
                &["--user", "is-enabled", HEARTBEAT_TIMER_NAME],
                FakeSystemctl::ok("enabled\n"),
            )
            .with(
                &["--user", "is-active", HEARTBEAT_TIMER_NAME],
                FakeSystemctl::ok("active\n"),
            )
            .with(
                &["--user", "is-enabled", TICK_TIMER_NAME],
                FakeSystemctl::ok("enabled\n"),
            )
            .with(
                &["--user", "is-active", TICK_TIMER_NAME],
                FakeSystemctl::ok("active\n"),
            )
            .with(
                &["--user", "is-enabled", "phantombot-heartbeat@omar.timer"],
                FakeSystemctl::fail(1, ""),
            )
            .with(
                &[
                    "--user",
                    "enable",
                    "--now",
                    "phantombot-heartbeat@omar.timer",
                ],
                FakeSystemctl::ok(""),
            )
            .with(
                &[
                    "--user",
                    "list-unit-files",
                    "--no-legend",
                    "--no-pager",
                    "phantombot-heartbeat@*.timer",
                ],
                FakeSystemctl::ok(""),
            );
        let r = ensure_systemd_units_current(
            &mut sys,
            &EnsureUnitsCurrentOptions {
                overrides,
                bin_path: bin.into(),
                personas: Some(vec!["omar".into()]),
                legacy_heartbeat_service_path: Some(legacy_heartbeat_service_path_in(home)),
                legacy_heartbeat_timer_path: Some(legacy_heartbeat_timer_path_in(home)),
                force_rearm_timers: vec![],
            },
        )
        .unwrap();
        assert_eq!(
            r.removed_retired,
            vec![
                "phantombot-heartbeat.timer".to_string(),
                "phantombot-heartbeat.service".to_string()
            ]
        );
        assert!(!legacy_heartbeat_timer_path_in(home).exists());
    }

    #[test]
    fn a_failed_instance_restart_keeps_the_legacy_heartbeat_unit() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let bin = "/usr/local/bin/phantombot";
        let overrides = all_overrides(home);
        write_all_units(home, bin, &overrides);
        std::fs::write(legacy_heartbeat_timer_path_in(home), "old\n").unwrap();
        let mut sys = FakeSystemctl::new()
            .with(
                &["--user", "is-enabled", HEARTBEAT_TIMER_NAME],
                FakeSystemctl::ok("enabled\n"),
            )
            .with(
                &["--user", "is-active", HEARTBEAT_TIMER_NAME],
                FakeSystemctl::ok("active\n"),
            )
            .with(
                &["--user", "is-enabled", TICK_TIMER_NAME],
                FakeSystemctl::ok("enabled\n"),
            )
            .with(
                &["--user", "is-active", TICK_TIMER_NAME],
                FakeSystemctl::ok("active\n"),
            )
            .with(
                &["--user", "is-enabled", "phantombot-heartbeat@omar.timer"],
                FakeSystemctl::ok("enabled\n"),
            )
            .with(
                &["--user", "is-active", "phantombot-heartbeat@omar.timer"],
                FakeSystemctl::ok("active\n"),
            )
            .with(
                &["--user", "restart", "phantombot-heartbeat@omar.timer"],
                FakeSystemctl::fail(1, "restart failed"),
            )
            .with(
                &[
                    "--user",
                    "list-unit-files",
                    "--no-legend",
                    "--no-pager",
                    "phantombot-heartbeat@*.timer",
                ],
                FakeSystemctl::ok(""),
            );
        let r = ensure_systemd_units_current(
            &mut sys,
            &EnsureUnitsCurrentOptions {
                overrides,
                bin_path: bin.into(),
                personas: Some(vec!["omar".into()]),
                legacy_heartbeat_service_path: Some(legacy_heartbeat_service_path_in(home)),
                legacy_heartbeat_timer_path: Some(legacy_heartbeat_timer_path_in(home)),
                force_rearm_timers: vec!["phantombot-heartbeat@omar.timer".into()],
            },
        )
        .unwrap();
        assert!(r.removed_retired.is_empty());
        assert!(legacy_heartbeat_timer_path_in(home).exists());
    }

    #[test]
    fn a_restart_that_leaves_the_instance_inactive_keeps_the_legacy_unit() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let bin = "/usr/local/bin/phantombot";
        let overrides = all_overrides(home);
        write_all_units(home, bin, &overrides);
        std::fs::write(legacy_heartbeat_timer_path_in(home), "old\n").unwrap();
        let mut sys = FakeSystemctl::new()
            .with(
                &["--user", "is-enabled", HEARTBEAT_TIMER_NAME],
                FakeSystemctl::ok("enabled\n"),
            )
            .with(
                &["--user", "is-active", HEARTBEAT_TIMER_NAME],
                FakeSystemctl::ok("active\n"),
            )
            .with(
                &["--user", "is-enabled", TICK_TIMER_NAME],
                FakeSystemctl::ok("enabled\n"),
            )
            .with(
                &["--user", "is-active", TICK_TIMER_NAME],
                FakeSystemctl::ok("active\n"),
            )
            .with(
                &["--user", "is-enabled", "phantombot-heartbeat@omar.timer"],
                FakeSystemctl::ok("enabled\n"),
            )
            .with(
                &["--user", "is-active", "phantombot-heartbeat@omar.timer"],
                FakeSystemctl::ok("active\n"),
            )
            .with(
                &["--user", "is-active", "phantombot-heartbeat@omar.timer"],
                FakeSystemctl::ok("inactive\n"),
            )
            .with(
                &[
                    "--user",
                    "list-unit-files",
                    "--no-legend",
                    "--no-pager",
                    "phantombot-heartbeat@*.timer",
                ],
                FakeSystemctl::ok(""),
            );
        let r = ensure_systemd_units_current(
            &mut sys,
            &EnsureUnitsCurrentOptions {
                overrides,
                bin_path: bin.into(),
                personas: Some(vec!["omar".into()]),
                legacy_heartbeat_service_path: Some(legacy_heartbeat_service_path_in(home)),
                legacy_heartbeat_timer_path: Some(legacy_heartbeat_timer_path_in(home)),
                force_rearm_timers: vec!["phantombot-heartbeat@omar.timer".into()],
            },
        )
        .unwrap();
        assert!(r.removed_retired.is_empty());
        assert!(legacy_heartbeat_timer_path_in(home).exists());
        assert!(!r
            .repaired_timers
            .contains(&"phantombot-heartbeat@omar.timer".to_string()));
    }

    #[test]
    fn drift_names_only_differing_existing_units() {
        let targets = phantombot_unit_targets("/bin/phantombot", &Default::default());
        let none = drifted_unit_names(&targets, &|_p| None);
        assert!(none.is_empty());
        let names = drifted_unit_names(&targets, &|p| {
            if p.ends_with("phantombot-tick.timer") {
                Some("old".into())
            } else {
                Some(
                    targets
                        .iter()
                        .find(|t| t.path == p)
                        .unwrap()
                        .content
                        .clone(),
                )
            }
        });
        assert_eq!(names, vec!["phantombot-tick.timer".to_string()]);
    }

    #[test]
    fn ensure_user_systemd_env_paths() {
        let mut env: BTreeMap<String, String> =
            BTreeMap::from([("XDG_RUNTIME_DIR".into(), "/run/user/1000".into())]);
        let exists = |_p: &str| false;
        let mut opts = EnsureUserSystemdEnvOptions {
            uid: Some(1000),
            runtime_dir: None,
            exists: &exists,
            env: &mut env,
        };
        let r = ensure_user_systemd_env(&mut opts);
        assert!(r.ready && !r.auto_set);
        assert_eq!(r.runtime_dir.as_deref(), Some("/run/user/1000"));

        let mut env: BTreeMap<String, String> = BTreeMap::new();
        let exists = |p: &str| p == "/run/user/1000";
        let mut opts = EnsureUserSystemdEnvOptions {
            uid: Some(1000),
            runtime_dir: None,
            exists: &exists,
            env: &mut env,
        };
        let r = ensure_user_systemd_env(&mut opts);
        assert!(r.ready && r.auto_set);
        assert_eq!(
            env.get("XDG_RUNTIME_DIR").map(String::as_str),
            Some("/run/user/1000")
        );
        assert_eq!(
            env.get("DBUS_SESSION_BUS_ADDRESS").map(String::as_str),
            Some("unix:path=/run/user/1000/bus")
        );

        let mut env: BTreeMap<String, String> =
            BTreeMap::from([("DBUS_SESSION_BUS_ADDRESS".into(), "unix:path=/other".into())]);
        let exists = |_p: &str| true;
        let mut opts = EnsureUserSystemdEnvOptions {
            uid: Some(1000),
            runtime_dir: None,
            exists: &exists,
            env: &mut env,
        };
        ensure_user_systemd_env(&mut opts);
        assert_eq!(
            env.get("DBUS_SESSION_BUS_ADDRESS").map(String::as_str),
            Some("unix:path=/other")
        );

        let mut env: BTreeMap<String, String> = BTreeMap::from([("USER".into(), "omar".into())]);
        let exists = |_p: &str| false;
        let mut opts = EnsureUserSystemdEnvOptions {
            uid: Some(1000),
            runtime_dir: None,
            exists: &exists,
            env: &mut env,
        };
        let r = ensure_user_systemd_env(&mut opts);
        assert!(!r.ready);
        assert!(r
            .reason
            .unwrap()
            .contains("sudo loginctl enable-linger omar"));
    }

    #[test]
    fn build_env_overlays_xdg_and_dbus_without_clobbering() {
        let sys_env = UserSystemdEnv {
            ready: true,
            auto_set: true,
            runtime_dir: Some("/run/user/1".into()),
            reason: None,
        };
        let ambient: BTreeMap<String, String> = BTreeMap::from([("HOME".into(), "/h".into())]);
        let env = build_systemctl_env(&sys_env, &ambient);
        assert_eq!(env.get("XDG_RUNTIME_DIR").unwrap(), "/run/user/1");
        assert_eq!(
            env.get("DBUS_SESSION_BUS_ADDRESS").unwrap(),
            "unix:path=/run/user/1/bus"
        );
        assert_eq!(env.get("HOME").unwrap(), "/h");

        let ambient = BTreeMap::from([(
            "DBUS_SESSION_BUS_ADDRESS".to_string(),
            "unix:path=/keep".to_string(),
        )]);
        let env = build_systemctl_env(&sys_env, &ambient);
        assert_eq!(
            env.get("DBUS_SESSION_BUS_ADDRESS").unwrap(),
            "unix:path=/keep"
        );
    }

    #[test]
    fn user_bus_available_probes_both_candidates() {
        let tmp = tempfile::tempdir().unwrap();
        let xdg = tmp.path().join("xdg");
        let fallback = tmp.path().join("run");
        std::fs::create_dir_all(fallback.join("systemd")).unwrap();
        std::fs::write(fallback.join("systemd").join("private"), "x").unwrap();
        assert!(user_bus_available(
            true,
            Some(&xdg.to_string_lossy()),
            Some(1000),
            Some(&fallback)
        ));
        assert!(!user_bus_available(
            false,
            Some(&xdg.to_string_lossy()),
            Some(1000),
            Some(&fallback)
        ));
        assert!(!user_bus_available(
            true,
            Some(&xdg.to_string_lossy()),
            Some(1000),
            Some(&tmp.path().join("nope"))
        ));
    }

    #[test]
    fn ensure_unit_current_noops_on_identical_and_backs_up_otherwise() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("phantombot.service");
        std::fs::create_dir_all(tmp.path()).unwrap();
        std::fs::write(&path, "old body").unwrap();
        let mut sys = FakeSystemctl::new();
        let r = ensure_unit_current(&path, "/bin/phantombot", &mut sys).unwrap();
        assert!(r.rerendered);
        assert_eq!(
            r.backup_path
                .as_ref()
                .map(|p| std::fs::read_to_string(p).unwrap()),
            Some("old body".to_string())
        );
        assert_eq!(sys.calls, vec![vec!["--user", "daemon-reload"]]);
        let mut sys2 = FakeSystemctl::new();
        let r2 = ensure_unit_current(&path, "/bin/phantombot", &mut sys2).unwrap();
        assert!(!r2.rerendered);
        assert!(sys2.calls.is_empty());
    }

    #[test]
    fn uninstall_stops_disables_and_deletes() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        std::fs::create_dir_all(user_unit_dir(home)).unwrap();
        let unit_path = default_unit_path_in(home);
        std::fs::write(&unit_path, "body").unwrap();
        std::fs::write(heartbeat_timer_path_in(home), "body").unwrap();
        let mut sys = FakeSystemctl::new().with(
            &[
                "--user",
                "list-unit-files",
                "--no-legend",
                "--no-pager",
                "phantombot-heartbeat@*.timer",
            ],
            FakeSystemctl::ok("phantombot-heartbeat@kai.timer enabled\n"),
        );
        let mut out_buf = String::new();
        let mut err_buf = String::new();
        let mut out = |s: &str| out_buf.push_str(s);
        let mut err = |s: &str| err_buf.push_str(s);
        let removed = uninstall_phantombot_unit(
            &mut sys,
            &UninstallOptions {
                unit_path: unit_path.clone(),
                home: home.to_path_buf(),
            },
            &mut out,
            &mut err,
        )
        .unwrap();
        assert!(removed);
        assert!(!unit_path.exists());
        assert!(!heartbeat_timer_path_in(home).exists());
        assert!(out_buf.contains(&format!("removed {}\n", unit_path.display())));
        assert!(sys.calls.contains(&vec![
            "--user".into(),
            "stop".into(),
            "phantombot-heartbeat@kai.timer".into()
        ]));
        assert_eq!(err_buf, "");
    }

    #[derive(Clone)]
    struct SharedRunner {
        calls: std::rc::Rc<std::cell::RefCell<Vec<Vec<String>>>>,
        reply: std::rc::Rc<std::cell::RefCell<SystemctlResult>>,
    }

    impl SharedRunner {
        fn new(reply: SystemctlResult) -> Self {
            SharedRunner {
                calls: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
                reply: std::rc::Rc::new(std::cell::RefCell::new(reply)),
            }
        }
        fn set_reply(&self, reply: SystemctlResult) {
            *self.reply.borrow_mut() = reply;
        }
        fn calls(&self) -> Vec<Vec<String>> {
            self.calls.borrow().clone()
        }
    }

    impl SystemctlRunner for SharedRunner {
        fn run(&mut self, args: &[&str]) -> SystemctlResult {
            self.calls
                .borrow_mut()
                .push(args.iter().map(|s| s.to_string()).collect());
            self.reply.borrow().clone()
        }
    }

    fn ready_env() -> UserSystemdEnv {
        UserSystemdEnv {
            ready: true,
            auto_set: false,
            runtime_dir: Some("/run/user/1000".to_string()),
            reason: None,
        }
    }

    fn control_over(sys_env: UserSystemdEnv, runner: SharedRunner) -> DefaultSystemdServiceControl {
        DefaultSystemdServiceControl::with_probe(Box::new(move || {
            (
                sys_env.clone(),
                Box::new(runner.clone()) as Box<dyn SystemctlRunner>,
            )
        }))
    }

    #[test]
    fn control_reports_inactive_when_the_bus_is_unreachable() {
        let runner = SharedRunner::new(FakeSystemctl::ok("active\n"));
        let reason = "/run/user/1000 does not exist".to_string();
        let mut svc = control_over(
            UserSystemdEnv {
                ready: false,
                auto_set: false,
                runtime_dir: None,
                reason: Some(reason.clone()),
            },
            runner.clone(),
        );
        assert!(!svc.is_active());
        for r in [svc.start(), svc.stop(), svc.restart()] {
            assert!(!r.ok);
            assert_eq!(r.stderr.as_deref(), Some(reason.as_str()));
        }
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn control_maps_the_lifecycle_verbs_onto_systemctl() {
        let runner = SharedRunner::new(FakeSystemctl::ok(" active \n"));
        let mut svc = control_over(ready_env(), runner.clone());
        assert!(svc.is_active());
        runner.set_reply(FakeSystemctl::ok("inactive\n"));
        assert!(!svc.is_active());

        runner.set_reply(FakeSystemctl::ok(""));
        assert!(svc.start().ok);
        assert!(svc.stop().ok);

        runner.set_reply(FakeSystemctl::fail(5, "  boom  \n"));
        let r = svc.start();
        assert!(!r.ok);
        assert_eq!(r.stderr.as_deref(), Some("boom"));

        runner.set_reply(FakeSystemctl::fail(3, ""));
        let r = svc.stop();
        assert!(!r.ok);
        assert_eq!(r.stderr.as_deref(), Some("exit 3"));

        let calls = runner.calls();
        assert_eq!(calls[0], vec!["--user", "is-active", PHANTOMBOT_UNIT_NAME]);
        assert_eq!(calls[1], vec!["--user", "is-active", PHANTOMBOT_UNIT_NAME]);
        assert_eq!(calls[2], vec!["--user", "start", PHANTOMBOT_UNIT_NAME]);
        assert_eq!(calls[3], vec!["--user", "stop", PHANTOMBOT_UNIT_NAME]);
        assert_eq!(calls[4], vec!["--user", "start", PHANTOMBOT_UNIT_NAME]);
        assert_eq!(calls[5], vec!["--user", "stop", PHANTOMBOT_UNIT_NAME]);
    }

    #[test]
    fn control_restart_treats_self_restart_teardown_as_success() {
        let mut tear = FakeSystemctl::ok("");
        tear.exit_code = 143;
        let runner = SharedRunner::new(tear);
        let mut svc = control_over(ready_env(), runner.clone());
        assert!(svc.restart().ok);
        assert_eq!(
            runner.calls()[0],
            SELF_RESTART_ARGS
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
        );

        runner.set_reply(FakeSystemctl::fail(1, "nope\n"));
        let r = svc.restart();
        assert!(!r.ok);
        assert_eq!(r.stderr.as_deref(), Some("nope"));
    }

    #[test]
    fn control_rerender_is_a_noop_in_a_dev_build() {
        let runner = SharedRunner::new(FakeSystemctl::ok(""));
        let mut svc = control_over(ready_env(), runner.clone());
        let r = svc.rerender_unit_if_stale();
        assert!(!r.rerendered);
        assert!(r.backup_path.is_none());
        assert!(runner.calls().is_empty());
    }
}
