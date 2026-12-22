//! `lib/logRotate.ts`, ported: size-capped rotation for phantombot's
//! file-based service logs (#428).
//!
//! Only two platforms need this. On Linux the systemd --user units log to
//! journald, which rotates on its own; on macOS launchd appends forever to the
//! `StandardOutPath`/`StandardErrorPath` files baked into the plist, and on
//! Windows each scheduled task appends with `cmd >>`. Neither caps anything, so
//! a long-lived box grows a single log file without limit.
//!
//! COPY-TRUNCATE, NEVER RENAME — this is the whole design. The live file is
//! held open by a process we do not control (launchd, or the always-on `cmd`
//! wrapper) with an O_APPEND descriptor, and a descriptor follows the INODE:
//! rename the live file to `.1` and the writer keeps appending to the renamed
//! inode forever, so the freshly-created `<name>.log` stays empty. Copying the
//! bytes out and then truncating the original in place keeps the writer's
//! descriptor on the same inode, and O_APPEND recomputes the offset per write,
//! so the file refills from 0 rather than leaving a sparse hole.
//!
//! The known cost of copy-truncate (logrotate's `copytruncate` has the same
//! one): lines written between the copy and the truncate are lost. Rotated
//! generations (`<name>.log.1` … `.log.N`) are NOT held open by anyone, so
//! those are shifted with plain renames.
//!
//! The TypeScript is async over node:fs/promises; this port is synchronous —
//! every call blocks on the same handful of syscalls, and the heartbeat that
//! drives it is a single-threaded pass anyway.

use crate::binary_identity::is_current_phantombot_binary;
use crate::js;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Per-file size above which a log is rotated.
pub const DEFAULT_MAX_BYTES: u64 = 16 * 1024 * 1024;
/// How many rotated generations to retain per log file.
pub const DEFAULT_KEEP: u64 = 3;
/// A lock older than this is treated as abandoned by a crashed rotation.
pub const LOCK_STALE_MS: f64 = 5.0 * 60_000.0;

const LOCK_FILE: &str = ".rotate.lock";
/// Second lock, taken ONLY to serialise the takeover of a stale [`LOCK_FILE`].
/// Every mutation of the real lock happens while holding this, so "is it still
/// stale?" can be re-checked without a race.
const STEAL_FILE: &str = ".rotate.lock.steal";

/// Input for [`rotate_log_dir`].
#[derive(Debug, Clone)]
pub struct RotateLogDirInput {
    /// Directory of `*.log` files to rotate.
    pub dir: PathBuf,
    /// Rotate a file once it exceeds this many bytes. Default 16 MiB.
    pub max_bytes: Option<u64>,
    /// Retained generations per file; 0 discards instead of keeping. Default 3.
    pub keep: Option<u64>,
    /// Injectable clock, for lock staleness. Default `js::now_ms()`.
    pub now_ms: Option<f64>,
}

impl RotateLogDirInput {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            max_bytes: None,
            keep: None,
            now_ms: None,
        }
    }
}

/// One log file that was rotated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotatedLog {
    /// Base name of the rotated log.
    pub file: String,
    /// Size in bytes at the moment it was rotated.
    pub bytes: u64,
}

/// One over-cap file that could not be rotated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedLog {
    pub file: String,
    /// Error code (`EBUSY`, `EACCES`, …) or message.
    pub reason: String,
}

/// Outcome of one rotation pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotateLogDirResult {
    pub dir: PathBuf,
    pub rotated: Vec<RotatedLog>,
    /// Files that were over the cap but could not be rotated.
    pub skipped: Vec<SkippedLog>,
    /// True when another rotation holds the directory lock; nothing was done.
    pub locked_out: bool,
}

/// Read-only view of a log directory, for `doctor`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogDirStats {
    /// Total bytes of every `*.log*` file (live and rotated) under `dir`.
    pub bytes: u64,
    /// Live logs already over the cap; the next pass rotates these.
    pub over_cap: Vec<String>,
}

/// Contents of a held lock: owner pid, when it was taken, and its token.
#[derive(Debug, Clone, Default)]
struct LockHolder {
    held_at: Option<f64>,
    token: Option<String>,
}

/// ECMAScript white space, as `js::trim` defines it.
fn is_js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}'
}

/// `Number(raw)` for the forms an env var carries. `None` is `NaN`.
fn js_number(raw: &str) -> Option<f64> {
    let t = js::trim(raw);
    if t.is_empty() {
        return Some(0.0);
    }
    let lower = t.to_ascii_lowercase();
    for (prefix, radix) in [("0x", 16), ("0b", 2), ("0o", 8)] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            return u64::from_str_radix(rest, radix).ok().map(|v| v as f64);
        }
    }
    t.parse::<f64>().ok()
}

