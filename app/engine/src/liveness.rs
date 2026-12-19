//! `lib/processLiveness.ts`: is a pid alive, and which process holds it.
//!
//! The start token is compared ACROSS engines: a TypeScript process reads the
//! `pid_start` this one wrote and checks it against its own probe of our pid,
//! and the other way round. So the token has to be the same string from both:
//!
//!   Linux    field 22 of /proc/<pid>/stat (start time in clock ticks)
//!   macOS    `ps -o lstart= -p <pid>`, trimmed
//!   Windows  `wmic process where ProcessId=<pid> get CreationDate`, falling
//!            back to PowerShell's `Get-CimInstance` (ISO 8601), pinned to
//!            whichever answered first
//!
//! "Cannot tell" is `None` and never counts as a match or a mismatch.

use serde_json::Value;
use std::sync::OnceLock;
#[cfg(not(target_os = "linux"))]
use std::{collections::HashMap, sync::Mutex, time::Instant};

/// `isProcessAlive`: signal 0 succeeds, or fails only for permission.
#[cfg(unix)]
pub fn is_alive(pid: i32) -> bool {
    // SAFETY: kill with signal 0 only checks; it sends nothing.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(windows)]
pub fn is_alive(pid: i32) -> bool {
    win::is_alive(pid)
}

/// A JSON pid as the engine would hand it to `process.kill`: an integer, or
/// nothing (a pid that is not an integer throws there, and the throw reads as
/// dead).
pub fn pid_of(v: Option<&Value>) -> Option<i32> {
    let f = v?.as_f64()?;
    (f.fract() == 0.0 && f >= f64::from(i32::MIN) && f <= f64::from(i32::MAX)).then_some(f as i32)
}

pub fn probe_enabled() -> bool {
    crate::js::toggle("PHANTOMBOT_PROCESS_START_PROBE", true)
}

/// `processStartToken`.
pub fn start_token(pid: i32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let tail = stat.get(stat.rfind(')').map_or(0, |i| i + 2)..)?;
        tail.split(' ').nth(19).map(str::to_string)
    }
    #[cfg(not(target_os = "linux"))]
    {
        cached(pid)
    }
}

/// `selfStartToken`, memoised for the life of the process.
pub fn self_start_token() -> Option<String> {
    static OWN: OnceLock<Option<String>> = OnceLock::new();
    OWN.get_or_init(|| start_token(std::process::id() as i32))
        .clone()
}

/// `isSameProcess`.
pub fn is_same_process(pid: Option<&Value>, pid_start: Option<&Value>) -> bool {
    let Some(pid) = pid_of(pid) else { return false };
    if !is_alive(pid) {
        return false;
    }
    if !crate::js::truthy(pid_start) {
        return true;
    }
    match start_token(pid) {
        None => true,
        Some(seen) => crate::js::eq_str(pid_start, &seen),
    }
}

/// One cached answer per pid, and when it was asked.
#[cfg(not(target_os = "linux"))]
type TokenCache = Mutex<HashMap<i32, (Option<String>, Instant)>>;

/// macOS and Windows spawn a probe, so answers are kept 15 s per pid.
#[cfg(not(target_os = "linux"))]
fn cached(pid: i32) -> Option<String> {
    static CACHE: OnceLock<TokenCache> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some((token, at)) = cache.lock().ok()?.get(&pid) {
        if at.elapsed().as_millis() < 15_000 {
            return token.clone();
        }
    }
    #[cfg(target_os = "macos")]
    let token = mac_token(pid);
    #[cfg(windows)]
    let token = win::start_token(pid);
    #[cfg(not(any(target_os = "macos", windows)))]
    let token: Option<String> = None;
    let mut map = cache.lock().ok()?;
    if map.len() >= 256 {
        map.clear();
    }
    map.insert(pid, (token.clone(), Instant::now()));
    token
}

#[cfg(not(target_os = "linux"))]
enum Probe {
    Answered(String),
    Unusable,
}

