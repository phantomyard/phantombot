//! Restore points for the memory database (src/memory/dbBackup.ts), ported
//! for R1 (#861). Snapshots use `VACUUM INTO` inside a read transaction, an
//! integrity check runs BEFORE the snapshot (a corrupt source is never
//! rotated into every restore point), and snapshots of one database are
//! serialised on a lock file beside them.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, UNIX_EPOCH};

use regex::Regex;
use rusqlite::{Connection, OpenFlags};
use serde_json::json;

use crate::js;

pub const DEFAULT_KEEP: usize = 5;
pub const SNAPSHOT_COALESCE_MS: i64 = 5 * 60_000;
const LOCK_WAIT_MS: i64 = 15_000;
const LOCK_STALE_MS: i64 = 10 * 60_000;
const SIDECARS: [&str; 2] = ["-wal", "-shm"];

fn stamp_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\.(\d{8}T\d{6}Z)\.sqlite$").unwrap())
}

pub fn backup_dir(db_path: &Path) -> PathBuf {
    db_path
        .parent()
        .map(|p| p.join("backups"))
        .unwrap_or_else(|| PathBuf::from("backups"))
}

fn lock_path(db_path: &Path) -> PathBuf {
    backup_dir(db_path).join(".snapshot.lock")
}

fn mtime_ms(path: &Path) -> Option<i64> {
    let m = fs::metadata(path).ok()?;
    let t = m.modified().ok()?;
    Some(match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(e) => -(e.duration().as_millis() as i64),
    })
}

/// `randomUUID()`: RFC 4122 v4, lowercase.
fn random_uuid() -> String {
    let mut b: [u8; 16] = rand::random();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

#[derive(Debug)]
pub struct SnapshotLock {
    path: PathBuf,
    token: String,
}

impl SnapshotLock {
    /// `release()`: only remove the lock if it is still OURS.
    fn release(self) {
        let held = fs::read_to_string(&self.path);
        match held {
            Ok(text) if text.starts_with(&format!("{} ", self.token)) => {
                let _ = fs::remove_file(&self.path);
            }
            Ok(_) => {
                crate::log::warn(
                    "dbBackup: snapshot lock was taken over; not releasing",
                    &[("path", json!(self.path.display().to_string()))],
                );
            }
            Err(_) => {}
        }
    }
}

/// `acquireSnapshotLock`: `create_new` is the atomic primitive; returns
/// `Ok(None)` if the lock stayed held for `wait_ms`. Any error other than
/// `EEXIST` propagates, as TypeScript's `open(..., "wx")` throws it — an
/// unwritable backup directory must not read as "another snapshot is in
/// flight".
pub fn acquire_snapshot_lock(
    db_path: &Path,
    wait_ms: i64,
) -> std::io::Result<Option<SnapshotLock>> {
    let path = lock_path(db_path);
    let deadline = (js::now_ms() as i64) + wait_ms;
    loop {
        let token = format!("{}:{}", std::process::id(), random_uuid());
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut f) => {
                let line = format!("{token} {}\n", js::iso(js::now_ms()));
                f.write_all(line.as_bytes())?;
                f.flush()?;
                return Ok(Some(SnapshotLock { path, token }));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                match mtime_ms(&path) {
                    Some(m) => {
                        let age = (js::now_ms() as i64) - m;
                        if age > LOCK_STALE_MS {
                            crate::log::warn(
                                "dbBackup: clearing a stale snapshot lock",
                                &[
                                    ("path", json!(path.display().to_string())),
                                    ("age", json!(age)),
                                ],
                            );
                            let _ = fs::remove_file(&path);
                            continue;
                        }
                    }
                    None => continue,
                }
                if (js::now_ms() as i64) >= deadline {
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e),
        }
    }
}

/// `stampNow`: `20261221T150000Z`.
pub fn stamp_now(now_ms: i64) -> String {
    let iso = js::iso(now_ms as f64);
    // YYYY-MM-DDTHH:MM:SS.sssZ -> YYYYMMDDTHHMMSSZ
    format!(
        "{}{}{}T{}{}{}Z",
        &iso[0..4],
        &iso[5..7],
        &iso[8..10],
        &iso[11..13],
        &iso[14..16],
        &iso[17..19]
    )
}

