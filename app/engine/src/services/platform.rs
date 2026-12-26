//! Host platform helpers from `src/lib/platform.ts` (R7): sandbox detection
//! and the write-suppressed service control, the no-op control for unsupported
//! hosts, the in-process self-restart, and the log command / spec / location
//! helpers the CLI and TUI ask for.
//!
//! The service-manager hint commands (`startCommand` & co.) live in
//! [`super::lifecycle`]; this module carries the rest of the platform router.

use std::path::PathBuf;

use serde_json::json;

use super::launchd::{
    heartbeat_plist_label_for, launchd_log_paths, launchd_logs_dir, DefaultLaunchdServiceControl,
    LaunchdServiceControl,
};
use super::lifecycle::{Platform, RerenderResult, ServiceControl, ServiceControlResult};
use super::systemd::{heartbeat_instance_timer, DefaultSystemdServiceControl};
use super::task_scheduler::{
    task_log_paths, task_logs_dir, task_names, DefaultTaskSchedulerServiceControl, TaskLabel,
    TaskSchedulerServiceControl,
};

/// `isSandbox(env)`: truthy iff `PHANTOMBOT_SANDBOX` is set to something other
/// than `""` / `"0"`. The raw value is JS `String.prototype.trim`-ed first.
pub fn is_sandbox(raw: Option<&str>) -> bool {
    let trimmed = crate::js::trim(raw.unwrap_or(""));
    !trimmed.is_empty() && trimmed != "0"
}

fn suppressed(op: &str) -> ServiceControlResult {
    crate::log::warn(
        "platform: service change suppressed",
        &[("reason", json!("PHANTOMBOT_SANDBOX")), ("op", json!(op))],
    );
    ServiceControlResult {
        ok: true,
        stderr: Some(format!(
            "sandbox: service change suppressed (PHANTOMBOT_SANDBOX, {op})"
        )),
    }
}

/// Read-through, write-suppressed `ServiceControl` for a development checkout.
///
/// Queries still tell the truth (`is_active` delegates), while every mutation
/// becomes a no-op that reports success and logs a warning, so dogfooding a
/// branch never bounces the host's live `phantombot.service`.
pub struct SandboxServiceControl<C: ServiceControl> {
    inner: C,
}

impl<C: ServiceControl> SandboxServiceControl<C> {
    pub fn new(inner: C) -> Self {
        SandboxServiceControl { inner }
    }
}

impl<C: ServiceControl> ServiceControl for SandboxServiceControl<C> {
    fn is_active(&mut self) -> bool {
        self.inner.is_active()
    }

    fn start(&mut self) -> ServiceControlResult {
        suppressed("start")
    }

    fn stop(&mut self) -> ServiceControlResult {
        suppressed("stop")
    }

    fn restart(&mut self) -> ServiceControlResult {
        suppressed("restart")
    }

    /// Logged at info, not warn: `{rerendered:false}` is honest, and is what
    /// the real POSIX backend answers in the sandbox's own headline case.
    fn rerender_unit_if_stale(&mut self) -> RerenderResult {
        crate::log::info(
            "platform: unit re-render skipped",
            &[
                ("reason", json!("PHANTOMBOT_SANDBOX")),
                ("op", json!("rerenderUnitIfStale")),
            ],
        );
        RerenderResult::default()
    }
}

/// `noopServiceControl()`: the service is never active and refuses to start,
/// stop or restart, naming the host platform in the message.
pub struct NoopServiceControl {
    platform_name: String,
}

impl NoopServiceControl {
    pub fn new(platform_name: &str) -> Self {
        NoopServiceControl {
            platform_name: platform_name.to_string(),
        }
    }

    fn unsupported(&self) -> ServiceControlResult {
        ServiceControlResult {
            ok: false,
            stderr: Some(format!(
                "phantombot has no service-manager backend on {}",
                self.platform_name
            )),
        }
    }
}

impl ServiceControl for NoopServiceControl {
    fn is_active(&mut self) -> bool {
        false
    }

    fn start(&mut self) -> ServiceControlResult {
        self.unsupported()
    }

    fn stop(&mut self) -> ServiceControlResult {
        self.unsupported()
    }

