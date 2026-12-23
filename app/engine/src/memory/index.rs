//! The search index, read-only (#852 S3 memory, D; invariant 103).
//!
//! `memory-index/<persona>.sqlite` is written by the TypeScript engine
//! (src/lib/memoryIndex.ts and the 14 modules around it); the Rust writer in
//! index_write.rs stays unrouted until R9. This reader opens it only
//! when TypeScript would find nothing to do before searching:
//!
//! - the file exists, is in WAL mode, and carries exactly the
//!   `MEMORY_INDEX_SCHEMA_VERSION` this build was written against, with the
//!   notes and turn layouts at the versions TypeScript stamps (so neither the
//!   schema setup nor a self-heal would write);
//! - `refreshStale` would index and remove nothing: every note file under
//!   memory/ and kb/ is recorded at its current mtime (or is shadowed by a
//!   newer virtual note), and no recorded file has gone;
//! - the drawer sync would change nothing: the active drawer rows in
//!   memory.sqlite are exactly the virtual notes under `drawers/`.
//!
//! Anything else (a new or edited note, a capture since the last index, a
//! database TypeScript would migrate, an I/O error) answers `None` and the
//! TypeScript engine refreshes the index and searches. The next search is
//! then Rust's.

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Must equal `MEMORY_INDEX_SCHEMA_VERSION` in src/lib/memoryIndex.ts.
pub const MEMORY_INDEX_SCHEMA_VERSION: i64 = 1;
/// `NOTES_SCHEMA_VERSION` and `TURN_SCHEMA_VERSION` in src/lib/memoryIndex.ts.
const NOTES_SCHEMA_VERSION: &str = "5";
const TURN_SCHEMA_VERSION: &str = "3";

/// `FS_CLOCK_GRACE_MS`.
const FS_CLOCK_GRACE_MS: f64 = 50.0;

pub const DRAWER_PREFIX: &str = "drawers/";

pub struct Index {
    pub db: Connection,
}

/// Open an existing index for reading. `None` = TypeScript would set it up,
/// migrate it, or could answer differently.
pub fn open(path: &Path) -> Option<Index> {
    if !path.is_file() {
        return None;
    }
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    db.busy_timeout(std::time::Duration::from_millis(5000))
        .ok()?;
    let mode: String = db.query_row("PRAGMA journal_mode", [], |r| r.get(0)).ok()?;
    if !mode.eq_ignore_ascii_case("wal") {
        return None;
    }
    // Readers never write; this makes it so.
    db.execute_batch("PRAGMA query_only = 1").ok()?;
    // One snapshot for the version, the metadata, the freshness checks and the
    // search. The version read is the transaction's first read, so it pins the
    // snapshot: a TypeScript upgrade committed after it is invisible here,
    // and an accepted snapshot can never carry an unsupported version.
    db.execute_batch("BEGIN").ok()?;
    let v: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0)).ok()?;
    if v != MEMORY_INDEX_SCHEMA_VERSION {
        return None;
    }
    after_version_check();
    let meta = |key: &str| -> Option<String> {
        db.query_row("SELECT value FROM meta WHERE key = ?", [key], |r| r.get(0))
            .optional()
            .ok()?
    };
    if meta("notes_schema_version")?.as_str() != NOTES_SCHEMA_VERSION
        || meta("turn_schema_version")?.as_str() != TURN_SCHEMA_VERSION
    {
        return None;
    }
    Some(Index { db })
}

/// Test-only pause between a version check and the reads it guards, so a
/// test can commit a concurrent upgrade exactly there. A no-op in builds.
#[cfg(not(test))]
fn after_version_check() {}

