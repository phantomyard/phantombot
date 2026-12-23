//! `lib/processLiveness.ts`: is a pid alive, and which process holds it.
//!
//! The start token is compared ACROSS engines: a TypeScript process reads the
//! `pid_start` this one wrote and checks it against its own probe of our pid,
//! and the other way round. So the token has to be the same string from both:
//!
//!   Linux    field 22 of /proc/<pid>/stat (start time in clock ticks)
//!   macOS    `ps -o lstart= -p <pid>`, trimmed
//!   Windows  `GetProcessTimes` creation time, printed the way the older
//!            wmic/PowerShell probes printed it (`format_windows_start`)
//!
//! Windows tokens are also compared by instant (`same_start_token`), so the two
//! shapes and a changed UTC offset still name the same process.
//!
//! "Cannot tell" is `None` and never counts as a match or a mismatch.

use serde_json::Value;
use std::sync::OnceLock;
#[cfg(not(any(target_os = "linux", windows)))]
use std::{collections::HashMap, sync::Mutex, time::Instant};

/// `isProcessAlive`: signal 0 succeeds, or fails only for permission. Zero and
/// below name a process group, never one process.
#[cfg(unix)]
pub fn is_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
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
    #[cfg(windows)]
    {
        win::start_token(pid)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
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
        Some(seen) => same_start_token(pid_start, &seen),
    }
}

/// One cached answer per pid, and when it was asked.
#[cfg(not(any(target_os = "linux", windows)))]
type TokenCache = Mutex<HashMap<i32, (Option<String>, Instant)>>;

/// macOS spawns a probe, so answers are kept 15 s per pid.
#[cfg(not(any(target_os = "linux", windows)))]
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
    #[cfg(not(target_os = "macos"))]
    let token: Option<String> = None;
    let mut map = cache.lock().ok()?;
    if map.len() >= 256 {
        map.clear();
    }
    map.insert(pid, (token.clone(), Instant::now()));
    token
}

#[cfg(not(any(target_os = "linux", windows)))]
enum Probe {
    Answered(String),
    Unusable,
}

/// `runProbe`: stdout of a short-lived command, killed after 3 s. A missing
/// or forbidden binary, or a timeout, makes the probe unusable; any other
/// failure is an empty answer.
#[cfg(not(any(target_os = "linux", windows)))]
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

/// 100 ns ticks between 1601-01-01 (FILETIME) and 1970-01-01 (Unix).
const FILETIME_UNIX_EPOCH: u64 = 116_444_736_000_000_000;

/// Days since 1970-01-01 for a proleptic Gregorian date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The date for days since 1970-01-01.
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if m <= 2 {
            yoe + era * 400 + 1
        } else {
            yoe + era * 400
        },
        m,
        d,
    )
}

/// `formatWindowsStart`: a FILETIME creation time in local time, as wmic
/// (`cim`, `20261219172004.069169+060`) or PowerShell's round-trip format
/// (`2026-12-19T17:20:04.0691690+01:00`) printed it. Cut to microseconds,
/// which is what WMI carries.
pub fn format_windows_start(filetime: u64, cim: bool, offset_minutes: i32) -> String {
    let micros = (filetime as i64 - FILETIME_UNIX_EPOCH as i64).div_euclid(10);
    let local = micros + i64::from(offset_minutes) * 60_000_000;
    let secs = local.div_euclid(1_000_000);
    let frac = local.rem_euclid(1_000_000);
    let (y, mo, d) = civil_from_days(secs.div_euclid(86_400));
    let t = secs.rem_euclid(86_400);
    let (h, mi, se) = (t / 3600, t / 60 % 60, t % 60);
    let sign = if offset_minutes < 0 { '-' } else { '+' };
    let a = offset_minutes.unsigned_abs();
    if cim {
        format!("{y:04}{mo:02}{d:02}{h:02}{mi:02}{se:02}.{frac:06}{sign}{a:03}")
    } else {
        format!(
            "{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{se:02}.{frac:06}0{sign}{:02}:{:02}",
            a / 60,
            a % 60
        )
    }
}