    fn restart(&mut self) -> ServiceControlResult {
        self.unsupported()
    }

    fn rerender_unit_if_stale(&mut self) -> RerenderResult {
        RerenderResult::default()
    }
}

/// Adapts a [`LaunchdServiceControl`] (macOS) to the lifecycle
/// [`ServiceControl`] the router hands out.
pub struct LaunchdServiceControlAdapter<C: LaunchdServiceControl> {
    inner: C,
}

impl<C: LaunchdServiceControl> LaunchdServiceControlAdapter<C> {
    pub fn new(inner: C) -> Self {
        LaunchdServiceControlAdapter { inner }
    }
}

impl<C: LaunchdServiceControl> ServiceControl for LaunchdServiceControlAdapter<C> {
    fn is_active(&mut self) -> bool {
        self.inner.is_active()
    }
    fn start(&mut self) -> ServiceControlResult {
        let r = self.inner.start();
        ServiceControlResult {
            ok: r.ok,
            stderr: r.stderr,
        }
    }
    fn stop(&mut self) -> ServiceControlResult {
        let r = self.inner.stop();
        ServiceControlResult {
            ok: r.ok,
            stderr: r.stderr,
        }
    }
    fn restart(&mut self) -> ServiceControlResult {
        let r = self.inner.restart();
        ServiceControlResult {
            ok: r.ok,
            stderr: r.stderr,
        }
    }
    fn rerender_unit_if_stale(&mut self) -> RerenderResult {
        let r = self.inner.rerender_unit_if_stale();
        RerenderResult {
            rerendered: r.rerendered,
            backup_path: r.backup_path.map(|p| p.to_string_lossy().into_owned()),
        }
    }
}

/// Adapts a [`TaskSchedulerServiceControl`] (Windows) to the lifecycle
/// [`ServiceControl`] the router hands out.
pub struct TaskSchedulerServiceControlAdapter<C: TaskSchedulerServiceControl> {
    inner: C,
}

impl<C: TaskSchedulerServiceControl> TaskSchedulerServiceControlAdapter<C> {
    pub fn new(inner: C) -> Self {
        TaskSchedulerServiceControlAdapter { inner }
    }
}

impl<C: TaskSchedulerServiceControl> ServiceControl for TaskSchedulerServiceControlAdapter<C> {
    fn is_active(&mut self) -> bool {
        self.inner.is_active()
    }
    fn start(&mut self) -> ServiceControlResult {
        let r = self.inner.start();
        ServiceControlResult {
            ok: r.ok,
            stderr: r.stderr,
        }
    }
    fn stop(&mut self) -> ServiceControlResult {
        let r = self.inner.stop();
        ServiceControlResult {
            ok: r.ok,
            stderr: r.stderr,
        }
    }
    fn restart(&mut self) -> ServiceControlResult {
        let r = self.inner.restart();
        ServiceControlResult {
            ok: r.ok,
            stderr: r.stderr,
        }
    }
    fn rerender_unit_if_stale(&mut self) -> RerenderResult {
        let r = self.inner.rerender_unit_if_stale();
        RerenderResult {
            rerendered: r.rerendered,
            backup_path: r.backup_path.map(|p| p.to_string_lossy().into_owned()),
        }
    }
}

/// `process.platform` for the host, in Node's naming (`win32`, `darwin`).
fn node_platform_name() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

/// `defaultServiceControl(env = process.env)`: the ServiceControl wired to the
/// host's backend, wrapped in the sandbox's write-suppression when
/// `PHANTOMBOT_SANDBOX` is set.
pub fn default_service_control() -> Box<dyn ServiceControl> {
    default_service_control_for(
        Platform::current(),
        std::env::var("PHANTOMBOT_SANDBOX").ok().as_deref(),
    )
}

/// [`default_service_control`] over an explicit platform and sandbox value so
/// the routing is testable on any host.
pub fn default_service_control_for(
    platform: Platform,
    sandbox_env: Option<&str>,
) -> Box<dyn ServiceControl> {
    let backend: Box<dyn ServiceControl> = match platform {
        Platform::Linux => Box::new(DefaultSystemdServiceControl::new()),
        Platform::Darwin => Box::new(LaunchdServiceControlAdapter::new(
            DefaultLaunchdServiceControl::new(),
        )),
        Platform::Windows => Box::new(TaskSchedulerServiceControlAdapter::new(
            DefaultTaskSchedulerServiceControl::production(),
        )),
        Platform::Unsupported => Box::new(NoopServiceControl::new(node_platform_name())),
    };
    if is_sandbox(sandbox_env) {
        Box::new(SandboxServiceControl::new(backend))
    } else {
        backend
    }
}

