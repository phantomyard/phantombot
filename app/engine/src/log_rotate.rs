//! Size-capped rotation for phantombot's file-based service logs (#428),
//! ported from `src/lib/logRotate.ts`.
//!
//! Only two platforms need this. On Linux the systemd --user units log to
//! journald, which rotates on its own; on macOS launchd appends forever to the
//! `StandardOutPath`/`StandardErrorPath` files baked into the plist, and on
//! Windows each scheduled task appends with `cmd >>`. Neither caps anything, so
//! a long-lived box grows a single log file without limit — one macOS host
//! reached ~700 MB before it was truncated by hand.
//!
//! COPY-TRUNCATE, NEVER RENAME — this is the whole design, and getting it
//! wrong is worse than shipping nothing. The live file is held open by a
//! process we do not control (launchd, or the always-on `cmd` wrapper) with an
//! O_APPEND descriptor. A descriptor follows the INODE, not the path: rename
//! the live file to `.1` and the writer keeps appending to the renamed inode
//! forever, so the freshly-created `<name>.log` stays empty and every log line
//! after the first rotation silently lands in a file nobody tails. Copying the
//! bytes out and then truncating the original in place keeps the writer's
//! descriptor pointed at the same inode, and O_APPEND recomputes the offset per
//! write, so the file refills from 0 rather than leaving a sparse hole.
//!
//! The known cost of copy-truncate (logrotate's `copytruncate` has the same
//! one): lines written between the copy and the truncate are lost. That window
//! is a few milliseconds against a 30-minute cadence, and the alternative is
//! losing every line indefinitely — see above.
//!
//! Rotated generations (`<name>.log.1` … `.log.N`) are NOT held open by
//! anyone, so those are shifted with plain renames.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::binary_identity::is_current_phantombot_binary;
use crate::js;
use crate::memory::store::{js_space, random_uuid};
use crate::paths;

/// Per-file size above which a log is rotated.
pub const DEFAULT_MAX_BYTES: u64 = 16 * 1024 * 1024;
/// How many rotated generations to retain per log file.
pub const DEFAULT_KEEP: u32 = 3;
/// A lock older than this is treated as abandoned by a crashed rotation.
pub const LOCK_STALE_MS: f64 = 5.0 * 60_000.0;

const LOCK_FILE: &str = ".rotate.lock";
/// Second lock, taken ONLY to serialise the takeover of a stale
/// [`LOCK_FILE`]. Every mutation of the real lock happens while holding this,
/// so "is it still stale?" can be re-checked without a race.
const STEAL_FILE: &str = ".rotate.lock.steal";

/// Input for [`rotate_log_dir`]; every optional field exists to be injected.
#[derive(Debug, Clone)]
pub struct RotateLogDirInput {
    /// Directory of `*.log` files to rotate.
    pub dir: PathBuf,
    /// Rotate a file once it exceeds this many bytes. Default 16 MiB.
    pub max_bytes: Option<u64>,
    /// Retained generations per file; 0 discards instead of keeping. Default 3.
    pub keep: Option<u32>,
    /// Injectable clock (milliseconds since the epoch), for lock staleness.
    pub now_ms: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotatedLog {
    /// Base name of the rotated log.
    pub file: String,
    /// Size in bytes at the moment it was rotated.
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedLog {
    pub file: String,
    /// Error code (`EBUSY`, `EACCES`, …) or message.
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotateLogDirResult {
    pub dir: PathBuf,
    pub rotated: Vec<RotatedLog>,
    /// Files that were over the cap but could not be rotated.
    pub skipped: Vec<SkippedLog>,
    /// True when another rotation holds the directory lock; nothing was done.
    pub locked_out: bool,
}

/// `Number(raw)` as the ECMAScript engine evaluates it: trimmed whitespace,
/// decimal or `0x`/`0b`/`0o` radix prefixes, `±Infinity`, NaN otherwise.
pub(crate) fn js_number_str(s: &str) -> f64 {
    let t = js::trim(s);
    if t.is_empty() {
        return 0.0;
    }
    if t == "Infinity" || t == "+Infinity" {
        return f64::INFINITY;
    }
    if t == "-Infinity" {
        return f64::NEG_INFINITY;
    }
    for (prefix, radix) in [
        ("0x", 16u32),
        ("0X", 16),
        ("0b", 2),
        ("0B", 2),
        ("0o", 8),
        ("0O", 8),
    ] {
        if let Some(rest) = t.strip_prefix(prefix) {
            if rest.is_empty() {
                return f64::NAN;
            }
            let mut v = 0.0f64;
            for c in rest.chars() {
                match c.to_digit(radix) {
                    Some(d) => v = v * radix as f64 + d as f64,
                    None => return f64::NAN,
                }
            }
            return v;
        }
    }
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
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return f64::NAN;
        }
    }
    if i != bytes.len() {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// Read the numeric override from `name`, ignoring anything that isn't a
/// finite, non-negative number. A typo'd env var must never disable rotation
/// or set a nonsense cap — it falls back to the default instead.
fn numeric_env(name: &str, fallback: f64) -> f64 {
    let Some(raw) = std::env::var_os(name) else {
        return fallback;
    };
    let raw = raw.to_string_lossy();
    if js::trim(&raw).is_empty() {
        return fallback;
    }
    let n = js_number_str(&raw);
    if !n.is_finite() || n < 0.0 {
        return fallback;
    }
    n.floor()
}

/// Configured per-file cap (`PHANTOMBOT_LOG_MAX_BYTES`, else 16 MiB).
pub fn configured_max_bytes() -> u64 {
    let n = numeric_env("PHANTOMBOT_LOG_MAX_BYTES", DEFAULT_MAX_BYTES as f64);
    // 0 would mean "rotate on every pass", which is a footgun, not a setting.
    if n > 0.0 {
        n as u64
    } else {
        DEFAULT_MAX_BYTES
    }
}

/// Configured retained generations (`PHANTOMBOT_LOG_KEEP`, else 3).
pub fn configured_keep() -> u32 {
    numeric_env("PHANTOMBOT_LOG_KEEP", DEFAULT_KEEP as f64) as u32
}

/// Contents of a held lock: owner pid, when it was taken, and its token.
#[derive(Debug, Clone, PartialEq)]
struct LockHolder {
    held_at: Option<f64>,
    token: Option<String>,
}

fn read_lock(path: &Path) -> Option<LockHolder> {
    let body = match fs::read(path) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        // Unreadable but present — treat it as a holder with no timestamp,
        // which makes it stale (and therefore stealable) rather than
        // permanent.
        Err(_) => {
            return Some(LockHolder {
                held_at: None,
                token: None,
            })
        }
    };
    let trimmed = js::trim(&body);
    let parts: Vec<&str> = trimmed
        .split(js_space)
        .filter(|part| !part.is_empty())
        .collect();
    let iso = parts.get(1).copied();
    let held_at = iso.and_then(js::parse_iso);
    Some(LockHolder {
        held_at,
        token: parts.get(2).map(|t| t.to_string()),
    })
}

fn is_stale(holder: &LockHolder, now_ms: f64) -> bool {
    match holder.held_at {
        None => true,
        Some(held_at) => now_ms - held_at >= LOCK_STALE_MS,
    }
}

/// Create the lock exclusively. Returns our token, or `None` if it exists.
fn create_lock(path: &Path, now_ms: f64) -> io::Result<Option<String>> {
    let token = random_uuid();
    let body = format!("{} {} {}\n", std::process::id(), js::iso(now_ms), token);
    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut file) => {
            file.write_all(body.as_bytes())?;
            Ok(Some(token))
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(None),
        Err(e) => Err(e),
    }
}

struct RemoveOnDrop<'a>(&'a Path);

