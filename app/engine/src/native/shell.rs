//! The `bash` tool (pi `core/tools/bash.ts`, `utils/shell.ts`,
//! `utils/child-process.ts`).

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use super::output::Output;
use crate::turn::harness::AbortSignal;

/// After the shell exits, how long quiet pipes held by a background process
/// may keep the tool waiting.
const EXIT_GRACE: Duration = Duration::from_millis(100);
const POLL: Duration = Duration::from_millis(20);
/// How often a running command reports that it is still producing output.
const UPDATE_EVERY: Duration = Duration::from_millis(100);
/// `setTimeout`'s ceiling, pi's limit too.
const MAX_TIMEOUT_SECONDS: f64 = 2_147_483.647;

/// How the command reaches the shell (`commandTransport`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transport {
    Argv,
    #[cfg_attr(not(windows), allow(dead_code))]
    Env,
    #[cfg_attr(not(windows), allow(dead_code))]
    Stdin,
}

struct Shell {
    bin: String,
    transport: Transport,
}

const COMMAND_VAR: &str = "PI_BASH_COMMAND";
/// Git Bash cuts long or multi-line `-c` arguments, so there the command
/// travels in the environment and is dropped from it before it runs.
const ENV_RUNNER: &str = r#": "${PI_BASH_COMMAND?the command was not passed in PI_BASH_COMMAND}"; eval -- "unset PI_BASH_COMMAND; $PI_BASH_COMMAND""#;

#[cfg(unix)]
fn find_shell(env: &BTreeMap<String, String>) -> Result<Shell, String> {
    let on_path = || {
        std::env::split_paths(env.get("PATH")?)
            .map(|d| d.join("bash"))
            .find(|p| p.is_file())
            .map(|p| p.display().to_string())
    };
    let bin = if Path::new("/bin/bash").exists() {
        "/bin/bash".to_string()
    } else {
        on_path().unwrap_or_else(|| "sh".to_string())
    };
    Ok(Shell {
        bin,
        transport: Transport::Argv,
    })
}

#[cfg(windows)]
fn find_shell(env: &BTreeMap<String, String>) -> Result<Shell, String> {
    let var = |name: &str| {
        env.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };
    let path = var("PATH").unwrap_or_default();
    let on_path = |name: &str| {
        std::env::split_paths(path)
            .map(|d| d.join(name))
            .find(|p| p.symlink_metadata().is_ok())
    };
    let git_bash: Vec<std::path::PathBuf> = ["ProgramFiles", "ProgramFiles(x86)"]
        .iter()
        .filter_map(|v| var(v))
        .map(|d| Path::new(d).join("Git").join("bin").join("bash.exe"))
        .collect();
    let searched: Vec<String> = git_bash
        .iter()
        .map(|p| format!("  {}", p.display()))
        .collect();
    // Before any bash.exe on PATH: that is usually the WSL launcher.
    let of_git = || {
        let out = Command::new(on_path("git.exe")?)
            .args(["var", "GIT_SHELL_PATH"])
            .output()
            .ok()?;
        let sh = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let root = Path::new(&sh).ancestors().nth(3)?.to_path_buf();
        Some(root.join("bin").join("bash.exe")).filter(|p| p.exists())
    };
    let bin = git_bash
        .into_iter()
        .find(|p| p.exists())
        .or_else(of_git)
        .or_else(|| on_path("bash.exe"))
        .ok_or_else(|| {
            format!(
                "No bash shell found. Install Git for Windows: https://git-scm.com/download/win, \
                 or add your bash to PATH.\n\nSearched Git Bash in:\n{}",
                searched.join("\n")
            )
        })?;
    let bin = bin.display().to_string();
    let lower = bin.to_lowercase().replace('/', "\\");
    let transport = if ["system32", "sysnative"]
        .iter()
        .any(|d| lower.ends_with(&format!("\\{d}\\bash.exe")))
    {
        Transport::Stdin
    } else if lower.contains("\\windowsapps\\") {
        Transport::Argv
    } else {
        Transport::Env
    };
    Ok(Shell { bin, transport })
}

fn command_line(shell: &Shell, command: &str, env: &BTreeMap<String, String>) -> Command {
    let mut cmd = Command::new(&shell.bin);
    cmd.env_clear().envs(env);
    match shell.transport {
        Transport::Argv => cmd.args(["-c", command]),
        Transport::Env => cmd.args(["-c", ENV_RUNNER]).env(COMMAND_VAR, command),
        Transport::Stdin => cmd.arg("-s"),
    };
    cmd
}

