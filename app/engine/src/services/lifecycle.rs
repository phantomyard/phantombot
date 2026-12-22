//! `runLifecycleAction` (`src/lib/serviceLifecycle.ts`) and the copy-pasteable
//! service-manager hint commands from `src/lib/platform.ts` (R7).
//!
//! `phantombot start | stop | restart` are thin wrappers over
//! [`run_lifecycle_action`], which asks a [`ServiceControl`] for the verb and
//! prints a consistent, copy-pasteable result. It never throws: a backend
//! error becomes a reported failure plus a manual-command hint, so the CLI
//! stays scriptable.
//!
//! Keep this module OS-agnostic: the hint commands name the host's service
//! manager, while the actual backend wiring (: `defaultServiceControl`) lands
//! with its systemd counterparts.

use std::io::Write;

use super::task_scheduler::{current_persona_name, task_names};

/// `currentPlatform()` from `src/lib/platform.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Linux,
    Darwin,
    Windows,
    Unsupported,
}

impl Platform {
    /// `process.platform` -> the narrowed enum.
    pub fn from_name(platform: &str) -> Self {
        match platform {
            "linux" => Platform::Linux,
            "darwin" => Platform::Darwin,
            "win32" | "windows" => Platform::Windows,
            _ => Platform::Unsupported,
        }
    }

    pub fn current() -> Self {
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
}

/// `restartCommand` / `startCommand` / `stopCommand` / `statusCommand`
/// overrides: a fake platform and persona so the Windows shapes are testable
/// on any host.
#[derive(Debug, Clone, Copy, Default)]
pub struct HintOverrides<'a> {
    pub platform: Option<Platform>,
    pub persona: Option<&'a str>,
}

/// Past-tense success line + the copy-pasteable manual hint per action.
#[derive(Debug, Clone, Copy)]
pub struct ActionText {
    pub done: &'static str,
    pub hint: fn(Option<Platform>, Option<&str>) -> String,
}

/// `start` | `stop` | `restart`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleAction {
    Start,
    Stop,
    Restart,
}

impl LifecycleAction {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "start" => Some(LifecycleAction::Start),
            "stop" => Some(LifecycleAction::Stop),
            "restart" => Some(LifecycleAction::Restart),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            LifecycleAction::Start => "start",
            LifecycleAction::Stop => "stop",
            LifecycleAction::Restart => "restart",
        }
    }

    pub fn text(self) -> ActionText {
        match self {
            LifecycleAction::Start => ActionText {
                done: "started",
                hint: start_command,
            },
            LifecycleAction::Stop => ActionText {
                done: "stopped",
                hint: stop_command,
            },
            LifecycleAction::Restart => ActionText {
                done: "restarted",
                hint: restart_command,
            },
        }
    }
}

/// The `ServiceControl` result (`{ ok, stderr? }` in TS).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ServiceControlResult {
    pub ok: bool,
    pub stderr: Option<String>,
}

/// `rerenderUnitIfStale()` answer (`{ rerendered, backupPath? }` in TS).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RerenderResult {
    pub rerendered: bool,
    /// Path the stale unit's previous contents were saved to, when the
    /// rerender replaced one.
    pub backup_path: Option<String>,
}

/// The host-service-manager seam behind `defaultServiceControl()`. A fake
/// implementation is enough to drive [`run_lifecycle_action`] in tests.
pub trait ServiceControl {
    fn is_active(&mut self) -> bool;
    fn start(&mut self) -> ServiceControlResult;
    fn stop(&mut self) -> ServiceControlResult;
    fn restart(&mut self) -> ServiceControlResult;
    fn rerender_unit_if_stale(&mut self) -> RerenderResult;
}

/// A boxed control is a control, so the platform router can hand back either
/// a backend or a sandbox wrapper around one.
impl<C: ServiceControl + ?Sized> ServiceControl for Box<C> {
    fn is_active(&mut self) -> bool {
        (**self).is_active()
    }
    fn start(&mut self) -> ServiceControlResult {
        (**self).start()
    }
    fn stop(&mut self) -> ServiceControlResult {
        (**self).stop()
    }
    fn restart(&mut self) -> ServiceControlResult {
        (**self).restart()
    }
    fn rerender_unit_if_stale(&mut self) -> RerenderResult {
        (**self).rerender_unit_if_stale()
    }
}

fn windows_main_task_name(persona: Option<&str>) -> String {
    let persona = persona
        .map(str::to_string)
        .unwrap_or_else(|| current_persona_name().unwrap_or_default());
    task_names(&persona).main
}

