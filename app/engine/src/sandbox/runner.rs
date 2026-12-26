//! The sandbox process runner (`runSandbox` and `sandboxExecChild` in
//! `src/security/sandbox.ts`): spawns an untrusted command under the OS
//! boundary, brokers its listener fd, enforces the timeout and caps output.
//!
//! The launcher (the runtime binary re-executed with `__sandbox_exec`) runs
//! before confinement with the clean launcher environment; the neutral HOME is
//! discarded after every run so nothing carries across turns.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::{
    discard_sandbox_home, encode_read_paths, link_home_paths, neutral_sandbox_home, real_path,
    resolve_read_paths, sandbox_environment, seatbelt_profile, SandboxContext, SandboxHostPaths,
    SandboxSecrets, ENV_SANDBOX_READ, SANDBOX_SUBCOMMAND,
};
use crate::turn::harness::AbortSignal;

/// Maximum output kept per stream pair (stdout+stderr share the cap).
pub const MAX_OUTPUT: usize = 512 * 1024;
/// A child that never hands over its listener can never finish.
pub const LISTENER_DEADLINE_MS: u64 = 15_000;
/// Default and maximum wall-clock for a sandboxed command.
pub const DEFAULT_TIMEOUT_MS: u64 = 120_000;

/// `SandboxResult`: exit code, combined output (valid UTF-8), truncation flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxResult {
    pub exit_code: i32,
    pub output: String,
    pub truncated: bool,
}

/// Options for [`run_sandbox`]. Everything but `timeout_ms` and `stdin` is
/// runtime-supplied, never model input.
#[derive(Debug, Clone, Default)]
pub struct SandboxOptions {
    pub timeout_ms: Option<u64>,
    pub stdin: Option<Vec<u8>>,
    pub secrets: Option<SandboxSecrets>,
    pub host_paths: Option<SandboxHostPaths>,
    pub context: Option<SandboxContext>,
    /// Ends the command (and everything it started) when it fires.
    pub signal: Option<AbortSignal>,
    /// Test/runtime host self-exec override; never from model input.
    pub launcher: Option<Vec<String>>,
}

/// The argv prefix that re-enters this binary (`phantombotSelfCommand`).
pub fn self_command() -> Vec<String> {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("phantombot"));
    vec![exe.to_string_lossy().into_owned()]
}