fn sqlite_basename(db_path: &Path) -> String {
    let name = db_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    name.strip_suffix(".sqlite").unwrap_or(&name).to_string()
}

pub fn snapshot_path(db_path: &Path, now_ms: i64) -> PathBuf {
    backup_dir(db_path).join(format!(
        "{}.{}.sqlite",
        sqlite_basename(db_path),
        stamp_now(now_ms)
    ))
}

#[derive(Debug, Clone, PartialEq)]
pub struct IntegrityResult {
    pub ok: bool,
    pub detail: String,
}

/// `PRAGMA integrity_check` on a database file, opened read-only and
/// without creating it.
pub fn check_integrity(db_path: &Path) -> IntegrityResult {
    if !db_path.exists() {
        return IntegrityResult {
            ok: false,
            detail: "missing".into(),
        };
    }
    let db = match Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        Ok(d) => d,
        Err(e) => {
            return IntegrityResult {
                ok: false,
                detail: e.to_string(),
            }
        }
    };
    let mut st = match db.prepare("PRAGMA integrity_check") {
        Ok(s) => s,
        Err(e) => {
            return IntegrityResult {
                ok: false,
                detail: e.to_string(),
            }
        }
    };
    let mut rows = match st.query([]) {
        Ok(r) => r,
        Err(e) => {
            return IntegrityResult {
                ok: false,
                detail: e.to_string(),
            }
        }
    };
    let mut parts: Vec<String> = Vec::new();
    loop {
        match rows.next() {
            Ok(Some(r)) => {
                use rusqlite::types::ValueRef;
                let v = match r.get_ref(0) {
                    Ok(ValueRef::Null) => String::new(),
                    Ok(ValueRef::Integer(i)) => i.to_string(),
                    Ok(ValueRef::Real(f)) => js::to_string(Some(&json!(f))),
                    Ok(ValueRef::Text(t)) => String::from_utf8_lossy(t).into_owned(),
                    Ok(ValueRef::Blob(b)) => String::from_utf8_lossy(b).into_owned(),
                    Err(e) => {
                        return IntegrityResult {
                            ok: false,
                            detail: e.to_string(),
                        }
                    }
                };
                parts.push(v);
            }
            Ok(None) => break,
            Err(e) => {
                return IntegrityResult {
                    ok: false,
                    detail: e.to_string(),
                }
            }
        }
    }
    let detail = parts.join("; ").trim().to_string();
    IntegrityResult {
        ok: detail == "ok",
        detail: if detail.is_empty() {
            "empty result".into()
        } else {
            detail
        },
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RestorePoint {
    pub path: PathBuf,
    pub taken_at: i64,
    pub bytes: u64,
}

/// `listRestorePoints` on disk, newest first.
pub fn list_restore_points(db_path: &Path) -> Vec<RestorePoint> {
    let dir = backup_dir(db_path);
    let rd = match fs::read_dir(&dir) {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(c) = stamp_re().captures(&name) else {
            continue;
        };
        let s = &c[1];
        let iso = format!(
            "{}-{}-{}T{}:{}:{}Z",
            &s[0..4],
            &s[4..6],
            &s[6..8],
            &s[9..11],
            &s[11..13],
            &s[13..15]
        );
        let Some(ms) = js::parse_iso(&iso) else {
            continue;
        };
        let full = dir.join(&name);
        let bytes = fs::metadata(&full).map(|m| m.len()).unwrap_or(0);
        out.push(RestorePoint {
            path: full,
            taken_at: ms as i64,
            bytes,
        });
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.taken_at));
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupStatus {
    Taken,
    Skipped,
    Refused,
    Fresh,
}

impl BackupStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            BackupStatus::Taken => "taken",
            BackupStatus::Skipped => "skipped",
            BackupStatus::Refused => "refused",
            BackupStatus::Fresh => "fresh",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BackupResult {
    pub status: BackupStatus,
    pub path: Option<PathBuf>,
    pub bytes: Option<u64>,
    pub pruned: Vec<String>,
    pub integrity: IntegrityResult,
}

pub struct BackupInput<'a> {
    pub db_path: &'a Path,
    pub keep: Option<usize>,
    pub now_ms: i64,
    pub coalesce_ms: Option<i64>,
    pub lock_wait_ms: Option<i64>,
}

