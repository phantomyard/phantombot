//! `lib/platform.ts` log helpers: `logsCommand`, `serviceLogDir`, `logsSpec`,
//! `logsLocation`, and the `PHANTOMBOT_SANDBOX` check.
//!
//! Every helper resolves its target through the same path helpers the
//! backends write with (`launchdLogsDir`/`launchdLogPaths` on macOS,
//! `taskLogsDir`/`taskLogPaths` on Windows, journald on Linux), so an
//! `XDG_DATA_HOME` override points the hint and the tailer at the real files.
//!
//! The host is named by `platform`: `"linux"`, `"darwin"`, `"windows"` or
//! `"unsupported"` (the narrowed `Platform` type of `platform.ts`). Callers
//! pass `None` for the host this process runs on, or an explicit value so the
//! other platforms' shapes are testable on any build.
//!
//! `logsLocation().command` keeps the TypeScript quirk: it is always
//! `logsCommand()` for the HOST platform, even when the location itself was
//! resolved for an overriding platform.

use crate::js;
use crate::services::launchd;
use crate::services::task_scheduler::{self, TaskLabel};

pub const PLATFORM_LINUX: &str = "linux";
pub const PLATFORM_DARWIN: &str = "darwin";
pub const PLATFORM_WINDOWS: &str = "windows";
pub const PLATFORM_UNSUPPORTED: &str = "unsupported";

/// `currentPlatform()`: `process.platform` narrowed to the `Platform` enum.
pub fn current_platform() -> &'static str {
    if cfg!(target_os = "linux") {
        PLATFORM_LINUX
    } else if cfg!(target_os = "macos") {
        PLATFORM_DARWIN
    } else if cfg!(target_os = "windows") {
        PLATFORM_WINDOWS
    } else {
        PLATFORM_UNSUPPORTED
    }
}

fn resolve(platform: Option<&str>) -> &str {
    match platform {
        Some(p) => p,
        None => current_platform(),
    }
}

/// `isSandbox`: truthy iff `PHANTOMBOT_SANDBOX` is set to something other
/// than `""` / `0` after trimming.
pub fn is_sandbox(raw: Option<&str>) -> bool {
    match raw.map(js::trim) {
        Some(t) => !t.is_empty() && t != "0",
        None => false,
    }
}

/// What a child process should exec to tail phantombot's service logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogsSpec {
    pub cmd: String,
    pub args: Vec<String>,
}

/// Argument for `logsSpec`: stream new lines (default true) and how many
/// trailing lines to show first (default 50).
#[derive(Debug, Clone, Copy)]
pub struct LogsSpecOpts {
    pub follow: bool,
    pub lines: i64,
}

impl Default for LogsSpecOpts {
    fn default() -> Self {
        LogsSpecOpts {
            follow: true,
            lines: 50,
        }
    }
}

/// WHERE the service logs physically live, for display (issue #478).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogsLocation {
    /// `"journal"` where the stream has no file at all (systemd), `"file"`
    /// otherwise.
    pub kind: &'static str,
    /// Human label: a unit description, or the directory the files sit in.
    pub label: String,
    /// Concrete file paths, empty for a journal.
    pub paths: Vec<String>,
    /// Copy-pasteable command that shows the full stream.
    pub command: String,
}

/// Copy-pasteable command string for "tail the logs".
pub fn logs_command(platform: Option<&str>) -> String {
    match resolve(platform) {
        PLATFORM_DARWIN => {
            "tail -f ~/Library/Logs/phantombot/dev.phantombot.phantombot.{out,err}.log".to_string()
        }
        PLATFORM_WINDOWS => {
            let (out, err) = task_scheduler::task_log_paths(TaskLabel::Phantombot);
            format!(
                "powershell -Command \"Get-Content -Wait -Tail 50 \\\"{out}\\\",\\\"{err}\\\"\""
            )
        }
        _ => "journalctl --user -u phantombot -f".to_string(),
    }
}

/// Directory of file-based service logs phantombot itself must keep bounded,
/// or `None` when the platform's service manager already does it (Linux logs
/// to journald).
pub fn service_log_dir(platform: Option<&str>) -> Option<String> {
    match resolve(platform) {
        PLATFORM_DARWIN => Some(launchd::launchd_logs_dir().display().to_string()),
        PLATFORM_WINDOWS => Some(task_scheduler::task_logs_dir().display().to_string()),
        _ => None,
    }
}

