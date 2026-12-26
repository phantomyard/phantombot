//! Port of `src/lib/windowsPath.ts` — Windows PATH handling for harness
//! children (#647).
//!
//! Two Windows facts the POSIX-shaped PATH helpers got wrong, leaving a fresh
//! install with no usable shell:
//!
//! 1. THE VARIABLE IS CALLED `Path`. A plain object keeps the original case
//!    (`Path`), so a `PATH` lookup sees nothing and a brand-new `PATH` key
//!    shadows the real one in the child environment. `path_key_of` and
//!    `normalize_path_key` find every case variant and collapse them.
//! 2. A DAEMON'S PATH IS A SNAPSHOT. `with_windows_login_path` APPENDS the
//!    machine + user PATH read fresh from the registry (the path a new
//!    interactive login gets) to whatever the daemon already carries, nothing
//!    removed, cached for 30 s.
//!
//! Everything here is a no-op on POSIX.

use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const WIN_DELIMITER: &str = ";";
pub const WINDOWS_MACHINE_ENV_KEY: &str =
    "HKLM\\SYSTEM\\CurrentControlSet\\Control\\Session Manager\\Environment";
pub const WINDOWS_USER_ENV_KEY: &str = "HKCU\\Environment";
/// How long a registry read is reused: long enough that a burst of spawns
/// costs one `reg query` pair, short enough that a fresh install is picked up
/// on the next turn without a daemon restart.
pub const WINDOWS_LOGIN_PATH_TTL_MS: f64 = 30_000.0;

const REG_QUERY_TIMEOUT: Duration = Duration::from_millis(5000);

/// A child environment as an ordered key/value list (JavaScript object order).
pub type Env = Vec<(String, String)>;

/// `process.platform` in TS terms: `"win32"` on Windows, else the OS name.
pub fn current_platform() -> &'static str {
    if cfg!(windows) {
        "win32"
    } else {
        std::env::consts::OS
    }
}

/// The key PATH lives under in `env`: on Windows whichever case variant is
/// present (`Path`, `PATH`, `path`); elsewhere, and when none is present,
/// `PATH`.
pub fn path_key_of(env: &Env, platform: &str) -> String {
    if platform != "win32" {
        return "PATH".to_string();
    }
    for (key, _) in env {
        if key.to_lowercase() == "path" {
            return key.clone();
        }
    }
    "PATH".to_string()
}

/// Case- and trailing-separator-insensitive identity of a PATH entry.
fn win_entry_id(entry: &str) -> String {
    crate::js::trim(entry)
        .trim_end_matches(['\\', '/'])
        .to_lowercase()
}

fn split_semicolon(value: &str) -> Vec<String> {
    value.split(WIN_DELIMITER).map(str::to_string).collect()
}

/// Join PATH entries, dropping blanks and (Windows-insensitive) duplicates.
fn merge_win_entries(groups: &[Vec<String>]) -> String {
    let mut seen: Vec<String> = Vec::new();
    let mut out: Vec<String> = Vec::new();
    for group in groups {
        for raw in group {
            let entry = crate::js::trim(raw);
            if entry.is_empty() {
                continue;
            }
            let id = win_entry_id(entry);
            if seen.contains(&id) {
                continue;
            }
            seen.push(id);
            out.push(entry.to_string());
        }
    }
    out.join(WIN_DELIMITER)
}

/// Collapse every case variant of PATH in `env` into ONE key, so a Windows
/// child can never be handed `Path` and `PATH` side by side. Entries are
/// merged in key order and de-duplicated; the surviving key is the first
/// variant present. No-op off Windows.
pub fn normalize_path_key(env: Env, platform: &str) -> Env {
    if platform != "win32" {
        return env;
    }
    let variants: Vec<usize> = env
        .iter()
        .enumerate()
        .filter(|(_, (key, _))| key.to_lowercase() == "path")
        .map(|(i, _)| i)
        .collect();
    if variants.len() <= 1 {
        return env;
    }
    let groups: Vec<Vec<String>> = variants
        .iter()
        .map(|&i| split_semicolon(&env[i].1))
        .collect();
    let merged = merge_win_entries(&groups);
    let first_key = env[variants[0]].0.clone();
    let mut out: Env = env
        .into_iter()
        .enumerate()
        .filter(|(i, _)| !variants.contains(i))
        .map(|(_, kv)| kv)
        .collect();
    // JavaScript: delete every variant, then assign `out[variants[0]] = merged`
    // — the surviving key lands at the end of the object.
    out.push((first_key, merged));
    out
}