/// `backupMemoryDb`: take a verified snapshot and rotate old ones out.
///
/// `Err` mirrors the cases where TypeScript's `backupMemoryDb` rejects: the
/// backup directory cannot be created (`mkdir` throws) or the snapshot lock
/// cannot be opened for a reason other than "already held". A caller that can
/// hand the command back to TypeScript (the CLI) does so; nobody turns an
/// unwritable directory into "another snapshot is already in flight".
pub fn backup_memory_db(input: BackupInput<'_>) -> std::io::Result<BackupResult> {
    let now_ms = input.now_ms;
    let keep = input.keep.unwrap_or(DEFAULT_KEEP);
    if !input.db_path.exists() {
        return Ok(BackupResult {
            status: BackupStatus::Skipped,
            path: None,
            bytes: None,
            pruned: vec![],
            integrity: IntegrityResult {
                ok: false,
                detail: "missing".into(),
            },
        });
    }
    let integrity = check_integrity(input.db_path);
    if !integrity.ok {
        crate::log::warn(
            "dbBackup: refusing to snapshot an unhealthy database",
            &[
                ("db", json!(input.db_path.display().to_string())),
                ("detail", json!(integrity.detail)),
            ],
        );
        return Ok(BackupResult {
            status: BackupStatus::Refused,
            path: None,
            bytes: None,
            pruned: vec![],
            integrity,
        });
    }
    let dir = backup_dir(input.db_path);
    // TypeScript `mkdir(dir, { recursive: true })` throws; swallowing the
    // error turned an unwritable backup directory into a skipped snapshot.
    fs::create_dir_all(&dir)?;
    let Some(lock) =
        acquire_snapshot_lock(input.db_path, input.lock_wait_ms.unwrap_or(LOCK_WAIT_MS))?
    else {
        crate::log::info(
            "dbBackup: another snapshot is in flight — skipping",
            &[("db", json!(input.db_path.display().to_string()))],
        );
        return Ok(BackupResult {
            status: BackupStatus::Fresh,
            path: None,
            bytes: None,
            pruned: vec![],
            integrity,
        });
    };
    let outcome = (|| -> BackupResult {
        if let Some(coalesce) = input.coalesce_ms {
            let points = list_restore_points(input.db_path);
            let newest = points.first();
            let age = newest.map(|p| now_ms - p.taken_at).unwrap_or(i64::MAX);
            if let Some(p) = newest {
                if age >= 0 && age < coalesce {
                    crate::log::info(
                        "dbBackup: recent restore point already covers this run",
                        &[
                            ("path", json!(p.path.display().to_string())),
                            ("ageMs", json!(age)),
                        ],
                    );
                    return BackupResult {
                        status: BackupStatus::Fresh,
                        path: Some(p.path.clone()),
                        bytes: Some(p.bytes),
                        pruned: vec![],
                        integrity,
                    };
                }
            }
        }
        let dest = snapshot_path(input.db_path, now_ms);
        if dest.exists() {
            let _ = fs::remove_file(&dest);
        }
        {
            let db = match Connection::open_with_flags(
                input.db_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            ) {
                Ok(d) => d,
                Err(e) => {
                    crate::log::warn(
                        "dbBackup: snapshot failed",
                        &[("error", json!(e.to_string()))],
                    );
                    return BackupResult {
                        status: BackupStatus::Refused,
                        path: None,
                        bytes: None,
                        pruned: vec![],
                        integrity,
                    };
                }
            };
            let dest_s = dest.to_string_lossy().into_owned();
            if let Err(e) = db.execute("VACUUM INTO ?1", [&dest_s]) {
                crate::log::warn(
                    "dbBackup: snapshot failed",
                    &[("error", json!(e.to_string()))],
                );
                return BackupResult {
                    status: BackupStatus::Refused,
                    path: None,
                    bytes: None,
                    pruned: vec![],
                    integrity,
                };
            }
        }
        let mut pruned: Vec<String> = Vec::new();
        let points = list_restore_points(input.db_path);
        for old in points.iter().skip(keep) {
            if fs::remove_file(&old.path).is_ok() {
                pruned.push(old.path.display().to_string());
            }
        }
        let bytes = fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
        crate::log::info(
            "dbBackup: snapshot taken",
            &[
                ("path", json!(dest.display().to_string())),
                ("bytes", json!(bytes)),
                ("pruned", json!(pruned.len())),
            ],
        );
        BackupResult {
            status: BackupStatus::Taken,
            path: Some(dest),
            bytes: Some(bytes),
            pruned,
            integrity,
        }
    })();
    lock.release();
    Ok(outcome)
}

