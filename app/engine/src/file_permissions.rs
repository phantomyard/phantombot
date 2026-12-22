//! Port of `src/lib/filePermissions.ts` — the cross-platform "lock this file
//! down to just me" primitive.
//!
//! On POSIX the caller already writes sensitive files at mode 0o600 and the
//! kernel enforces it, so this is a no-op. On Windows POSIX mode bits passed to
//! writeFile are ignored: a fresh file inherits its parent directory's ACL,
//! which on a shared machine can grant read access to other principals. For the
//! persona's crown jewel — `identity.json`, which holds the nsec every vault
//! secret is encrypted under — that is not acceptable, so we apply an explicit
//! restrictive ACL via `icacls`:
//!
//!   `/inheritance:r`  — drop all INHERITED ACEs (Users, Authenticated Users…)
//!   `/grant:r <me>:F` — replace any explicit grant for the current user with
//!                       one Full-control ACE (granted by SID, not by name).
//!
//! The net DACL is exactly one ACE: the current user, full control. Fails
//! CLOSED: an unresolvable SID or an `icacls` error is an `Err`, so callers
//! that apply it to a tempfile before linking it into place never persist the
//! nsec in a file other users could read.

use crate::js;

/// Captured output of one external tool invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Runs an external tool without a shell (`Bun.spawnSync` with `windowsHide`).
pub trait SystemToolRunner {
    fn run(&mut self, program: &str, args: &[&str]) -> Result<ToolOutput, String>;
}

/// Real runner: `std::process::Command`, with `CREATE_NO_WINDOW` on Windows so
/// a console-less phantombot (scheduled task, service, GUI launch) does not
/// allocate a console window for the child.
pub struct RealSystemToolRunner;