/// Case-insensitive env lookup (Windows variable names are case-insensitive).
fn win_env_lookup<'a>(env: &'a Env, name: &str) -> Option<&'a str> {
    let wanted = name.to_lowercase();
    env.iter()
        .find(|(key, _)| key.to_lowercase() == wanted)
        .map(|(_, value)| value.as_str())
}

/// Expand `%VAR%` references the way the logon process expands a
/// REG_EXPAND_SZ PATH. An unknown variable is left verbatim (as Windows
/// does).
pub fn expand_windows_env_refs(value: &str, env: &Env) -> String {
    static REF_RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = REF_RE.get_or_init(|| regex::Regex::new(r"%([^%;]+)%").expect("static regex"));
    re.replace_all(value, |caps: &regex::Captures<'_>| {
        let name = &caps[1];
        match win_env_lookup(env, name) {
            Some(resolved) => resolved.to_string(),
            None => caps[0].to_string(),
        }
    })
    .into_owned()
}

/// Pull the `Path` value out of `reg query <key> /v Path` output:
///
/// ```text
/// HKEY_CURRENT_USER\Environment
///     Path    REG_EXPAND_SZ    %USERPROFILE%\bin;C:\tools
/// ```
///
/// `None` when the value is absent or the output is not what we expect.
pub fn parse_reg_query_path(stdout: &str) -> Option<String> {
    static LINE_RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = LINE_RE.get_or_init(|| {
        regex::Regex::new(r"(?i)^\s+path\s+REG_(?:EXPAND_)?SZ(?:\s+(.*))?$").expect("static regex")
    });
    for line in stdout.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(caps) = re.captures(line) {
            return Some(
                caps.get(1)
                    .map_or("", |m| crate::js::trim(m.as_str()))
                    .to_string(),
            );
        }
    }
    None
}

/// Reads the raw (unexpanded) `Path` value of one registry key, or `None`.
pub type RegistryPathReader<'a> = dyn Fn(&str) -> Option<String> + 'a;

/// Spawn `cmd` with a deadline, draining stdout on a reader thread from the
/// start. `Bun.spawnSync` read the pipe concurrently; polling `try_wait()`
/// with an unread pipe stalls the child once the (small, on Windows)
/// anonymous-pipe buffer fills, so a long `Path` value would die on the
/// deadline and read as "no value". The timeouts mirror the TS contract: on
/// expiry the child is killed and waited, then the reader is joined. Never
/// panics; spawn/wait failure is `None`.
fn run_with_output_deadline(
    mut cmd: Command,
    timeout: Duration,
) -> Option<(std::process::ExitStatus, Vec<u8>)> {
    use std::io::Read;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let mut pipe = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        if let Some(p) = pipe.as_mut() {
            let _ = p.read_to_end(&mut out);
        }
        out
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let out = reader.join().unwrap_or_default();
    Some((status?, out))
}

/// Run `reg.exe query <key> /v Path` with a 5 s kill. Never panics; any
/// failure is `None`.
fn run_reg_query(program: &str, reg_key: &str) -> Option<String> {
    let mut cmd = Command::new(program);
    cmd.args(["query", reg_key, "/v", "Path"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let (status, out) = run_with_output_deadline(cmd, REG_QUERY_TIMEOUT)?;
    if !status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

/// Default reader: `reg.exe query`, invoked by ABSOLUTE path under SystemRoot
/// — the whole point is to work when PATH is broken, so this must not depend
/// on PATH to find reg.exe. Never throws; any failure reads as "no value".
pub fn default_registry_path_reader(env: &Env) -> impl Fn(&str) -> Option<String> + '_ {
    move |reg_key: &str| {
        let root = win_env_lookup(env, "SystemRoot")
            .or_else(|| win_env_lookup(env, "windir"))
            .unwrap_or("C:\\Windows");
        let reg = format!("{root}\\System32\\reg.exe");
        let stdout = run_reg_query(&reg, reg_key)?;
        parse_reg_query_path(&stdout)
    }
}

/// The PATH entries a fresh interactive login would get: machine PATH first,
/// then user PATH (the order Windows composes them in), `%VAR%` references
/// expanded against `env`. Empty when neither key yields a value.
pub fn read_windows_login_path(env: &Env, reader: &RegistryPathReader<'_>) -> Vec<String> {
    let mut entries: Vec<String> = Vec::new();
    for reg_key in [WINDOWS_MACHINE_ENV_KEY, WINDOWS_USER_ENV_KEY] {
        let raw = match reader(reg_key) {
            Some(raw) if !raw.is_empty() => raw,
            _ => continue,
        };
        for part in split_semicolon(&expand_windows_env_refs(&raw, env)) {
            let trimmed = crate::js::trim(&part);
            if !trimmed.is_empty() {
                entries.push(trimmed.to_string());
            }
        }
    }
    entries
}

#[derive(Default)]
struct CacheState {
    cached: Option<(f64, Vec<String>)>,
    warned_empty: bool,
}

fn cache_state() -> &'static Mutex<CacheState> {
    static STATE: OnceLock<Mutex<CacheState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(CacheState::default()))
}

