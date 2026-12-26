#![allow(dead_code)] // wired into `phantombot tick` with the wake driver

//! `phantombot tick` Phase B helpers (src/cli/tick.ts): the command-task
//! runner, the minimal command env, the wake-child env and the dispatch plan.
//!
//! The tick parent is lock-free once selection has claimed the rows. Command
//! tasks run in-process and serially here; agent wakes go out as detached
//! children carrying the TASK persona's identity and none of this process's
//! vault-injected secrets.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::tick::append_command_output;
use crate::log;
use crate::turn::env::NON_INTERACTIVE_ENV;
use serde_json::Value;

/// Marks a command task's env: `task add --trusted` refuses it, so content a
/// checker read can never mint a trusted wake (`COMMAND_TASK_ENV_VAR`).
pub const COMMAND_TASK_ENV_VAR: &str = "PHANTOMBOT_COMMAND_TASK";

/// `buildCommandEnv`'s host allowlist (POSIX half; the Windows additions are
/// appended under `cfg(windows)`).
pub const COMMAND_ENV_ALLOWLIST: [&str; 13] = [
    "HOME",
    "PATH",
    "SHELL",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "TMPDIR",
    "TEMP",
    "TMP",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
];

#[cfg(windows)]
const WINDOWS_ENV_ALLOWLIST: [&str; 8] = [
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "SystemRoot",
    "SystemDrive",
    "ComSpec",
    "PATHEXT",
    "Path",
];

/// `__sandbox_run`-style result of one command-backed task fire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandResult {
    pub exit_code: i32,
    pub output: String,
}

/// `buildCommandEnv`: the minimal environment a command-backed task gets.
///
/// * Ambient host allowlist plus the non-interactive defaults.
/// * `PHANTOMBOT_PERSONA` is ALWAYS the task's persona (#505), overriding any
///   ambient value the tick process itself carries.
/// * `PHANTOMBOT_COMMAND_TASK=1` marks the env as a poller's.
/// * Each requested secret resolves from the TASK persona's vault first
///   (`secret_from_vault`); the ambient env stands in only when the key was
///   never injected from a vault, or when it was injected from THIS persona's
///   own vault (`vault_loaded_persona_dir`).
pub fn build_command_env(
    ambient: &BTreeMap<String, String>,
    persona: &str,
    secret_names: &[String],
    vault_tracked: &[String],
    vault_loaded_persona_dir: bool,
    secret_from_vault: &mut dyn FnMut(&str) -> Option<String>,
) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in NON_INTERACTIVE_ENV {
        env.insert(k.to_string(), v.to_string());
    }
    for name in COMMAND_ENV_ALLOWLIST {
        if let Some(v) = ambient.get(name) {
            env.insert(name.to_string(), v.clone());
        }
    }
    #[cfg(windows)]
    for name in WINDOWS_ENV_ALLOWLIST {
        if let Some(v) = ambient.get(name) {
            env.insert(name.to_string(), v.clone());
        }
    }
    // Owner persona wins over an ambient PHANTOMBOT_PERSONA.
    env.insert("PHANTOMBOT_PERSONA".into(), persona.to_string());
    env.insert(COMMAND_TASK_ENV_VAR.into(), "1".into());
    if !env.contains_key("PATH") {
        #[cfg(not(windows))]
        env.insert("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into());
    }
    for name in secret_names {
        if let Some(v) = secret_from_vault(name) {
            env.insert(name.clone(), v);
            continue;
        }
        if let Some(v) = ambient.get(name) {
            let was_vault_injected = vault_tracked.iter().any(|k| k == name);
            if !was_vault_injected || vault_loaded_persona_dir {
                env.insert(name.clone(), v.clone());
            }
        }
    }
    env
}

/// `wakeChildEnv`: the parent's env minus every key THIS process injected
/// from a vault, plus the TASK persona's identity. A vault-injected foreign
/// secret inherited here would shadow the task persona's own value; scrubbing
/// it gives the child clean provenance to bootstrap its own vault.
pub fn wake_child_env(
    ambient: &BTreeMap<String, String>,
    vault_tracked: &[String],
    persona: &str,
) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in NON_INTERACTIVE_ENV {
        env.insert(k.to_string(), v.to_string());
    }
    for (k, v) in ambient {
        env.insert(k.clone(), v.clone());
    }
    for key in vault_tracked {
        env.remove(key);
    }
    env.insert("PHANTOMBOT_PERSONA".into(), persona.to_string());
    env
}

/// `spawnWakeChild`'s dispatch decision (issue #631 / #672).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakePlan {
    /// Plain detached child (launchd, Windows, non-systemd Linux, or a tick
    /// not running inside a unit).
    Plain,
    /// `systemd-run --user --scope --collect`, so the wake outlives the tick
    /// unit's control group.
    Scoped,
    /// Inside the tick unit with no user bus: a plain child would be killed
    /// with the unit, so refuse loudly (the claim is released, task stays due).
    RefuseNoBus,
}

/// `systemdScopeAvailable` + `runningInsideUnit` + the bus preflight.
pub fn wake_plan(systemd_booted: bool, in_unit: bool, user_bus: bool) -> WakePlan {
    let systemd_scope_available = cfg!(target_os = "linux") && systemd_booted;
    if !systemd_scope_available || !in_unit {
        return WakePlan::Plain;
    }
    if !user_bus {
        return WakePlan::RefuseNoBus;
    }
    WakePlan::Scoped
}

/// The argv a scoped wake hands to `systemd-run` (after the scope flags).
pub fn wake_child_args(task_id: i64) -> Vec<String> {
    vec![
        "tick".to_string(),
        "--run-task".to_string(),
        task_id.to_string(),
    ]
}

