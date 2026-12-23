//! `vault exec` (`runVaultExec`, #820): one `bash -c` command with only the
//! named secrets added to its environment, its output redacted to `«NAME»`.
//!
//! The environment is the caller's (the CLI's own process, or the turn's env
//! for the `pbot_vault` tool) with every name the target vault holds
//! removed, then the requested ones put back. The names the start-up
//! bootstrap injected (`vaultTrackedKeys`) go too: they come from the launch
//! persona's vault, which may not be the target's.
//!
//! The command runs in its own session, so the timeout kills the whole tree
//! (on Windows a kill-on-close Job Object does the same).

use super::{env_var_name, err, out, resolve, store};
use std::collections::BTreeMap;
use std::io::Read;

pub const DEFAULT_TIMEOUT_S: u64 = 120;
pub const MAX_TIMEOUT_S: u64 = 600;

/// JavaScript `Number(s)` for the `--timeout` string: trimmed, empty is 0,
/// `0x`/`0o`/`0b` and exponent forms accepted, `Infinity` and `NaN` as JS.
pub(super) fn js_number(s: &str) -> f64 {
    let t = crate::js::trim(s);
    if t.is_empty() {
        return 0.0;
    }
    if t == "Infinity" || t == "+Infinity" {
        return f64::INFINITY;
    }
    if t == "-Infinity" {
        return f64::NEG_INFINITY;
    }
    let lower = t.to_ascii_lowercase();
    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if let Some(body) = lower.strip_prefix(prefix) {
            return u64::from_str_radix(body, radix)
                .map(|n| n as f64)
                .unwrap_or(f64::NAN);
        }
    }
    // Rust's parse accepts "inf"/"NaN"; JavaScript's Number() does not.
    let bytes = t.as_bytes();
    let mut i = 0;
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        i += 1;
    }
    let mut digits = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
        digits += 1;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return f64::NAN;
    }
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        i += 1;
        if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
            i += 1;
        }
        let mut exp = 0;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
            exp += 1;
        }
        if exp == 0 {
            return f64::NAN;
        }
    }
    if i != bytes.len() {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// [`clamp_timeout`] for the CLI's `--timeout` string.
pub(super) fn timeout_seconds(timeout: Option<&str>) -> f64 {
    clamp_timeout(timeout.map(js_number))
}

/// `Math.min(MAX, Math.max(1, Math.trunc(timeoutS ?? DEFAULT)))`: NaN
/// propagates (TypeScript's `setTimeout(NaN)` fires immediately).
pub(super) fn clamp_timeout(timeout: Option<f64>) -> f64 {
    match timeout {
        None => DEFAULT_TIMEOUT_S as f64,
        Some(n) => {
            let n = n.trunc();
            if n.is_nan() {
                n
            } else {
                n.max(1.0).min(MAX_TIMEOUT_S as f64)
            }
        }
    }
}

/// `redactSecretValues`: every non-empty value, longest first, to `«NAME»`.
pub fn redact(text: &str, secrets: &[(String, String)]) -> String {
    let mut pairs: Vec<&(String, String)> = secrets.iter().filter(|(_, v)| !v.is_empty()).collect();
    // JS sorts by UTF-16 length, stably.
    pairs.sort_by_key(|(_, v)| std::cmp::Reverse(v.encode_utf16().count()));
    let mut text = text.to_string();
    for (name, value) in pairs {
        text = text.replace(value.as_str(), &format!("«{name}»"));
    }
    text
}

/// `env` is the environment the command starts from; `None` = this process's
/// own (the CLI).
pub fn run<'a>(
    host: &resolve::Host,
    command: &str,
    secrets: impl IntoIterator<Item = &'a str>,
    timeout_s: f64,
    persona: Option<&str>,
    env: Option<&BTreeMap<String, String>>,
) -> Option<i32> {
    let mut names: Vec<String> = vec![];
    for n in secrets {
        let n = crate::js::trim(n);
        if !n.is_empty() && !names.iter().any(|x| x == n) {
            names.push(n.to_string());
        }
    }
    for n in &names {
        if !env_var_name(n) {
            err(&format!("'{n}' is not a valid env var name.\n"));
            return Some(2);
        }
    }
    if crate::js::trim(command).is_empty() {
        err("vault exec: empty command\n");
        return Some(2);
    }
    let vault = host.target(persona)?;
    let all = match vault.list() {
        Ok(all) => all,
        Err(e) => {
            err(&format!("phantombot vault: {e}\n"));
            return Some(1);
        }
    };
    let mut values: Vec<(String, String)> = vec![];
    for n in &names {
        match vault.get(n) {
            Err(e) => {
                err(&format!("phantombot vault: {e}\n"));
                return Some(1);
            }
            Ok(None) => {
                err(&format!("{n} not set\n"));
                return Some(1);
            }
            Ok(Some(Err(store::Undecryptable))) => {
                resolve::fail(store::UNDECRYPTABLE.into());
                return None;
            }
            Ok(Some(Ok(v))) => values.push((n.clone(), v)),
        }
    }
    drop(vault);
    spawn(command, env, &all, &values, timeout_s)
}