/// Read the numeric override from `name`, ignoring anything that isn't a
/// finite, non-negative number. A typo'd env var must never disable rotation
/// or set a nonsense cap — it falls back to the default instead.
fn numeric_env(name: &str, fallback: u64) -> u64 {
    let raw = match std::env::var(name) {
        Ok(v) => v,
        Err(_) => return fallback,
    };
    if js::trim(&raw).is_empty() {
        return fallback;
    }
    match js_number(&raw) {
        Some(n) if n.is_finite() && n >= 0.0 => n.floor() as u64,
        _ => fallback,
    }
}

/// Configured per-file cap (`PHANTOMBOT_LOG_MAX_BYTES`, else 16 MiB).
pub fn configured_max_bytes() -> u64 {
    let n = numeric_env("PHANTOMBOT_LOG_MAX_BYTES", DEFAULT_MAX_BYTES);
    // 0 would mean "rotate on every pass", which is a footgun, not a setting.
    if n > 0 {
        n
    } else {
        DEFAULT_MAX_BYTES
    }
}

/// Configured retained generations (`PHANTOMBOT_LOG_KEEP`, else 3).
pub fn configured_keep() -> u64 {
    numeric_env("PHANTOMBOT_LOG_KEEP", DEFAULT_KEEP)
}

/// A random token in the shape `randomUUID()` writes (8-4-4-4-12 hex).
fn random_token() -> String {
    let mut b: [u8; 16] = rand::random();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

fn read_lock(path: &Path) -> Option<LockHolder> {
    let body = match fs::read_to_string(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        // Unreadable but present — treat it as a holder with no timestamp,
        // which makes it stale (and therefore stealable) rather than permanent.
        Err(_) => return Some(LockHolder::default()),
    };
    let trimmed = js::trim(&body);
    let mut parts = trimmed.split(is_js_space).filter(|s| !s.is_empty());
    let _pid = parts.next();
    let iso = parts.next();
    let token = parts.next();
    let held_at = iso.and_then(js::parse_iso).filter(|t| t.is_finite());
    Some(LockHolder {
        held_at,
        token: token.map(str::to_string),
    })
}

fn is_stale(holder: &LockHolder, now_ms: f64) -> bool {
    match holder.held_at {
        None => true,
        Some(t) => now_ms - t >= LOCK_STALE_MS,
    }
}

/// Create the lock exclusively. Returns our token, or `None` if it exists.
fn create_lock(path: &Path, now_ms: f64) -> io::Result<Option<String>> {
    let token = random_token();
    let body = format!("{} {} {}\n", std::process::id(), js::iso(now_ms), token);
    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut f) => {
            f.write_all(body.as_bytes())?;
            Ok(Some(token))
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(None),
        Err(e) => Err(e),
    }
}

/// Take the directory lock. Two personas' heartbeats can fire at the same
/// second and both target the same shared log directory; without this they can
/// interleave the generation shift and lose (or duplicate) a generation.
/// Returns the owner token, or `None` when a FRESH lock is already held.
///
/// Takeover of a STALE lock (left by a crashed pass, so rotation cannot wedge
/// forever) is the delicate part: a plain overwrite lets every contender that
/// read the same stale timestamp decide it won. So the steal is serialised by a
/// SECOND exclusive create — `create_new` is atomic on every supported
/// platform — and the winner re-reads the lock while holding it.
pub fn acquire_lock(dir: &Path, now_ms: f64) -> io::Result<Option<String>> {
    let path = dir.join(LOCK_FILE);
    let steal = dir.join(STEAL_FILE);

    if let Some(token) = create_lock(&path, now_ms)? {
        return Ok(Some(token));
    }

    // Vanished between the create and the read — one more uncontended attempt.
    let holder = match read_lock(&path) {
        None => return create_lock(&path, now_ms),
        Some(h) => h,
    };
    if !is_stale(&holder, now_ms) {
        return Ok(None);
    }

    // Serialise the steal. Only the winner of this create may touch the lock.
    if create_lock(&steal, now_ms)?.is_none() {
        // Someone else is stealing right now, or crashed mid-steal. A steal
        // lock that is itself stale is cleared here so the NEXT pass can
        // proceed; clearing and stealing in one pass would reintroduce the
        // race.
        if let Some(sh) = read_lock(&steal) {
            if is_stale(&sh, now_ms) {
                let _ = fs::remove_file(&steal);
            }
        }
        return Ok(None);
    }

    let outcome = (|| -> io::Result<Option<String>> {
        // Re-check under the steal lock: this is the read that cannot be raced.
        if let Some(current) = read_lock(&path) {
            if !is_stale(&current, now_ms) {
                return Ok(None);
            }
        }
        let _ = fs::remove_file(&path);
        create_lock(&path, now_ms)
    })();
    let _ = fs::remove_file(&steal);
    outcome
}