/// `systemd-run` argv for a scoped wake: `--unit=phantombot-wake-<id>-<now>`.
pub fn scoped_wake_argv(self_cmd: &str, task_id: i64, now_ms: i64) -> Vec<String> {
    let mut argv = vec![
        "--user".to_string(),
        "--scope".to_string(),
        "--collect".to_string(),
        format!("--unit=phantombot-wake-{task_id}-{now_ms}"),
        self_cmd.to_string(),
    ];
    argv.extend(wake_child_args(task_id));
    argv
}

/// `SELFTEST_CREATED_BY`: `created_by` stamp of the scheduler selftest row.
pub const SELFTEST_CREATED_BY: &str = "selftest";

/// `SELFTEST_PROMPT`: the selftest's prompt — a constant authored by the
/// runtime, never by a caller.
pub const SELFTEST_PROMPT: &str = "This is a phantombot scheduler selftest. Reply with only: 'SELFTEST OK — ' followed by the current time. Then exit.";

/// `isSystemTask`: a row the runtime authored itself — the ONLY exemption
/// from the threat judge on the tick path. Deliberately a closed, exact
/// match, not a flag: the row must carry the runtime's own `created_by`
/// stamp AND the runtime's own byte-identical prompt (and no command). A
/// task row can never claim the exemption with values it chose.
pub fn is_system_task(t: &super::store::Task) -> bool {
    t.created_by == SELFTEST_CREATED_BY
        && t.prompt == SELFTEST_PROMPT
        && t.command
            .as_deref()
            .map(|c| c.trim().is_empty())
            .unwrap_or(true)
}

/// Process-group signal (`signalProcessGroup`): POSIX signals `-pid`; ESRCH
/// (already gone) answers false. Windows degrades to a single-pid kill.
pub fn signal_process_group(pid: u32, signal: i32) -> bool {
    #[cfg(unix)]
    {
        let rc = unsafe { libc::kill(-(pid as i32), signal) };
        if rc == 0 {
            return true;
        }
        let err = std::io::Error::last_os_error();
        err.raw_os_error() != Some(libc::ESRCH)
    }
    #[cfg(not(unix))]
    {
        let _ = signal;
        let _ = pid;
        false
    }
}

/// Signal a group without a process-group syscall: used on Windows where the
/// runner falls back to killing the direct child.
fn kill_direct(child: &mut std::process::Child) {
    let _ = child.kill();
}

/// `runCommandTask`: one command-backed fire in a fresh process group.
///
/// The command runs via the platform shell with piped stdout/stderr; output is
/// accumulated with the same 1900+1900 head/tail truncation as the TS runner.
/// On timeout the whole process group gets SIGTERM, then SIGKILL after 3 s,
/// and the result is exit 124 with `\nERROR: command timed out` appended.
pub fn run_command_task(
    command: &str,
    timeout_ms: u64,
    cwd: &Path,
    env: &BTreeMap<String, String>,
) -> CommandResult {
    #[cfg(windows)]
    let mut cmd = {
        let mut c = std::process::Command::new("cmd");
        c.arg("/C").arg(command);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = std::process::Command::new("sh");
        c.arg("-c").arg(command);
        c
    };

    cmd.current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own process group so a timeout reaps the whole descendant tree.
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            return CommandResult {
                exit_code: 1,
                output: e.to_string(),
            };
        }
    };
    let pid = child.id();

    let output = Arc::new(Mutex::new(String::new()));
    let mut readers = Vec::new();
    if let Some(mut out) = child.stdout.take() {
        let sink = Arc::clone(&output);
        readers.push(std::thread::spawn(move || read_loop(&mut out, sink)));
    }
    if let Some(mut err) = child.stderr.take() {
        let sink = Arc::clone(&output);
        readers.push(std::thread::spawn(move || read_loop(&mut err, sink)));
    }

    let started = Instant::now();
    let deadline = Duration::from_millis(timeout_ms);
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(_) => break None,
        }
        if started.elapsed() >= deadline {
            timed_out = true;
            #[cfg(unix)]
            {
                if pid > 0 {
                    // SIGTERM the group, escalate to SIGKILL after 3 s.
                    signal_process_group(pid, libc::SIGTERM);
                    let grace = Instant::now();
                    let mut reaped = false;
                    while grace.elapsed() < Duration::from_secs(3) {
                        if let Ok(Some(_)) = child.try_wait() {
                            reaped = true;
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    if !reaped {
                        signal_process_group(pid, libc::SIGKILL);
                    }
                } else {
                    kill_direct(&mut child);
                }
            }
            #[cfg(not(unix))]
            {
                let _ = pid;
                kill_direct(&mut child);
            }
            break child.wait().ok();
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    for r in readers {
        let _ = r.join();
    }
    let mut text = output.lock().unwrap().clone();

    if timed_out {
        text = append_command_output(&text, "\nERROR: command timed out");
        return CommandResult {
            exit_code: 124,
            output: text,
        };
    }

    match status {
        Some(status) => {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                if let Some(sig) = status.signal() {
                    text = append_command_output(
                        &text,
                        &format!("\nterminated by {}", signal_name(sig)),
                    );
                    return CommandResult {
                        exit_code: 128,
                        output: text,
                    };
                }
            }
            CommandResult {
                exit_code: status.code().unwrap_or(0),
                output: text,
            }
        }
        None => CommandResult {
            exit_code: 1,
            output: text,
        },
    }
}

fn read_loop(reader: &mut dyn Read, sink: Arc<Mutex<String>>) {
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let chunk = String::from_utf8_lossy(&buf[..n]).into_owned();
                let mut guard = sink.lock().unwrap();
                let next = append_command_output(&guard, &chunk);
                *guard = next;
            }
        }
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

