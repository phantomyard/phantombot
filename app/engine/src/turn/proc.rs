//! A real child process as the harness runner sees it
//! (src/lib/processGroup.ts: `spawnInNewSession` + the `KillTarget` surface).
//!
//! The child is started in its OWN session (`setsid`), so its pid is also its
//! process group and a kill reaches every tool it spawned. The runner thread
//! drives stdin/stdout/stderr; the kill coordinator signals the group through
//! [`KillTarget::signal_group`] from its timer thread.

use std::io::{self, Read, Write};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use crate::turn::killer::KillTarget;
use crate::turn::runner::{ExitInfo, HarnessProcess};

/// The child's stdio plus its exit wait, wrapped for the harness runner.
pub struct SpawnedProcess {
    pid: u32,
    child: Mutex<Option<Child>>,
    exited: AtomicBool,
    stdin: Mutex<Option<ChildStdin>>,
    stdout: Mutex<ChildStdout>,
    stderr: Mutex<ChildStderr>,
    exit: Mutex<Option<ExitInfo>>,
}

/// Spawn a command in a new session with piped stdio (`spawnInNewSession`).
///
/// `cwd` defaults to inherited; env is passed explicitly (the caller has
/// already built the filtered, persona-scoped map).
pub fn spawn_in_new_session(
    argv: &[String],
    cwd: Option<&std::path::Path>,
    env: &std::collections::BTreeMap<String, String>,
) -> io::Result<SpawnedProcess> {
    let (bin, args) = argv
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty argv"))?;
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .envs(env);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and touches no Rust state.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let mut child = cmd.spawn()?;
    let pid = child.id();
    let stdin = child.stdin.take();
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    Ok(SpawnedProcess {
        pid,
        child: Mutex::new(Some(child)),
        exited: AtomicBool::new(false),
        stdin: Mutex::new(stdin),
        stdout: Mutex::new(stdout),
        stderr: Mutex::new(stderr),
        exit: Mutex::new(None),
    })
}

/// Rust's `ExitStatus` as the runner's `ExitInfo`: code plus signal name.
#[cfg(unix)]
fn exit_info(status: std::process::ExitStatus) -> ExitInfo {
    use std::os::unix::process::ExitStatusExt;
    if let Some(sig) = status.signal() {
        return ExitInfo {
            code: 128 + sig,
            signal: Some(signal_name(sig)),
        };
    }
    ExitInfo {
        code: status.code().unwrap_or(0),
        signal: None,
    }
}

#[cfg(not(unix))]
fn exit_info(status: std::process::ExitStatus) -> ExitInfo {
    ExitInfo {
        code: status.code().unwrap_or(0),
        signal: None,
    }
}

#[cfg(unix)]
fn signal_name(sig: i32) -> String {
    match sig {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        4 => "SIGILL",
        6 => "SIGABRT",
        8 => "SIGFPE",
        9 => "SIGKILL",
        11 => "SIGSEGV",
        13 => "SIGPIPE",
        14 => "SIGALRM",
        15 => "SIGTERM",
        other => return format!("SIG{other}"),
    }
    .to_string()
}

impl KillTarget for SpawnedProcess {
    fn pid(&self) -> Option<u32> {
        Some(self.pid)
    }

    fn has_exited(&self) -> bool {
        if self.exited.load(Ordering::SeqCst) {
            return true;
        }
        // Opportunistically reap a child that already ended. Never block on a
        // running one: `try_lock` is a miss while the runner thread waits.
        if let Ok(mut guard) = self.child.try_lock() {
            if let Some(child) = guard.as_mut() {
                if let Ok(Some(status)) = child.try_wait() {
                    let info = exit_info(status);
                    *self.exit.lock().unwrap() = Some(info);
                    *guard = None;
                    self.exited.store(true, Ordering::SeqCst);
                    return true;
                }
            }
        }
        false
    }