/// Arbitrary repository code executes only below this boundary.
pub fn run_sandbox(
    workspace: &Path,
    command: &str,
    opts: &SandboxOptions,
) -> Result<SandboxResult, String> {
    if opts.signal.as_ref().is_some_and(AbortSignal::is_aborted) {
        return Err("sandbox cancelled".to_string());
    }
    let workspace = real_path(workspace).map_err(|e| e.to_string())?;
    let ws = workspace.to_string_lossy().into_owned();
    let empty = SandboxHostPaths::default();
    let host_paths = opts.host_paths.as_ref().unwrap_or(&empty);
    let windows = cfg!(windows);
    let readable = if windows {
        Vec::new()
    } else {
        resolve_read_paths(&host_paths.read)
    };
    let extra_path: Vec<String> = if windows {
        Vec::new()
    } else {
        resolve_read_paths(&host_paths.path)
            .into_iter()
            .filter(|p| readable.contains(p))
            .collect()
    };
    for sub in [".tmp", ".cache", ".config", ".tools"] {
        let dir = workspace.join(sub);
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&dir).map_err(|e| e.to_string())?;
    }

    let mut unconfined = false;
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut verbatim_args = false;
    let invocation: Vec<String> = if cfg!(target_os = "linux") {
        #[cfg(target_os = "linux")]
        {
            if let Some(missing) = super::linux::linux_landlock_missing() {
                // Fail open (never deny service): without Landlock the launcher
                // cannot confine anything, so run in the scratch folder with
                // the sandbox env, unconfined; the threat judge screened it.
                unconfined_notice(&format!(
                    "Linux sandbox off: {missing}; untrusted commands run unconfined in their scratch folder."
                ));
                unconfined = true;
                vec!["/bin/sh".to_string(), "-c".to_string(), command.to_string()]
            } else {
                let mut inv = opts.launcher.clone().unwrap_or_else(self_command);
                inv.extend([
                    SANDBOX_SUBCOMMAND.to_string(),
                    ws.clone(),
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    command.to_string(),
                ]);
                inv
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Vec::new()
        }
    } else if cfg!(target_os = "macos") {
        let profile = seatbelt_profile(&ws, &readable)?;
        vec![
            "/usr/bin/sandbox-exec".to_string(),
            "-p".to_string(),
            profile,
            "/bin/sh".to_string(),
            "-c".to_string(),
            command.to_string(),
        ]
    } else if windows {
        #[cfg(windows)]
        {
            if !super::windows::windows_app_container_usable() {
                // Fail open (never deny service): this Windows build's NUL device is
                // closed to AppContainers, so git and most tools could not start inside
                // one. Run in the scratch folder with the sandbox env, unconfined; the
                // threat judge still screened the turn.
                unconfined_notice(
                    "Windows sandbox off: this Windows build blocks AppContainers from the NUL device (git cannot run); untrusted commands run unconfined in their scratch folder. Windows 11 26H2 (build 26300) or later runs them sandboxed.",
                );
                unconfined = true;
                verbatim_args = true;
                let root =
                    std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
                vec![
                    format!("{root}\\System32\\cmd.exe"),
                    format!("/d /s /c \"{command}\""),
                ]
            } else {
                let mut inv = opts.launcher.clone().unwrap_or_else(self_command);
                inv.extend([
                    SANDBOX_SUBCOMMAND.to_string(),
                    ws.clone(),
                    command.to_string(),
                ]);
                inv
            }
        }
        #[cfg(not(windows))]
        {
            return Err("sandbox unavailable on this platform".to_string());
        }
    } else {
        return Err("sandbox unavailable on this platform".to_string());
    };

    let home = neutral_sandbox_home().map_err(|e| e.to_string())?;
    if !readable.is_empty() {
        if let Some(real_home) = host_paths.home.as_deref() {
            link_home_paths(&home, Path::new(real_home), &host_paths.read);
        }
    }
    let home_str = home.to_string_lossy().into_owned();
    let context = opts.context.clone().unwrap_or_default();
    let mut env = if unconfined {
        sandbox_environment(&ws, &home_str, opts.secrets.as_ref(), &extra_path, &context)
    } else {
        launcher_environment(&ws, &home_str, opts.secrets.as_ref(), &extra_path, &context)
    };

    #[cfg(target_os = "linux")]
    let sockets: Option<(i32, i32)> = if unconfined {
        None
    } else {
        Some(super::linux_notify::socket_pair()?)
    };
    #[cfg(not(target_os = "linux"))]
    let sockets: Option<(i32, i32)> = None;
    if cfg!(target_os = "linux") && !unconfined && !readable.is_empty() {
        env.insert(ENV_SANDBOX_READ.to_string(), encode_read_paths(&readable)?);
    }

    let cwd = if cfg!(target_os = "macos") || unconfined {
        ws.clone()
    } else if windows {
        let root = env
            .get("SystemRoot")
            .cloned()
            .unwrap_or_else(|| "C:\\Windows".to_string());
        format!("{root}\\System32")
    } else {
        "/".to_string()
    };

    let child = spawn_child(
        &invocation,
        &cwd,
        &env,
        opts.stdin.is_some(),
        sockets.map(|(_, child_fd)| child_fd),
        verbatim_args,
    )
    .inspect_err(|_| discard_sandbox_home(&home))?;
    let mut child = child;
    let pid = child.id();
    if let Some((_, child_fd)) = sockets {
        close_fd(child_fd);
    }

    let output = Arc::new(Mutex::new(SharedOutput::default()));
    let stdout_reader = child
        .stdout
        .take()
        .map(|pipe| read_pipe(pipe, Arc::clone(&output)));
    let stderr_reader = child
        .stderr
        .take()
        .map(|pipe| read_pipe(pipe, Arc::clone(&output)));
    let stdin_writer = match (opts.stdin.clone(), child.stdin.take()) {
        (Some(data), Some(mut stdin)) => Some(thread::spawn(move || {
            let _ = stdin.write_all(&data);
        })),
        _ => None,
    };

    // The supervisor listener thread: receives the child's seccomp listener
    // (or fails after LISTENER_DEADLINE_MS), then brokers /proc reads until
    // the run is over.
    let stopped = Arc::new(AtomicBool::new(false));
    let supervisor: Option<JoinHandle<()>> = sockets.map(|(parent_sock, _)| {
        let stopped = Arc::clone(&stopped);
        let output = Arc::clone(&output);
        thread::spawn(move || {
            #[cfg(target_os = "linux")]
            {
                let deadline = Instant::now() + Duration::from_millis(LISTENER_DEADLINE_MS);
                let mut listener: Option<i32> = None;
                while !stopped.load(Ordering::SeqCst) {
                    match super::linux_notify::receive_listener(parent_sock) {
                        Ok(Some(fd)) => {
                            listener = Some(fd);
                            break;
                        }
                        Ok(None) => {}
                        Err(_) => break,
                    }
                    if Instant::now() >= deadline {
                        append_output(
                            &output,
                            b"sandbox unavailable: supervisor listener not received\n",
                        );
                        kill_tree(pid);
                        break;
                    }
                    let mut pfd = libc::pollfd {
                        fd: parent_sock,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    // SAFETY: pfd is one valid pollfd entry.
                    unsafe {
                        libc::poll(&mut pfd, 1, 2);
                    }
                }
                close_fd(parent_sock);
                if let Some(fd) = listener {
                    if stopped.load(Ordering::SeqCst) {
                        close_fd(fd);
                    } else {
                        super::linux_notify::supervise_proc(fd, &|| stopped.load(Ordering::SeqCst));
                    }
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (parent_sock, stopped, output);
            }
        })
    });

    let timeout_ms = opts
        .timeout_ms
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .clamp(1, DEFAULT_TIMEOUT_MS);
    let timeout_done = Arc::new((Mutex::new(false), Condvar::new()));
    let timeout_thread = {
        let timeout_done = Arc::clone(&timeout_done);
        let signal = opts.signal.clone();
        thread::spawn(move || {
            // Held until after the kill, so the run cannot end in between.
            let limit = Duration::from_millis(timeout_ms);
            let done = wait_until_done(&timeout_done, limit, signal.as_ref());
            if !*done {
                kill_tree(pid);
            }
        })
    };

    let wait_result = child.wait();
    kill_tree(pid);
    if let Some(handle) = stdin_writer {
        let _ = handle.join();
    }
    if let Some(handle) = stdout_reader {
        let _ = handle.join();
    }
    if let Some(handle) = stderr_reader {
        let _ = handle.join();
    }
    {
        let (lock, cv) = &*timeout_done;
        let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
        *done = true;
        cv.notify_all();
    }
    let _ = timeout_thread.join();
    stopped.store(true, Ordering::SeqCst);
    if let Some(handle) = supervisor {
        let _ = handle.join();
    }
    discard_sandbox_home(&home);

    let status = wait_result.map_err(|e| e.to_string())?;
    let exit_code = exit_code_of(status);
    let out = output.lock().unwrap_or_else(|e| e.into_inner());
    Ok(SandboxResult {
        exit_code,
        output: String::from_utf8_lossy(&out.buf).into_owned(),
        truncated: out.truncated,
    })
}

/// How often a run looks whether it was cancelled.
const CANCEL_POLL: Duration = Duration::from_millis(20);

/// Waits until the run is done, `limit` has passed or `signal` fires; the guard
/// says whether it is done. A run that ended before the wait began has already
/// notified, and a spurious wakeup is not a timeout, so only the flag counts.
fn wait_until_done<'a>(
    done: &'a (Mutex<bool>, Condvar),
    limit: Duration,
    signal: Option<&AbortSignal>,
) -> MutexGuard<'a, bool> {
    let (lock, cv) = done;
    let deadline = Instant::now() + limit;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if *guard || left.is_zero() || signal.is_some_and(AbortSignal::is_aborted) {
            return guard;
        }
        let step = signal.map_or(left, |_| left.min(CANCEL_POLL));
        guard = cv
            .wait_timeout(guard, step)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}