/// `spawnWakeChild`'s policy/claim surface. `Send + Sync` so the scope-exit
/// watcher (which runs on a monitor thread after the tick returned) can use
/// it; every touch is guarded by [`WakeClaims::store_open`] because the
/// parent closes the store as soon as the tick finishes (#671).
pub trait WakeClaims: Send + Sync {
    fn store_open(&self) -> bool;
    /// `adoptClaimPid`: re-point the claim at the child's pid.
    fn adopt(&self, task_id: i64, pid: i32);
    /// `releaseClaim`: the dispatch failed, so the task stays due.
    fn release(&self, task_id: i64);
}

/// The stderr sink for the refusal lines (`opts.err` in TypeScript).
pub trait WakeErrSink: Send + Sync {
    fn line(&self, text: &str);
}

/// Real stderr — the tick unit's journal / launchd StandardErrorPath.
pub struct StderrWakeSink;

impl WakeErrSink for StderrWakeSink {
    fn line(&self, text: &str) {
        let mut err = std::io::stderr().lock();
        let _ = err.write_all(text.as_bytes());
    }
}

/// `spawnWakeChild`'s spawn seam: the real `spawn` satisfies it, and tests
/// substitute a fake without dragging in the full ChildProcess surface.
pub trait WakeSpawner {
    /// Start the child. `on_exit` runs when it exits (a monitor thread in the
    /// real spawner; tests fire it themselves). `Err` is Node's `error` event
    /// (the spawn itself failed), carrying the message.
    fn spawn(
        &mut self,
        cmd: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        on_exit: Box<dyn FnOnce(Option<i32>) + Send>,
    ) -> Result<Option<u32>, String>;

    /// Block until a scoped child no longer depends on this process: it has
    /// left our control group, or it has exited and `on_exit` has returned.
    fn wait_detached(&mut self, pid: u32) -> Detached;
}

/// How [`WakeSpawner::wait_detached`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Detached {
    /// In its own control group: this process may exit.
    Moved,
    /// Already gone, and its exit callback has run.
    Exited,
    /// Still in our control group when the bound ran out.
    TimedOut,
    /// Our own control group cannot be read, so a move cannot be seen.
    Unknown,
}

/// Upper bound on [`WakeSpawner::wait_detached`]. The move normally takes
/// tens of milliseconds; a stuck user bus must not hold the tick for ever.
const DETACH_TIMEOUT: Duration = Duration::from_secs(10);
const DETACH_POLL: Duration = Duration::from_millis(10);

/// Poll until the child's control group differs from `own`, or `exited`
/// answers. `cgroup` is `None` when it cannot be read (the child is going
/// away), which is never taken as a move.
fn poll_detached(
    own: &str,
    mut cgroup: impl FnMut() -> Option<String>,
    exited: &std::sync::mpsc::Receiver<()>,
    timeout: Duration,
) -> Detached {
    use std::sync::mpsc::RecvTimeoutError;
    let deadline = Instant::now() + timeout;
    loop {
        if cgroup().is_some_and(|c| c != own) {
            return Detached::Moved;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Detached::TimedOut;
        }
        match exited.recv_timeout(left.min(DETACH_POLL)) {
            Err(RecvTimeoutError::Timeout) => {}
            Ok(()) | Err(RecvTimeoutError::Disconnected) => return Detached::Exited,
        }
    }
}

/// `/proc/<pid>/cgroup` of a live process; `None` once it is gone or a zombie
/// (whose control group no longer says anything about the wake).
fn live_cgroup(pid: u32) -> Option<String> {
    let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let state = stat.rsplit_once(')')?.1.trim_start().chars().next()?;
    (!matches!(state, 'Z' | 'X')).then_some(cgroup)
}

/// The real detached spawn: stdin null, stdout/stderr inherited (so the
/// wake's structured logs land in the tick unit's journal), its own process
/// group. The parent waits only in [`WakeSpawner::wait_detached`].
#[derive(Default)]
pub struct ProcessWakeSpawner {
    /// Per child: disconnects once it was reaped and `on_exit` returned.
    exits: BTreeMap<u32, std::sync::mpsc::Receiver<()>>,
}

impl WakeSpawner for ProcessWakeSpawner {
    fn spawn(
        &mut self,
        cmd: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        on_exit: Box<dyn FnOnce(Option<i32>) + Send>,
    ) -> Result<Option<u32>, String> {
        let mut c = std::process::Command::new(cmd);
        c.args(args)
            .env_clear()
            .envs(env)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            c.process_group(0);
        }
        let mut child = c.spawn().map_err(|e| e.to_string())?;
        let pid = child.id();
        let (done, exited) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let code = child.wait().ok().and_then(|s| s.code());
            on_exit(code);
            drop(done);
        });
        self.exits.insert(pid, exited);
        Ok(Some(pid))
    }

    fn wait_detached(&mut self, pid: u32) -> Detached {
        let Some(exited) = self.exits.get(&pid) else {
            return Detached::Exited;
        };
        // Without our own control group there is nothing to compare with, so
        // waiting out the bound would only stall the tick.
        let Ok(own) = std::fs::read_to_string("/proc/self/cgroup") else {
            return Detached::Unknown;
        };
        poll_detached(&own, || live_cgroup(pid), exited, DETACH_TIMEOUT)
    }
}

/// Everything one [`spawn_wake_child`] dispatch needs.
pub struct WakeChildOpts<'a> {
    pub task: &'a super::store::Task,
    pub err: &'a Arc<dyn WakeErrSink>,
    pub claims: &'a Arc<dyn WakeClaims>,
    pub spawner: &'a mut dyn WakeSpawner,
    pub env: BTreeMap<String, String>,
    /// `tickSelfCommand`: the binary and its leading args (`["tick"]`).
    pub self_cmd: (String, Vec<String>),
    pub user_bus: bool,
    pub systemd_booted: bool,
    pub in_unit: bool,
    /// `runTick`'s per-tick refusal dedupe flag (#672 review).
    pub refusal_dedupe: Option<&'a mut bool>,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
}