/// Seams for [`self_restart`]. `trigger_shutdown` is the run-loop graceful
/// shutdown trigger and is always invoked on the Windows path (like the TS
/// default of emitting `SIGTERM`); `proc_platform` and `schedule_relaunch`
/// have real production defaults when `None`.
pub struct SelfRestartSeams<'a> {
    /// Fake the host OS (process.platform). `win32` | `linux` | `darwin`.
    pub proc_platform: Option<&'a str>,
    /// Windows graceful-exit trigger; production hands over the run-loop
    /// shutdown path.
    pub trigger_shutdown: &'a mut dyn FnMut(),
    /// Windows deferred-relaunch scheduler; production detaches a watcher that
    /// waits for this process to exit and starts the swapped binary.
    pub schedule_relaunch: Option<&'a mut dyn FnMut(u32) -> ServiceControlResult>,
    /// This process's pid (production: `std::process::id()`).
    pub self_pid: u32,
}

/// Restart THE CURRENT phantombot process so it comes back running the
/// freshly-swapped binary (the in-process `/update` + `/restart` path).
///
/// POSIX delegates to the supervisor's restart verb. Windows schedules a
/// detached deferred relaunch FIRST, then exits cleanly, falling back to the
/// keep-alive trigger if the watcher could not be spawned.
pub fn self_restart(
    control: &mut dyn ServiceControl,
    seams: SelfRestartSeams<'_>,
) -> ServiceControlResult {
    let platform = seams
        .proc_platform
        .map(Platform::from_name)
        .unwrap_or_else(Platform::current);
    if platform != Platform::Windows {
        return control.restart();
    }
    let pid = seams.self_pid;
    let relaunch = match seams.schedule_relaunch {
        Some(schedule) => schedule(pid),
        None => {
            let r = super::task_scheduler::schedule_windows_relaunch(
                super::task_scheduler::ScheduleWindowsRelaunchOpts {
                    self_pid: Some(pid),
                    grace_seconds: None,
                    bin_path: None,
                    persona: None,
                    spawn_impl: None,
                },
            );
            ServiceControlResult {
                ok: r.ok,
                stderr: r.stderr,
            }
        }
    };
    (seams.trigger_shutdown)();
    if relaunch.ok {
        ServiceControlResult {
            ok: true,
            stderr: None,
        }
    } else {
        let stderr = relaunch.stderr.as_deref().unwrap_or("unknown");
        ServiceControlResult {
            ok: false,
            stderr: Some(format!(
                "deferred relaunch scheduling failed ({stderr}); falling back to the keep-alive trigger"
            )),
        }
    }
}

/// Copy-pasteable command string for "show me this persona's heartbeat job".
pub fn heartbeat_status_command(persona: &str, platform: Option<Platform>) -> String {
    match platform.unwrap_or_else(Platform::current) {
        Platform::Darwin => format!(
            "launchctl print gui/$(id -u)/{}",
            heartbeat_plist_label_for(persona)
        ),
        Platform::Windows => format!(
            "schtasks /Query /TN \"{}\" /V /FO LIST",
            task_names(persona).heartbeat
        ),
        _ => format!(
            "systemctl --user status {}",
            heartbeat_instance_timer(persona)
        ),
    }
}

fn quote_ps_single(path: &str) -> String {
    format!("'{}'", path.replace('\'', "''"))
}

/// Copy-pasteable command string for "tail the logs".
pub fn logs_command(platform: Option<Platform>) -> String {
    match platform.unwrap_or_else(Platform::current) {
        Platform::Darwin => {
            "tail -f ~/Library/Logs/phantombot/dev.phantombot.phantombot.{out,err}.log".to_string()
        }
        Platform::Windows => {
            let (out, err) = task_log_paths(TaskLabel::Phantombot);
            format!(
                "powershell -Command \"Get-Content -Wait -Tail 50 \\\"{out}\\\",\\\"{err}\\\"\""
            )
        }
        _ => "journalctl --user -u phantombot -f".to_string(),
    }
}