#[derive(Debug, Clone, PartialEq)]
pub struct RestoreResult {
    pub restored_from: PathBuf,
    pub previous_at: Option<PathBuf>,
    pub bytes: u64,
}

/// `restoreMemoryDb`: put a restore point back over the live database.
pub fn restore_memory_db(
    db_path: &Path,
    from: &Path,
    now_ms: i64,
) -> Result<RestoreResult, String> {
    if !from.exists() {
        return Err(format!("restore point not found: {}", from.display()));
    }
    let health = check_integrity(from);
    if !health.ok {
        return Err(format!(
            "restore point {} fails its integrity check ({}) — try an older one: phantombot memory restore --list",
            from.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            health.detail
        ));
    }
    let mut previous_at: Option<PathBuf> = None;
    if db_path.exists() {
        let prev = PathBuf::from(format!(
            "{}.pre-restore-{}",
            db_path.display(),
            stamp_now(now_ms)
        ));
        fs::rename(db_path, &prev).map_err(|e| e.to_string())?;
        previous_at = Some(prev);
    }
    for suffix in SIDECARS {
        let side = PathBuf::from(format!("{}{}", db_path.display(), suffix));
        if side.exists() {
            let _ = fs::remove_file(&side);
        }
    }
    fs::copy(from, db_path).map_err(|e| e.to_string())?;
    let bytes = fs::metadata(db_path).map(|m| m.len()).unwrap_or(0);
    crate::log::info(
        "dbBackup: restored",
        &[
            ("from", json!(from.display().to_string())),
            (
                "previousAt",
                json!(previous_at.as_ref().map(|p| p.display().to_string())),
            ),
            ("bytes", json!(bytes)),
        ],
    );
    Ok(RestoreResult {
        restored_from: from.to_path_buf(),
        previous_at,
        bytes,
    })
}

// ---------------------------------------------------------------------------
// CLI: `memory backup [--list] [--keep N]` and
// `memory restore --from <point> --yes | --list` (src/cli/memory.ts). Both are
// R1 writes, routed only behind `PHANTOMYARD_CONTRACT_ROUTE=memory`.
// ---------------------------------------------------------------------------

use super::config::{self, SearchConfig};
use crate::vault::{out, parse, resolve};

fn open_config() -> Option<SearchConfig> {
    let host = resolve::host()?;
    config::resolve(&host)
}

fn kb(bytes: u64) -> f64 {
    (bytes as f64 / 1024.0).round()
}

fn list_restore_points_output(db_path: &Path) -> i32 {
    let health = check_integrity(db_path);
    let status = if health.ok {
        "ok".to_string()
    } else {
        format!("UNHEALTHY ({})", health.detail)
    };
    out(&format!("live: {} — {status}\n", db_path.display()));
    let points = list_restore_points(db_path);
    if points.is_empty() {
        out("no restore points yet — the nightly takes one per sweep\n");
        return 0;
    }
    for p in points {
        let v = check_integrity(&p.path);
        let verdict = if v.ok {
            "ok".to_string()
        } else {
            format!("UNHEALTHY ({})", v.detail)
        };
        out(&format!(
            "{}  {} KB  {}  {}\n",
            js::iso(p.taken_at as f64),
            kb(p.bytes) as i64,
            verdict,
            p.path.display()
        ));
    }
    0
}