/// Argv for a child process that tails phantombot's service logs, resolved
/// for the host platform. `None` on unsupported platforms so the caller can
/// print a hint instead of spawning garbage.
pub fn logs_spec(platform: Option<&str>, opts: LogsSpecOpts) -> Option<LogsSpec> {
    let follow = opts.follow;
    let lines = opts.lines;
    match resolve(platform) {
        PLATFORM_LINUX => {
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
        PLATFORM_DARWIN => {
            let (out, err) = launchd::launchd_log_paths();
            let mut args = Vec::new();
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
        PLATFORM_WINDOWS => {
            // BOTH sinks, like darwin: the structured logger writes every
            // level to stderr, and Task Scheduler redirects stderr to a
            // separate .err.log.
            //
            // Guard on Test-Path first: Get-Content throws a red "Cannot find
            // path" error if a log doesn't exist yet. -LiteralPath so
            // spaces/brackets in the path aren't treated as globs.
            let (out, err) = task_scheduler::task_log_paths(TaskLabel::Phantombot);
            let quoted = [out, err]
                .iter()
                .map(|p| format!("'{}'", p.replace('\'', "''")))
                .collect::<Vec<_>>()
                .join(",");
            let head = format!(
                "$all=@({quoted}); \
                 $p=@($all | Where-Object {{ Test-Path -LiteralPath $_ }}); \
                 if ($p.Count -eq 0) {{ \
                 Write-Host \"no phantombot logs yet at $($all -join ', ')\"; exit 0 }}; \
                 foreach ($f in $p) {{ Get-Content -LiteralPath $f -Tail {lines} }}"
            );
            // Following two files needs one waiter each: Get-Content -Wait
            // binds to a single handle, so a bare array would silently follow
            // only one of them.
            let tail = if follow {
                "; $j=@(foreach ($f in $p) { Start-Job -ArgumentList $f -ScriptBlock \
                 { param($f) Get-Content -LiteralPath $f -Wait -Tail 0 } }); \
                 try { while ($true) { $j | Receive-Job; Start-Sleep -Milliseconds 500 } } \
                 finally { $j | Stop-Job; $j | Remove-Job -Force }"
                    .to_string()
            } else {
                String::new()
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
        _ => None,
    }
}

/// WHERE the service logs physically live, for display (issue #478).
pub fn logs_location(platform: Option<&str>) -> LogsLocation {
    let p = resolve(platform);
    // `logsLocation` calls `logsCommand()` with no override, so the command
    // names the HOST platform's tailer even when `platform` was overridden.
    let command = logs_command(None);
    match p {
        PLATFORM_DARWIN => {
            let (out, err) = launchd::launchd_log_paths();
            LogsLocation {
                kind: "file",
                label: launchd::launchd_logs_dir().display().to_string(),
                paths: vec![out, err],
                command,
            }
        }
        PLATFORM_WINDOWS => {
            let (out, err) = task_scheduler::task_log_paths(TaskLabel::Phantombot);
            LogsLocation {
                kind: "file",
                label: task_scheduler::task_logs_dir().display().to_string(),
                paths: vec![out, err],
                command,
            }
        }
        _ => LogsLocation {
            kind: "journal",
            label: "journald · systemd --user unit phantombot".to_string(),
            paths: Vec::new(),
            command,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_platform_is_one_of_the_four_enum_values() {
        assert!(matches!(
            current_platform(),
            PLATFORM_LINUX | PLATFORM_DARWIN | PLATFORM_WINDOWS | PLATFORM_UNSUPPORTED
        ));
    }

    #[test]
    fn is_sandbox_trims_and_treats_empty_and_zero_as_off() {
        assert!(is_sandbox(Some("1")));
        assert!(is_sandbox(Some("  true ")));
        assert!(!is_sandbox(Some("0")));
        assert!(!is_sandbox(Some(" 0 ")));
        assert!(!is_sandbox(Some("   ")));
        assert!(!is_sandbox(Some("")));
        assert!(!is_sandbox(None));
        // ECMAScript trim: U+FEFF is white space, U+0085 is not.
        assert!(!is_sandbox(Some("\u{FEFF}\u{FEFF}")));
        assert!(is_sandbox(Some("\u{85}1")));
    }

    #[test]
    fn logs_command_per_platform() {
        assert_eq!(
            logs_command(Some("linux")),
            "journalctl --user -u phantombot -f"
        );
        assert_eq!(
            logs_command(Some("unsupported")),
            "journalctl --user -u phantombot -f"
        );
        assert_eq!(
            logs_command(Some("darwin")),
            "tail -f ~/Library/Logs/phantombot/dev.phantombot.phantombot.{out,err}.log"
        );
        let win = logs_command(Some("windows"));
        assert!(win.starts_with("powershell -Command \"Get-Content -Wait -Tail 50 \\\""));
        assert!(win.ends_with(".err.log\\\"\""));
    }

    #[test]
    fn linux_logs_spec_defaults_to_follow_50() {
        let spec = logs_spec(Some("linux"), LogsSpecOpts::default()).unwrap();
        assert_eq!(spec.cmd, "journalctl");
        assert_eq!(spec.args, ["--user", "-u", "phantombot", "-n", "50", "-f"]);
    }

    #[test]
    fn linux_logs_spec_no_follow_drops_f() {
        let spec = logs_spec(
            Some("linux"),
            LogsSpecOpts {
                follow: false,
                lines: 10,
            },
        )
        .unwrap();
        assert_eq!(spec.args, ["--user", "-u", "phantombot", "-n", "10"]);
    }

    #[test]
    fn darwin_logs_spec_tails_both_logs() {
        let (out, err) = launchd::launchd_log_paths();
        let spec = logs_spec(Some("darwin"), LogsSpecOpts::default()).unwrap();
        assert_eq!(spec.cmd, "tail");
        assert_eq!(spec.args, vec!["-f", "-n", "50", &out, &err]);
        let no_follow = logs_spec(
            Some("darwin"),
            LogsSpecOpts {
                follow: false,
                lines: 20,
            },
        )
        .unwrap();
        assert_eq!(no_follow.args, vec!["-n", "20", &out, &err]);
    }

    #[test]
    fn windows_logs_spec_tails_both_sinks_and_guards_missing_files() {
        let spec = logs_spec(Some("windows"), LogsSpecOpts::default()).unwrap();
        assert_eq!(spec.cmd, "powershell");
        assert_eq!(
            &spec.args[..4],
            ["-NoProfile", "-NoLogo", "-NonInteractive", "-Command"]
        );
        let cmd = &spec.args[4];
        assert!(cmd.starts_with("$all=@('"));
        assert!(cmd.contains("Test-Path -LiteralPath"));
        assert!(cmd.contains("no phantombot logs yet"));
        assert!(cmd.contains("; exit 0 }; "));
        assert!(cmd.contains("Get-Content -LiteralPath $f -Tail 50 }"));
        assert!(cmd.contains("-Wait -Tail 0"));
        assert!(cmd.contains("Start-Job"));
        assert!(cmd.contains("Remove-Job -Force"));
        let (out, err) = task_scheduler::task_log_paths(TaskLabel::Phantombot);
        assert!(cmd.contains(&format!("'{out}'")));
        assert!(cmd.contains(&format!("'{err}'")));
        let no_follow = logs_spec(
            Some("windows"),
            LogsSpecOpts {
                follow: false,
                lines: 20,
            },
        )
        .unwrap();
        let cmd = &no_follow.args[4];
        assert!(cmd.contains("-Tail 20 }"));
        assert!(!cmd.contains("-Wait"));
        assert!(!cmd.contains("Start-Job"));
    }

    #[test]
    fn unsupported_platform_has_no_logs_spec() {
        assert!(logs_spec(Some("unsupported"), LogsSpecOpts::default()).is_none());
    }

    #[test]
    fn service_log_dir_is_only_for_file_logging_platforms() {
        assert!(service_log_dir(Some("linux")).is_none());
        assert!(service_log_dir(Some("unsupported")).is_none());
        assert_eq!(
            service_log_dir(Some("darwin")).unwrap(),
            launchd::launchd_logs_dir().display().to_string()
        );
        assert_eq!(
            service_log_dir(Some("windows")).unwrap(),
            task_scheduler::task_logs_dir().display().to_string()
        );
    }

    #[test]
    fn logs_location_journal_on_linux_and_file_elsewhere() {
        let loc = logs_location(Some("linux"));
        assert_eq!(loc.kind, "journal");
        assert_eq!(loc.label, "journald · systemd --user unit phantombot");
        assert!(loc.paths.is_empty());
        // The command always names the HOST tailer, not the override.
        assert_eq!(loc.command, logs_command(None));

        let (out, err) = launchd::launchd_log_paths();
        let loc = logs_location(Some("darwin"));
        assert_eq!(loc.kind, "file");
        assert_eq!(loc.paths, vec![out, err]);
        assert_eq!(loc.label, launchd::launchd_logs_dir().display().to_string());

        let (out, err) = task_scheduler::task_log_paths(TaskLabel::Phantombot);
        let loc = logs_location(Some("windows"));
        assert_eq!(loc.kind, "file");
        assert_eq!(loc.paths, vec![out, err]);
        assert_eq!(
            loc.label,
            task_scheduler::task_logs_dir().display().to_string()
        );
    }

    #[test]
    fn logs_spec_none_platform_matches_the_host() {
        let host = logs_spec(None, LogsSpecOpts::default());
        let explicit = logs_spec(Some(current_platform()), LogsSpecOpts::default());
        assert_eq!(host, explicit);
    }
}