impl Drop for RemoveOnDrop<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0);
    }
}

/// Take the directory lock. Two personas' heartbeats can fire at the same
/// second and both target the same shared log directory; without this they can
/// interleave the generation shift and lose (or duplicate) a generation.
/// Returns the owner token, or `None` when a FRESH lock is already held.
///
/// Takeover of a STALE lock (left by a crashed pass, so rotation cannot wedge
/// forever) is the delicate part: a plain overwrite lets every contender that
/// read the same stale timestamp decide it won. So the steal is serialised by
/// a SECOND exclusive create — `create_new` is atomic on every supported
/// platform — and the winner re-reads the lock while holding it. A contender
/// that was looking at a now-superseded stale lock therefore sees the
/// successor's FRESH lock and backs out instead of clobbering it. Exactly one
/// contender enters.
pub fn acquire_lock(dir: &Path, now_ms: f64) -> io::Result<Option<String>> {
    let path = dir.join(LOCK_FILE);
    let steal_path = dir.join(STEAL_FILE);

    if let Some(token) = create_lock(&path, now_ms)? {
        return Ok(Some(token));
    }

    // Vanished between the create and the read — one more uncontended attempt.
    let Some(holder) = read_lock(&path) else {
        return create_lock(&path, now_ms);
    };
    if !is_stale(&holder, now_ms) {
        return Ok(None);
    }

    // Serialise the steal. Only the winner of this create may touch the lock.
    if create_lock(&steal_path, now_ms)?.is_none() {
        // Someone else is stealing right now, or crashed mid-steal. A steal
        // lock that is itself stale is cleared here so the NEXT pass can
        // proceed; clearing and stealing in one pass would reintroduce the
        // race.
        if let Some(steal_holder) = read_lock(&steal_path) {
            if is_stale(&steal_holder, now_ms) {
                let _ = fs::remove_file(&steal_path);
            }
        }
        return Ok(None);
    }
    let _cleanup = RemoveOnDrop(&steal_path);

    // Re-check under the steal lock: this is the read that cannot be raced.
    if let Some(current) = read_lock(&path) {
        if !is_stale(&current, now_ms) {
            return Ok(None);
        }
    }
    let _ = fs::remove_file(&path);
    create_lock(&path, now_ms)
}

/// Options for [`release_lock`].
#[derive(Default)]
pub struct ReleaseLockOptions<'a> {
    /// Injectable clock (milliseconds since the epoch), for staleness of the
    /// steal lock. Default `Date.now()`.
    pub now_ms: Option<f64>,
    /// Test hook, run between the ownership read and the unlink, i.e. exactly
    /// at the interleave a check-then-unlink release would lose. Not used in
    /// production.
    pub after_ownership_read: Option<&'a dyn Fn()>,
}