/// Directory of file-based service logs phantombot must keep bounded, or
/// `None` when the platform's service manager already does it (Linux →
/// journald).
pub fn service_log_dir(platform: Option<Platform>) -> Option<PathBuf> {
    match platform.unwrap_or_else(Platform::current) {
        Platform::Darwin => Some(launchd_logs_dir()),
        Platform::Windows => Some(task_logs_dir()),
        _ => None,
    }
}

/// Argv for a child process that tails phantombot's service logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogsSpec {
    pub cmd: String,
    pub args: Vec<String>,
}

/// Options for [`logs_spec`].
#[derive(Debug, Clone, Copy, Default)]
pub struct LogsSpecOpts {
    pub follow: Option<bool>,
    pub lines: Option<usize>,
}

/// Argv for a child process that tails phantombot's service logs, resolved for
/// the host platform. `None` on unsupported platforms.
pub fn logs_spec(platform: Option<Platform>, opts: LogsSpecOpts) -> Option<LogsSpec> {
    let follow = opts.follow.unwrap_or(true);
    let lines = opts.lines.unwrap_or(50);
    match platform.unwrap_or_else(Platform::current) {
        Platform::Linux => {
            let mut args = vec![
                "--user".to_string(),
                "-u".to_string(),
                "phantombot".to_string(),
                "-n".to_string(),
                lines.to_string(),
            ];
            if follow {
                args.push("-f".to_string());
            }
            Some(LogsSpec {
                cmd: "journalctl".to_string(),
                args,
            })
        }
        Platform::Darwin => {
            let (out, err) = launchd_log_paths();
            let mut args: Vec<String> = Vec::new();
            if follow {
                args.push("-f".to_string());
            }
            args.push("-n".to_string());
            args.push(lines.to_string());
            args.push(out);
            args.push(err);
            Some(LogsSpec {
                cmd: "tail".to_string(),
                args,
            })
        }
        Platform::Windows => {
            let (out, err) = task_log_paths(TaskLabel::Phantombot);
            let quoted = format!("{},{}", quote_ps_single(&out), quote_ps_single(&err));
            let head = format!(
                "$all=@({quoted}); \
$p=@($all | Where-Object {{ Test-Path -LiteralPath $_ }}); \
if ($p.Count -eq 0) {{ \
Write-Host \"no phantombot logs yet at $($all -join ', ')\"; exit 0 }}; \
foreach ($f in $p) {{ Get-Content -LiteralPath $f -Tail {lines} }}"
            );
            let tail = if follow {
                "; $j=@(foreach ($f in $p) { Start-Job -ArgumentList $f -ScriptBlock \
{ param($f) Get-Content -LiteralPath $f -Wait -Tail 0 } }); \
try { while ($true) { $j | Receive-Job; Start-Sleep -Milliseconds 500 } } \
finally { $j | Stop-Job; $j | Remove-Job -Force }"
            } else {
                ""
            };
            Some(LogsSpec {
                cmd: "powershell".to_string(),
                args: vec![
                    "-NoProfile".to_string(),
                    "-NoLogo".to_string(),
                    "-NonInteractive".to_string(),
                    "-Command".to_string(),
                    format!("{head}{tail}"),
                ],
            })
        }
        Platform::Unsupported => None,
    }
}

/// Where the service logs physically live, for display (#478).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogsLocation {
    /// "journal" where the stream has no file at all (systemd), else "file".
    pub journal: bool,
    /// Human label: a unit description, or the directory the files sit in.
    pub label: String,
    /// Concrete file paths, empty for a journal.
    pub paths: Vec<String>,
    /// Copy-pasteable command that shows the full stream.
    pub command: String,
}