/// `windowsStartMicros`: the instant a Windows token names (microseconds
/// since 1970), or `None` for anything that is not one of the two shapes.
pub fn windows_start_micros(token: &str) -> Option<i64> {
    static ISO: OnceLock<regex::Regex> = OnceLock::new();
    static CIM: OnceLock<regex::Regex> = OnceLock::new();
    let iso = ISO.get_or_init(|| {
        regex::Regex::new(
            r"^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})(?:\.(\d{1,7}))?(Z|([+-])(\d{2}):(\d{2}))$",
        )
        .expect("static regex")
    });
    let cim = CIM.get_or_init(|| {
        regex::Regex::new(r"^(\d{4})(\d{2})(\d{2})(\d{2})(\d{2})(\d{2})\.(\d{6})([+-])(\d{1,4})$")
            .expect("static regex")
    });
    let n = |c: &regex::Captures, i: usize| {
        c.get(i)
            .map_or(0, |m| m.as_str().parse::<i64>().unwrap_or(0))
    };
    let (c, frac, off) = if let Some(c) = iso.captures(token) {
        let frac = c.get(7).map_or("", |m| m.as_str()).to_string();
        let off = if &c[8] == "Z" {
            0
        } else {
            let v = n(&c, 10) * 60 + n(&c, 11);
            if &c[9] == "-" {
                -v
            } else {
                v
            }
        };
        (c, frac, off)
    } else {
        let c = cim.captures(token)?;
        let frac = c[7].to_string();
        let v = n(&c, 9);
        let off = if &c[8] == "-" { -v } else { v };
        (c, frac, off)
    };
    let (y, mo, d, h, mi, se) = (n(&c, 1), n(&c, 2), n(&c, 3), n(&c, 4), n(&c, 5), n(&c, 6));
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    let mut us = format!("{frac:0<6}");
    us.truncate(6);
    let secs = days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + se - off * 60;
    Some(secs * 1_000_000 + us.parse::<i64>().ok()?)
}

/// `sameStartToken`: equal strings, or two Windows tokens for the same
/// microsecond (±1, in case WMI rounds where we cut). A non-string recorded
/// value never matches.
pub fn same_start_token(recorded: Option<&Value>, observed: &str) -> bool {
    let Some(Value::String(r)) = recorded else {
        return false;
    };
    if r == observed {
        return true;
    }
    match (windows_start_micros(r), windows_start_micros(observed)) {
        (Some(a), Some(b)) => (a - b).abs() <= 1,
        _ => false,
    }
}

#[cfg(windows)]
mod win {
    use std::sync::OnceLock;

    type Handle = *mut core::ffi::c_void;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const ERROR_INVALID_PARAMETER: i32 = 87;
    const STILL_ACTIVE: u32 = 259;

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        millis: u16,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn GetExitCodeProcess(process: Handle, code: *mut u32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
        fn GetProcessTimes(
            process: Handle,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
        fn FileTimeToSystemTime(ft: *const FileTime, st: *mut SystemTime) -> i32;
        fn SystemTimeToTzSpecificLocalTime(
            tz: *const core::ffi::c_void,
            utc: *const SystemTime,
            local: *mut SystemTime,
        ) -> i32;
        fn SystemTimeToFileTime(st: *const SystemTime, ft: *mut FileTime) -> i32;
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

    fn as_u64(ft: FileTime) -> u64 {
        (u64::from(ft.high) << 32) | u64::from(ft.low)
    }

    /// Local offset from UTC, in minutes, at that instant (this zone's rules).
    fn offset_minutes(utc: FileTime) -> Option<i32> {
        let (mut st, mut local, mut lft) = (
            SystemTime::default(),
            SystemTime::default(),
            FileTime::default(),
        );
        // SAFETY: out-pointers to locals; a NULL zone means the active one.
        unsafe {
            if FileTimeToSystemTime(&utc, &mut st) == 0
                || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &st, &mut local) == 0
                || SystemTimeToFileTime(&local, &mut lft) == 0
            {
                return None;
            }
        }
        // SYSTEMTIME keeps milliseconds only; round the difference to minutes.
        let diff = as_u64(lft) as i64 - as_u64(utc) as i64;
        i32::try_from((diff + 300_000_000).div_euclid(600_000_000)).ok()
    }

    /// Which shape would an older phantombot's probe print here? wmic's, when
    /// it is installed (it was asked first), else PowerShell's.
    fn has_wmic() -> bool {
        static HAS: OnceLock<bool> = OnceLock::new();
        *HAS.get_or_init(|| {
            let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
            std::path::Path::new(&root)
                .join("System32\\wbem\\WMIC.exe")
                .is_file()
        })
    }

    /// `nativeWindowsStartToken`: the kernel's creation time, no child process.
    pub fn start_token(pid: i32) -> Option<String> {
        if pid <= 0 {
            return None;
        }
        let mut times = [FileTime::default(); 4];
        // SAFETY: plain Win32 calls on a handle we own and close.
        let ok = unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32);
            if h.is_null() {
                return None;
            }
            let [c, e, k, u] = &mut times;
            let ok = GetProcessTimes(h, c, e, k, u);
            CloseHandle(h);
            ok
        };
        let created = times[0];
        if ok == 0 || as_u64(created) == 0 {
            return None;
        }
        Some(super::format_windows_start(
            as_u64(created),
            has_wmic(),
            offset_minutes(created)?,
        ))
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

