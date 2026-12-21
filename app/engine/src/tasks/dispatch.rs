#![allow(dead_code)] // wired into `phantombot tick` with the wake driver

//! `phantombot tick` Phase B helpers (src/cli/tick.ts): the command-task
//! runner, the minimal command env, the wake-child env and the dispatch plan.
//!
//! The tick parent is lock-free once selection has claimed the rows. Command
//! tasks run in-process and serially here; agent wakes go out as detached
//! children carrying the TASK persona's identity and none of this process's
//! vault-injected secrets.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::tick::append_command_output;
use crate::turn::env::NON_INTERACTIVE_ENV;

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

/// `isSystemTask`: the scheduler selftest task id is exempt from the screen.
pub fn is_system_task(t: &super::store::Task) -> bool {
    t.persona == "system" && t.id == 0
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
}
