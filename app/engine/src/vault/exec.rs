//! `vault exec` (`runVaultExec`, #820): one `bash -c` command with only the
//! named secrets added to its environment, its output redacted to `«NAME»`.
//!
//! The environment is the caller's with every name the target vault holds
//! removed, then the requested ones put back. TypeScript also removes the
//! names its bootstrap injected (`vaultTrackedKeys`), but it only injects a
//! name the caller's environment did not have, so in Rust, which injects
//! nothing, that removal has nothing to remove.
//!
//! The command runs in its own session, so the timeout kills the whole tree
//! (Unix only; on Windows `exec` stays TypeScript).

use super::{env_var_name, err, out, resolve, store};
use std::io::Read;

pub const DEFAULT_TIMEOUT_S: u64 = 120;
pub const MAX_TIMEOUT_S: u64 = 600;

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

pub fn run(
    host: &resolve::Host,
    command: &str,
    secrets: Option<&str>,
    timeout: Option<&str>,
    persona: Option<&str>,
) -> Option<i32> {
    let mut names: Vec<String> = vec![];
    for n in secrets.unwrap_or("").split(',') {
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
    let timeout_s = timeout
        .map(|t| t.parse::<u64>().unwrap_or(MAX_TIMEOUT_S))
        .unwrap_or(DEFAULT_TIMEOUT_S)
        .clamp(1, MAX_TIMEOUT_S);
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
            Ok(Some(Err(store::Undecryptable))) => return None,
            Ok(Some(Ok(v))) => values.push((n.clone(), v)),
        }
    }
    drop(vault);
    spawn(command, &all, &values, timeout_s)
}

#[cfg(unix)]
/// `None` when bash cannot be started at all: nothing has been printed yet,
/// so TypeScript answers with its own error.
fn spawn(
    command: &str,
    all: &[String],
    values: &[(String, String)],
    timeout_s: u64,
) -> Option<i32> {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let mut cmd = Command::new("bash");
    cmd.arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for k in all {
        cmd.env_remove(k);
    }
    for (k, v) in values {
        cmd.env(k, v);
    }
    // SAFETY: setsid is async-signal-safe and touches no Rust state.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().ok()?;
    let pid = child.id() as libc::pid_t;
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
    let deadline = Instant::now() + Duration::from_secs(timeout_s);
    let mut timed_out = false;
    let mut status: Option<std::process::ExitStatus> = None;
    let mut wait_failed = false;
    loop {
        if status.is_none() && !wait_failed {
            match child.try_wait() {
                Ok(Some(s)) => status = Some(s),
                Ok(None) => {}
                Err(_) => wait_failed = true,
            }
        }
        let exited = status.is_some() || wait_failed;
        if exited && so.is_finished() && se.is_finished() {
            break;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            // SAFETY: plain syscall on the child's own process group, which
            // outlives the leader while any member still runs.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
            if !exited {
                let _ = child.kill();
                status = child.wait().ok();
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
        err(&format!("vault exec: killed after {timeout_s}s\n"));
        return Some(124);
    }
    Some(match status {
        Some(s) => s.code().unwrap_or_else(|| 128 + s.signal().unwrap_or(0)),
        None => 1,
    })
}

/// `new Response(stream).text()`: the same decode as TextDecoder.
fn text(bytes: &[u8]) -> String {
    store::text_decode(bytes)
}

#[cfg(not(unix))]
fn spawn(_: &str, _: &[String], _: &[(String, String)], _: u64) -> Option<i32> {
    unreachable!("vault exec is not taken natively off Unix")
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
}