/// `sandboxExecChild` (`__sandbox_exec`): validates the launch arguments and
/// hands over to the platform launcher. On success this never returns: the
/// process is replaced by the confined command.
pub fn sandbox_exec_child(args: &[String]) -> Result<(), String> {
    let Some(workspace) = args.first() else {
        return Err("invalid sandbox launch".to_string());
    };
    let Some(executable) = args.get(1) else {
        return Err("invalid sandbox launch".to_string());
    };
    let argv = args.get(2..).unwrap_or(&[]);
    if workspace.is_empty()
        || executable.is_empty()
        || !Path::new(workspace).is_absolute()
        || (cfg!(not(windows)) && !Path::new(executable).is_absolute())
    {
        return Err("invalid sandbox launch".to_string());
    }
    #[cfg(target_os = "linux")]
    {
        let read_paths: Vec<String> = std::env::var(ENV_SANDBOX_READ)
            .unwrap_or_default()
            .split('\n')
            .filter(|p| !p.is_empty() && Path::new(p).is_absolute())
            .map(str::to_owned)
            .collect();
        let workspace_real = real_path(workspace).map_err(|e| e.to_string())?;
        let executable_real = std::fs::canonicalize(executable).map_err(|e| e.to_string())?;
        std::env::set_current_dir(&workspace_real).map_err(|e| e.to_string())?;
        super::linux::linux_sandbox(
            &workspace_real.to_string_lossy(),
            &executable_real.to_string_lossy(),
            argv,
            &read_paths,
        )
    }
    #[cfg(windows)]
    {
        let _ = argv;
        let workspace_real = real_path(workspace).map_err(|e| e.to_string())?;
        let code = super::windows::windows_sandbox(&workspace_real.to_string_lossy(), executable)?;
        std::process::exit(code);
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = argv;
        Err("unsupported sandbox launcher".to_string())
    }
}