    fn signal_group(&self, graceful: bool) -> bool {
        if self.exited.load(Ordering::SeqCst) {
            return false;
        }
        #[cfg(unix)]
        {
            // Negative pid = the whole process group (setsid made it one).
            let sig = if graceful {
                libc::SIGTERM
            } else {
                libc::SIGKILL
            };
            // SAFETY: plain syscall; no Rust state touched.
            let rc = unsafe { libc::kill(-(self.pid as i32), sig) };
            if rc == 0 {
                return true;
            }
            // ESRCH (or any error): the group is already gone.
            false
        }
        #[cfg(not(unix))]
        {
            let mut guard = self.child.lock().unwrap();
            match guard.as_mut() {
                Some(child) => child.kill().is_ok(),
                None => false,
            }
        }
    }
}

impl HarnessProcess for SpawnedProcess {
    fn write_stdin(&self, data: &[u8]) -> io::Result<()> {
        let mut guard = self.stdin.lock().unwrap();
        if let Some(stdin) = guard.as_mut() {
            stdin.write_all(data)?;
            stdin.flush()
        } else {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "stdin closed"))
        }
    }

    fn close_stdin(&self) {
        // Dropping the pipe gives the child EOF.
        *self.stdin.lock().unwrap() = None;
    }

    fn read_stdout(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.stdout.lock().unwrap().read(buf)
    }

    fn read_stderr(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.stderr.lock().unwrap().read(buf)
    }

    fn wait(&self) -> ExitInfo {
        if let Some(info) = self.exit.lock().unwrap().clone() {
            self.exited.store(true, Ordering::SeqCst);
            return info;
        }
        let child = self.child.lock().unwrap().take();
        let info = match child {
            Some(mut child) => match child.wait() {
                Ok(status) => exit_info(status),
                Err(_) => ExitInfo {
                    code: -1,
                    signal: None,
                },
            },
            None => self.exit.lock().unwrap().clone().unwrap_or(ExitInfo {
                code: 0,
                signal: None,
            }),
        };
        *self.exit.lock().unwrap() = Some(info.clone());
        self.exited.store(true, Ordering::SeqCst);
        info
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::time::{Duration, Instant};

    fn sh(script: &str) -> Vec<String> {
        vec!["/bin/sh".into(), "-c".into(), script.into()]
    }

    fn env() -> BTreeMap<String, String> {
        BTreeMap::new()
    }

    #[test]
    fn reads_stdout_stderr_and_exit_code() {
        let p =
            spawn_in_new_session(&sh("printf out; printf err >&2; exit 3"), None, &env()).unwrap();
        let mut out = vec![0u8; 16];
        let mut err = vec![0u8; 16];
        let n = p.read_stdout(&mut out).unwrap();
        let m = p.read_stderr(&mut err).unwrap();
        assert_eq!(&out[..n], b"out");
        assert_eq!(&err[..m], b"err");
        let info = p.wait();
        assert_eq!(info.code, 3);
        assert_eq!(info.signal, None);
        assert!(p.has_exited());
    }

    #[test]
    fn writes_stdin_and_closes() {
        let p = spawn_in_new_session(&sh("cat"), None, &env()).unwrap();
        p.write_stdin(b"hello").unwrap();
        p.close_stdin();
        let mut out = vec![0u8; 16];
        let n = p.read_stdout(&mut out).unwrap();
        assert_eq!(&out[..n], b"hello");
        assert_eq!(p.wait().code, 0);
    }

    #[test]
    fn group_kill_terminates_child_and_its_tools() {
        // The child spawns a grandchild that ignores nothing; SIGTERM to the
        // group must end both.
        let p = spawn_in_new_session(&sh("sleep 30 & sleep 30; wait"), None, &env()).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert!(!p.has_exited());
        assert!(p.signal_group(true));
        let start = Instant::now();
        while !p.has_exited() && start.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(p.has_exited());
        let info = p.wait();
        assert_eq!(info.signal.as_deref(), Some("SIGTERM"));
    }

    #[test]
    fn group_sigkill_reaches_terminating_child() {
        let p = spawn_in_new_session(&sh("sleep 30"), None, &env()).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        assert!(p.signal_group(false));
        let start = Instant::now();
        while !p.has_exited() && start.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let info = p.wait();
        assert_eq!(info.signal.as_deref(), Some("SIGKILL"));
    }

    #[test]
    fn spawn_failure_is_an_error() {
        let r = spawn_in_new_session(&["/definitely/missing/binary".into()], None, &env());
        assert!(r.is_err());
    }
}