/// Copy-pasteable command string the user can run to restart phantombot.
pub fn restart_command(platform: Option<Platform>, persona: Option<&str>) -> String {
    match platform.unwrap_or_else(Platform::current) {
        Platform::Darwin => {
            "launchctl kickstart -k gui/$(id -u)/dev.phantombot.phantombot".to_string()
        }
        Platform::Windows => {
            let task = windows_main_task_name(persona);
            format!("schtasks /End /TN \"{task}\" & schtasks /Run /TN \"{task}\"")
        }
        _ => "systemctl --user restart phantombot".to_string(),
    }
}

/// Copy-pasteable command string the user can run to start phantombot.
pub fn start_command(platform: Option<Platform>, persona: Option<&str>) -> String {
    match platform.unwrap_or_else(Platform::current) {
        Platform::Darwin => "launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.phantombot.phantombot.plist".to_string(),
        Platform::Windows => {
            let task = windows_main_task_name(persona);
            format!("schtasks /Change /TN \"{task}\" /ENABLE & schtasks /Run /TN \"{task}\"")
        }
        _ => "systemctl --user start phantombot".to_string(),
    }
}

/// Copy-pasteable command string the user can run to stop phantombot.
pub fn stop_command(platform: Option<Platform>, persona: Option<&str>) -> String {
    match platform.unwrap_or_else(Platform::current) {
        Platform::Darwin => "launchctl bootout gui/$(id -u)/dev.phantombot.phantombot".to_string(),
        Platform::Windows => {
            let task = windows_main_task_name(persona);
            format!("schtasks /Change /TN \"{task}\" /DISABLE & schtasks /End /TN \"{task}\"")
        }
        _ => "systemctl --user stop phantombot".to_string(),
    }
}

/// Copy-pasteable command string for "show me the service status".
pub fn status_command(platform: Option<Platform>, persona: Option<&str>) -> String {
    match platform.unwrap_or_else(Platform::current) {
        Platform::Darwin => "launchctl print gui/$(id -u)/dev.phantombot.phantombot".to_string(),
        Platform::Windows => {
            let task = windows_main_task_name(persona);
            format!("schtasks /Query /TN \"{task}\" /V /FO LIST")
        }
        _ => "systemctl --user status phantombot".to_string(),
    }
}