/// `None` when bash cannot be started at all, with the error recorded.
fn spawn(
    command: &str,
    env: Option<&BTreeMap<String, String>>,
    all: &[String],
    values: &[(String, String)],
    timeout_s: f64,
) -> Option<i32> {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let mut cmd = Command::new("bash");
    cmd.arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    match env {
        Some(env) => {
            cmd.env_clear().envs(env);
        }
        None => {
            for k in super::bootstrap::injected() {
                cmd.env_remove(k);
            }
        }
    }
    for k in all {
        cmd.env_remove(k);
    }
    for (k, v) in values {
        cmd.env(k, v);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and touches no Rust state.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // `windowsHide: true` — suppress the console window Windows opens for
        // every child of a GUI/service process (issue #271).
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .spawn()
        .map_err(|_| resolve::fail("Executable not found in $PATH: \"bash\"".into()))
        .ok()?;
    let pid = child.id();
    // Windows: TS's `spawnInNewSession` owns the whole descendant tree with a
    // kill-on-close Job Object, assigned right after the spawn. POSIX has no
    // equivalent here — the fresh session from `setsid` already does it.
    #[cfg(windows)]
    let job = match crate::turn::windows_job::create_windows_job() {
        Some(job) => {
            if job.assign(pid) {
                Some(job)
            } else {
                job.close();
                crate::log::warn(
                    "processGroup: could not assign child to a Windows Job Object",
                    &[("pid", serde_json::json!(pid))],
                );
                None
            }
        }
        None => None,
    };
    let reader = |mut pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut buf = vec![];
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    };
    let so = reader(Box::new(child.stdout.take().expect("piped")));
    let se = reader(Box::new(child.stderr.take().expect("piped")));

    // TypeScript awaits both pipes AND the exit with its timer still armed, so
    // the deadline holds until the output closes too: a background child
    // (`sleep 3 &`) keeps the pipes open after bash itself has exited, and is
    // still killed at the deadline (exit 124).
    let deadline = if timeout_s.is_nan() {
        Instant::now()
    } else {
        Instant::now() + Duration::from_secs(timeout_s as u64)
    };
    let mut timed_out = false;
    let mut status: Option<std::process::ExitStatus> = None;
    let mut wait_failed = false;
    #[cfg(windows)]
    let mut job_closed = false;
    loop {
        if status.is_none() && !wait_failed {
            match child.try_wait() {
                Ok(Some(s)) => status = Some(s),
                Ok(None) => {}
                Err(_) => wait_failed = true,
            }
        }
        let exited = status.is_some() || wait_failed;
        // Windows: the leader's exit resolves `proc.exited`, whose `.finally`
        // closes the Job — killing every still-running descendant, which in
        // turn closes the pipes. A POSIX run keeps a background child alive
        // until the deadline instead; that difference is TS's own.
        #[cfg(windows)]
        if exited && !job_closed {
            job_closed = true;
            if let Some(job) = &job {
                job.close();
            }
        }
        if exited && so.is_finished() && se.is_finished() {
            break;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            #[cfg(unix)]
            // SAFETY: plain syscall on the child's own process group, which
            // outlives the leader while any member still runs.
            unsafe {
                libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            }
            // `signalProcessGroup(pid, "SIGKILL")` is `taskkill /T /F` on
            // Windows (`windowsKillTree`); its result is ignored by TS here.
            #[cfg(windows)]
            {
                let _ = crate::turn::windows_job::windows_kill_tree(pid);
            }
            if !exited {
                let _ = child.kill();
                status = child.wait().ok();
                #[cfg(windows)]
                if !job_closed {
                    if let Some(job) = &job {
                        job.close();
                    }
                }
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let stdout = so.join().unwrap_or_default();
    let stderr = se.join().unwrap_or_default();
    let stdout = text(&stdout);
    let stderr = text(&stderr);
    if !stdout.is_empty() {
        out(&redact(&stdout, values));
    }
    if !stderr.is_empty() {
        err(&redact(&stderr, values));
    }
    if timed_out {
        let label = if timeout_s.is_nan() {
            "NaN".to_string()
        } else {
            format!("{timeout_s:.0}")
        };
        err(&format!("vault exec: killed after {label}s\n"));
        return Some(124);
    }
    Some(match status {
        Some(s) => exit_code(&s),
        None => 1,
    })
}

/// `proc.exited`: the signal-augmented code on POSIX, the plain code on
/// Windows (a terminated Windows process reports its exit code directly).
fn exit_code(status: &std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        128 + status.signal().unwrap_or(0)
    }
    #[cfg(not(unix))]
    {
        1
    }
}

/// `new Response(stream).text()`: the same decode as TextDecoder.
fn text(bytes: &[u8]) -> String {
    store::text_decode(bytes)
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn redacts_longest_first_and_every_length() {
        let s = vec![
            ("A".to_string(), "ab".to_string()),
            ("B".to_string(), "abc".to_string()),
            ("C".to_string(), "x".to_string()),
            ("D".to_string(), String::new()),
        ];
        assert_eq!(redact("abc ab x y", &s), "«B» «A» «C» y");
    }

    /// The child starts from the env it is given, not this process's: an
    /// untrusted turn's markers reach the command, the vault's own names do
    /// not, and the requested secret does (redacted in the output).
    #[cfg(unix)]
    #[test]
    fn the_child_env_is_the_given_env_minus_the_vaults_names() {
        let env = [
            ("PATH", std::env::var("PATH").unwrap_or_default().as_str()),
            ("PHANTOMBOT_CONVERSATION", "tick:1"),
            ("PHANTOMBOT_TURN_ID", "turn-1"),
            ("PHANTOMBOT_TRUSTED", "0"),
            ("OTHER_SECRET", "leaked"),
            ("ASKED_FOR", "stale"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        // Cargo sets CARGO_MANIFEST_DIR for the test process only.
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        let (code, out, err) = crate::vault::capture_output(|| {
            super::spawn(
                "echo \"$PHANTOMBOT_CONVERSATION $PHANTOMBOT_TURN_ID $PHANTOMBOT_TRUSTED\"; \
                 echo \"[$OTHER_SECRET] [$CARGO_MANIFEST_DIR] [$ASKED_FOR]\"",
                Some(&env),
                &["OTHER_SECRET".to_string(), "ASKED_FOR".to_string()],
                &[("ASKED_FOR".to_string(), "fresh".to_string())],
                30.0,
            )
        });
        assert_eq!(err, "");
        assert_eq!(out, "tick:1 turn-1 0\n[] [] [«ASKED_FOR»]\n");
        assert_eq!(code, Some(0));
    }
}