#[cfg(test)]
thread_local! {
    static AFTER_VERSION: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn after_version_check() {
    AFTER_VERSION.with(|h| {
        if let Some(f) = h.borrow_mut().as_mut() {
            f()
        }
    });
}

/// One file `walkMarkdown` finds.
pub(crate) struct Live {
    pub(crate) path: String,
    pub(crate) scope: &'static str,
    pub(crate) mtime_ms: i64,
    pub(crate) size: u64,
}

/// `walkMarkdown`: memory/ then kb/, `.md` regular files, dot-names skipped,
/// `archive/` skipped at each scope root. `None` on any I/O error or a name
/// that is not UTF-8 (TypeScript would throw, or name it differently).
pub(crate) fn walk_markdown(persona_dir: &Path) -> Option<Vec<Live>> {
    let mut out = vec![];
    for scope in ["memory", "kb"] {
        let root = persona_dir.join(scope);
        match std::fs::metadata(&root) {
            Ok(_) => walk(&root, &root, scope, scope, &mut out)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    Some(out)
}

fn walk(
    root: &Path,
    dir: &Path,
    scope: &'static str,
    rel: &str,
    out: &mut Vec<Live>,
) -> Option<()> {
    for entry in std::fs::read_dir(dir).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name().into_string().ok()?;
        if name.starts_with('.') {
            continue;
        }
        let ft = entry.file_type().ok()?;
        let full = entry.path();
        // Paths are stored with `/` on every OS (walk() in memoryIndex.ts).
        let child = format!("{rel}/{name}");
        if ft.is_dir() {
            if dir == root && name == "archive" {
                continue;
            }
            walk(root, &full, scope, &child, out)?;
            continue;
        }
        if !ft.is_file() || !name.ends_with(".md") {
            continue;
        }
        let st = std::fs::metadata(&full).ok()?;
        out.push(Live {
            path: child,
            scope,
            mtime_ms: mtime_ms(&st)?,
            size: st.len(),
        });
    }
    Some(())
}

/// `Math.floor(statSync(p).mtimeMs)`, with mtimeMs computed as Node does:
/// `sec * 1e3 + nsec / 1e6` in doubles.
fn mtime_ms(st: &std::fs::Metadata) -> Option<i64> {
    let t = st.modified().ok()?;
    let d = t.duration_since(std::time::UNIX_EPOCH).ok()?;
    let ms = d.as_secs() as f64 * 1e3 + d.subsec_nanos() as f64 / 1e6;
    Some(ms.floor() as i64)
}

impl Index {
    /// True when `refreshStale(personaDir)` would write nothing.
    pub fn files_fresh(&self, persona_dir: &Path) -> Option<bool> {
        let live = walk_markdown(persona_dir)?;
        struct Rec {
            mtime_ms: i64,
            is_virtual: bool,
            indexed_at_ms: f64,
        }
        let mut recorded: HashMap<String, Rec> = HashMap::new();
        {
            let mut q = self
                .db
                .prepare("SELECT path, mtime_ms, virtual, indexed_at FROM files")
                .ok()?;
            let rows = q
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })
                .ok()?;
            for row in rows {
                let (path, mtime_ms, v, at) = row.ok()?;
                recorded.insert(
                    path,
                    Rec {
                        mtime_ms,
                        is_virtual: v == 1,
                        indexed_at_ms: crate::js::parse_iso(&at).unwrap_or(f64::NEG_INFINITY),
                    },
                );
            }
        }
        let live_set: HashSet<&str> = live.iter().map(|f| f.path.as_str()).collect();
        for (path, rec) in &recorded {
            if !rec.is_virtual && !live_set.contains(path.as_str()) {
                return Some(false);
            }
        }
        for f in &live {
            match recorded.get(&f.path) {
                Some(p)
                    if p.is_virtual
                        && (f.mtime_ms as f64) < p.indexed_at_ms - FS_CLOCK_GRACE_MS => {}
                Some(p) if p.mtime_ms == f.mtime_ms => {}
                _ => return Some(false),
            }
        }
        Some(true)
    }

    /// True when `syncDrawerIndex` would write nothing: `desired` (path →
    /// body of every active drawer row) is exactly the virtual notes under
    /// `drawers/`, apart from paths a real file owns.
    pub fn drawers_fresh(&self, desired: &HashMap<String, String>) -> Option<bool> {
        let upper = "drawers0"; // prefixUpperBound("drawers/"): '/' + 1 = '0'
        let mut virtual_paths = HashSet::new();
        let mut real_paths = HashSet::new();
        {
            let mut q = self
                .db
                .prepare("SELECT path, virtual FROM files WHERE path >= ? AND path < ?")
                .ok()?;
            let rows = q
                .query_map([DRAWER_PREFIX, upper], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })
                .ok()?;
            for row in rows {
                let (p, v) = row.ok()?;
                if v == 1 {
                    virtual_paths.insert(p);
                } else {
                    real_paths.insert(p);
                }
            }
        }
        let mut bodies: HashMap<String, String> = HashMap::new();
        {
            let mut q = self
                .db
                .prepare("SELECT path, body FROM notes WHERE path >= ? AND path < ?")
                .ok()?;
            let rows = q
                .query_map([DRAWER_PREFIX, upper], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .ok()?;
            for row in rows {
                let (p, b) = row.ok()?;
                // Map.set: the last row for a path wins, as in TypeScript.
                if virtual_paths.contains(&p) {
                    bodies.insert(p, b);
                }
            }
        }
        for (path, body) in desired {
            if !path.starts_with(DRAWER_PREFIX) || real_paths.contains(path) {
                continue;
            }
            if bodies.get(path) != Some(body) {
                return Some(false);
            }
        }
        Some(virtual_paths.iter().all(|p| desired.contains_key(p)))
    }
}