/// Run a start/stop/restart against the host service manager. Returns the
/// process exit code: 0 on success, 1 on failure. Never panics: a backend
/// error is reported and turned into a non-zero exit with a manual-command
/// hint, so the CLI stays scriptable.
pub fn run_lifecycle_action(
    action: LifecycleAction,
    control: &mut dyn ServiceControl,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let r = match action {
        LifecycleAction::Start => control.start(),
        LifecycleAction::Stop => control.stop(),
        LifecycleAction::Restart => control.restart(),
    };
    let text = action.text();
    if r.ok {
        let _ = writeln!(out, "phantombot {}.", text.done);
        return 0;
    }
    let stderr = r.stderr.as_deref().unwrap_or("unknown");
    let hint = (text.hint)(None, None);
    let status = status_command(None, None);
    let _ = write!(
        err,
        "{} failed: {} \u{2014} run '{}' manually.\n(check status with: {})\n",
        action.name(),
        stderr,
        hint,
        status
    );
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeSvc {
        results: FakeResults,
        calls: Vec<&'static str>,
    }

    #[derive(Default)]
    struct FakeResults {
        start: Option<ServiceControlResult>,
        stop: Option<ServiceControlResult>,
        restart: Option<ServiceControlResult>,
    }

    impl FakeSvc {
        fn new() -> Self {
            FakeSvc {
                results: FakeResults::default(),
                calls: Vec::new(),
            }
        }

        fn ok() -> ServiceControlResult {
            ServiceControlResult {
                ok: true,
                stderr: None,
            }
        }
    }

    impl ServiceControl for FakeSvc {
        fn is_active(&mut self) -> bool {
            true
        }
        fn start(&mut self) -> ServiceControlResult {
            self.calls.push("start");
            self.results.start.clone().unwrap_or_else(Self::ok)
        }
        fn stop(&mut self) -> ServiceControlResult {
            self.calls.push("stop");
            self.results.stop.clone().unwrap_or_else(Self::ok)
        }
        fn restart(&mut self) -> ServiceControlResult {
            self.calls.push("restart");
            self.results.restart.clone().unwrap_or_else(Self::ok)
        }
        fn rerender_unit_if_stale(&mut self) -> RerenderResult {
            RerenderResult::default()
        }
    }

    fn run(action: LifecycleAction, svc: &mut FakeSvc) -> (i32, String, String) {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_lifecycle_action(action, svc, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn success_paths_call_the_matching_verb_and_print_past_tense() {
        for (action, done) in [
            (LifecycleAction::Start, "started"),
            (LifecycleAction::Stop, "stopped"),
            (LifecycleAction::Restart, "restarted"),
        ] {
            let mut svc = FakeSvc::new();
            let (code, out, err) = run(action, &mut svc);
            assert_eq!(code, 0);
            assert_eq!(svc.calls, vec![action.name()]);
            assert_eq!(out, format!("phantombot {done}.\n"));
            assert!(err.is_empty());
        }
    }

    #[test]
    fn failure_surfaces_backend_stderr_a_manual_hint_and_exits_one() {
        let mut svc = FakeSvc::new();
        svc.results.start = Some(ServiceControlResult {
            ok: false,
            stderr: Some("no linger".to_string()),
        });
        let (code, out, err) = run(LifecycleAction::Start, &mut svc);
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert!(err.contains("start failed: no linger"));
        assert!(err.contains("run '"));
        assert!(err.contains("' manually."));
        assert!(err.contains("check status with:"));
    }

    #[test]
    fn missing_stderr_falls_back_to_unknown_and_empty_stays_empty() {
        let mut svc = FakeSvc::new();
        svc.results.stop = Some(ServiceControlResult {
            ok: false,
            stderr: None,
        });
        let (code, _, err) = run(LifecycleAction::Stop, &mut svc);
        assert_eq!(code, 1);
        assert!(err.contains("stop failed: unknown"));

        // TS `r.stderr ?? "unknown"` keeps an empty string.
        let mut svc = FakeSvc::new();
        svc.results.restart = Some(ServiceControlResult {
            ok: false,
            stderr: Some(String::new()),
        });
        let (code, _, err) = run(LifecycleAction::Restart, &mut svc);
        assert_eq!(code, 1);
        assert!(err.contains("restart failed:  \u{2014} run '"), "{err:?}");
        assert!(!err.contains("restart failed: unknown"));
    }

    #[test]
    fn hint_commands_match_the_host_platform() {
        assert_eq!(
            restart_command(Some(Platform::Linux), None),
            "systemctl --user restart phantombot"
        );
        assert_eq!(
            start_command(Some(Platform::Linux), None),
            "systemctl --user start phantombot"
        );
        assert_eq!(
            stop_command(Some(Platform::Linux), None),
            "systemctl --user stop phantombot"
        );
        assert_eq!(
            status_command(Some(Platform::Linux), None),
            "systemctl --user status phantombot"
        );
        assert!(restart_command(Some(Platform::Darwin), None).contains("launchctl kickstart -k"));
        assert!(restart_command(Some(Platform::Darwin), None).contains("dev.phantombot.phantombot"));
        assert!(status_command(Some(Platform::Darwin), None).contains("launchctl print"));
        assert!(start_command(Some(Platform::Darwin), None).contains("launchctl bootstrap"));
        assert!(stop_command(Some(Platform::Darwin), None).contains("launchctl bootout"));
    }

    #[test]
    fn windows_hints_name_the_persona_scoped_task() {
        let win = Some(Platform::Windows);
        let task = "\\Phantombot\\phantombot-megan";
        assert_eq!(
            restart_command(win, Some("megan")),
            format!("schtasks /End /TN \"{task}\" & schtasks /Run /TN \"{task}\"")
        );
        assert_eq!(
            start_command(win, Some("megan")),
            format!("schtasks /Change /TN \"{task}\" /ENABLE & schtasks /Run /TN \"{task}\"")
        );
        assert_eq!(
            stop_command(win, Some("megan")),
            format!("schtasks /Change /TN \"{task}\" /DISABLE & schtasks /End /TN \"{task}\"")
        );
        assert_eq!(
            status_command(win, Some("megan")),
            format!("schtasks /Query /TN \"{task}\" /V /FO LIST")
        );
        for cmd in [
            restart_command(win, Some("megan")),
            start_command(win, Some("megan")),
            stop_command(win, Some("megan")),
            status_command(win, Some("megan")),
        ] {
            assert!(!cmd.contains("\"\\Phantombot\\phantombot\""));
            assert!(cmd.contains("phantombot-megan"));
        }
    }

    #[test]
    fn platform_names_narrow_like_process_platform() {
        assert_eq!(Platform::from_name("linux"), Platform::Linux);
        assert_eq!(Platform::from_name("darwin"), Platform::Darwin);
        assert_eq!(Platform::from_name("win32"), Platform::Windows);
        assert_eq!(Platform::from_name("freebsd"), Platform::Unsupported);
        assert_eq!(
            LifecycleAction::parse("restart"),
            Some(LifecycleAction::Restart)
        );
        assert_eq!(LifecycleAction::parse("logs"), None);
    }
}