/// Release a lock we own. Ownership is checked against the token we wrote: a
/// pass whose lock was stolen as stale must not delete the successor's lock
/// and hand a third pass the directory mid-rotation.
///
/// The token check alone is not enough, because reading the token and deleting
/// the file are two syscalls. A pass that overran [`LOCK_STALE_MS`] still
/// holds a lock any contender may steal, so the steal can land BETWEEN our
/// read (which still returns our own token) and our unlink (which would then
/// remove the successor's fresh lock, letting a third pass in mid-rotation).
/// So the release runs under the same [`STEAL_FILE`] lock that serialises
/// takeover in [`acquire_lock`]: every mutation of the real lock — steal and
/// release alike — happens while holding it, which makes the check and the
/// unlink atomic with respect to each other.
///
/// If the steal lock cannot be taken, a takeover is in flight right now (or a
/// pass crashed mid-steal). Either way we return WITHOUT deleting: not
/// deleting is always safe (a leftover lock is stale within [`LOCK_STALE_MS`]
/// and stealable by the next pass), whereas deleting under a racing takeover
/// is the bug this guards. A steal lock that is itself stale is cleared on the
/// way out so it cannot wedge later passes — but, exactly as in
/// [`acquire_lock`], clearing and then taking it in the same pass would
/// reintroduce the race: the original steal holder may be paused just before
/// its own mutation of the real lock, and would install its successor into the
/// window we just opened.
///
/// Exported (with [`acquire_lock`]) so the lock protocol itself can be driven
/// directly from tests; nothing outside this module calls it.
pub fn release_lock(dir: &Path, token: &str, options: &ReleaseLockOptions<'_>) -> io::Result<()> {
    let now_ms = options.now_ms.unwrap_or_else(js::now_ms);
    let path = dir.join(LOCK_FILE);
    let steal_path = dir.join(STEAL_FILE);

    if create_lock(&steal_path, now_ms)?.is_none() {
        // A steal lock left behind by a crashed pass must not wedge later
        // passes, so clear it once it is itself stale — but do NOT take it
        // here. Leaving our own lock in place is safe; it goes stale and the
        // next pass steals it.
        if let Some(steal_holder) = read_lock(&steal_path) {
            if is_stale(&steal_holder, now_ms) {
                let _ = fs::remove_file(&steal_path);
            }
        }
        return Ok(());
    }
    let _cleanup = RemoveOnDrop(&steal_path);

    let holder = read_lock(&path);
    if let Some(hook) = options.after_ownership_read {
        hook();
    }
    if let Some(holder) = holder {
        if holder.token.as_deref() == Some(token) {
            // Already gone — nothing to release.
            let _ = fs::remove_file(&path);
        }
    }
    Ok(())
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os: OsString = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn path_basename(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Absolute paths of `<path>.<n>` generations with `n >= min`, newest first.
fn generations_at_least(path: &Path, min: i64) -> io::Result<Vec<PathBuf>> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    let dir: &Path = parent.unwrap_or_else(|| Path::new("."));
    let prefix = format!("{}.", path_basename(path));
    let mut hits = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(rest) = name.strip_prefix(&prefix) else {
            continue;
        };
        let n = js_number_str(rest);
        if n.is_finite() && n.fract() == 0.0 && n >= min as f64 {
            hits.push(dir.join(name));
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
/// generation on every heartbeat until all retained history is gone — without
/// ever producing a new snapshot. So the copy goes to a temporary file in the
/// same directory FIRST; only once those bytes are safely on disk are the
/// existing generations touched, and the snapshot is published with a rename.
/// Every failure path removes the temporary and leaves the live file and all
/// generations exactly as they were.
///
/// `keep === 0` means "discard", not "keep what is already there": every
/// numbered generation is pruned and no new snapshot is taken.
fn rotate_one(path: &Path, keep: u32) -> io::Result<()> {
    if keep > 0 {
        // Not `*.log`, and not a numeric generation, so neither the rotation
        // scan nor the prune scan can ever mistake it for a log.
        let tmp = append_suffix(path, &format!(".rotating-{}", random_uuid()));
        let result = (|| -> io::Result<()> {
            fs::copy(path, &tmp)?;
            // Prune every generation at or beyond `keep` before shifting.
            // `.${keep}` alone would be handled by the rename below
            // overwriting it, but a keep that was LOWERED (or a leftover from
            // an older install) strands `.4`, `.5`, … on disk forever — files
            // nothing rotates and nothing ever deletes, which is the same
            // unbounded growth one directory deeper. Scan rather than
            // counting up from `keep`, so a GAP in the sequence cannot hide
            // everything above it.
            for dead in generations_at_least(path, keep as i64)? {
                fs::remove_file(&dead)?;
            }
            for i in (1..keep).rev() {
                let from = append_suffix(path, &format!(".{i}"));
                if from.exists() {
                    fs::rename(&from, append_suffix(path, &format!(".{}", i + 1)))?;
                }
            }
            fs::rename(&tmp, append_suffix(path, ".1"))
        })();
        if let Err(e) = result {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
    } else {
        for dead in generations_at_least(path, 1)? {
            fs::remove_file(&dead)?;
        }
    }
    OpenOptions::new().write(true).open(path)?.set_len(0)
}

fn error_reason(e: &io::Error) -> String {
    errno_code(e.raw_os_error())
        .map(str::to_owned)
        .unwrap_or_else(|| e.to_string())
}

#[cfg(unix)]
fn errno_code(code: Option<i32>) -> Option<&'static str> {
    let code = code?;
    Some(match code {
        libc::EPERM => "EPERM",
        libc::ENOENT => "ENOENT",
        libc::EACCES => "EACCES",
        libc::EEXIST => "EEXIST",
        libc::EBUSY => "EBUSY",
        libc::EISDIR => "EISDIR",
        libc::ENOTDIR => "ENOTDIR",
        libc::EINVAL => "EINVAL",
        libc::EMFILE => "EMFILE",
        libc::ENOSPC => "ENOSPC",
        libc::EROFS => "EROFS",
        libc::EXDEV => "EXDEV",
        libc::ENAMETOOLONG => "ENAMETOOLONG",
        _ => return None,
    })
}

#[cfg(windows)]
fn errno_code(code: Option<i32>) -> Option<&'static str> {
    // Node/libuv maps Windows error numbers to the same errno names.
    match code? {
        2 | 3 => Some("ENOENT"),
        5 | 11 | 12 | 13 | 15 | 19 => Some("EACCES"),
        32 | 33 => Some("EBUSY"),
        80 | 183 => Some("EEXIST"),
        _ => None,
    }
}

#[cfg(not(any(unix, windows)))]
fn errno_code(_code: Option<i32>) -> Option<&'static str> {
    None
}

/// JS `Array.prototype.sort()` on strings: UTF-16 code-unit order.
fn sort_utf16(names: &mut [String]) {
    names.sort_by(|a, b| {
        a.encode_utf16()
            .collect::<Vec<u16>>()
            .cmp(&b.encode_utf16().collect::<Vec<u16>>())
    });
}

/// Rotate every `*.log` in `dir` that exceeds the size cap. Already-rotated
/// generations (`*.log.1`) are not candidates — the `.log` suffix test excludes
/// them, so a generation is never rotated twice.
///
/// Never returns an error for a single unrotatable file: on Windows the live
/// log can be locked by the writing `cmd`, which surfaces as EBUSY/EPERM. That
/// file is reported in `skipped` and the pass continues.
pub fn rotate_log_dir(input: &RotateLogDirInput) -> io::Result<RotateLogDirResult> {
    let dir = &input.dir;
    let max_bytes = input.max_bytes.unwrap_or_else(configured_max_bytes);
    let keep = input.keep.unwrap_or_else(configured_keep);
    let now_ms = input.now_ms.unwrap_or_else(js::now_ms);
    let mut result = RotateLogDirResult {
        dir: dir.clone(),
        rotated: Vec::new(),
        skipped: Vec::new(),
        locked_out: false,
    };
    if !dir.exists() {
        return Ok(result);
    }

    let Some(token) = acquire_lock(dir, now_ms)? else {
        result.locked_out = true;
        return Ok(result);
    };
    let outcome = (|| -> io::Result<()> {
        let mut names: Vec<String> = fs::read_dir(dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".log"))
            .collect();
        sort_utf16(&mut names);
        for name in names {
            let path = dir.join(&name);
            let rotated = fs::metadata(&path).and_then(|meta| {
                if !meta.is_file() || meta.len() <= max_bytes {
                    return Ok(None);
                }
                rotate_one(&path, keep)?;
                Ok(Some(meta.len()))
            });
            match rotated {
                Ok(Some(bytes)) => result.rotated.push(RotatedLog { file: name, bytes }),
                Ok(None) => {}
                Err(e) => result.skipped.push(SkippedLog {
                    file: name,
                    reason: error_reason(&e),
                }),
            }
        }
        Ok(())
    })();
    release_lock(dir, &token, &ReleaseLockOptions::default())?;
    outcome?;
    Ok(result)
}