fn lock_cache() -> std::sync::MutexGuard<'static, CacheState> {
    cache_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Test-only: drop the cached registry read.
pub fn clear_windows_login_path_cache() {
    let mut state = lock_cache();
    state.cached = None;
    state.warned_empty = false;
}

/// Injected seams for [`with_windows_login_path`]; all default to the host.
#[derive(Default)]
pub struct WindowsLoginPathOptions<'a> {
    pub platform: Option<&'a str>,
    pub reader: Option<&'a RegistryPathReader<'a>>,
    pub now: Option<f64>,
}

/// Give a Windows child the full login PATH: every machine- and user-PATH
/// entry from the registry that the env does not already carry is APPENDED,
/// so what the daemon already had keeps its precedence and nothing is
/// removed. Also collapses `Path`/`PATH` duplicates first (see
/// [`normalize_path_key`]).
///
/// Returns `env` unchanged when nothing changes; never mutates the caller's
/// env. No-op off Windows. A failed registry read leaves the env as it was.
pub fn with_windows_login_path(env: Env, opts: &WindowsLoginPathOptions<'_>) -> Env {
    let platform: &str = match opts.platform {
        Some(p) => p,
        None => current_platform(),
    };
    if platform != "win32" {
        return env;
    }
    let base = normalize_path_key(env, platform);

    let now = opts.now.unwrap_or_else(crate::js::now_ms);
    let mut login: Option<Vec<String>> = None;
    if opts.reader.is_none() {
        let state = lock_cache();
        if let Some((at, entries)) = &state.cached {
            if now - *at < WINDOWS_LOGIN_PATH_TTL_MS {
                login = Some(entries.clone());
            }
        }
    }

    let login = match login {
        Some(entries) => entries,
        None => {
            let default_reader = default_registry_path_reader(&base);
            let reader: &RegistryPathReader<'_> = match opts.reader {
                Some(reader) => reader,
                None => &default_reader,
            };
            let entries = read_windows_login_path(&base, reader);
            let mut state = lock_cache();
            if opts.reader.is_none() {
                state.cached = Some((now, entries.clone()));
            }
            if entries.is_empty() && !state.warned_empty {
                state.warned_empty = true;
                drop(state);
                crate::log::warn(
                    "windowsPath: could not read the machine/user PATH from the registry; \
                     harness children keep the daemon's own PATH",
                    &[],
                );
            }
            entries
        }
    };
    if login.is_empty() {
        return base;
    }

    let key = path_key_of(&base, platform);
    let current = base
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    let merged = merge_win_entries(&[split_semicolon(&current), login]);
    if merged == current {
        return base;
    }
    let pos = base.iter().position(|(k, _)| *k == key);
    let mut out = base;
    match pos {
        Some(i) => out[i].1 = merged,
        None => out.push((key, merged)),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn get(env: &Env, key: &str) -> Option<String> {
        env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    #[test]
    fn path_key_follows_platform_and_case_variants() {
        assert_eq!(path_key_of(&env(&[("Path", "C:\\a")]), "linux"), "PATH");
        assert_eq!(path_key_of(&env(&[("Path", "C:\\a")]), "win32"), "Path");
        assert_eq!(path_key_of(&env(&[("path", "x")]), "win32"), "path");
        assert_eq!(path_key_of(&env(&[("OTHER", "x")]), "win32"), "PATH");
        assert_eq!(path_key_of(&Env::new(), "win32"), "PATH");
    }

    #[test]
    fn normalize_merges_case_variants_deduping_entries() {
        let out = normalize_path_key(
            env(&[
                ("Path", "C:\\a;C:\\b"),
                ("OTHER", "1"),
                ("PATH", "c:\\A\\;C:\\c"),
            ]),
            "win32",
        );
        // First variant survives (moved to the end, as JS delete+assign does).
        assert_eq!(out, env(&[("OTHER", "1"), ("Path", "C:\\a;C:\\b;C:\\c")]));
    }

    #[test]
    fn normalize_is_noop_off_windows_or_with_one_variant() {
        let original = env(&[("Path", "x"), ("PATH", "y")]);
        assert_eq!(normalize_path_key(original.clone(), "linux"), original);
        let single = env(&[("Path", "x")]);
        assert_eq!(normalize_path_key(single.clone(), "win32"), single);
    }

    #[test]
    fn normalize_keeps_trailing_separator_identity() {
        let out = normalize_path_key(
            env(&[("Path", "C:\\Tools\\;/usr/bin"), ("path", "c:\\tools")]),
            "win32",
        );
        assert_eq!(get(&out, "Path").as_deref(), Some("C:\\Tools\\;/usr/bin"));
    }

    #[test]
    fn expand_refs_expands_known_and_keeps_unknown_verbatim() {
        let e = env(&[
            ("userprofile", "C:\\Users\\me"),
            ("SystemRoot", "C:\\Windows"),
        ]);
        assert_eq!(
            expand_windows_env_refs("%USERPROFILE%\\bin;%NOPE%;C:\\x", &e),
            "C:\\Users\\me\\bin;%NOPE%;C:\\x"
        );
        assert_eq!(expand_windows_env_refs("50% off", &e), "50% off");
        assert_eq!(expand_windows_env_refs("%%", &e), "%%");
    }

    #[test]
    fn expand_refs_does_not_span_a_semicolon() {
        let e = env(&[("A", "1")]);
        assert_eq!(expand_windows_env_refs("%A%;%B%", &e), "1;%B%");
    }

    #[test]
    fn parse_reg_query_reads_expand_sz_and_sz() {
        let expand = "HKEY_CURRENT_USER\\Environment\r\n    Path    REG_EXPAND_SZ    %USERPROFILE%\\bin;C:\\tools\r\n";
        assert_eq!(
            parse_reg_query_path(expand).as_deref(),
            Some("%USERPROFILE%\\bin;C:\\tools")
        );
        let plain = "HKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Control\\Session Manager\\Environment\n    Path    REG_SZ    C:\\Windows\\System32\n";
        assert_eq!(
            parse_reg_query_path(plain).as_deref(),
            Some("C:\\Windows\\System32")
        );
    }

    #[test]
    fn parse_reg_query_handles_empty_and_missing() {
        let empty = "HKEY_CURRENT_USER\\Environment\n    Path    REG_EXPAND_SZ\n";
        assert_eq!(parse_reg_query_path(empty).as_deref(), Some(""));
        assert_eq!(
            parse_reg_query_path(
                "ERROR: The system was unable to find the specified registry key or value.\n"
            ),
            None
        );
        assert_eq!(parse_reg_query_path(""), None);
    }

    #[test]
    fn parse_reg_query_is_case_insensitive_and_ignores_other_lines() {
        let out = "HKEY_CURRENT_USER\\Environment\n    something    REG_SZ    nope\n    PATH    REG_SZ    C:\\p\n";
        assert_eq!(parse_reg_query_path(out).as_deref(), Some("C:\\p"));
    }

    #[test]
    fn read_login_path_is_machine_then_user_with_expansion() {
        let e = env(&[("USERPROFILE", "C:\\Users\\me")]);
        let reader = |key: &str| match key {
            WINDOWS_MACHINE_ENV_KEY => {
                Some("C:\\Windows\\System32;%USERPROFILE%\\..\\..\\".to_string())
            }
            WINDOWS_USER_ENV_KEY => Some(" %USERPROFILE%\\bin ;;C:\\Tools".to_string()),
            _ => None,
        };
        assert_eq!(
            read_windows_login_path(&e, &reader),
            vec![
                "C:\\Windows\\System32",
                "C:\\Users\\me\\..\\..\\",
                "C:\\Users\\me\\bin",
                "C:\\Tools",
            ]
        );
    }

    #[test]
    fn read_login_path_skips_empty_or_missing_keys() {
        let e = Env::new();
        let reader = |key: &str| match key {
            WINDOWS_MACHINE_ENV_KEY => Some(String::new()),
            _ => None,
        };
        assert!(read_windows_login_path(&e, &reader).is_empty());
    }

    #[test]
    fn with_login_path_is_noop_off_windows() {
        let original = env(&[("Path", "C:\\a")]);
        let opts = WindowsLoginPathOptions {
            platform: Some("linux"),
            ..Default::default()
        };
        assert_eq!(with_windows_login_path(original.clone(), &opts), original);
    }

    #[test]
    fn with_login_path_appends_missing_and_keeps_existing_first() {
        let opts = WindowsLoginPathOptions {
            platform: Some("win32"),
            reader: Some(&|key: &str| match key {
                WINDOWS_MACHINE_ENV_KEY => Some("C:\\Windows\\System32;C:\\DAEMON".to_string()),
                WINDOWS_USER_ENV_KEY => Some("C:\\Users\\me\\bin".to_string()),
                _ => None,
            }),
            now: Some(1_000.0),
        };
        let out = with_windows_login_path(env(&[("Path", "C:\\DAEMON")]), &opts);
        assert_eq!(
            get(&out, "Path").as_deref(),
            Some("C:\\DAEMON;C:\\Windows\\System32;C:\\Users\\me\\bin")
        );
    }

    #[test]
    fn with_login_path_collapses_variants_and_creates_missing_key() {
        let reader = |key: &str| {
            if key == WINDOWS_MACHINE_ENV_KEY {
                Some("C:\\m".to_string())
            } else {
                None
            }
        };
        let opts = WindowsLoginPathOptions {
            platform: Some("win32"),
            reader: Some(&reader),
            now: Some(1_000.0),
        };
        let out =
            with_windows_login_path(env(&[("Path", "C:\\a"), ("path", "C:\\a\\;C:\\b")]), &opts);
        assert_eq!(out, env(&[("Path", "C:\\a;C:\\b;C:\\m")]));
        let out = with_windows_login_path(env(&[("OTHER", "1")]), &opts);
        assert_eq!(out, env(&[("OTHER", "1"), ("PATH", "C:\\m")]));
    }

    #[test]
    fn with_login_path_returns_env_when_nothing_changes() {
        let opts = WindowsLoginPathOptions {
            platform: Some("win32"),
            reader: Some(&|key: &str| {
                (key == WINDOWS_MACHINE_ENV_KEY).then(|| "C:\\a".to_string())
            }),
            now: Some(1_000.0),
        };
        let original = env(&[("Path", "C:\\a")]);
        assert_eq!(with_windows_login_path(original.clone(), &opts), original);
    }

    #[test]
    fn with_login_path_failed_read_leaves_env_as_it_was() {
        let opts = WindowsLoginPathOptions {
            platform: Some("win32"),
            reader: Some(&|_key: &str| None),
            now: Some(1_000.0),
        };
        let original = env(&[("Path", "C:\\a"), ("PATH", "C:\\b")]);
        let expected = normalize_path_key(original.clone(), "win32");
        assert_eq!(with_windows_login_path(original, &opts), expected);
    }

    #[test]
    fn cache_clear_resets_state() {
        clear_windows_login_path_cache();
        assert!(lock_cache().cached.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn run_with_output_deadline_drains_a_pipe_larger_than_the_buffer() {
        // A >8 KiB Path value: the old try_wait-then-read left the child's
        // stdout pipe unread, which stalls once the pipe buffer fills.
        let value = "C:\\Windows\\System32;".repeat(600);
        assert!(value.len() > 8192, "{}", value.len());
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(format!(
            "printf 'HKEY_CURRENT_USER\\\\Environment\\r\\n    Path    REG_SZ    %s\\r\\n' '{value}'"
        ));
        let (status, out) =
            run_with_output_deadline(cmd, Duration::from_secs(5)).expect("captured");
        assert!(status.success());
        let text = String::from_utf8_lossy(&out).into_owned();
        assert_eq!(parse_reg_query_path(&text).as_deref(), Some(value.as_str()));
    }
}