/// SIGKILL the shell and everything it started.
fn kill_tree(pid: u32) {
    #[cfg(unix)]
    // SAFETY: plain syscall; the child leads its own session, so its pid is
    // the group's.
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
    #[cfg(windows)]
    crate::turn::windows_job::windows_kill_tree(pid);
}

fn exit_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(sig) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return 128 + sig;
    }
    status.code().unwrap_or(1)
}

fn pump(mut from: impl Read + Send + 'static, to: Sender<Vec<u8>>) {
    std::thread::spawn(move || {
        let mut buf = vec![0; 64 * 1024];
        while let Ok(n @ 1..) = from.read(&mut buf) {
            if to.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
}

fn timeout_of(seconds: Option<f64>) -> Result<Option<Duration>, String> {
    let Some(s) = seconds else {
        return Ok(None);
    };
    if !s.is_finite() || s <= 0.0 {
        return Err("Invalid timeout: must be a finite number of seconds".into());
    }
    if s > MAX_TIMEOUT_SECONDS {
        return Err(format!(
            "Invalid timeout: maximum is {MAX_TIMEOUT_SECONDS} seconds"
        ));
    }
    Ok(Some(Duration::from_secs_f64(s)))
}

/// Where and how commands run.
pub struct ShellContext<'a> {
    pub cwd: &'a Path,
    pub env: &'a BTreeMap<String, String>,
    pub temp_dir: &'a Path,
    pub abort: &'a AbortSignal,
}

/// A command that ran to its end.
pub struct Finished {
    /// The output, and the exit code when it is not 0.
    pub text: String,
    pub code: i32,
    /// Some of the output was left out.
    pub truncated: bool,
}

/// Run one command. `Err` is a failed call: the model reads either text.
/// `on_update` fires while the command keeps printing.
pub fn run(
    ctx: &ShellContext<'_>,
    command: &str,
    timeout: Option<f64>,
    on_update: &mut dyn FnMut(),
) -> Result<String, String> {
    let done = finish(ctx, command, timeout, on_update)?;
    match done.code {
        0 => Ok(done.text),
        _ => Err(done.text),
    }
}

/// [`run`], for a caller that wants the exit code. `Err` is a command that did
/// not start or was stopped.
pub fn finish(
    ctx: &ShellContext<'_>,
    command: &str,
    timeout: Option<f64>,
    on_update: &mut dyn FnMut(),
) -> Result<Finished, String> {
    let limit = timeout_of(timeout)?;
    if ctx.abort.is_aborted() {
        return Err("Command aborted".into());
    }
    let shell = find_shell(ctx.env)?;
    if !ctx.cwd.exists() {
        return Err(format!(
            "Working directory does not exist: {}\nCannot execute bash commands.",
            ctx.cwd.display()
        ));
    }
    let mut cmd = command_line(&shell, command, ctx.env);
    cmd.current_dir(ctx.cwd)
        .stdin(match shell.transport {
            Transport::Stdin => Stdio::piped(),
            _ => Stdio::null(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and touches no Rust state.
        unsafe {
            cmd.pre_exec(|| match libc::setsid() {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Could not start {}: {e}", shell.bin))?;
    if let Some(mut stdin) = child.stdin.take() {
        let text = command.to_string();
        std::thread::spawn(move || stdin.write_all(text.as_bytes()));
    }
    let (tx, rx) = channel();
    pump(child.stdout.take().expect("piped"), tx.clone());
    pump(child.stderr.take().expect("piped"), tx);

    let started = Instant::now();
    let mut out = Output::new(ctx.temp_dir);
    let mut updated: Option<Instant> = None;
    let mut exit: Option<(i32, Duration)> = None;
    let mut quiet_since = started;
    // The outcome of the first kill, and what the shell had already done.
    let mut timed_out: Option<Option<(i32, Duration)>> = None;
    let mut aborted = false;
    loop {
        match rx.recv_timeout(POLL) {
            Ok(data) => {
                out.append(&data);
                quiet_since = Instant::now();
                if updated.is_none_or(|t| t.elapsed() >= UPDATE_EVERY) {
                    updated = Some(Instant::now());
                    on_update();
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            // Both pipes ended; only the exit status is left.
            Err(RecvTimeoutError::Disconnected) => {
                if exit.is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        if exit.is_none() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    exit = Some((exit_code(status), started.elapsed()));
                    quiet_since = Instant::now();
                }
                Ok(None) => {}
                Err(e) => return Err(format!("Could not wait for the command: {e}")),
            }
        }
        if !aborted && ctx.abort.is_aborted() {
            aborted = true;
            kill_tree(child.id());
        }
        if timed_out.is_none() && limit.is_some_and(|l| started.elapsed() >= l) {
            timed_out = Some(exit);
            // Also when the shell already exited: the group still reaches
            // background processes that hold the pipes.
            kill_tree(child.id());
        }
        if exit.is_some() && quiet_since.elapsed() >= EXIT_GRACE {
            break;
        }
    }
    let code = exit.map_or(1, |(c, _)| c);
    let with_status = |text: String, status: String| {
        if text.is_empty() {
            status
        } else {
            format!("{text}\n\n{status}")
        }
    };
    if aborted {
        return Err(with_status(out.finish("").0, "Command aborted".into()));
    }
    if let Some(before) = timed_out {
        let mut status = format!(
            "Command timed out after {} seconds",
            timeout.unwrap_or_default()
        );
        if let Some((code, after)) = before {
            let after = (after.as_secs_f64() * 10.0).round() / 10.0;
            status += &format!(". The shell exited with code {code} after {after} seconds, but background processes it started kept writing output until the timeout.");
        }
        return Err(with_status(out.finish("").0, status));
    }
    let (mut text, truncated) = out.finish("(no output)");
    if code != 0 {
        text = with_status(text, format!("Command exited with code {code}"));
    }
    Ok(Finished {
        text,
        code,
        truncated,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(command: &str, timeout: Option<f64>, abort: &AbortSignal) -> Result<String, String> {
        let dir = tempfile::tempdir().unwrap();
        let env = BTreeMap::from([
            ("PATH".to_string(), "/usr/bin:/bin".to_string()),
            ("ONLY".to_string(), "mine".to_string()),
        ]);
        let ctx = ShellContext {
            cwd: dir.path(),
            env: &env,
            temp_dir: dir.path(),
            abort,
        };
        run(&ctx, command, timeout, &mut || {})
    }

    #[test]
    fn output_exit_code_and_environment() {
        let live = AbortSignal::new();
        assert_eq!(
            sh("echo out; echo $ONLY", None, &live).unwrap(),
            "out\nmine\n"
        );
        assert_eq!(sh("true", None, &live).unwrap(), "(no output)");
        assert_eq!(
            sh("echo bad >&2; exit 3", None, &live).unwrap_err(),
            "bad\n\n\nCommand exited with code 3"
        );
        assert!(sh("kill -9 $$", None, &live)
            .unwrap_err()
            .ends_with("code 137"));
        assert_eq!(
            sh("env | grep -c HOME", None, &live)
                .unwrap_err()
                .lines()
                .next(),
            Some("0")
        );
    }

    #[test]
    fn a_background_process_does_not_hold_the_call() {
        let t = Instant::now();
        assert_eq!(
            sh("sleep 20 & echo hi", None, &AbortSignal::new()).unwrap(),
            "hi\n"
        );
        assert!(t.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_timeout_kills_the_tree_and_keeps_what_was_printed() {
        let t = Instant::now();
        let err = sh("echo a; sleep 20 | cat", Some(0.5), &AbortSignal::new()).unwrap_err();
        assert_eq!(err, "a\n\n\nCommand timed out after 0.5 seconds");
        assert!(t.elapsed() < Duration::from_secs(5));
        for bad in [0.0, -1.0, f64::NAN, 3e9] {
            assert!(timeout_of(Some(bad))
                .unwrap_err()
                .starts_with("Invalid timeout: "));
        }
    }

    #[test]
    fn a_timeout_after_the_shell_exited_says_both() {
        let cmd = "(while :; do echo x; sleep 0.02; done) & exit 0";
        let err = sh(cmd, Some(0.6), &AbortSignal::new()).unwrap_err();
        assert!(
            err.contains("The shell exited with code 0 after 0"),
            "{err}"
        );
    }

    #[test]
    fn stopping_the_turn_stops_the_command() {
        let abort = AbortSignal::new();
        let stop = abort.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            stop.abort();
        });
        let t = Instant::now();
        assert_eq!(sh("sleep 20", None, &abort).unwrap_err(), "Command aborted");
        assert!(t.elapsed() < Duration::from_secs(5));
    }

    /// Git Bash gets the command this way; any bash runs it the same.
    #[test]
    fn a_command_carried_in_the_environment_runs_whole() {
        let shell = Shell {
            bin: "bash".into(),
            transport: Transport::Env,
        };
        let env = BTreeMap::from([("PATH".to_string(), "/usr/bin:/bin".to_string())]);
        let out = command_line(&shell, "echo \"a b\"\necho ${PI_BASH_COMMAND-gone}", &env)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "a b\ngone\n");
    }
}