/// Read-only view of a log directory, for `doctor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogDirStats {
    /// Total bytes of every `*.log*` file (live and rotated) under `dir`.
    pub bytes: u64,
    /// Live logs already over the cap; the next pass rotates these.
    pub over_cap: Vec<String>,
}

/// Size up a log directory without touching it. Takes no lock and renames
/// nothing, so it is safe to call while a rotation is in flight — a file that
/// vanishes mid-scan simply contributes nothing.
pub fn inspect_log_dir(dir: &Path, max_bytes: Option<u64>) -> io::Result<LogDirStats> {
    let max_bytes = max_bytes.unwrap_or_else(configured_max_bytes);
    let mut stats = LogDirStats {
        bytes: 0,
        over_cap: Vec::new(),
    };
    if !dir.exists() {
        return Ok(stats);
    }
    let mut names: Vec<String> = fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    sort_utf16(&mut names);
    for name in names {
        if !name.contains(".log") {
            continue;
        }
        let Ok(meta) = fs::metadata(dir.join(&name)) else {
            // Raced with a rotation — a missing file contributes nothing.
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        stats.bytes += meta.len();
        // Only LIVE logs are rotation candidates; a `.log.1` generation is
        // already rotated and is never a candidate again.
        if name.ends_with(".log") && meta.len() > max_bytes {
            stats.over_cap.push(name);
        }
    }
    Ok(stats)
}

/// Log directory of the host's service manager: macOS launchd's
/// `~/Library/Logs/phantombot`, Windows task logs under the XDG data home,
/// `None` on Linux (journald rotates on its own).
pub fn service_log_dir() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        Some(crate::services::launchd::launchd_logs_dir())
    } else if cfg!(target_os = "windows") {
        Some(paths::join(&paths::xdg_data_home(), "phantombot/logs"))
    } else {
        None
    }
}