/// Release a lock we own. Ownership is checked against the token we wrote: a
/// pass whose lock was stolen as stale must not delete the successor's lock
/// and hand a third pass the directory mid-rotation.
///
/// The token check alone is not enough, because reading the token and deleting
/// the file are two syscalls. So the release runs under the same [`STEAL_FILE`]
/// lock that serialises takeover in [`acquire_lock`]: every mutation of the
/// real lock — steal and release alike — happens while holding it.
///
/// If the steal lock cannot be taken, a takeover is in flight right now (or a
/// pass crashed mid-steal). Either way we return WITHOUT deleting: not
/// deleting is always safe (a leftover lock is stale within [`LOCK_STALE_MS`]
/// and stealable by the next pass), whereas deleting under a racing takeover
/// is the bug this guards.
///
/// `after_ownership_read` is the test hook the TypeScript exposes: it runs
/// between the ownership read and the unlink, i.e. exactly at the interleave a
/// check-then-unlink release would lose.
pub fn release_lock(
    dir: &Path,
    token: &str,
    now_ms: f64,
    after_ownership_read: Option<&dyn Fn()>,
) -> io::Result<()> {
    let path = dir.join(LOCK_FILE);
    let steal = dir.join(STEAL_FILE);

    if create_lock(&steal, now_ms)?.is_none() {
        // A steal lock left behind by a crashed pass must not wedge later
        // passes, so clear it once it is itself stale — but do NOT take it
        // here. Leaving our own lock in place is safe; it goes stale and the
        // next pass steals it.
        if let Some(sh) = read_lock(&steal) {
            if is_stale(&sh, now_ms) {
                let _ = fs::remove_file(&steal);
            }
        }
        return Ok(());
    }

    let holder = read_lock(&path);
    if let Some(cb) = after_ownership_read {
        cb();
    }
    if let Some(h) = holder {
        if h.token.as_deref() == Some(token) {
            // Already gone — nothing to release.
            let _ = fs::remove_file(&path);
        }
    }
    let _ = fs::remove_file(&steal);
    Ok(())
}

/// `<path>.<n>`.
fn numbered(path: &Path, n: u64) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(format!(".{n}"));
    PathBuf::from(os)
}

/// Absolute paths of `<path>.<n>` generations with `n >= min`.
fn generations_at_least(path: &Path, min: u64) -> io::Result<Vec<PathBuf>> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let base = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let prefix = format!("{base}.");
    let mut hits = Vec::new();
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name().to_string_lossy().to_string();
        if !name.starts_with(&prefix) {
            continue;
        }
        let rest = &name[prefix.len()..];
        if let Some(n) = js_number(rest) {
            if n.is_finite() && n.fract() == 0.0 && n >= min as f64 {
                hits.push(dir.join(name));
            }
        }
    }
    Ok(hits)
}

/// Snapshot the live file into `.1` and truncate it in place, shifting the
/// existing generations up by one and dropping anything beyond `keep`.
///
/// ORDER MATTERS. The copy is the step most likely to fail (on Windows the live
/// log can be held by the writing `cmd`, which surfaces as EBUSY/EACCES), and
/// pruning/shifting first would mean a file that never manages to copy loses a
/// generation on every heartbeat until all retained history is gone. So the
/// copy goes to a temporary file in the same directory FIRST; only once those
/// bytes are safely on disk are the existing generations touched, and the
/// snapshot is published with a rename. Every failure path removes the
/// temporary and leaves the live file and all generations exactly as they were.
///
/// `keep == 0` means "discard", not "keep what is already there".
fn rotate_one(path: &Path, keep: u64) -> io::Result<()> {
    if keep > 0 {
        // Not `*.log`, and not a numeric generation, so neither the rotation
        // scan nor the prune scan can ever mistake it for a log.
        let mut os = path.as_os_str().to_os_string();
        os.push(format!(".rotating-{}", random_token()));
        let tmp = PathBuf::from(os);
        let outcome = (|| -> io::Result<()> {
            fs::copy(path, &tmp)?;
            // Prune every generation at or beyond `keep` before shifting.
            for dead in generations_at_least(path, keep)? {
                fs::remove_file(&dead)?;
            }
            let mut i = keep;
            while i > 1 {
                i -= 1;
                let from = numbered(path, i);
                if from.exists() {
                    fs::rename(&from, numbered(path, i + 1))?;
                }
            }
            fs::rename(&tmp, numbered(path, 1))?;
            Ok(())
        })();
        if outcome.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        outcome?;
    } else {
        for dead in generations_at_least(path, 1)? {
            fs::remove_file(&dead)?;
        }
    }
    OpenOptions::new().write(true).open(path)?.set_len(0)
}

/// Node's `err.code ?? err.message` for the failure reasons a rotation pass
/// reports. The names match the POSIX codes the TypeScript surfaces on Linux
/// and macOS; elsewhere it is the OS error text.
fn err_reason(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::NotFound => "ENOENT".to_string(),
        io::ErrorKind::PermissionDenied => "EACCES".to_string(),
        io::ErrorKind::AlreadyExists => "EEXIST".to_string(),
        _ => e.to_string(),
    }
}