/// `memory backup [--list] [--keep N]`
pub fn backup_command(rest: &[String]) -> Option<i32> {
    let a = parse(rest, 0, &[], &["keep"], &["list"])?;
    let cfg = open_config()?;
    let db_path = cfg.memory_db;
    if a.has("list") {
        return Some(list_restore_points_output(&db_path));
    }
    let keep = a.value("keep").and_then(|v| {
        let n: f64 = v.parse().ok()?;
        (n.is_finite() && n > 0.0).then(|| n.floor() as usize)
    });
    // TS `backupMemoryDb` throws here (unwritable backup dir, lock open
    // failure): hand the command to TypeScript so the operator sees the same
    // failure instead of a success line that took nothing.
    let r = backup_memory_db(BackupInput {
        db_path: &db_path,
        keep,
        now_ms: js::now_ms() as i64,
        coalesce_ms: None,
        lock_wait_ms: None,
    })
    .ok()?;
    match r.status {
        BackupStatus::Taken => {
            let pruned = if r.pruned.is_empty() {
                String::new()
            } else {
                format!(", {} rotated out", r.pruned.len())
            };
            out(&format!(
                "snapshot {} ({} KB){pruned}\n",
                r.path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
                kb(r.bytes.unwrap_or(0)) as i64
            ));
            Some(0)
        }
        BackupStatus::Fresh => {
            out(&format!(
                "another snapshot of {} is already in flight — nothing taken. Check 'phantombot memory backup --list'.\n",
                db_path.display()
            ));
            Some(0)
        }
        BackupStatus::Skipped => {
            out(&format!("no memory database at {}\n", db_path.display()));
            Some(1)
        }
        BackupStatus::Refused => {
            out(&format!(
                "REFUSED: {} fails its integrity check ({}).\nExisting restore points were left untouched — recover with 'phantombot memory restore --list'.\n",
                db_path.display(),
                r.integrity.detail
            ));
            Some(1)
        }
    }
}