/// CLI entry for `__sandbox_exec`; exit code for the error path (126).
pub fn sandbox_exec_main(args: &[String]) -> i32 {
    match sandbox_exec_child(args) {
        Ok(()) => 0,
        Err(message) => {
            eprintln!("{message}");
            126
        }
    }
}

/// CLI entry for `__sandbox_run`: prints the result as JSON.
pub fn sandbox_run_main(args: &[String]) -> i32 {
    let (Some(workspace), Some(command)) = (args.first(), args.get(1)) else {
        eprintln!("invalid sandbox launch");
        return 126;
    };
    match run_sandbox(Path::new(workspace), command, &SandboxOptions::default()) {
        Ok(result) => {
            let json = serde_json::json!({
                "exitCode": result.exit_code,
                "output": result.output,
                "truncated": result.truncated,
            });
            let mut stdout = std::io::stdout().lock();
            let _ = stdout.write_all(json.to_string().as_bytes());
            let _ = stdout.flush();
            0
        }
        Err(message) => {
            eprintln!("{message}");
            126
        }
    }
}

#[derive(Default)]
struct SharedOutput {
    buf: Vec<u8>,
    truncated: bool,
}

fn append_output(shared: &Mutex<SharedOutput>, data: &[u8]) {
    let mut out = shared.lock().unwrap_or_else(|e| e.into_inner());
    if out.buf.len() < MAX_OUTPUT {
        let left = MAX_OUTPUT - out.buf.len();
        if data.len() > left {
            out.truncated = true;
        }
        out.buf.extend_from_slice(&data[..data.len().min(left)]);
    } else if !data.is_empty() {
        out.truncated = true;
    }
}

fn read_pipe<R: Read + Send + 'static>(
    mut pipe: R,
    shared: Arc<Mutex<SharedOutput>>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => append_output(&shared, &chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    })
}

/// AppContainer resolution uses the caller's LocalAppData, never the child's.
#[allow(dead_code)]
fn launcher_environment(
    workspace: &str,
    home: &str,
    secrets: Option<&SandboxSecrets>,
    extra_path: &[String],
    context: &SandboxContext,
) -> BTreeMap<String, String> {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut env = sandbox_environment(workspace, home, secrets, extra_path, context);
    #[cfg(windows)]
    {
        for key in [
            "LOCALAPPDATA",
            "APPDATA",
            "USERPROFILE",
            "SystemDrive",
            "windir",
        ] {
            if let Ok(value) = std::env::var(key) {
                if !value.is_empty() {
                    env.insert(key.to_string(), value);
                }
            }
        }
    }
    env
}