/// `logsLocation(over)`. `command` stays `logsCommand()` on the HOST platform
/// (the TS helper takes no override), mirroring the original.
pub fn logs_location(platform: Option<Platform>) -> LogsLocation {
    match platform.unwrap_or_else(Platform::current) {
        Platform::Darwin => {
            let (out, err) = launchd_log_paths();
            LogsLocation {
                journal: false,
                label: launchd_logs_dir().display().to_string(),
                paths: vec![out, err],
                command: logs_command(None),
            }
        }
        Platform::Windows => {
            let (out, err) = task_log_paths(TaskLabel::Phantombot);
            LogsLocation {
                journal: false,
                label: task_logs_dir().display().to_string(),
                paths: vec![out, err],
                command: logs_command(None),
            }
        }
        _ => LogsLocation {
            journal: true,
            label: "journald · systemd --user unit phantombot".to_string(),
            paths: Vec::new(),
            command: "journalctl --user -u phantombot -f".to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeSvc {
        active: bool,
        calls: Vec<&'static str>,
        restart: ServiceControlResult,
    }

    impl FakeSvc {
        fn new() -> Self {
            FakeSvc {
                active: true,
                calls: Vec::new(),
                restart: ServiceControlResult {
                    ok: true,
                    stderr: None,
                },
            }
        }
    }

    impl ServiceControl for FakeSvc {
        fn is_active(&mut self) -> bool {
            self.active
        }
        fn start(&mut self) -> ServiceControlResult {
            self.calls.push("start");
            ServiceControlResult {
                ok: true,
                stderr: None,
            }
        }
        fn stop(&mut self) -> ServiceControlResult {
            self.calls.push("stop");
            ServiceControlResult {
                ok: true,
                stderr: None,
            }
        }
        fn restart(&mut self) -> ServiceControlResult {
            self.calls.push("restart");
            self.restart.clone()
        }
        fn rerender_unit_if_stale(&mut self) -> RerenderResult {
            RerenderResult {
                rerendered: true,
                backup_path: None,
            }
        }
    }

    #[test]
    fn is_sandbox_reads_the_env_var_like_js() {
        assert!(!is_sandbox(None));
        assert!(!is_sandbox(Some("")));
        assert!(!is_sandbox(Some("   ")));
        assert!(!is_sandbox(Some("0")));
        assert!(!is_sandbox(Some(" 0 ")));
        assert!(is_sandbox(Some("1")));
        assert!(is_sandbox(Some("yes")));
        // JS trim strips a BOM; Rust str::trim does not.
        assert!(!is_sandbox(Some("\u{FEFF}")));
    }

    #[test]
    fn sandbox_control_suppresses_mutations_and_delegates_queries() {
        let mut svc = SandboxServiceControl::new(FakeSvc::new());
        assert!(svc.is_active());
        for (op, r) in [
            ("start", svc.start()),
            ("stop", svc.stop()),
            ("restart", svc.restart()),
        ] {
            assert!(r.ok);
            assert_eq!(
                r.stderr.as_deref(),
                Some(
                    format!("sandbox: service change suppressed (PHANTOMBOT_SANDBOX, {op})")
                        .as_str()
                )
            );
        }
        assert!(!svc.rerender_unit_if_stale().rerendered);
    }

    #[test]
    fn sandbox_control_reports_the_real_service_state() {
        let mut inner = FakeSvc::new();
        inner.active = false;
        let mut svc = SandboxServiceControl::new(inner);
        assert!(!svc.is_active());
    }

    #[test]
    fn noop_control_names_the_platform() {
        let mut svc = NoopServiceControl::new("freebsd");
        assert!(!svc.is_active());
        assert_eq!(
            svc.start().stderr.as_deref(),
            Some("phantombot has no service-manager backend on freebsd")
        );
        assert!(!svc.stop().ok);
        assert!(!svc.restart().ok);
        assert!(!svc.rerender_unit_if_stale().rerendered);
    }

    #[test]
    fn self_restart_posix_delegates_to_restart() {
        let mut svc = FakeSvc::new();
        let r = self_restart(
            &mut svc,
            SelfRestartSeams {
                proc_platform: Some("linux"),
                trigger_shutdown: &mut || {},
                schedule_relaunch: None,
                self_pid: 42,
            },
        );
        assert!(r.ok);
        assert_eq!(svc.calls, vec!["restart"]);
    }

    #[test]
    fn self_restart_windows_schedules_then_triggers_shutdown() {
        let mut svc = FakeSvc::new();
        let order = std::cell::RefCell::new(Vec::<String>::new());
        let piston = std::cell::Cell::new(0u32);
        let mut trigger = || order.borrow_mut().push("trigger".to_string());
        let mut schedule = |pid: u32| {
            piston.set(pid);
            order.borrow_mut().push("schedule".to_string());
            ServiceControlResult {
                ok: true,
                stderr: None,
            }
        };
        let r = self_restart(
            &mut svc,
            SelfRestartSeams {
                proc_platform: Some("win32"),
                trigger_shutdown: &mut trigger,
                schedule_relaunch: Some(&mut schedule),
                self_pid: 4242,
            },
        );
        assert!(r.ok);
        assert_eq!(
            *order.borrow(),
            vec!["schedule".to_string(), "trigger".to_string()]
        );
        assert_eq!(piston.get(), 4242);
        assert!(svc.calls.is_empty());
    }

    #[test]
    fn self_restart_windows_surfaces_a_relaunch_failure_and_still_exits() {
        let mut svc = FakeSvc::new();
        let mut fired = false;
        let mut trigger = || fired = true;
        let mut schedule = |_pid: u32| ServiceControlResult {
            ok: false,
            stderr: Some("spawn failed".to_string()),
        };
        let r = self_restart(
            &mut svc,
            SelfRestartSeams {
                proc_platform: Some("win32"),
                trigger_shutdown: &mut trigger,
                schedule_relaunch: Some(&mut schedule),
                self_pid: 7,
            },
        );
        assert!(fired);
        assert!(!r.ok);
        assert_eq!(
            r.stderr.as_deref(),
            Some(
                "deferred relaunch scheduling failed (spawn failed); falling back to the keep-alive trigger"
            )
        );
    }

    #[test]
    fn heartbeat_status_command_per_platform() {
        assert_eq!(
            heartbeat_status_command("lena", Some(Platform::Linux)),
            "systemctl --user status phantombot-heartbeat@lena.timer"
        );
        assert_eq!(
            heartbeat_status_command("lena", Some(Platform::Darwin)),
            "launchctl print gui/$(id -u)/dev.phantombot.heartbeat.lena"
        );
        assert_eq!(
            heartbeat_status_command("lena", Some(Platform::Windows)),
            "schtasks /Query /TN \"\\Phantombot\\heartbeat-lena\" /V /FO LIST"
        );
    }

    #[test]
    fn logs_command_per_platform() {
        assert_eq!(
            logs_command(Some(Platform::Linux)),
            "journalctl --user -u phantombot -f"
        );
        assert_eq!(
            logs_command(Some(Platform::Darwin)),
            "tail -f ~/Library/Logs/phantombot/dev.phantombot.phantombot.{out,err}.log"
        );
        let win = logs_command(Some(Platform::Windows));
        assert!(win.starts_with("powershell -Command \"Get-Content -Wait -Tail 50 \\\""));
        assert!(win.contains(".out.log\\\",\\\""));
        assert!(win.ends_with(".err.log\\\"\""));
    }

    #[test]
    fn logs_spec_linux_defaults_to_follow_50() {
        let spec = logs_spec(Some(Platform::Linux), LogsSpecOpts::default()).unwrap();
        assert_eq!(spec.cmd, "journalctl");
        assert_eq!(
            spec.args,
            vec!["--user", "-u", "phantombot", "-n", "50", "-f"]
        );
    }

    #[test]
    fn logs_spec_linux_without_follow_drops_the_flag() {
        let spec = logs_spec(
            Some(Platform::Linux),
            LogsSpecOpts {
                follow: Some(false),
                lines: Some(10),
            },
        )
        .unwrap();
        assert_eq!(spec.args, vec!["--user", "-u", "phantombot", "-n", "10"]);
    }

    #[test]
    fn logs_spec_darwin_puts_flags_before_the_files() {
        let spec = logs_spec(Some(Platform::Darwin), LogsSpecOpts::default()).unwrap();
        assert_eq!(spec.cmd, "tail");
        assert_eq!(spec.args.len(), 5);
        assert_eq!(spec.args[0], "-f");
        assert_eq!(&spec.args[1..3], &["-n", "50"]);
        assert!(spec.args[3].ends_with("phantombot.out.log"));
        assert!(spec.args[4].ends_with("phantombot.err.log"));
    }

    #[test]
    fn logs_spec_windows_uses_noprofile_and_literalpath() {
        let spec = logs_spec(
            Some(Platform::Windows),
            LogsSpecOpts {
                follow: Some(false),
                lines: Some(50),
            },
        )
        .unwrap();
        assert_eq!(spec.cmd, "powershell");
        assert_eq!(
            &spec.args[..4],
            &["-NoProfile", "-NoLogo", "-NonInteractive", "-Command"]
        );
        let cmd = &spec.args[4];
        assert!(cmd.starts_with("$all=@("));
        assert!(cmd.contains("Test-Path -LiteralPath $_"));
        assert!(
            cmd.contains("exit 0 }; foreach ($f in $p) { Get-Content -LiteralPath $f -Tail 50 }")
        );
        assert!(!cmd.contains("Start-Job"));
    }

    #[test]
    fn logs_spec_windows_follow_adds_per_file_jobs() {
        let spec = logs_spec(Some(Platform::Windows), LogsSpecOpts::default()).unwrap();
        let cmd = &spec.args[4];
        assert!(cmd.contains("Start-Job -ArgumentList $f"));
        assert!(cmd.ends_with("finally { $j | Stop-Job; $j | Remove-Job -Force }"));
    }

    #[test]
    fn logs_spec_unsupported_is_none() {
        assert!(logs_spec(Some(Platform::Unsupported), LogsSpecOpts::default()).is_none());
    }

    #[test]
    fn logs_location_linux_is_the_journal() {
        let loc = logs_location(Some(Platform::Linux));
        assert!(loc.journal);
        assert_eq!(loc.label, "journald · systemd --user unit phantombot");
        assert!(loc.paths.is_empty());
        assert_eq!(loc.command, "journalctl --user -u phantombot -f");
    }

    #[test]
    fn logs_location_darwin_and_windows_list_two_files() {
        let mac = logs_location(Some(Platform::Darwin));
        assert!(!mac.journal);
        assert_eq!(mac.paths.len(), 2);
        assert!(mac.paths[0].ends_with("phantombot.out.log"));
        assert!(mac.label.ends_with("Library/Logs/phantombot"));

        let win = logs_location(Some(Platform::Windows));
        assert!(!win.journal);
        assert_eq!(win.paths.len(), 2);
        assert!(win.paths[0].ends_with("phantombot.out.log"));
    }

    #[test]
    fn default_service_control_unsupported_is_a_noop_naming_the_host() {
        let mut svc = default_service_control_for(Platform::Unsupported, None);
        assert!(!svc.is_active());
        let r = svc.start();
        assert!(!r.ok);
        assert_eq!(
            r.stderr.as_deref(),
            Some(
                format!(
                    "phantombot has no service-manager backend on {}",
                    node_platform_name()
                )
                .as_str()
            )
        );
        assert!(!svc.stop().ok);
        assert!(!svc.restart().ok);
        let rr = svc.rerender_unit_if_stale();
        assert!(!rr.rerendered);
        assert!(rr.backup_path.is_none());
    }

    #[test]
    fn default_service_control_wraps_in_the_sandbox_control_when_set() {
        let mut svc = default_service_control_for(Platform::Unsupported, Some("1"));
        assert!(!svc.is_active());
        let r = svc.start();
        assert!(r.ok);
        assert_eq!(
            r.stderr.as_deref(),
            Some("sandbox: service change suppressed (PHANTOMBOT_SANDBOX, start)")
        );
        let rr = svc.rerender_unit_if_stale();
        assert!(!rr.rerendered);
    }

    #[test]
    fn default_service_control_real_backends_construct_on_their_platform() {
        // Constructing a backend must not run the service manager until a verb
        // is called; these are the three wiring arms.
        for platform in [Platform::Linux, Platform::Darwin, Platform::Windows] {
            let mut svc = default_service_control_for(platform, Some("1"));
            // In the sandbox control every mutation is suppressed — safe on
            // any host, including hosts with a live phantombot.service.
            assert!(svc.start().ok);
            assert!(svc.stop().ok);
            assert!(svc.restart().ok);
        }
    }
}