/// `runProbe`: stdout of a short-lived command, killed after 3 s. A missing
/// or forbidden binary, or a timeout, makes the probe unusable; any other
/// failure is an empty answer.
#[cfg(not(target_os = "linux"))]
fn run_probe(cmd: &str, args: &[String]) -> Probe {
    use std::{
        io::{ErrorKind, Read},
        process::{Command, Stdio},
        time::Duration,
    };
    let mut command = Command::new(cmd);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied) => {
            return Probe::Unusable
        }
        Err(_) => return Probe::Answered(String::new()),
    };
    let mut stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        if let Some(s) = stdout.as_mut() {
            let _ = s.read_to_end(&mut out);
        }
        out
    });
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let out = reader.join().unwrap_or_default();
                return Probe::Answered(if status.success() {
                    String::from_utf8_lossy(&out).into_owned()
                } else {
                    String::new()
                });
            }
            Ok(None) if started.elapsed() < Duration::from_millis(3000) => {
                std::thread::sleep(Duration::from_millis(5))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Probe::Unusable;
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn mac_token(pid: i32) -> Option<String> {
    if !probe_enabled() {
        return None;
    }
    match run_probe(
        "ps",
        &["-o".into(), "lstart=".into(), "-p".into(), pid.to_string()],
    ) {
        Probe::Answered(out) => {
            let t = crate::js::trim(&out);
            (!t.is_empty()).then(|| t.to_string())
        }
        Probe::Unusable => None,
    }
}

/// `parseWindowsStart`.
pub fn parse_windows_start(out: &str) -> Option<String> {
    for raw in out.split('\n') {
        let line = crate::js::trim(raw.strip_suffix('\r').unwrap_or(raw));
        if line.is_empty() || line.eq_ignore_ascii_case("CreationDate") {
            continue;
        }
        let b = line.as_bytes();
        let digits =
            |r: std::ops::Range<usize>| b.get(r).is_some_and(|p| p.iter().all(u8::is_ascii_digit));
        let iso = digits(0..4)
            && b.get(4) == Some(&b'-')
            && digits(5..7)
            && b.get(7) == Some(&b'-')
            && digits(8..10)
            && b.get(10) == Some(&b'T')
            && digits(11..13)
            && b.get(13) == Some(&b':')
            && digits(14..16)
            && b.get(16) == Some(&b':')
            && digits(17..19);
        if iso {
            return Some(line.to_string());
        }
        // CIM_DATETIME: 14 digits, '.', 6 digits, sign, 1-4 digits.
        let cim = b.len() >= 23
            && b.len() <= 26
            && digits(0..14)
            && b[14] == b'.'
            && digits(15..21)
            && matches!(b[21], b'+' | b'-')
            && digits(22..b.len());
        if cim {
            return Some(line.to_string());
        }
    }
    None
}

#[cfg(windows)]
mod win {
    use super::{run_probe, Probe};
    use std::sync::Mutex;

    type Handle = *mut core::ffi::c_void;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const ERROR_INVALID_PARAMETER: i32 = 87;
    const STILL_ACTIVE: u32 = 259;

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn GetExitCodeProcess(process: Handle, code: *mut u32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    /// What libuv's `kill(pid, 0)` answers: no such process is dead, a
    /// process we may not open is alive, otherwise alive until it has exited.
    pub fn is_alive(pid: i32) -> bool {
        if pid <= 0 {
            return false;
        }
        // SAFETY: plain Win32 calls on a handle we own and close.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32);
            if h.is_null() {
                return std::io::Error::last_os_error().raw_os_error()
                    != Some(ERROR_INVALID_PARAMETER);
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(h, &mut code);
            CloseHandle(h);
            ok == 0 || code == STILL_ACTIVE
        }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Rung {
        Wmic,
        PowerShell,
    }

    /// `undefined` = not discovered yet, `null` = nothing on this box answers.
    static CHOICE: Mutex<Option<Option<Rung>>> = Mutex::new(None);

    fn argv(rung: Rung, pid: i32) -> (&'static str, Vec<String>) {
        match rung {
            Rung::Wmic => (
                "wmic",
                vec!["process".into(), "where".into(), format!("ProcessId={pid}"), "get".into(), "CreationDate".into()],
            ),
            Rung::PowerShell => (
                "powershell.exe",
                vec![
                    "-NoProfile".into(),
                    "-NonInteractive".into(),
                    "-Command".into(),
                    format!(
                        "$p = Get-CimInstance Win32_Process -Filter \"ProcessId={pid}\"; if ($p) {{ $p.CreationDate.ToString(\"o\") }}"
                    ),
                ],
            ),
        }
    }

    /// `windowsStartToken`.
    pub fn start_token(pid: i32) -> Option<String> {
        if pid <= 0 || !super::probe_enabled() {
            return None;
        }
        let mut choice = CHOICE.lock().ok()?;
        if *choice == Some(None) {
            return None;
        }
        let pinned = choice.flatten();
        let ladder: Vec<Rung> = pinned.map_or(vec![Rung::Wmic, Rung::PowerShell], |p| vec![p]);
        for rung in ladder {
            let (cmd, args) = argv(rung, pid);
            match run_probe(cmd, &args) {
                Probe::Answered(out) => {
                    *choice = Some(Some(rung));
                    return super::parse_windows_start(&out);
                }
                Probe::Unusable if pinned.is_some() => {
                    *choice = None;
                    return None;
                }
                Probe::Unusable => {}
            }
        }
        *choice = Some(None);
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn this_process_is_alive_and_has_a_stable_token() {
        let me = std::process::id() as i32;
        assert!(is_alive(me));
        assert_eq!(self_start_token(), start_token(me));
        assert!(is_same_process(
            Some(&json!(me)),
            self_start_token().map(Value::String).as_ref()
        ));
        assert!(
            !is_same_process(Some(&json!(me)), Some(&json!("not-my-start")))
                || self_start_token().is_none()
        );
    }

    #[test]
    fn exited_child_is_dead() {
        let mut child = std::process::Command::new(if cfg!(windows) { "cmd" } else { "true" })
            .args(if cfg!(windows) {
                vec!["/c", "exit"]
            } else {
                vec![]
            })
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        child.wait().unwrap();
        assert!(!is_alive(pid));
    }

    #[test]
    fn non_integer_pids_are_dead() {
        assert_eq!(pid_of(Some(&json!(1.5))), None);
        assert_eq!(pid_of(Some(&json!("12"))), None);
        assert_eq!(pid_of(Some(&json!(12))), Some(12));
    }

    #[test]
    fn windows_start_parsing() {
        assert_eq!(
            parse_windows_start("CreationDate\r\n20261219151826.343000+060\r\n\r\n").as_deref(),
            Some("20261219151826.343000+060")
        );
        assert_eq!(
            parse_windows_start("2026-12-19T15:18:26.3430000+01:00\n").as_deref(),
            Some("2026-12-19T15:18:26.3430000+01:00")
        );
        assert_eq!(parse_windows_start("No Instance(s) Available.\r\n"), None);
    }
}