/// Rotate every `*.log` in `dir` that exceeds the size cap. Already-rotated
/// generations (`*.log.1`) are not candidates — the `.log` suffix test excludes
/// them, so a generation is never rotated twice.
///
/// Never throws for a single unrotatable file: on Windows the live log can be
/// locked by the writing `cmd`, which surfaces as EBUSY/EPERM. That file is
/// reported in `skipped` and the pass continues.
pub fn rotate_log_dir(input: &RotateLogDirInput) -> io::Result<RotateLogDirResult> {
    let max_bytes = input.max_bytes.unwrap_or_else(configured_max_bytes);
    let keep = input.keep.unwrap_or_else(configured_keep);
    let now_ms = input.now_ms.unwrap_or_else(js::now_ms);
    let mut result = RotateLogDirResult {
        dir: input.dir.clone(),
        rotated: Vec::new(),
        skipped: Vec::new(),
        locked_out: false,
    };
    if !input.dir.exists() {
        return Ok(result);
    }

    let token = match acquire_lock(&input.dir, now_ms)? {
        Some(t) => t,
        None => {
            result.locked_out = true;
            return Ok(result);
        }
    };

    let outcome = (|| -> io::Result<()> {
        let mut names: Vec<String> = fs::read_dir(&input.dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".log"))
            .collect();
        names.sort();
        for name in names {
            let path = input.dir.join(&name);
            let one = (|| -> io::Result<()> {
                let s = fs::metadata(&path)?;
                if !s.is_file() || s.len() <= max_bytes {
                    return Ok(());
                }
                rotate_one(&path, keep)?;
                result.rotated.push(RotatedLog {
                    file: name.clone(),
                    bytes: s.len(),
                });
                Ok(())
            })();
            if let Err(e) = one {
                result.skipped.push(SkippedLog {
                    file: name.clone(),
                    reason: err_reason(&e),
                });
            }
        }
        Ok(())
    })();

    // `releaseLock(dir, token)` in the TypeScript takes the default clock.
    let _ = release_lock(&input.dir, &token, js::now_ms(), None);
    outcome?;
    Ok(result)
}

/// Size up a log directory without touching it. Takes no lock and renames
/// nothing, so it is safe to call while a rotation is in flight — a file that
/// vanishes mid-scan simply contributes nothing.
pub fn inspect_log_dir(dir: &Path, max_bytes: u64) -> LogDirStats {
    let mut stats = LogDirStats::default();
    if !dir.exists() {
        return stats;
    }
    let mut names: Vec<String> = match fs::read_dir(dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect(),
        Err(_) => return stats,
    };
    names.sort();
    for name in names {
        if !name.contains(".log") {
            continue;
        }
        let Ok(s) = fs::metadata(dir.join(&name)) else {
            // Raced with a rotation — a missing file contributes nothing.
            continue;
        };
        if !s.is_file() {
            continue;
        }
        stats.bytes += s.len();
        // Only LIVE logs are rotation candidates; a `.log.1` generation is
        // already rotated and is never a candidate again.
        if name.ends_with(".log") && s.len() > max_bytes {
            stats.over_cap.push(name);
        }
    }
    stats
}

/// Where [`rotate_service_logs`] finds logs when no directory is injected.
/// Mirrors `serviceLogDir()` in `lib/platform.ts`: macOS launchd, Windows
/// Task Scheduler, and `None` on Linux (journald rotates on its own).
pub fn service_log_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        Some(crate::services::launchd::launchd_logs_dir())
    }
    #[cfg(target_os = "windows")]
    {
        Some(crate::services::task_scheduler::task_logs_dir())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        None
    }
}

/// The `dir?: string | null` argument of `rotateServiceLogs`: `Default` uses
/// the host's service log directory, `None` is the TypeScript `null` ("this
/// platform has none"), `Path` is an injected directory.
#[derive(Debug, Clone)]
pub enum LogDirOverride {
    Default,
    None,
    Path(PathBuf),
}

/// Input for [`rotate_service_logs`]; both fields exist to be injected.
#[derive(Debug, Clone, Default)]
pub struct RotateServiceLogsInput {
    pub dir: Option<LogDirOverride>,
    /// Whether we are the INSTALLED binary. Defaults to a real check of the
    /// running executable.
    pub installed: Option<bool>,
}