/// What `syncDrawersInto` would publish for `persona`: path → body of every
/// active row. `Some(None)` = no memory.sqlite (TypeScript skips the sync);
/// `None` = a database TypeScript would migrate or could not read.
pub fn desired_drawers(db_path: &Path, persona: &str) -> Option<Option<HashMap<String, String>>> {
    match std::fs::metadata(db_path) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(None),
        Err(_) => return None,
    }
    let db = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    db.busy_timeout(std::time::Duration::from_millis(5000))
        .ok()?;
    let mode: String = db.query_row("PRAGMA journal_mode", [], |r| r.get(0)).ok()?;
    if !mode.eq_ignore_ascii_case("wal") {
        return None;
    }
    db.execute_batch("PRAGMA query_only = 1").ok()?;
    // The stamp and the rows come from one snapshot (see `open`).
    db.execute_batch("BEGIN").ok()?;
    if !crate::memdb::native_ok(&db) {
        return None;
    }
    after_version_check();
    let mut q = db
        .prepare("SELECT kind, id, content, status FROM drawer_entries WHERE persona = ?")
        .ok()?;
    let rows = q
        .query_map([persona], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })
        .ok()?;
    let mut out = HashMap::new();
    for row in rows {
        let (kind, id, content, status) = row.ok()?;
        if status != "active" {
            continue;
        }
        out.insert(
            format!("{DRAWER_PREFIX}{kind}/{id}.md"),
            format!("{kind} [{id}]\n\n{}\n", crate::js::trim(&content)),
        );
    }
    Some(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wal(path: &Path, ddl: &str) {
        let c = Connection::open(path).unwrap();
        c.execute_batch(&format!("PRAGMA journal_mode = WAL; {ddl}"))
            .unwrap();
    }

    /// While `f` runs, every version check commits `user_version = next`
    /// (and `extra`) to `path` from a second connection, as a TypeScript
    /// upgrade racing the reader would. `next` is past both stamps this
    /// file's readers accept, so the upgrade is always one they must refuse.
    fn racing_upgrade<T>(path: &Path, extra: &'static str, f: impl FnOnce() -> T) -> T {
        let next = MEMORY_INDEX_SCHEMA_VERSION.max(crate::memdb::MEMORY_DB_SCHEMA_VERSION) + 1;
        let p = path.to_path_buf();
        AFTER_VERSION.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                let w = Connection::open(&p).unwrap();
                w.execute_batch(&format!(
                    "BEGIN IMMEDIATE; {extra} PRAGMA user_version = {next}; COMMIT"
                ))
                .unwrap();
            }))
        });
        let out = f();
        AFTER_VERSION.with(|h| *h.borrow_mut() = None);
        out
    }

    fn version(c: &Connection) -> i64 {
        c.query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn an_accepted_index_snapshot_never_has_an_unsupported_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ix.sqlite");
        wal(
            &path,
            &format!(
                "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);
                 INSERT INTO meta VALUES ('notes_schema_version', '{NOTES_SCHEMA_VERSION}'),
                                         ('turn_schema_version', '{TURN_SCHEMA_VERSION}');
                 PRAGMA user_version = {MEMORY_INDEX_SCHEMA_VERSION};"
            ),
        );
        let ix = racing_upgrade(&path, "", || open(&path)).expect("v1 was current at the check");
        // The upgrade committed after the check; the snapshot still shows v1.
        assert_eq!(version(&ix.db), MEMORY_INDEX_SCHEMA_VERSION);
        drop(ix);
        // And the next open sees v2 and hands over to TypeScript.
        assert!(open(&path).is_none());
    }

    #[test]
    fn drawer_rows_come_from_the_snapshot_the_stamp_was_checked_in() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.sqlite");
        wal(
            &path,
            &format!(
                "CREATE TABLE drawer_entries (persona TEXT, kind TEXT, id TEXT, content TEXT, status TEXT);
                 INSERT INTO drawer_entries VALUES ('p', 'norms', 'a', 'old', 'active');
                 PRAGMA user_version = {};",
                crate::memdb::MEMORY_DB_SCHEMA_VERSION
            ),
        );
        let got = racing_upgrade(
            &path,
            "INSERT INTO drawer_entries VALUES ('p', 'norms', 'b', 'v2 row', 'active');",
            || desired_drawers(&path, "p"),
        )
        .expect("v1 was current at the check")
        .unwrap();
        // Only the v1 snapshot's row: the v2 write is not mixed in.
        assert_eq!(got.keys().collect::<Vec<_>>(), vec!["drawers/norms/a.md"]);
        // The newer file is read whole next time.
        assert_eq!(desired_drawers(&path, "p").unwrap().unwrap().len(), 2);
    }
}