    // 2026-12-19T16:20:04.069169Z plus 3 sub-microsecond ticks.
    const FT: u64 = 1_797_697_204_000 * 10_000 + 691_693 + FILETIME_UNIX_EPOCH;

    #[test]
    fn windows_start_formats_match_the_typescript_engine() {
        assert_eq!(
            format_windows_start(FT, false, 60),
            "2026-12-19T17:20:04.0691690+01:00"
        );
        assert_eq!(
            format_windows_start(FT, false, 0),
            "2026-12-19T16:20:04.0691690+00:00"
        );
        assert_eq!(
            format_windows_start(FT, false, -330),
            "2026-12-19T10:50:04.0691690-05:30"
        );
        assert_eq!(
            format_windows_start(FT, true, 60),
            "20261219172004.069169+060"
        );
        assert_eq!(
            format_windows_start(FT, true, -300),
            "20261219112004.069169-300"
        );
        for cim in [true, false] {
            let t = format_windows_start(FT, cim, 120);
            assert_eq!(parse_windows_start(&t).as_deref(), Some(t.as_str()));
        }
    }

    #[test]
    fn windows_tokens_match_by_instant() {
        let s = |v: &str| Value::String(v.into());
        let iso = format_windows_start(FT, false, 60);
        assert!(same_start_token(
            Some(&s(&format_windows_start(FT, true, 0))),
            &iso
        ));
        assert!(same_start_token(
            Some(&s(&format_windows_start(FT, false, 120))),
            &iso
        ));
        assert_eq!(
            windows_start_micros("2026-12-19T16:20:04.069169Z"),
            windows_start_micros(&iso)
        );
        let utc = format_windows_start(FT, false, 0);
        assert!(same_start_token(
            Some(&s("2026-12-19T16:20:04.0691700+00:00")),
            &utc
        ));
        assert!(!same_start_token(
            Some(&s("2026-12-19T16:20:04.0691710+00:00")),
            &utc
        ));
        assert!(!same_start_token(
            Some(&s("20261219162004.069171+000")),
            &utc
        ));
        assert!(same_start_token(Some(&s("12345")), "12345"));
        assert!(!same_start_token(Some(&s("12345")), "12346"));
        assert!(!same_start_token(Some(&json!(12345)), "12345"));
        assert!(!same_start_token(None, "12345"));
        assert_eq!(windows_start_micros("Sat Dec 19 16:20:04 2026"), None);
        assert_eq!(windows_start_micros("98765"), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_token_comes_from_the_kernel() {
        let me = std::process::id() as i32;
        let t = start_token(me).expect("GetProcessTimes answers for ourselves");
        assert_eq!(parse_windows_start(&t).as_deref(), Some(t.as_str()));
        let at = windows_start_micros(&t).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_micros() as i64;
        assert!(at <= now && now - at < 3_600_000_000, "{t}");
        assert_eq!(start_token(0x7fff_fffc), None);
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