/// Rotate the host's service logs, or return `None` when there is nothing to
/// do.
///
/// Guarded on binary identity for the same reason the service self-heal is: a
/// dev run (or a test that reaches production code by accident) shares the
/// developer's real log directory, and truncating a developer's logs from a
/// unit test is not an acceptable side effect of running the suite.
pub fn rotate_service_logs(
    input: &RotateServiceLogsInput,
) -> io::Result<Option<RotateLogDirResult>> {
    let installed = input.installed.unwrap_or_else(is_current_phantombot_binary);
    if !installed {
        return Ok(None);
    }
    let dir = match input.dir.as_ref().unwrap_or(&LogDirOverride::Default) {
        LogDirOverride::Default => service_log_dir(),
        LogDirOverride::None => None,
        LogDirOverride::Path(p) => Some(p.clone()),
    };
    let Some(dir) = dir else {
        return Ok(None);
    };
    rotate_log_dir(&RotateLogDirInput::new(dir)).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_log(dir: &Path, name: &str, bytes: usize) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, "x".repeat(bytes)).unwrap();
        path
    }

    fn read(dir: &Path, name: &str) -> String {
        fs::read_to_string(dir.join(name)).unwrap()
    }

    #[test]
    fn rotates_a_log_over_the_cap_and_leaves_one_under_it_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_log(dir, "big.log", 200);
        write_log(dir, "small.log", 10);

        let r = rotate_log_dir(&RotateLogDirInput {
            max_bytes: Some(100),
            ..RotateLogDirInput::new(dir)
        })
        .unwrap();

        assert_eq!(
            r.rotated.iter().map(|f| f.file.clone()).collect::<Vec<_>>(),
            vec!["big.log"]
        );
        assert_eq!(r.rotated[0].bytes, 200);
        assert!(r.skipped.is_empty());
        assert!(!r.locked_out);
        assert_eq!(fs::metadata(dir.join("big.log")).unwrap().len(), 0);
        assert_eq!(read(dir, "big.log.1").len(), 200);
        assert_eq!(fs::metadata(dir.join("small.log")).unwrap().len(), 10);
        assert!(!dir.join("small.log.1").exists());
    }

    /// The regression test for the whole design: a writer holding the live
    /// file across the rotation keeps writing to the LIVE path, because the
    /// file was truncated in place rather than renamed.
    #[test]
    fn a_writer_holding_the_live_file_keeps_writing_to_the_live_path() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let path = write_log(dir, "held.log", 200);
        let mut fh = OpenOptions::new().append(true).open(&path).unwrap();

        rotate_log_dir(&RotateLogDirInput {
            max_bytes: Some(100),
            ..RotateLogDirInput::new(dir)
        })
        .unwrap();
        fh.write_all(b"after-rotation\n").unwrap();
        drop(fh);

        assert_eq!(read(dir, "held.log"), "after-rotation\n");
        assert_eq!(read(dir, "held.log.1").len(), 200);
    }

    #[test]
    fn shifts_generations_and_drops_the_oldest_beyond_keep() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::write(dir.join("a.log.1"), "gen1").unwrap();
        fs::write(dir.join("a.log.2"), "gen2").unwrap();
        fs::write(dir.join("a.log.3"), "gen3").unwrap();
        write_log(dir, "a.log", 200);

        rotate_log_dir(&RotateLogDirInput {
            max_bytes: Some(100),
            keep: Some(3),
            ..RotateLogDirInput::new(dir)
        })
        .unwrap();

        assert_eq!(read(dir, "a.log.1").len(), 200);
        assert_eq!(read(dir, "a.log.2"), "gen1");
        assert_eq!(read(dir, "a.log.3"), "gen2");
        assert!(!dir.join("a.log.4").exists());
    }

    #[test]
    fn prunes_generations_stranded_beyond_a_lowered_keep() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::write(dir.join("a.log.4"), "old4").unwrap();
        fs::write(dir.join("a.log.5"), "old5").unwrap();
        write_log(dir, "a.log", 200);

        rotate_log_dir(&RotateLogDirInput {
            max_bytes: Some(100),
            keep: Some(3),
            ..RotateLogDirInput::new(dir)
        })
        .unwrap();

        assert!(!dir.join("a.log.4").exists());
        assert!(!dir.join("a.log.5").exists());
        assert_eq!(read(dir, "a.log.1").len(), 200);
    }

    #[test]
    fn keep_zero_truncates_and_discards_every_existing_generation() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_log(dir, "a.log", 200);
        fs::write(dir.join("a.log.1"), "gen1").unwrap();
        fs::write(dir.join("a.log.2"), "gen2").unwrap();
        fs::write(dir.join("a.log.3"), "gen3").unwrap();

        rotate_log_dir(&RotateLogDirInput {
            max_bytes: Some(100),
            keep: Some(0),
            ..RotateLogDirInput::new(dir)
        })
        .unwrap();

        assert_eq!(fs::metadata(dir.join("a.log")).unwrap().len(), 0);
        assert!(!dir.join("a.log.1").exists());
        assert!(!dir.join("a.log.2").exists());
        assert!(!dir.join("a.log.3").exists());
    }

    #[test]
    fn an_already_rotated_generation_is_never_itself_a_candidate() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::write(dir.join("a.log.1"), "y".repeat(500)).unwrap();
        write_log(dir, "a.log", 10);

        let r = rotate_log_dir(&RotateLogDirInput {
            max_bytes: Some(100),
            ..RotateLogDirInput::new(dir)
        })
        .unwrap();

        assert!(r.rotated.is_empty());
        assert!(!dir.join("a.log.1.1").exists());
        assert_eq!(read(dir, "a.log.1").len(), 500);
    }

    #[test]
    fn a_fresh_lock_held_by_another_pass_rotates_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_log(dir, "a.log", 200);
        fs::write(
            dir.join(LOCK_FILE),
            format!("999999 {}\n", js::iso(js::now_ms())),
        )
        .unwrap();

        let r = rotate_log_dir(&RotateLogDirInput {
            max_bytes: Some(100),
            ..RotateLogDirInput::new(dir)
        })
        .unwrap();

        assert!(r.locked_out);
        assert!(r.rotated.is_empty());
        assert_eq!(fs::metadata(dir.join("a.log")).unwrap().len(), 200);
    }

    #[test]
    fn a_stale_lock_is_stolen_so_a_crash_cannot_wedge_rotation() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_log(dir, "a.log", 200);
        let stale = js::iso(js::now_ms() - LOCK_STALE_MS - 1000.0);
        fs::write(dir.join(LOCK_FILE), format!("999999 {stale}\n")).unwrap();

        let r = rotate_log_dir(&RotateLogDirInput {
            max_bytes: Some(100),
            ..RotateLogDirInput::new(dir)
        })
        .unwrap();

        assert!(!r.locked_out);
        assert_eq!(
            r.rotated.iter().map(|f| f.file.clone()).collect::<Vec<_>>(),
            vec!["a.log"]
        );
        assert!(!dir.join(LOCK_FILE).exists());
    }

    /// The stale-takeover race: every contender reads the SAME stale
    /// timestamp, so a plain overwrite lets all of them conclude they own the
    /// directory. Exactly one may enter — the steal lock serialises them.
    #[test]
    fn only_one_of_many_concurrent_passes_steals_a_stale_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let stale = js::iso(js::now_ms() - LOCK_STALE_MS - 1000.0);
        fs::write(dir.join(LOCK_FILE), format!("999999 {stale}\n")).unwrap();
        let now = js::now_ms();

        // No release: the one winner keeps the lock, so the answer is exactly
        // one holder whatever the thread timing.
        let handles: Vec<_> = (0..20)
            .map(|_| {
                let dir = dir.to_path_buf();
                std::thread::spawn(move || acquire_lock(&dir, now).unwrap())
            })
            .collect();
        let winners: Vec<String> = handles
            .into_iter()
            .filter_map(|h| h.join().unwrap())
            .collect();

        assert_eq!(winners.len(), 1);
        assert!(read(dir, LOCK_FILE).contains(&winners[0]));
    }

    /// …and the pass that wins does the rotation exactly once, whatever the
    /// rest of the stampede finds when it looks.
    #[test]
    fn a_concurrent_stampede_rotates_the_file_exactly_once() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_log(dir, "a.log", 200);
        let stale = js::iso(js::now_ms() - LOCK_STALE_MS - 1000.0);
        fs::write(dir.join(LOCK_FILE), format!("999999 {stale}\n")).unwrap();

        let handles: Vec<_> = (0..20)
            .map(|_| {
                let dir = dir.to_path_buf();
                std::thread::spawn(move || {
                    rotate_log_dir(&RotateLogDirInput {
                        max_bytes: Some(100),
                        ..RotateLogDirInput::new(dir)
                    })
                    .unwrap()
                })
            })
            .collect();
        let results: Vec<RotateLogDirResult> =
            handles.into_iter().map(|h| h.join().unwrap()).collect();

        assert_eq!(
            results
                .iter()
                .flat_map(|r| r.rotated.iter().map(|f| f.file.clone()))
                .collect::<Vec<_>>(),
            vec!["a.log"]
        );
        assert_eq!(read(dir, "a.log.1").len(), 200);
        assert!(!dir.join("a.log.2").exists());
    }

    #[test]
    fn a_pass_whose_lock_was_stolen_cannot_release_its_successors() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let stale = js::iso(js::now_ms() - LOCK_STALE_MS - 1000.0);
        fs::write(dir.join(LOCK_FILE), format!("999999 {stale}\n")).unwrap();

        let successor = acquire_lock(dir, js::now_ms()).unwrap();
        assert!(successor.is_some());
        let successor = successor.unwrap();

        release_lock(dir, "the-stale-owners-token", js::now_ms(), None).unwrap();
        assert!(dir.join(LOCK_FILE).exists());
        assert!(read(dir, LOCK_FILE).contains(&successor));

        release_lock(dir, &successor, js::now_ms(), None).unwrap();
        assert!(!dir.join(LOCK_FILE).exists());
    }

    /// The release race: the token check and the unlink are two syscalls, so a
    /// pass that overran `LOCK_STALE_MS` can have its lock stolen BETWEEN them
    /// and then delete the successor's fresh lock.
    #[test]
    fn release_cannot_delete_a_successor_installed_mid_release() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let stale_now = js::now_ms() - LOCK_STALE_MS - 1000.0;
        let token = acquire_lock(dir, stale_now).unwrap().unwrap();

        // A contender tries to steal our (now stale) lock at the worst moment.
        let takeover: std::cell::RefCell<Option<Option<String>>> = std::cell::RefCell::new(None);
        let after = || {
            *takeover.borrow_mut() = Some(acquire_lock(dir, js::now_ms()).unwrap());
        };
        release_lock(dir, &token, js::now_ms(), Some(&after)).unwrap();
        let takeover = takeover.into_inner().unwrap();

        // Takeover is serialised against release, so it cannot land in the
        // window.
        assert!(takeover.is_none());
        // Our own lock is gone, so the contender's next pass gets in cleanly.
        assert!(!dir.join(LOCK_FILE).exists());
        let next = acquire_lock(dir, js::now_ms()).unwrap();
        assert!(next.is_some());
        release_lock(dir, &next.unwrap(), js::now_ms(), None).unwrap();
        assert!(!dir.join(LOCK_FILE).exists());
    }

    #[test]
    fn release_leaves_no_steal_lock_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let token = acquire_lock(dir, js::now_ms()).unwrap().unwrap();
        release_lock(dir, &token, js::now_ms(), None).unwrap();
        assert!(!dir.join(STEAL_FILE).exists());
    }

    #[test]
    fn release_never_deletes_the_real_lock_while_a_steal_lock_is_held() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let token = acquire_lock(dir, js::now_ms()).unwrap().unwrap();
        fs::write(
            dir.join(STEAL_FILE),
            format!("999999 {} contender\n", js::iso(js::now_ms())),
        )
        .unwrap();

        release_lock(dir, &token, js::now_ms(), None).unwrap();

        assert!(dir.join(LOCK_FILE).exists());
        assert!(dir.join(STEAL_FILE).exists());
    }

    #[test]
    fn release_clears_a_stale_steal_lock_but_still_leaves_the_real_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let token = acquire_lock(dir, js::now_ms()).unwrap().unwrap();
        let stale = js::iso(js::now_ms() - LOCK_STALE_MS - 1000.0);
        fs::write(dir.join(STEAL_FILE), format!("999999 {stale} old\n")).unwrap();

        release_lock(dir, &token, js::now_ms(), None).unwrap();

        assert!(dir.join(LOCK_FILE).exists());
        assert!(!dir.join(STEAL_FILE).exists());
        let later = js::now_ms() + LOCK_STALE_MS + 1000.0;
        assert!(acquire_lock(dir, later).unwrap().is_some());
    }

    #[test]
    fn the_lock_file_itself_is_never_rotated() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::write(dir.join(LOCK_FILE), "x".repeat(500)).unwrap();
        let r = rotate_log_dir(&RotateLogDirInput {
            max_bytes: Some(100),
            ..RotateLogDirInput::new(dir)
        })
        .unwrap();
        assert!(r.rotated.is_empty());
    }

    #[test]
    fn a_missing_directory_is_a_no_op_not_a_throw() {
        let tmp = tempfile::tempdir().unwrap();
        let r = rotate_log_dir(&RotateLogDirInput {
            max_bytes: Some(100),
            ..RotateLogDirInput::new(tmp.path().join("nope"))
        })
        .unwrap();
        assert!(r.rotated.is_empty());
        assert!(!r.locked_out);
    }

    /// A failed live copy must leave every retained generation untouched and
    /// no half-written snapshot behind.
    #[test]
    fn a_failed_live_copy_leaves_every_retained_generation_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_log(dir, "a.log", 200);
        fs::write(dir.join("a.log.1"), "gen1").unwrap();
        fs::write(dir.join("a.log.2"), "gen2").unwrap();
        fs::write(dir.join("a.log.3"), "gen3").unwrap();
        // Make the live file unreadable: copyFile then fails and the live
        // bytes must survive. Skipped when running as root (DAC override).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if unsafe { libc::geteuid() } == 0 {
                return;
            }
            fs::set_permissions(dir.join("a.log"), fs::Permissions::from_mode(0o000)).unwrap();
        }
        #[cfg(not(unix))]
        {
            return;
        }

        let r = rotate_log_dir(&RotateLogDirInput {
            max_bytes: Some(100),
            keep: Some(3),
            ..RotateLogDirInput::new(dir)
        })
        .unwrap();

        assert!(r.rotated.is_empty());
        assert_eq!(
            r.skipped.iter().map(|f| f.file.clone()).collect::<Vec<_>>(),
            vec!["a.log"]
        );
        assert_eq!(read(dir, "a.log.1"), "gen1");
        assert_eq!(read(dir, "a.log.2"), "gen2");
        assert_eq!(read(dir, "a.log.3"), "gen3");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir.join("a.log"), fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert_eq!(fs::metadata(dir.join("a.log")).unwrap().len(), 200);
        let leftovers: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".rotating-"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn inspect_counts_every_generation_but_flags_only_live_logs_over_the_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_log(dir, "a.log", 200);
        fs::write(dir.join("a.log.1"), "y".repeat(300)).unwrap();
        write_log(dir, "b.log", 10);

        let s = inspect_log_dir(dir, 100);

        assert_eq!(s.bytes, 510);
        assert_eq!(s.over_cap, vec!["a.log".to_string()]);
    }

    #[test]
    fn inspect_of_a_missing_directory_reports_zero() {
        let tmp = tempfile::tempdir().unwrap();
        let s = inspect_log_dir(&tmp.path().join("nope"), 100);
        assert_eq!(s.bytes, 0);
        assert!(s.over_cap.is_empty());
    }

    #[test]
    fn a_non_installed_run_never_touches_the_logs() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_log(dir, "a.log", 200);

        let out = rotate_service_logs(&RotateServiceLogsInput {
            dir: Some(LogDirOverride::Path(dir.to_path_buf())),
            installed: Some(false),
        })
        .unwrap();

        assert!(out.is_none());
        assert_eq!(fs::metadata(dir.join("a.log")).unwrap().len(), 200);
        assert!(!dir.join("a.log.1").exists());
    }

    #[test]
    fn a_platform_with_no_file_logs_is_a_no_op() {
        let out = rotate_service_logs(&RotateServiceLogsInput {
            dir: Some(LogDirOverride::None),
            installed: Some(true),
        })
        .unwrap();
        assert!(out.is_none());
    }

    #[test]
    fn an_installed_run_rotates_the_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_log(dir, "a.log", 200);
        // The cap is read from the environment when no input overrides it.
        let prev = std::env::var("PHANTOMBOT_LOG_MAX_BYTES").ok();
        // SAFETY: single-threaded test process for this variable's readers.
        unsafe { std::env::set_var("PHANTOMBOT_LOG_MAX_BYTES", "100") };

        let out = rotate_service_logs(&RotateServiceLogsInput {
            dir: Some(LogDirOverride::Path(dir.to_path_buf())),
            installed: Some(true),
        })
        .unwrap()
        .unwrap();

        match prev {
            Some(v) => unsafe { std::env::set_var("PHANTOMBOT_LOG_MAX_BYTES", v) },
            None => unsafe { std::env::remove_var("PHANTOMBOT_LOG_MAX_BYTES") },
        }

        assert_eq!(
            out.rotated
                .iter()
                .map(|f| f.file.clone())
                .collect::<Vec<_>>(),
            vec!["a.log"]
        );
        assert_eq!(fs::metadata(dir.join("a.log")).unwrap().len(), 0);
    }

    #[test]
    fn configured_limits_default_and_honour_valid_overrides() {
        let prev_max = std::env::var("PHANTOMBOT_LOG_MAX_BYTES").ok();
        let prev_keep = std::env::var("PHANTOMBOT_LOG_KEEP").ok();
        unsafe {
            std::env::remove_var("PHANTOMBOT_LOG_MAX_BYTES");
            std::env::remove_var("PHANTOMBOT_LOG_KEEP");
        }
        assert_eq!(configured_max_bytes(), DEFAULT_MAX_BYTES);
        assert_eq!(configured_keep(), DEFAULT_KEEP);

        unsafe {
            std::env::set_var("PHANTOMBOT_LOG_MAX_BYTES", "4096");
            std::env::set_var("PHANTOMBOT_LOG_KEEP", "1");
        }
        assert_eq!(configured_max_bytes(), 4096);
        assert_eq!(configured_keep(), 1);

        unsafe {
            std::env::set_var("PHANTOMBOT_LOG_MAX_BYTES", "sixteen megs");
            std::env::set_var("PHANTOMBOT_LOG_KEEP", "-3");
        }
        assert_eq!(configured_max_bytes(), DEFAULT_MAX_BYTES);
        assert_eq!(configured_keep(), DEFAULT_KEEP);

        unsafe { std::env::set_var("PHANTOMBOT_LOG_MAX_BYTES", "0") };
        assert_eq!(configured_max_bytes(), DEFAULT_MAX_BYTES);

        unsafe {
            match prev_max {
                Some(v) => std::env::set_var("PHANTOMBOT_LOG_MAX_BYTES", v),
                None => std::env::remove_var("PHANTOMBOT_LOG_MAX_BYTES"),
            }
            match prev_keep {
                Some(v) => std::env::set_var("PHANTOMBOT_LOG_KEEP", v),
                None => std::env::remove_var("PHANTOMBOT_LOG_KEEP"),
            }
        }
    }
}