/// Input for [`rotate_service_logs`]; both fields exist to be injected.
#[derive(Debug, Clone, Default)]
pub struct RotateServiceLogsInput {
    /// Log directory to cap. `None` defaults to the host's service log
    /// directory; `Some(None)` means "this platform has none" (Linux →
    /// journald), `Some(Some(dir))` is an explicit directory.
    pub dir: Option<Option<PathBuf>>,
    /// Whether we are the INSTALLED binary. Defaults to a real check of the
    /// current executable.
    pub installed: Option<bool>,
}

/// Rotate the host's service logs, or `None` when there is nothing to do.
///
/// Guarded on binary identity for the same reason the service self-heal is: a
/// dev `bun src/index.ts` run (or a test that reaches production code by
/// accident) shares the developer's real `~/Library/Logs/phantombot`, and
/// truncating a developer's logs from a unit test is not an acceptable side
/// effect of running the suite.
pub fn rotate_service_logs(
    input: &RotateServiceLogsInput,
) -> io::Result<Option<RotateLogDirResult>> {
    let installed = input.installed.unwrap_or_else(is_current_phantombot_binary);
    if !installed {
        return Ok(None);
    }
    let dir = match &input.dir {
        Some(dir) => dir.clone(),
        None => service_log_dir(),
    };
    let Some(dir) = dir else {
        return Ok(None);
    };
    rotate_log_dir(&RotateLogDirInput {
        dir,
        max_bytes: None,
        keep: None,
        now_ms: None,
    })
    .map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn write(path: &Path, bytes: usize) {
        fs::write(path, vec![b'x'; bytes]).unwrap();
    }

    const NOW: f64 = 1_700_000_000_000.0;

    #[test]
    fn defaults_match_the_ts_module() {
        assert_eq!(DEFAULT_MAX_BYTES, 16 * 1024 * 1024);
        assert_eq!(DEFAULT_KEEP, 3);
        assert_eq!(LOCK_STALE_MS, 300_000.0);
    }

    #[test]
    fn js_number_matches_ecmascript_number() {
        assert_eq!(js_number_str(""), 0.0);
        assert_eq!(js_number_str("   "), 0.0);
        assert_eq!(js_number_str(" 12 "), 12.0);
        assert_eq!(js_number_str("12.9"), 12.9);
        assert_eq!(js_number_str(".5"), 0.5);
        assert_eq!(js_number_str("5."), 5.0);
        assert_eq!(js_number_str("-3"), -3.0);
        assert_eq!(js_number_str("1e3"), 1000.0);
        assert_eq!(js_number_str("0x10"), 16.0);
        assert_eq!(js_number_str("0b101"), 5.0);
        assert_eq!(js_number_str("0o10"), 8.0);
        assert_eq!(js_number_str("Infinity"), f64::INFINITY);
        assert_eq!(js_number_str("-Infinity"), f64::NEG_INFINITY);
        assert!(js_number_str("NaN").is_nan());
        assert!(js_number_str("abc").is_nan());
        assert!(js_number_str("1e").is_nan());
        assert!(js_number_str("0x").is_nan());
        assert!(js_number_str(".").is_nan());
        assert!(js_number_str("1 2").is_nan());
        assert!(js_number_str("inf").is_nan());
        assert!(js_number_str("-0x10").is_nan());
    }

    #[test]
    fn env_overrides_use_js_number_and_ignore_nonsense() {
        let _guard = ENV_LOCK.lock().unwrap();
        let prev_max = std::env::var_os("PHANTOMBOT_LOG_MAX_BYTES");
        let prev_keep = std::env::var_os("PHANTOMBOT_LOG_KEEP");
        let restore = || {
            match &prev_max {
                Some(v) => std::env::set_var("PHANTOMBOT_LOG_MAX_BYTES", v),
                None => std::env::remove_var("PHANTOMBOT_LOG_MAX_BYTES"),
            }
            match &prev_keep {
                Some(v) => std::env::set_var("PHANTOMBOT_LOG_KEEP", v),
                None => std::env::remove_var("PHANTOMBOT_LOG_KEEP"),
            }
        };

        std::env::remove_var("PHANTOMBOT_LOG_MAX_BYTES");
        std::env::remove_var("PHANTOMBOT_LOG_KEEP");
        assert_eq!(configured_max_bytes(), DEFAULT_MAX_BYTES);
        assert_eq!(configured_keep(), DEFAULT_KEEP);

        std::env::set_var("PHANTOMBOT_LOG_MAX_BYTES", " 2048.9 ");
        std::env::set_var("PHANTOMBOT_LOG_KEEP", "5");
        assert_eq!(configured_max_bytes(), 2048);
        assert_eq!(configured_keep(), 5);

        // Zero cap is a footgun, not a setting; junk and negatives fall back.
        std::env::set_var("PHANTOMBOT_LOG_MAX_BYTES", "0");
        assert_eq!(configured_max_bytes(), DEFAULT_MAX_BYTES);
        std::env::set_var("PHANTOMBOT_LOG_KEEP", "0");
        assert_eq!(configured_keep(), 0);

        for junk in ["", "   ", "abc", "-1", "NaN", "Infinity", "1e"] {
            std::env::set_var("PHANTOMBOT_LOG_MAX_BYTES", junk);
            std::env::set_var("PHANTOMBOT_LOG_KEEP", junk);
            assert_eq!(configured_max_bytes(), DEFAULT_MAX_BYTES, "{junk:?}");
            assert_eq!(configured_keep(), DEFAULT_KEEP, "{junk:?}");
        }
        std::env::set_var("PHANTOMBOT_LOG_MAX_BYTES", "0x10");
        assert_eq!(configured_max_bytes(), 16);
        restore();
    }

    #[test]
    fn rotates_over_cap_and_shifts_generations() {
        let dir = tmp();
        write(&dir.path().join("a.log"), 100);
        write(&dir.path().join("a.log.1"), 7);
        write(&dir.path().join("small.log"), 5);
        let result = rotate_log_dir(&RotateLogDirInput {
            dir: dir.path().to_path_buf(),
            max_bytes: Some(50),
            keep: Some(2),
            now_ms: Some(NOW),
        })
        .unwrap();
        assert!(!result.locked_out);
        assert_eq!(
            result.rotated,
            vec![RotatedLog {
                file: "a.log".into(),
                bytes: 100
            }]
        );
        assert!(result.skipped.is_empty());
        assert_eq!(fs::metadata(dir.path().join("a.log")).unwrap().len(), 0);
        assert_eq!(fs::read(dir.path().join("a.log.1")).unwrap().len(), 100);
        assert_eq!(fs::read(dir.path().join("a.log.2")).unwrap().len(), 7);
        assert_eq!(fs::read(dir.path().join("small.log")).unwrap().len(), 5);
        // Lock files cleaned up; no leftover temporary.
        assert!(!dir.path().join(LOCK_FILE).exists());
        assert!(!dir.path().join(STEAL_FILE).exists());
        assert!(!fs::read_dir(dir.path()).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".rotating-")));
    }

    #[test]
    fn equal_to_cap_and_non_files_are_not_rotated() {
        let dir = tmp();
        write(&dir.path().join("atcap.log"), 50);
        fs::create_dir(dir.path().join("sub.log")).unwrap();
        let result = rotate_log_dir(&RotateLogDirInput {
            dir: dir.path().to_path_buf(),
            max_bytes: Some(50),
            keep: Some(2),
            now_ms: Some(NOW),
        })
        .unwrap();
        assert!(result.rotated.is_empty());
        assert!(result.skipped.is_empty());
        assert_eq!(
            fs::metadata(dir.path().join("atcap.log")).unwrap().len(),
            50
        );
    }

    #[test]
    fn keep_zero_discards_generations_without_snapshot() {
        let dir = tmp();
        write(&dir.path().join("a.log"), 100);
        write(&dir.path().join("a.log.1"), 7);
        write(&dir.path().join("a.log.2"), 8);
        let result = rotate_log_dir(&RotateLogDirInput {
            dir: dir.path().to_path_buf(),
            max_bytes: Some(50),
            keep: Some(0),
            now_ms: Some(NOW),
        })
        .unwrap();
        assert_eq!(result.rotated.len(), 1);
        assert_eq!(fs::metadata(dir.path().join("a.log")).unwrap().len(), 0);
        assert!(!dir.path().join("a.log.1").exists());
        assert!(!dir.path().join("a.log.2").exists());
    }

    #[test]
    fn lowered_keep_prunes_stranded_generations_and_gaps() {
        let dir = tmp();
        write(&dir.path().join("a.log"), 100);
        write(&dir.path().join("a.log.1"), 7);
        write(&dir.path().join("a.log.3"), 8);
        write(&dir.path().join("a.log.9"), 9);
        rotate_log_dir(&RotateLogDirInput {
            dir: dir.path().to_path_buf(),
            max_bytes: Some(50),
            keep: Some(2),
            now_ms: Some(NOW),
        })
        .unwrap();
        // keep=2: prune >=2 (so .3 and .9 die), shift .1 -> .2, publish .1.
        assert_eq!(fs::read(dir.path().join("a.log.1")).unwrap().len(), 100);
        assert_eq!(fs::read(dir.path().join("a.log.2")).unwrap().len(), 7);
        assert!(!dir.path().join("a.log.3").exists());
        assert!(!dir.path().join("a.log.9").exists());

        // keep lowered to 1: .2 is stranded and pruned; .1 shifts nowhere and
        // is pruned too before the new snapshot takes .1.
        write(&dir.path().join("a.log"), 100);
        rotate_log_dir(&RotateLogDirInput {
            dir: dir.path().to_path_buf(),
            max_bytes: Some(50),
            keep: Some(1),
            now_ms: Some(NOW),
        })
        .unwrap();
        assert_eq!(fs::read(dir.path().join("a.log.1")).unwrap().len(), 100);
        assert!(!dir.path().join("a.log.2").exists());
    }

    #[test]
    fn copy_failure_leaves_live_file_and_generations_untouched() {
        let dir = tmp();
        write(&dir.path().join("missing.log.1"), 7);
        // The live file is gone; copy fails before any generation is touched.
        let err = rotate_one(&dir.path().join("missing.log"), 2).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert_eq!(fs::read(dir.path().join("missing.log.1")).unwrap().len(), 7);
        assert!(!dir.path().join("missing.log.2").exists());
        assert!(!fs::read_dir(dir.path()).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".rotating-")));
    }

    #[test]
    fn lock_is_exclusive_and_released_by_token() {
        let dir = tmp();
        let token = acquire_lock(dir.path(), NOW).unwrap().unwrap();
        assert!(acquire_lock(dir.path(), NOW).unwrap().is_none());

        release_lock(dir.path(), "other-token", &ReleaseLockOptions::default()).unwrap();
        assert!(dir.path().join(LOCK_FILE).exists());
        assert!(acquire_lock(dir.path(), NOW).unwrap().is_none());

        release_lock(
            dir.path(),
            &token,
            &ReleaseLockOptions {
                now_ms: Some(NOW),
                after_ownership_read: None,
            },
        )
        .unwrap();
        assert!(!dir.path().join(LOCK_FILE).exists());
        assert!(!dir.path().join(STEAL_FILE).exists());
        assert!(acquire_lock(dir.path(), NOW).unwrap().is_some());
    }

    #[test]
    fn stale_lock_is_stolen_and_fresh_successor_replaces_it() {
        let dir = tmp();
        let token = acquire_lock(dir.path(), NOW).unwrap().unwrap();
        // One millisecond short of stale: still held.
        let short = NOW + LOCK_STALE_MS - 1.0;
        assert!(acquire_lock(dir.path(), short).unwrap().is_none());
        // At the threshold it is stealable.
        let stolen = acquire_lock(dir.path(), NOW + LOCK_STALE_MS)
            .unwrap()
            .unwrap();
        assert_ne!(stolen, token);
        let body = fs::read_to_string(dir.path().join(LOCK_FILE)).unwrap();
        assert!(body.contains(&stolen));
        assert!(!dir.path().join(STEAL_FILE).exists());
    }

    #[test]
    fn unreadable_or_unparseable_lock_counts_as_stale() {
        let dir = tmp();
        fs::write(dir.path().join(LOCK_FILE), "garbled").unwrap();
        assert!(acquire_lock(dir.path(), NOW).unwrap().is_some());
    }

    #[test]
    fn steal_lock_serialises_takeover_and_stale_steal_is_cleared() {
        let dir = tmp();
        // Stale real lock + fresh steal lock: contender backs off, steal lock
        // kept (the stealer is in flight).
        let stale_iso = js::iso(NOW - LOCK_STALE_MS - 1.0);
        fs::write(
            dir.path().join(LOCK_FILE),
            format!("1 {} {}\n", stale_iso, "old-token"),
        )
        .unwrap();
        let fresh_steal = create_lock(&dir.path().join(STEAL_FILE), NOW)
            .unwrap()
            .unwrap();
        assert!(acquire_lock(dir.path(), NOW).unwrap().is_none());
        assert!(dir.path().join(STEAL_FILE).exists());
        let _ = fresh_steal;

        // Steal lock that is itself stale: cleared, but NOT taken in the same
        // pass — the contender still returns None.
        fs::write(
            dir.path().join(STEAL_FILE),
            format!("1 {} {}\n", stale_iso, "dead-stealer"),
        )
        .unwrap();
        assert!(acquire_lock(dir.path(), NOW).unwrap().is_none());
        assert!(!dir.path().join(STEAL_FILE).exists());
        // The next pass can now steal the stale real lock.
        assert!(acquire_lock(dir.path(), NOW).unwrap().is_some());
    }

    #[test]
    fn release_under_steal_lock_and_hook_ordering() {
        let dir = tmp();
        let token = acquire_lock(dir.path(), NOW).unwrap().unwrap();
        let saw_steal = std::cell::Cell::new(false);
        let hook = || {
            saw_steal.set(dir.path().join(STEAL_FILE).exists());
        };
        release_lock(
            dir.path(),
            &token,
            &ReleaseLockOptions {
                now_ms: Some(NOW),
                after_ownership_read: Some(&hook),
            },
        )
        .unwrap();
        assert!(saw_steal.get());
        assert!(!dir.path().join(LOCK_FILE).exists());
    }

    #[test]
    fn release_leaves_lock_when_steal_lock_is_fresh_or_stale() {
        let dir = tmp();
        let token = acquire_lock(dir.path(), NOW).unwrap().unwrap();

        // Fresh steal lock: takeover in flight, release must not delete.
        create_lock(&dir.path().join(STEAL_FILE), NOW)
            .unwrap()
            .unwrap();
        release_lock(
            dir.path(),
            &token,
            &ReleaseLockOptions {
                now_ms: Some(NOW),
                after_ownership_read: None,
            },
        )
        .unwrap();
        assert!(dir.path().join(LOCK_FILE).exists());
        assert!(dir.path().join(STEAL_FILE).exists());

        // Stale steal lock: cleared, but still nothing deleted this pass.
        let stale_iso = js::iso(NOW - LOCK_STALE_MS - 1.0);
        fs::write(
            dir.path().join(STEAL_FILE),
            format!("1 {} {}\n", stale_iso, "dead"),
        )
        .unwrap();
        release_lock(
            dir.path(),
            &token,
            &ReleaseLockOptions {
                now_ms: Some(NOW),
                after_ownership_read: None,
            },
        )
        .unwrap();
        assert!(dir.path().join(LOCK_FILE).exists());
        assert!(!dir.path().join(STEAL_FILE).exists());
    }

    #[test]
    fn rotate_reports_locked_out_and_missing_dir() {
        let dir = tmp();
        write(&dir.path().join("a.log"), 100);
        let _held = acquire_lock(dir.path(), NOW).unwrap().unwrap();
        let result = rotate_log_dir(&RotateLogDirInput {
            dir: dir.path().to_path_buf(),
            max_bytes: Some(50),
            keep: Some(2),
            now_ms: Some(NOW),
        })
        .unwrap();
        assert!(result.locked_out);
        assert!(result.rotated.is_empty());
        assert_eq!(fs::metadata(dir.path().join("a.log")).unwrap().len(), 100);

        let missing = dir.path().join("nope");
        let result = rotate_log_dir(&RotateLogDirInput {
            dir: missing,
            max_bytes: Some(50),
            keep: Some(2),
            now_ms: Some(NOW),
        })
        .unwrap();
        assert!(!result.locked_out);
        assert!(result.rotated.is_empty());
    }

    #[test]
    fn inspect_counts_logs_and_flags_only_live_over_cap() {
        let dir = tmp();
        write(&dir.path().join("b.log"), 60);
        write(&dir.path().join("a.log"), 51);
        write(&dir.path().join("a.log.1"), 100);
        write(&dir.path().join("atcap.log"), 50);
        fs::write(dir.path().join("notlog.txt"), vec![b'x'; 500]).unwrap();
        fs::create_dir(dir.path().join("dir.log")).unwrap();
        let stats = inspect_log_dir(dir.path(), Some(50)).unwrap();
        assert_eq!(stats.bytes, 60 + 51 + 100 + 50);
        assert_eq!(
            stats.over_cap,
            vec!["a.log".to_string(), "b.log".to_string()]
        );
        let empty = inspect_log_dir(&dir.path().join("missing"), Some(50)).unwrap();
        assert_eq!(empty.bytes, 0);
        assert!(empty.over_cap.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn skip_reports_errno_code_for_unreadable_live_log() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return; // root ignores the permission bits
        }
        let dir = tmp();
        let path = dir.path().join("a.log");
        write(&path, 100);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        let result = rotate_log_dir(&RotateLogDirInput {
            dir: dir.path().to_path_buf(),
            max_bytes: Some(50),
            keep: Some(2),
            now_ms: Some(NOW),
        })
        .unwrap();
        assert!(result.rotated.is_empty());
        assert_eq!(result.skipped.len(), 1);
        assert_eq!(result.skipped[0].file, "a.log");
        assert_eq!(result.skipped[0].reason, "EACCES");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), 100);
        assert!(!dir.path().join("a.log.1").exists());
    }

    #[test]
    fn rotate_service_logs_guards_binary_identity_and_platform_dir() {
        let dir = tmp();
        // Over the default 16 MiB cap; sparse so the test stays cheap.
        let log = dir.path().join("a.log");
        fs::File::create(&log)
            .unwrap()
            .set_len(DEFAULT_MAX_BYTES + 1)
            .unwrap();

        // Not the installed binary → nothing happens, whatever dir says.
        assert!(rotate_service_logs(&RotateServiceLogsInput {
            dir: Some(Some(dir.path().to_path_buf())),
            installed: Some(false),
        })
        .unwrap()
        .is_none());

        // Explicit null dir → nothing to do.
        assert!(rotate_service_logs(&RotateServiceLogsInput {
            dir: Some(None),
            installed: Some(true),
        })
        .unwrap()
        .is_none());

        // Explicit dir with installed=true rotates.
        let result = rotate_service_logs(&RotateServiceLogsInput {
            dir: Some(Some(dir.path().to_path_buf())),
            installed: Some(true),
        })
        .unwrap()
        .unwrap();
        assert_eq!(result.rotated.len(), 1);
        assert_eq!(result.rotated[0].bytes, DEFAULT_MAX_BYTES + 1);
        assert_eq!(fs::metadata(&log).unwrap().len(), 0);
        assert_eq!(
            fs::metadata(dir.path().join("a.log.1")).unwrap().len(),
            DEFAULT_MAX_BYTES + 1
        );

        // Default dir comes from the platform: only darwin/windows have one.
        let platform_dir = service_log_dir();
        if cfg!(target_os = "linux") {
            assert!(platform_dir.is_none());
            assert!(rotate_service_logs(&RotateServiceLogsInput {
                dir: None,
                installed: Some(true),
            })
            .unwrap()
            .is_none());
        } else {
            assert!(platform_dir.is_some());
        }
    }
}