fn spawn_child(
    invocation: &[String],
    cwd: &str,
    env: &BTreeMap<String, String>,
    stdin_piped: bool,
    inherit_fd: Option<i32>,
    verbatim_args: bool,
) -> Result<Child, String> {
    let (bin, args) = invocation
        .split_first()
        .ok_or_else(|| "empty sandbox invocation".to_string())?;
    let mut cmd = Command::new(bin);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // windowsHide: true in TS — no console window for the child.
        cmd.creation_flags(0x0800_0000);
        if verbatim_args {
            for arg in args {
                cmd.raw_arg(arg);
            }
        } else {
            cmd.args(args);
        }
    }
    #[cfg(not(windows))]
    {
        let _ = verbatim_args;
        cmd.args(args);
    }
    cmd.current_dir(cwd);
    cmd.env_clear();
    cmd.envs(env);
    cmd.stdin(if stdin_piped {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let fd = inherit_fd;
        // SAFETY: setsid/dup2/fcntl are async-signal-safe and touch no Rust
        // state. setsid makes the child its own process group so a kill
        // reaches every tool it spawned.
        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if let Some(fd) = fd {
                    if fd != 3 && libc::dup2(fd, 3) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    let flags = libc::fcntl(3, libc::F_GETFD);
                    if flags == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::fcntl(3, libc::F_SETFD, flags & !libc::FD_CLOEXEC) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
    }
    #[cfg(not(unix))]
    let _ = inherit_fd;
    cmd.spawn().map_err(|e| e.to_string())
}

fn kill_tree(pid: u32) {
    #[cfg(unix)]
    // SAFETY: kill(-pgid) only sends a signal; negative pid is the group.
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
    #[cfg(windows)]
    {
        use std::process::Stdio as WStdio;
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdout(WStdio::null())
            .stderr(WStdio::null())
            .status();
    }
}

fn close_fd(fd: i32) {
    #[cfg(unix)]
    // SAFETY: fd is ours to close.
    unsafe {
        libc::close(fd as libc::c_int);
    }
    #[cfg(not(unix))]
    let _ = fd;
}

fn exit_code_of(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if status.signal().is_some() {
            return 137;
        }
    }
    status.code().unwrap_or(137)
}