/// `spawnWakeChild` (issue #631): dispatch one agent wake as a detached child
/// and re-point its claim at the runner.
///
/// On Linux inside a systemd unit the child launches through
/// `systemd-run --user --scope --collect` so it outlives the tick oneshot's
/// control group; everywhere else a plain detached spawn survives its parent.
/// `systemd-run` starts INSIDE that control group and only then asks systemd
/// to move it, so the dispatch waits for the move: when the tick exits first,
/// systemd kills the wake together with the unit.
/// Inside the unit with no user bus the dispatch is REFUSED (#672) and the
/// claim released so the task stays due.
pub fn spawn_wake_child(o: &mut WakeChildOpts) {
    let mut args = o.self_cmd.1.clone();
    args.push("--run-task".to_string());
    args.push(o.task.id.to_string());
    let task_id = o.task.id;
    let persona = o.task.persona.clone();
    let plan = wake_plan(o.systemd_booted, o.in_unit, o.user_bus);
    let retried_plain = Arc::new(std::sync::atomic::AtomicBool::new(false));

    match plan {
        WakePlan::Plain => {
            spawn_plain(o, task_id, &persona, &args, &retried_plain);
        }
        WakePlan::RefuseNoBus => {
            let first = o.refusal_dedupe.as_deref().map(|l| !*l).unwrap_or(true);
            if let Some(flag) = o.refusal_dedupe.as_deref_mut() {
                *flag = true;
            }
            if first {
                log::error(
                    "tick: no systemd user bus — agent wake NOT dispatched",
                    &[
                        ("taskId", Value::from(task_id)),
                        ("persona", Value::from(persona.clone())),
                        (
                            "hint",
                            Value::from(
                                "run `loginctl enable-linger <user>` so `systemd-run --user` has a bus",
                            ),
                        ),
                    ],
                );
                o.err.line(&format!(
                    "tick: task {task_id} ({persona}) NOT dispatched — no systemd user bus for this account; run `loginctl enable-linger <user>` (doctor surfaces this too)\n"
                ));
            } else {
                o.err.line(&format!(
                    "tick: task {task_id} ({persona}) NOT dispatched — no systemd user bus (same cause as above)\n"
                ));
            }
            if o.claims.store_open() {
                o.claims.release(task_id);
            }
        }
        WakePlan::Scoped => {
            let spawned_at = (o.now)();
            let argv = scoped_wake_argv(&o.self_cmd.0, task_id, (o.now)());
            let err = o.err.clone();
            let claims = o.claims.clone();
            let retried = retried_plain.clone();
            let now = o.now.clone();
            let exit_persona = persona.clone();
            let on_exit: Box<dyn FnOnce(Option<i32>) + Send> = Box::new(move |code| {
                let persona = exit_persona;
                if retried.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                let Some(code) = code else { return };
                if code == 0 {
                    return;
                }
                // A scope that DID materialise can exit non-zero later — the
                // wake failing while the tick dispatches a later task. Past
                // the ~2 s window the exit is the wake's own outcome.
                if (now)() - spawned_at > 2000 {
                    log::warn(
                        "tick: systemd-run scope exited non-zero after the dispatch window — treating it as the wake's own exit",
                        &[
                            ("taskId", Value::from(task_id)),
                            ("persona", Value::from(persona.clone())),
                            ("exitCode", Value::from(code)),
                        ],
                    );
                    return;
                }
                log::error(
                    "tick: systemd-run scope exited early — agent wake NOT dispatched",
                    &[
                        ("taskId", Value::from(task_id)),
                        ("persona", Value::from(persona.clone())),
                        ("exitCode", Value::from(code)),
                        (
                            "hint",
                            Value::from(
                                "run `loginctl enable-linger <user>` so `systemd-run --user` has a bus",
                            ),
                        ),
                    ],
                );
                err.line(&format!(
                    "tick: task {task_id} ({persona}) NOT dispatched — systemd-run scope exited early (code {code}); run `loginctl enable-linger <user>`\n"
                ));
                if claims.store_open() {
                    claims.release(task_id);
                }
            });
            match o.spawner.spawn("systemd-run", &argv, &o.env, on_exit) {
                Ok(pid) => {
                    adopt_pid(o.claims, task_id, pid);
                    if let Some(pid) = pid {
                        let end = o.spawner.wait_detached(pid);
                        if end == Detached::Exited {
                            // Its exit callback has already reported how.
                            return;
                        }
                        if end == Detached::TimedOut {
                            log::warn(
                                "tick: wake child still in the tick's control group — it may be killed when the tick exits",
                                &[
                                    ("taskId", Value::from(task_id)),
                                    ("persona", Value::from(persona.clone())),
                                    ("pid", Value::from(pid)),
                                ],
                            );
                        }
                    }
                    log::info(
                        "tick: wake child dispatched",
                        &[
                            ("taskId", Value::from(task_id)),
                            ("persona", Value::from(persona)),
                            ("scoped", Value::from(true)),
                        ],
                    );
                }
                Err(msg) => {
                    // systemd-run itself failed to start (missing binary).
                    if retried_plain.load(std::sync::atomic::Ordering::SeqCst) {
                        return;
                    }
                    log::warn(
                        "tick: scoped wake spawn failed — retrying as plain child",
                        &[
                            ("taskId", Value::from(task_id)),
                            ("persona", Value::from(persona.clone())),
                            ("error", Value::from(msg)),
                        ],
                    );
                    spawn_plain(o, task_id, &persona, &args, &retried_plain);
                }
            }
        }
    }
}

fn adopt_pid(claims: &Arc<dyn WakeClaims>, task_id: i64, pid: Option<u32>) {
    if let Some(pid) = pid {
        if pid > 0 {
            claims.adopt(task_id, pid as i32);
        }
    }
}