/// `memory restore --from <point> --yes | --list`
pub fn restore_command(rest: &[String]) -> Option<i32> {
    let a = parse(rest, 0, &["from"], &[], &["list", "yes"])?;
    let from = a.value("from");
    if a.has("list") || from.is_none() {
        if !a.has("list") {
            out("--from <restore point> is required. Available points:\n");
        }
        let cfg = open_config()?;
        return Some(list_restore_points_output(&cfg.memory_db));
    }
    let from = from.unwrap();
    let cfg = open_config()?;
    let db_path = cfg.memory_db;
    if !a.has("yes") {
        out(&format!(
            "This replaces {} with {from}.\nStop phantombot first ('phantombot stop'), then re-run with --yes.\nThe current database is moved aside, not deleted.\n",
            db_path.display()
        ));
        return Some(1);
    }
    match restore_memory_db(&db_path, Path::new(from), js::now_ms() as i64) {
        Ok(r) => {
            out(&format!(
                "restored {} from {} ({} KB)\n",
                db_path.display(),
                r.restored_from.display(),
                kb(r.bytes) as i64
            ));
            if let Some(prev) = &r.previous_at {
                out(&format!("previous database kept at {}\n", prev.display()));
            }
            out("start phantombot again with 'phantombot start'\n");
            Some(0)
        }
        Err(msg) => {
            out(&format!("restore failed: {msg}\n"));
            Some(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn seeded_db(dir: &Path) -> PathBuf {
        let path = dir.join("memory.sqlite");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=WAL; CREATE TABLE t(x TEXT); INSERT INTO t VALUES ('kept');",
        )
        .unwrap();
        path
    }

    #[test]
    fn missing_and_corrupt_are_skipped_and_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("none.sqlite");
        let r = backup_memory_db(BackupInput {
            db_path: &missing,
            keep: None,
            now_ms: 1_000,
            coalesce_ms: None,
            lock_wait_ms: Some(10),
        })
        .unwrap();
        assert_eq!(r.status, BackupStatus::Skipped);
        assert_eq!(r.integrity.detail, "missing");

        let bad = tmp.path().join("bad.sqlite");
        std::fs::write(&bad, b"not a database at all").unwrap();
        let r = backup_memory_db(BackupInput {
            db_path: &bad,
            keep: None,
            now_ms: 1_000,
            coalesce_ms: None,
            lock_wait_ms: Some(10),
        })
        .unwrap();
        assert_eq!(r.status, BackupStatus::Refused);
        assert!(!r.integrity.ok);
        assert!(!backup_dir(&bad).exists() || list_restore_points(&bad).is_empty());
    }

    #[test]
    fn snapshot_rotation_coalesce_and_restore() {
        let tmp = tempfile::tempdir().unwrap();
        let db = seeded_db(tmp.path());
        let base = 1_767_000_000_000i64;
        // keep=2: three snapshots rotate the oldest out.
        for i in 0..3 {
            let r = backup_memory_db(BackupInput {
                db_path: &db,
                keep: Some(2),
                now_ms: base + i * 1000,
                coalesce_ms: None,
                lock_wait_ms: Some(100),
            })
            .unwrap();
            assert_eq!(r.status, BackupStatus::Taken, "run {i}");
            assert_eq!(r.pruned.len(), if i == 2 { 1 } else { 0 });
            assert!(r.bytes.unwrap() > 0);
            assert!(r.integrity.ok);
        }
        let points = list_restore_points(&db);
        assert_eq!(points.len(), 2);
        assert!(points[0].taken_at > points[1].taken_at);

        // A coalescing caller inside 5 minutes is covered by the newest.
        let r = backup_memory_db(BackupInput {
            db_path: &db,
            keep: Some(2),
            now_ms: base + 3000,
            coalesce_ms: Some(SNAPSHOT_COALESCE_MS),
            lock_wait_ms: Some(100),
        })
        .unwrap();
        assert_eq!(r.status, BackupStatus::Fresh);
        assert_eq!(r.bytes, Some(points[0].bytes));
        assert_eq!(list_restore_points(&db).len(), 2);

        // Restore puts the point back and moves the live file aside.
        let newest = list_restore_points(&db)[0].path.clone();
        let rr = restore_memory_db(&db, &newest, base + 4000).unwrap();
        assert_eq!(rr.restored_from, newest);
        assert!(rr.previous_at.unwrap().exists());
        for suffix in SIDECARS {
            assert!(!PathBuf::from(format!("{}{suffix}", db.display())).exists());
        }
        let c = Connection::open(&db).unwrap();
        let n: i64 = c
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        assert!(check_integrity(&db).ok);
    }

    #[test]
    fn lock_is_exclusive_and_stamp_matches_iso() {
        let tmp = tempfile::tempdir().unwrap();
        let db = seeded_db(tmp.path());
        std::fs::create_dir_all(backup_dir(&db)).unwrap();
        let held = acquire_snapshot_lock(&db, 100).unwrap().unwrap();
        // A second caller gives up after the wait while the first holds it.
        assert!(acquire_snapshot_lock(&db, 150).unwrap().is_none());
        held.release();
        let got = acquire_snapshot_lock(&db, 100).unwrap().unwrap();
        got.release();
        assert_eq!(stamp_now(0), "19700101T000000Z");
        assert_eq!(stamp_now(base_ms()), "20261221T151000Z");
    }

    /// Omar on #882: an unwritable backup directory must not read as
    /// "another snapshot is already in flight".
    #[test]
    fn unwritable_backup_dir_is_an_error_not_a_skip() {
        let tmp = tempfile::tempdir().unwrap();
        let db = seeded_db(tmp.path());
        // `backups` exists as a regular FILE: create_dir_all fails (ENOTDIR /
        // EEXIST), which TypeScript's mkdir throws on.
        std::fs::write(backup_dir(&db), b"not a directory").unwrap();
        let err = backup_memory_db(BackupInput {
            db_path: &db,
            keep: None,
            now_ms: 1_000,
            coalesce_ms: None,
            lock_wait_ms: Some(10),
        })
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    }

    /// A lock open failure that is NOT `EEXIST` propagates out of
    /// `acquire_snapshot_lock` instead of returning None, which the caller
    /// would print as "already in flight".
    #[test]
    fn lock_open_failure_propagates() {
        let tmp = tempfile::tempdir().unwrap();
        let db = seeded_db(tmp.path());
        // No `backups/` dir at all: open(O_CREAT) fails with ENOENT, where the
        // port used to swallow it as `Err(_) => return None`.
        let err = acquire_snapshot_lock(&db, 10).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    fn base_ms() -> i64 {
        // 2026-12-21T15:10:00.000Z
        js::parse_iso("2026-12-21T15:10:00.000Z").unwrap() as i64
    }
}