impl SystemToolRunner for RealSystemToolRunner {
    fn run(&mut self, program: &str, args: &[&str]) -> Result<ToolOutput, String> {
        let mut cmd = std::process::Command::new(program);
        cmd.args(args);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let out = cmd.output().map_err(|e| e.to_string())?;
        Ok(ToolOutput {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

/// `process.platform` in TS terms: `"win32"` on Windows, else the OS name.
pub fn current_platform() -> &'static str {
    if cfg!(windows) {
        "win32"
    } else {
        std::env::consts::OS
    }
}

fn system_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// `windowsSystemTool()`: absolute path to a Windows system tool.
///
/// A bare `whoami` resolves through PATH, and under Git Bash / MSYS (CI
/// runners, developer shells) that finds coreutils' `whoami`, which prints a
/// bare name and no SID (#855). On Windows always name the System32 binary;
/// elsewhere keep the bare name.
pub fn windows_system_tool(
    name: &str,
    platform: &str,
    env: impl Fn(&str) -> Option<String>,
) -> String {
    if platform != "win32" {
        return name.to_string();
    }
    let root = env("SystemRoot")
        .filter(|s| !s.is_empty())
        .or_else(|| env("SYSTEMROOT").filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "C:\\Windows".to_string());
    let root = root.trim_end_matches(['\\', '/']);
    format!("{root}\\System32\\{name}.exe")
}

fn windows_system_tool_for_current(name: &str) -> String {
    windows_system_tool(name, current_platform(), system_env)
}

/// `currentUserSid()`: resolve the current user's SID (`S-1-5-21-…`) so the
/// grant names a SID rather than an account name. Account names are ambiguous
/// on Windows: on a workgroup machine `%USERDOMAIN%` is `WORKGROUP`, which is
/// not a valid account authority, so `icacls /grant WORKGROUP\user` fails.
pub fn current_user_sid_with(runner: &mut dyn SystemToolRunner) -> Result<String, String> {
    let program = windows_system_tool_for_current("whoami");
    let res = runner.run(&program, &["/user", "/fo", "csv", "/nh"])?;
    let out = js::trim(&res.stdout).to_string();
    // Output shape: "DOMAIN\user","S-1-5-21-…"
    let re = regex::Regex::new(r"S-1-[0-9-]+").expect("static regex");
    if let Some(m) = re.find(&out) {
        return Ok(m.as_str().to_string());
    }
    Err(format!(
        "could not resolve current user SID (whoami: {})",
        if out.is_empty() { "no output" } else { &out }
    ))
}

/// `currentUserSid()` with the real runner.
pub fn current_user_sid() -> Result<String, String> {
    current_user_sid_with(&mut RealSystemToolRunner)
}

/// `currentUserName()`: the current account as `COMPUTER\user` (or
/// `DOMAIN\user`) — what plain `whoami` prints. Password-mode scheduled tasks
/// carry THIS string in their Principal `<UserId>`.
pub fn current_user_name_with(runner: &mut dyn SystemToolRunner) -> Result<String, String> {
    let program = windows_system_tool_for_current("whoami");
    let res = runner.run(&program, &[])?;
    let out = js::trim(&res.stdout).to_string();
    if res.code != 0 || out.is_empty() {
        return Err("could not resolve current user name (whoami: no output)".to_string());
    }
    Ok(out)
}

/// `currentUserName()` with the real runner.
pub fn current_user_name() -> Result<String, String> {
    current_user_name_with(&mut RealSystemToolRunner)
}

/// `restrictFileToCurrentUser()`: restrict `path` so ONLY the current user can
/// access it. No-op off Windows; on Windows applies an owner-only ACL and
/// errors if the lockdown cannot be verified to have succeeded.
pub fn restrict_file_to_current_user_with(
    platform: &str,
    runner: &mut dyn SystemToolRunner,
    path: &str,
) -> Result<(), String> {
    if platform != "win32" {
        return Ok(());
    }
    // Grant by SID (`*S-1-…`) — see current_user_sid.
    let sid = current_user_sid_with(runner)?;
    let program = windows_system_tool("icacls", platform, system_env);
    let grant = format!("*{sid}:(F)");
    let res = runner.run(&program, &[path, "/inheritance:r", "/grant:r", &grant])?;
    if res.code != 0 {
        let stderr = js::trim(&res.stderr).to_string();
        let stdout = js::trim(&res.stdout).to_string();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("exit {}", res.code)
        };
        return Err(format!("icacls lockdown failed for {path}: {detail}"));
    }
    Ok(())
}

/// `restrictFileToCurrentUser()` with the real runner and current platform.
pub fn restrict_file_to_current_user(path: &str) -> Result<(), String> {
    restrict_file_to_current_user_with(current_platform(), &mut RealSystemToolRunner, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fake runner that records invocations and returns canned outputs.
    struct FakeRunner {
        outputs: Vec<Result<ToolOutput, String>>,
        calls: Vec<(String, Vec<String>)>,
    }

    impl FakeRunner {
        fn new(outputs: Vec<Result<ToolOutput, String>>) -> Self {
            FakeRunner {
                outputs,
                calls: Vec::new(),
            }
        }
    }

    impl SystemToolRunner for FakeRunner {
        fn run(&mut self, program: &str, args: &[&str]) -> Result<ToolOutput, String> {
            self.calls.push((
                program.to_string(),
                args.iter().map(|s| s.to_string()).collect(),
            ));
            if self.outputs.is_empty() {
                return Err("unexpected call".to_string());
            }
            self.outputs.remove(0)
        }
    }

    fn ok(stdout: &str) -> Result<ToolOutput, String> {
        Ok(ToolOutput {
            code: 0,
            stdout: stdout.to_string(),
            stderr: String::new(),
        })
    }

    #[test]
    fn uses_system_root_system32() {
        let env = |k: &str| (k == "SystemRoot").then(|| "D:\\Win\\".to_string());
        assert_eq!(
            windows_system_tool("whoami", "win32", env),
            "D:\\Win\\System32\\whoami.exe"
        );
    }

    #[test]
    fn keeps_the_bare_name_off_windows() {
        let env = |_: &str| None;
        assert_eq!(windows_system_tool("whoami", "linux", env), "whoami");
        assert_eq!(windows_system_tool("whoami", "macos", env), "whoami");
    }

    #[test]
    fn falls_back_to_c_windows_when_system_root_is_unset() {
        let env = |_: &str| None;
        assert_eq!(
            windows_system_tool("icacls", "win32", env),
            "C:\\Windows\\System32\\icacls.exe"
        );
    }

    #[test]
    fn treats_empty_system_root_as_unset_and_checks_systemroot() {
        let env = |k: &str| match k {
            "SystemRoot" => Some(String::new()),
            "SYSTEMROOT" => Some("E:\\".to_string()),
            _ => None,
        };
        assert_eq!(
            windows_system_tool("icacls", "win32", env),
            "E:\\System32\\icacls.exe"
        );
    }

    #[test]
    fn resolves_the_sid_from_whoami_csv() {
        let mut r = FakeRunner::new(vec![ok(
            "\"DOMAIN\\user\",\"S-1-5-21-111-222-333-1001\"\r\n",
        )]);
        let sid = current_user_sid_with(&mut r).unwrap();
        assert_eq!(sid, "S-1-5-21-111-222-333-1001");
        assert_eq!(r.calls[0].1, vec!["/user", "/fo", "csv", "/nh"]);
    }

    #[test]
    fn sid_error_uses_no_output_when_empty() {
        let mut r = FakeRunner::new(vec![ok("   \n")]);
        let err = current_user_sid_with(&mut r).unwrap_err();
        assert_eq!(
            err,
            "could not resolve current user SID (whoami: no output)"
        );
    }

    #[test]
    fn sid_error_quotes_the_output_when_unparseable() {
        let mut r = FakeRunner::new(vec![ok("andrewhodges\n")]);
        let err = current_user_sid_with(&mut r).unwrap_err();
        assert_eq!(
            err,
            "could not resolve current user SID (whoami: andrewhodges)"
        );
    }

    #[test]
    fn sid_propagates_a_runner_failure() {
        let mut r = FakeRunner::new(vec![Err("spawn failed".to_string())]);
        assert_eq!(current_user_sid_with(&mut r).unwrap_err(), "spawn failed");
    }

    #[test]
    fn resolves_the_user_name() {
        let mut r = FakeRunner::new(vec![ok("COMPUTER\\omar\r\n")]);
        assert_eq!(current_user_name_with(&mut r).unwrap(), "COMPUTER\\omar");
    }

    #[test]
    fn name_errors_on_nonzero_exit_or_empty_output() {
        let mut r = FakeRunner::new(vec![Ok(ToolOutput {
            code: 1,
            stdout: "COMPUTER\\omar".to_string(),
            stderr: String::new(),
        })]);
        assert_eq!(
            current_user_name_with(&mut r).unwrap_err(),
            "could not resolve current user name (whoami: no output)"
        );
        let mut r = FakeRunner::new(vec![ok("")]);
        assert_eq!(
            current_user_name_with(&mut r).unwrap_err(),
            "could not resolve current user name (whoami: no output)"
        );
    }

    #[test]
    fn restrict_is_a_noop_off_windows() {
        let mut r = FakeRunner::new(vec![]);
        restrict_file_to_current_user_with("linux", &mut r, "/tmp/x").unwrap();
        assert!(r.calls.is_empty());
    }

    #[test]
    fn restrict_applies_the_owner_only_acl_by_sid() {
        let mut r = FakeRunner::new(vec![
            ok("\"DOMAIN\\user\",\"S-1-5-21-9-9-9-1001\"\n"),
            ok("Successfully processed 1 files\n"),
        ]);
        restrict_file_to_current_user_with("win32", &mut r, "C:\\tmp\\identity.json").unwrap();
        assert_eq!(r.calls.len(), 2);
        assert_eq!(
            r.calls[1].1,
            vec![
                "C:\\tmp\\identity.json",
                "/inheritance:r",
                "/grant:r",
                "*S-1-5-21-9-9-9-1001:(F)"
            ]
        );
        assert!(r.calls[1].0.ends_with("icacls.exe") || r.calls[1].0 == "icacls");
    }

    #[test]
    fn restrict_fails_closed_with_stderr_then_stdout_then_exit() {
        let mut r = FakeRunner::new(vec![
            ok("\"DOMAIN\\user\",\"S-1-5-21-9-9-9-1001\"\n"),
            Ok(ToolOutput {
                code: 5,
                stdout: "out".to_string(),
                stderr: "  bad acl  ".to_string(),
            }),
        ]);
        let err = restrict_file_to_current_user_with("win32", &mut r, "C:\\x").unwrap_err();
        assert_eq!(err, "icacls lockdown failed for C:\\x: bad acl");

        let mut r = FakeRunner::new(vec![
            ok("\"DOMAIN\\user\",\"S-1-5-21-9-9-9-1001\"\n"),
            Ok(ToolOutput {
                code: 5,
                stdout: "  denied  ".to_string(),
                stderr: String::new(),
            }),
        ]);
        let err = restrict_file_to_current_user_with("win32", &mut r, "C:\\x").unwrap_err();
        assert_eq!(err, "icacls lockdown failed for C:\\x: denied");

        let mut r = FakeRunner::new(vec![
            ok("\"DOMAIN\\user\",\"S-1-5-21-9-9-9-1001\"\n"),
            Ok(ToolOutput {
                code: 5,
                stdout: String::new(),
                stderr: String::new(),
            }),
        ]);
        let err = restrict_file_to_current_user_with("win32", &mut r, "C:\\x").unwrap_err();
        assert_eq!(err, "icacls lockdown failed for C:\\x: exit 5");
    }

    #[test]
    fn restrict_errors_when_the_sid_cannot_be_resolved() {
        let mut r = FakeRunner::new(vec![ok("no sid here\n")]);
        let err = restrict_file_to_current_user_with("win32", &mut r, "C:\\x").unwrap_err();
        assert_eq!(
            err,
            "could not resolve current user SID (whoami: no sid here)"
        );
        assert_eq!(r.calls.len(), 1);
    }
}