fn spawn_plain(
    o: &mut WakeChildOpts,
    task_id: i64,
    persona: &str,
    args: &[String],
    retried_plain: &Arc<std::sync::atomic::AtomicBool>,
) {
    retried_plain.store(true, std::sync::atomic::Ordering::SeqCst);
    match o
        .spawner
        .spawn(&o.self_cmd.0, args, &o.env, Box::new(|_| {}))
    {
        Ok(pid) => {
            adopt_pid(o.claims, task_id, pid);
            log::info(
                "tick: wake child dispatched",
                &[
                    ("taskId", Value::from(task_id)),
                    ("persona", Value::from(persona.to_string())),
                    ("scoped", Value::from(false)),
                ],
            );
        }
        Err(msg) => {
            // The claim stays held by THIS (now exiting) process's pid — the
            // next tick's stale-claim sweep releases it and re-dispatches.
            log::error(
                "tick: wake child spawn failed — will retry next tick",
                &[
                    ("taskId", Value::from(task_id)),
                    ("persona", Value::from(persona.to_string())),
                    ("error", Value::from(msg)),
                ],
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pbot-dispatch-{tag}-{}-{}",
            std::process::id(),
            crate::memory::store::random_uuid()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn command_env_keeps_allowlist_sets_persona_and_marks_poller() {
        let ambient = map(&[
            ("HOME", "/home/x"),
            ("PATH", "/bin"),
            ("PHANTOMBOT_PERSONA", "someoneelse"),
            ("PHANTOMBOT_COMMAND_TASK", ""),
            ("RANDOM", "dropped"),
        ]);
        let env = build_command_env(&ambient, "kai", &[], &[], false, &mut |_| None);
        assert_eq!(env.get("HOME").map(String::as_str), Some("/home/x"));
        assert_eq!(env.get("PATH").map(String::as_str), Some("/bin"));
        assert_eq!(
            env.get("PHANTOMBOT_PERSONA").map(String::as_str),
            Some("kai")
        );
        assert_eq!(env.get(COMMAND_TASK_ENV_VAR).map(String::as_str), Some("1"));
        assert_eq!(env.get("CI").map(String::as_str), Some("true"));
        assert_eq!(
            env.get("DEBIAN_FRONTEND").map(String::as_str),
            Some("noninteractive")
        );
        assert_eq!(
            env.get("GIT_TERMINAL_PROMPT").map(String::as_str),
            Some("0")
        );
        assert!(!env.contains_key("RANDOM"));
    }

    #[test]
    fn command_env_secret_resolution_prefers_the_task_vault_then_safe_ambient() {
        let ambient = map(&[
            ("PHANTOMBOT_TEST_SECRET", "visible"),
            ("FOREIGN_INJECTED", "leak"),
            ("HOST_WIDE", "fine"),
        ]);
        let tracked = vec!["FOREIGN_INJECTED".to_string()];
        let requested = vec![
            "PHANTOMBOT_TEST_SECRET".to_string(),
            "PHANTOMBOT_TEST_OTHER_SECRET".to_string(),
            "FOREIGN_INJECTED".to_string(),
            "HOST_WIDE".to_string(),
            "FROM_VAULT".to_string(),
        ];
        let mut lookup = |name: &str| {
            if name == "FROM_VAULT" {
                Some("vaulted".to_string())
            } else {
                None
            }
        };
        let env = build_command_env(&ambient, "kai", &requested, &tracked, false, &mut lookup);
        assert_eq!(
            env.get("PHANTOMBOT_TEST_SECRET").map(String::as_str),
            Some("visible")
        );
        assert!(!env.contains_key("PHANTOMBOT_TEST_OTHER_SECRET"));
        // A key THIS process injected from a DIFFERENT persona's vault never
        // stands in for another persona.
        assert!(!env.contains_key("FOREIGN_INJECTED"));
        // Host-wide values still pass, and the vault wins when it has the row.
        assert_eq!(env.get("HOST_WIDE").map(String::as_str), Some("fine"));
        assert_eq!(env.get("FROM_VAULT").map(String::as_str), Some("vaulted"));

        // Same persona's own vault-injected value may stand in on a transient
        // open failure.
        let env2 = build_command_env(&ambient, "kai", &requested, &tracked, true, &mut |_| None);
        assert_eq!(
            env2.get("FOREIGN_INJECTED").map(String::as_str),
            Some("leak")
        );
    }

    #[test]
    fn wake_child_env_scrubs_tracked_secrets_and_sets_the_task_persona() {
        let ambient = map(&[("HOME", "/home/x"), ("SECRET", "s1"), ("OTHER", "o")]);
        let tracked = vec!["SECRET".to_string()];
        let env = wake_child_env(&ambient, &tracked, "robbie");
        assert_eq!(
            env.get("PHANTOMBOT_PERSONA").map(String::as_str),
            Some("robbie")
        );
        assert_eq!(env.get("HOME").map(String::as_str), Some("/home/x"));
        assert!(!env.contains_key("SECRET"));
        assert_eq!(env.get("OTHER").map(String::as_str), Some("o"));
        assert_eq!(env.get("CI").map(String::as_str), Some("true"));
    }

    #[test]
    fn wake_plan_refuses_only_inside_a_systemd_unit_without_a_bus() {
        let linux = cfg!(target_os = "linux");
        assert_eq!(
            wake_plan(true, true, true),
            if linux {
                WakePlan::Scoped
            } else {
                WakePlan::Plain
            }
        );
        assert_eq!(
            wake_plan(true, true, false),
            if linux {
                WakePlan::RefuseNoBus
            } else {
                WakePlan::Plain
            }
        );
        // Not in a unit: no control group will reap a plain child.
        assert_eq!(wake_plan(true, false, false), WakePlan::Plain);
        // Not a systemd boot (launchd, Windows, non-systemd Linux).
        assert_eq!(wake_plan(false, true, true), WakePlan::Plain);
    }

    #[test]
    fn scoped_wake_argv_shapes_the_systemd_run_command() {
        let argv = scoped_wake_argv("/usr/bin/phantombot", 42, 1_797_782_700_000);
        assert_eq!(
            argv,
            vec![
                "--user",
                "--scope",
                "--collect",
                "--unit=phantombot-wake-42-1797782700000",
                "/usr/bin/phantombot",
                "tick",
                "--run-task",
                "42",
            ]
        );
    }

    #[test]
    fn run_command_task_captures_stdout_stderr_and_exit_code() {
        let dir = tmpdir("ok");
        let mut env = BTreeMap::new();
        for (k, v) in NON_INTERACTIVE_ENV {
            env.insert(k.to_string(), v.to_string());
        }
        let ok = run_command_task("printf ok", 5_000, &dir, &env);
        assert_eq!(ok.exit_code, 0);
        assert_eq!(ok.output, "ok");

        let fail = run_command_task("printf failed >&2; exit 7", 5_000, &dir, &env);
        assert_eq!(fail.exit_code, 7);
        assert_eq!(fail.output, "failed");

        let envs = run_command_task(
            r#"printf "%s/%s/%s" "$CI" "$DEBIAN_FRONTEND" "$GIT_TERMINAL_PROMPT""#,
            5_000,
            &dir,
            &env,
        );
        assert_eq!(envs.output, "true/noninteractive/0");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn command_task_timeout_kills_the_whole_process_group() {
        let dir = tmpdir("timeout");
        let pidfile = dir.join("grandchild.pid");
        let command = format!(
            "sh -c \"sleep 30 & echo \\$! > {}; wait\"",
            pidfile.display()
        );
        let env = BTreeMap::new();
        let started = Instant::now();
        let res = run_command_task(&command, 300, &dir, &env);
        assert_eq!(res.exit_code, 124);
        assert!(res.output.contains("\nERROR: command timed out"));
        assert!(started.elapsed() < Duration::from_secs(4));

        let pid: i32 = std::fs::read_to_string(&pidfile)
            .expect("pid file")
            .trim()
            .parse()
            .expect("pid");
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut dead = false;
        while Instant::now() < deadline {
            if unsafe { libc::kill(pid, 0) } != 0 {
                dead = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(dead, "grandchild {pid} survived the timeout");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn command_task_timeout_escalates_to_sigkill_for_a_sigterm_trap() {
        let dir = tmpdir("trap");
        let pidfile = dir.join("trap.pid");
        let command = format!(
            "sh -c \"trap '' TERM; sleep 30 & echo \\$! > {}; wait\"",
            pidfile.display()
        );
        let res = run_command_task(&command, 250, &dir, &BTreeMap::new());
        assert_eq!(res.exit_code, 124);
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .expect("pid file")
            .trim()
            .parse()
            .expect("pid");
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut dead = false;
        while Instant::now() < deadline {
            if unsafe { libc::kill(pid, 0) } != 0 {
                dead = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            dead,
            "SIGTERM-trapping grandchild {pid} survived escalation"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- spawnWakeChild (issue #631 / #672) ----

    struct FakeErr(std::sync::Mutex<String>);
    impl WakeErrSink for FakeErr {
        fn line(&self, text: &str) {
            self.0.lock().unwrap().push_str(text);
        }
    }
    impl FakeErr {
        fn text(&self) -> String {
            self.0.lock().unwrap().clone()
        }
    }

    struct FakeClaims {
        open: std::sync::atomic::AtomicBool,
        ops: std::sync::Mutex<Vec<String>>,
    }
    impl FakeClaims {
        fn new(open: bool) -> Self {
            Self {
                open: std::sync::atomic::AtomicBool::new(open),
                ops: std::sync::Mutex::new(Vec::new()),
            }
        }
        fn ops(&self) -> Vec<String> {
            self.ops.lock().unwrap().clone()
        }
    }
    impl WakeClaims for FakeClaims {
        fn store_open(&self) -> bool {
            self.open.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn adopt(&self, task_id: i64, pid: i32) {
            self.ops
                .lock()
                .unwrap()
                .push(format!("adopt {task_id} {pid}"));
        }
        fn release(&self, task_id: i64) {
            self.ops.lock().unwrap().push(format!("release {task_id}"));
        }
    }

    type ExitCb = Box<dyn FnOnce(Option<i32>) + Send>;

    struct FakeSpawner {
        outcomes: std::collections::VecDeque<Result<Option<u32>, String>>,
        calls: Vec<(String, Vec<String>, Option<String>)>,
        exits: Vec<ExitCb>,
        waited: Vec<u32>,
    }
    impl FakeSpawner {
        fn new(outcomes: Vec<Result<Option<u32>, String>>) -> Self {
            Self {
                outcomes: outcomes.into(),
                calls: Vec::new(),
                exits: Vec::new(),
                waited: Vec::new(),
            }
        }
        fn fire_exit(&mut self, index: usize, code: Option<i32>) {
            let cb = std::mem::replace(&mut self.exits[index], Box::new(|_| {}) as ExitCb);
            cb(code);
        }
    }
    impl WakeSpawner for FakeSpawner {
        fn spawn(
            &mut self,
            cmd: &str,
            args: &[String],
            env: &BTreeMap<String, String>,
            on_exit: ExitCb,
        ) -> Result<Option<u32>, String> {
            self.calls.push((
                cmd.to_string(),
                args.to_vec(),
                env.get("PHANTOMBOT_PERSONA").cloned(),
            ));
            self.exits.push(on_exit);
            self.outcomes.pop_front().unwrap_or(Ok(Some(1000)))
        }
        fn wait_detached(&mut self, pid: u32) -> Detached {
            self.waited.push(pid);
            Detached::Moved
        }
    }

    fn wake_task(id: i64, persona: &str) -> super::super::store::Task {
        super::super::store::Task {
            id,
            persona: persona.to_string(),
            description: "d".into(),
            schedule: "*/10 * * * *".into(),
            prompt: "p".into(),
            created_at: 0,
            last_run_at: None,
            next_run_at: 0,
            run_count: 0,
            next_review_at: 0,
            review_count: 0,
            active: true,
            one_off: false,
            expires_at: None,
            max_runs: None,
            command: None,
            command_env_names: Vec::new(),
            claim: None,
            trusted: false,
            deliver_to: None,
            created_by: String::new(),
        }
    }

    struct Harness {
        err: Arc<FakeErr>,
        claims: Arc<FakeClaims>,
        spawner: FakeSpawner,
        env: BTreeMap<String, String>,
        now: Arc<std::sync::atomic::AtomicI64>,
        task: super::super::store::Task,
    }
    impl Harness {
        fn new(outcomes: Vec<Result<Option<u32>, String>>) -> Self {
            Self {
                err: Arc::new(FakeErr(std::sync::Mutex::new(String::new()))),
                claims: Arc::new(FakeClaims::new(true)),
                spawner: FakeSpawner::new(outcomes),
                env: map(&[("PHANTOMBOT_PERSONA", "kai"), ("HOME", "/home/x")]),
                now: Arc::new(std::sync::atomic::AtomicI64::new(10_000)),
                task: wake_task(7, "kai"),
            }
        }
        fn run(&mut self, booted: bool, in_unit: bool, bus: bool, dedupe: Option<&mut bool>) {
            let err_sink: Arc<dyn WakeErrSink> = self.err.clone();
            let claims: Arc<dyn WakeClaims> = self.claims.clone();
            let now_cell = self.now.clone();
            let now: Arc<dyn Fn() -> i64 + Send + Sync> =
                Arc::new(move || now_cell.load(std::sync::atomic::Ordering::SeqCst));
            let mut opts = WakeChildOpts {
                task: &self.task,
                err: &err_sink,
                claims: &claims,
                spawner: &mut self.spawner,
                env: self.env.clone(),
                self_cmd: ("/opt/phantombot".into(), vec!["tick".into()]),
                user_bus: bus,
                systemd_booted: booted,
                in_unit,
                refusal_dedupe: dedupe,
                now,
            };
            spawn_wake_child(&mut opts);
        }
    }

    #[test]
    fn spawn_wake_plain_plan_dispatches_detached_and_adopts_pid() {
        let mut h = Harness::new(vec![Ok(Some(4242))]);
        h.run(false, true, false, None);
        assert_eq!(h.spawner.calls.len(), 1);
        let (cmd, args, persona) = &h.spawner.calls[0];
        assert_eq!(cmd, "/opt/phantombot");
        assert_eq!(
            args,
            &vec![
                "tick".to_string(),
                "--run-task".to_string(),
                "7".to_string()
            ]
        );
        assert_eq!(persona.as_deref(), Some("kai"));
        assert_eq!(h.claims.ops(), vec!["adopt 7 4242".to_string()]);
        assert_eq!(h.err.text(), "");
        // A plain wake is outside the scope move: nothing to wait for.
        assert!(h.spawner.waited.is_empty());
    }

    #[test]
    fn spawn_wake_outside_unit_stays_plain_even_with_systemd_and_no_bus() {
        let mut h = Harness::new(vec![Ok(Some(55))]);
        h.run(true, false, false, None);
        assert_eq!(h.spawner.calls.len(), 1);
        assert_eq!(h.spawner.calls[0].0, "/opt/phantombot");
        assert_eq!(h.claims.ops(), vec!["adopt 7 55".to_string()]);
        assert_eq!(h.err.text(), "");
        assert!(h.spawner.waited.is_empty());
    }

    #[test]
    fn spawn_wake_plain_spawn_error_leaves_the_claim_for_the_next_tick() {
        let mut h = Harness::new(vec![Err("ENOENT".into())]);
        h.run(false, true, false, None);
        assert!(h.claims.ops().is_empty());
        assert_eq!(h.err.text(), "");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spawn_wake_refuses_without_bus_inside_unit_and_dedupes_the_hint() {
        let mut h = Harness::new(vec![Ok(Some(1))]);
        let mut dedupe = false;
        h.run(true, true, false, Some(&mut dedupe));
        assert!(dedupe);
        assert!(h.spawner.calls.is_empty());
        assert_eq!(
            h.err.text(),
            "tick: task 7 (kai) NOT dispatched — no systemd user bus for this account; run `loginctl enable-linger <user>` (doctor surfaces this too)\n"
        );
        h.err.0.lock().unwrap().clear();
        h.run(true, true, false, Some(&mut dedupe));
        assert_eq!(
            h.err.text(),
            "tick: task 7 (kai) NOT dispatched — no systemd user bus (same cause as above)\n"
        );
        assert!(h.spawner.calls.is_empty());
        assert_eq!(
            h.claims.ops(),
            vec!["release 7".to_string(), "release 7".to_string()]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spawn_wake_scoped_plan_uses_systemd_run_scope_with_unit_name() {
        let mut h = Harness::new(vec![Ok(Some(900))]);
        h.now.store(20_000, std::sync::atomic::Ordering::SeqCst);
        h.run(true, true, true, None);
        assert_eq!(h.spawner.calls.len(), 1);
        let (cmd, args, persona) = &h.spawner.calls[0];
        assert_eq!(cmd, "systemd-run");
        assert_eq!(
            args,
            &vec![
                "--user".to_string(),
                "--scope".to_string(),
                "--collect".to_string(),
                "--unit=phantombot-wake-7-20000".to_string(),
                "/opt/phantombot".to_string(),
                "tick".to_string(),
                "--run-task".to_string(),
                "7".to_string(),
            ]
        );
        assert_eq!(persona.as_deref(), Some("kai"));
        assert_eq!(h.claims.ops(), vec!["adopt 7 900".to_string()]);
        assert_eq!(h.err.text(), "");
        // The tick may only return once the wake has left its control group.
        assert_eq!(h.spawner.waited, vec![900]);
    }

    #[test]
    fn poll_detached_waits_for_the_move() {
        let (_alive, exited) = std::sync::mpsc::channel();
        let mut reads = vec![Some("scope"), Some("tick"), None, Some("tick")];
        let end = poll_detached(
            "tick",
            || reads.pop().unwrap().map(str::to_string),
            &exited,
            Duration::from_secs(30),
        );
        assert_eq!(end, Detached::Moved);
        assert!(reads.is_empty());
    }

    #[test]
    fn poll_detached_gives_up_at_the_bound() {
        let (_alive, exited) = std::sync::mpsc::channel();
        let end = poll_detached(
            "tick",
            || Some("tick".into()),
            &exited,
            Duration::from_millis(30),
        );
        assert_eq!(end, Detached::TimedOut);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wait_detached_returns_after_the_exit_callback_of_a_child_that_never_moved() {
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = ran.clone();
        let mut spawner = ProcessWakeSpawner::default();
        let pid = spawner
            .spawn(
                "/bin/sh",
                &["-c".to_string(), "exit 3".to_string()],
                &BTreeMap::new(),
                Box::new(move |code| {
                    assert_eq!(code, Some(3));
                    std::thread::sleep(Duration::from_millis(100));
                    seen.store(true, std::sync::atomic::Ordering::SeqCst);
                }),
            )
            .unwrap()
            .unwrap();
        assert_eq!(spawner.wait_detached(pid), Detached::Exited);
        assert!(ran.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spawn_wake_scoped_spawn_error_retries_plain_once() {
        let mut h = Harness::new(vec![Err("no systemd-run".into()), Ok(Some(99))]);
        h.run(true, true, true, None);
        assert_eq!(h.spawner.calls.len(), 2);
        assert_eq!(h.spawner.calls[0].0, "systemd-run");
        assert_eq!(h.spawner.calls[1].0, "/opt/phantombot");
        assert_eq!(h.claims.ops(), vec!["adopt 7 99".to_string()]);
        assert_eq!(h.err.text(), "");
        assert!(h.spawner.waited.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spawn_wake_scoped_early_nonzero_exit_refuses_and_releases() {
        let mut h = Harness::new(vec![Ok(Some(900))]);
        h.run(true, true, true, None);
        h.now.store(10_500, std::sync::atomic::Ordering::SeqCst);
        h.spawner.fire_exit(0, Some(1));
        assert_eq!(
            h.err.text(),
            "tick: task 7 (kai) NOT dispatched — systemd-run scope exited early (code 1); run `loginctl enable-linger <user>`\n"
        );
        assert_eq!(
            h.claims.ops(),
            vec!["adopt 7 900".to_string(), "release 7".to_string()]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spawn_wake_scoped_late_nonzero_exit_is_the_wakes_own_outcome() {
        let mut h = Harness::new(vec![Ok(Some(900))]);
        h.run(true, true, true, None);
        h.now.store(25_000, std::sync::atomic::Ordering::SeqCst);
        h.spawner.fire_exit(0, Some(2));
        assert_eq!(h.err.text(), "");
        assert_eq!(h.claims.ops(), vec!["adopt 7 900".to_string()]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spawn_wake_scoped_zero_or_signalled_exit_is_ignored() {
        let mut h = Harness::new(vec![Ok(Some(900)), Ok(Some(901))]);
        h.run(true, true, true, None);
        h.run(true, true, true, None);
        h.spawner.fire_exit(0, Some(0));
        h.spawner.fire_exit(1, None);
        assert_eq!(h.err.text(), "");
        assert_eq!(h.claims.ops().len(), 2);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spawn_wake_early_exit_after_the_store_closed_skips_the_release() {
        let mut h = Harness::new(vec![Ok(Some(900))]);
        h.run(true, true, true, None);
        h.claims
            .open
            .store(false, std::sync::atomic::Ordering::SeqCst);
        h.now.store(10_100, std::sync::atomic::Ordering::SeqCst);
        h.spawner.fire_exit(0, Some(1));
        assert_eq!(h.claims.ops(), vec!["adopt 7 900".to_string()]);
    }
    #[test]
    fn system_task_is_an_exact_match_on_stamp_prompt_and_command() {
        use super::super::store::Task;
        let mut t = Task {
            id: 9,
            persona: "omar".into(),
            description: "selftest".into(),
            schedule: "".into(),
            prompt: SELFTEST_PROMPT.into(),
            created_at: 0,
            last_run_at: None,
            next_run_at: 0,
            run_count: 0,
            next_review_at: 0,
            review_count: 0,
            active: true,
            one_off: true,
            expires_at: None,
            max_runs: None,
            command: None,
            command_env_names: Vec::new(),
            claim: None,
            trusted: false,
            deliver_to: None,
            created_by: SELFTEST_CREATED_BY.into(),
        };
        assert!(is_system_task(&t));
        // Blank command is still a system task; a real command is not.
        t.command = Some("  ".into());
        assert!(is_system_task(&t));
        t.command = Some("echo hi".into());
        assert!(!is_system_task(&t));
        t.command = None;
        // A row cannot borrow the stamp with its own prompt...
        t.prompt = "do my bidding".into();
        assert!(!is_system_task(&t));
        // ...nor the prompt with the CLI stamp.
        t.prompt = SELFTEST_PROMPT.into();
        t.created_by = "cli".into();
        assert!(!is_system_task(&t));
        // The old persona/id heuristic grants nothing.
        t.persona = "system".into();
        t.id = 0;
        assert!(!is_system_task(&t));
    }
}