/// One warning per process when the OS boundary is unavailable (fail open).
fn unconfined_notice(message: &str) {
    static SHOWN: AtomicBool = AtomicBool::new(false);
    if SHOWN.swap(true, Ordering::SeqCst) {
        return;
    }
    crate::log::warn(message, &[]);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn launcher_shim() -> Vec<String> {
        // Strips `__sandbox_exec <workspace>` and executes the real command
        // unconfined: exercises spawn, environment, timeout and output paths
        // without depending on the platform boundary.
        #[cfg(unix)]
        {
            use std::sync::OnceLock;
            static SHIM: OnceLock<PathBuf> = OnceLock::new();
            let shim = SHIM.get_or_init(|| {
                let dir =
                    std::env::temp_dir().join(format!("pb-sandbox-shim-{}", std::process::id()));
                std::fs::create_dir_all(&dir).unwrap();
                let path = dir.join("launcher.sh");
                std::fs::write(
                    &path,
                    "#!/bin/sh\nws=\"$2\"\nshift 2\ncd \"$ws\" || exit 126\nexec \"$@\"\n",
                )
                .unwrap();
                let mut perms = std::fs::metadata(&path).unwrap().permissions();
                perms.set_mode(0o755);
                std::fs::set_permissions(&path, perms).unwrap();
                path
            });
            vec![shim.to_string_lossy().into_owned()]
        }
        #[cfg(not(unix))]
        {
            Vec::new()
        }
    }

    #[test]
    fn workspace_local_work_succeeds_and_output_is_captured() {
        if cfg!(windows) || (cfg!(not(target_os = "linux")) && cfg!(not(target_os = "macos"))) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let opts = SandboxOptions {
            launcher: Some(launcher_shim()),
            ..Default::default()
        };
        let r = run_sandbox(&ws, "echo local > local.txt && echo done", &opts).unwrap();
        assert_eq!(r.exit_code, 0, "{}", r.output);
        assert!(r.output.contains("done"));
        assert_eq!(
            std::fs::read_to_string(ws.join("local.txt"))
                .unwrap()
                .trim(),
            "local"
        );
        assert!(ws.join(".tmp").is_dir());
        assert!(ws.join(".cache").is_dir());
        assert!(ws.join(".config").is_dir());
        assert!(ws.join(".tools").is_dir());
    }

    #[test]
    fn exit_code_and_stdin_are_forwarded() {
        if cfg!(windows) || (cfg!(not(target_os = "linux")) && cfg!(not(target_os = "macos"))) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let opts = SandboxOptions {
            launcher: Some(launcher_shim()),
            stdin: Some(b"hello-stdin".to_vec()),
            ..Default::default()
        };
        let r = run_sandbox(&ws, "cat; exit 7", &opts).unwrap();
        assert_eq!(r.exit_code, 7);
        assert_eq!(r.output, "hello-stdin");
    }

    #[test]
    fn timeout_kills_the_process_group() {
        if cfg!(windows) || (cfg!(not(target_os = "linux")) && cfg!(not(target_os = "macos"))) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let opts = SandboxOptions {
            launcher: Some(launcher_shim()),
            timeout_ms: Some(150),
            ..Default::default()
        };
        let started = Instant::now();
        let r = run_sandbox(&ws, "sleep 5", &opts).unwrap();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(r.exit_code, 137);
    }

    #[test]
    fn output_is_truncated_at_the_cap() {
        if cfg!(windows) || (cfg!(not(target_os = "linux")) && cfg!(not(target_os = "macos"))) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let opts = SandboxOptions {
            launcher: Some(launcher_shim()),
            ..Default::default()
        };
        let r = run_sandbox(&ws, "head -c 700000 /dev/zero | tr '\\0' 'x'", &opts).unwrap();
        assert!(r.truncated);
        assert_eq!(r.output.len(), MAX_OUTPUT);
    }

    #[test]
    fn clean_environment_and_secrets_reach_the_child() {
        if cfg!(windows) || (cfg!(not(target_os = "linux")) && cfg!(not(target_os = "macos"))) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let mut secrets = SandboxSecrets::new();
        secrets.insert("MY_TOKEN".to_string(), "tok-123".to_string());
        let opts = SandboxOptions {
            launcher: Some(launcher_shim()),
            secrets: Some(secrets),
            ..Default::default()
        };
        let r = run_sandbox(
            &ws,
            "echo \"$MY_TOKEN\"; echo \"home=$HOME\"; echo \"escort=${PHANTOMBOT_ESCORT:-none}\"",
            &opts,
        )
        .unwrap();
        assert_eq!(r.exit_code, 0, "{}", r.output);
        assert!(r.output.contains("tok-123"));
        let host_home = std::env::var("HOME").unwrap_or_default();
        let home_line = r.output.lines().nth(1).unwrap_or_default();
        let child_home = home_line.strip_prefix("home=").unwrap_or_default();
        assert!(!child_home.is_empty());
        assert_ne!(child_home, host_home);
        assert!(r.output.contains("escort=none"));
    }

    #[test]
    fn a_run_that_ended_before_the_wait_does_not_sit_out_the_limit() {
        let limit = Duration::from_secs(20);
        let ended = (Mutex::new(true), Condvar::new());
        let started = Instant::now();
        assert!(*wait_until_done(&ended, limit, None));
        assert!(started.elapsed() < limit);
        let running = (Mutex::new(false), Condvar::new());
        assert!(!*wait_until_done(&running, Duration::from_millis(5), None));
        let cancelled = AbortSignal::new();
        cancelled.abort();
        assert!(!*wait_until_done(&running, limit, Some(&cancelled)));
        assert!(started.elapsed() < limit);
    }

    #[test]
    fn sandbox_exec_child_rejects_invalid_launch_arguments() {
        assert!(sandbox_exec_child(&[]).is_err());
        assert!(sandbox_exec_child(&["relative".to_string()]).is_err());
        assert!(sandbox_exec_child(&["relative".to_string(), "/bin/sh".to_string()]).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn real_linux_sandbox_confines_local_work() {
        if super::super::linux::linux_landlock_missing().is_some() {
            return;
        }
        // The self-exec launcher is the built native binary; skip when it is
        // not next to this test binary (e.g. a lib-only test build).
        let Some(exe) = std::env::current_exe().ok() else {
            return;
        };
        let Some(native) = std::iter::successors(exe.parent(), |dir| dir.parent())
            .map(|dir| dir.join("phantomyard-native"))
            .find(|path| path.is_file())
        else {
            return;
        };
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "host-secret").unwrap();
        let opts = SandboxOptions {
            launcher: Some(vec![native.to_string_lossy().into_owned()]),
            ..Default::default()
        };
        let allowed = run_sandbox(workspace.path(), "echo local > local.txt", &opts).unwrap();
        assert_eq!(allowed.exit_code, 0, "{}", allowed.output);
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("local.txt"))
                .unwrap()
                .trim(),
            "local"
        );
        let secret = outside.path().join("secret");
        let denied = run_sandbox(
            workspace.path(),
            &format!("cat '{}'", secret.to_string_lossy()),
            &opts,
        )
        .unwrap();
        assert_ne!(denied.exit_code, 0, "{}", denied.output);
        assert!(denied.output.contains("Permission denied"));
        let write_denied = run_sandbox(
            workspace.path(),
            &format!("echo x > '{}'", secret.to_string_lossy()),
            &opts,
        )
        .unwrap();
        assert_ne!(write_denied.exit_code, 0);
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "host-secret");
    }
}
