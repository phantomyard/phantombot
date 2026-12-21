//! The tasks and task_runs rows (src/lib/tasks.ts `TaskStore`), read-only.
//!
//! Every value is read with its exact SQLite type; a row TypeScript would
//! coerce (a number stored as text, a time it would reparse into another
//! string, a JSON cell `JSON.parse` and serde_json might read differently)
//! answers `None` and the command goes to TypeScript.

use rusqlite::{Connection, OpenFlags, OptionalExtension, Row};
use serde_json::Value;
use std::path::Path;

/// 2^53: past it a JavaScript number no longer holds every integer.
const SAFE: i64 = 9_007_199_254_740_992;

pub struct Store {
    db: Connection,
}

/// A time cell as the engine wrote it (`toISOString()`), in ms.
pub type Ms = i64;

#[derive(Debug, Clone, PartialEq)]
pub struct Claim {
    pub claimed_at: Ms,
    pub host: String,
    pub pid: i32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Task {
    pub id: i64,
    pub persona: String,
    pub description: String,
    pub schedule: String,
    pub prompt: String,
    pub created_at: Ms,
    pub last_run_at: Option<Ms>,
    pub next_run_at: Ms,
    pub run_count: i64,
    pub next_review_at: Ms,
    pub review_count: i64,
    pub active: bool,
    pub one_off: bool,
    pub expires_at: Option<Ms>,
    pub max_runs: Option<i64>,
    /// `command ?? undefined`: an empty command is kept, and is falsy.
    pub command: Option<String>,
    /// Vault entry NAMES the command gets as env vars (never values).
    pub command_env_names: Vec<String>,
    pub claim: Option<Claim>,
    /// `trusted === 1`: an owner-trusted agent task (schema v2).
    pub trusted: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Run {
    pub fired_at: Ms,
    pub status: String,
    pub exit_code: i64,
    pub output_excerpt: String,
    pub delivered: bool,
}

/// Open memory.sqlite for reading, when TypeScript's `openTaskStore` would
/// change nothing: the file exists, is in WAL mode, and carries exactly this
/// build's schema version (so `ensureMemoryDbSchema` would not write).
pub fn open(path: &Path) -> Option<Store> {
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
    db.execute_batch("PRAGMA query_only = 1").ok()?;
    // One snapshot; the version is its first read, so it pins it (#858).
    db.execute_batch("BEGIN").ok()?;
    if !crate::memdb::native_ok(&db) {
        return None;
    }
    Some(Store { db })
}

/// Open memory.sqlite for a write (R2): the file exists and already carries
/// exactly this build's schema version in WAL mode, so TypeScript's
/// `openTaskStore` writes nothing before the statement itself. A missing
/// file, another schema version, or a journal mode TypeScript would set is
/// the TypeScript engine's.
pub fn open_write(path: &Path) -> Option<Store> {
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
    // The version is the first read inside one transaction (#858).
    db.execute_batch("BEGIN").ok()?;
    let ok = crate::memdb::native_ok(&db);
    let _ = db.execute_batch("ROLLBACK");
    ok.then_some(Store { db })
}

/// A canonical `toISOString()` string, as ms; anything else is `None`.
pub fn iso_ms(s: &str) -> Option<Ms> {
    let ms = crate::js::parse_iso(s)?;
    let ms = ms as i64;
    (crate::js::iso(ms as f64) == s).then_some(ms)
}

/// `x ? new Date(x) : undefined` on a nullable time column.
fn opt_time(v: Option<String>) -> Option<Option<Ms>> {
    match v {
        None => Some(None),
        Some(s) if s.is_empty() => Some(None),
        Some(s) => Some(Some(iso_ms(&s)?)),
    }
}

fn safe(n: i64) -> Option<i64> {
    (-SAFE < n && n < SAFE).then_some(n)
}

/// 10000-01-01T00:00:00.000Z. `js::iso` prints four-digit years only; JS
/// `toISOString()` switches to an expanded `+YYYYYY` year from here (up to
/// `+275760-09-13`), so a later claim time is TypeScript's.
const ISO_4_DIGIT_END: i64 = 253_402_300_800_000;

/// `parseTaskClaim`: a cell serde_json reads exactly as `JSON.parse` would.
/// Wrong field types are "no claim" in both engines; a value Rust could not
/// print or probe identically (a fractional or huge time, a pid that is not a
/// positive i32) is TypeScript's.
fn claim(raw: Option<String>) -> Option<Option<Claim>> {
    let raw = match raw {
        None => return Some(None),
        Some(s) if s.is_empty() => return Some(None),
        Some(s) => s,
    };
    let v: Value = serde_json::from_str(&raw).ok()?;
    let Value::Object(o) = v else {
        return Some(None);
    };
    let (Some(Value::Number(at)), Some(Value::Number(pid)), Some(Value::String(host))) =
        (o.get("claimed_at"), o.get("pid"), o.get("host"))
    else {
        return Some(None);
    };
    let at = at.as_i64().filter(|n| (0..ISO_4_DIGIT_END).contains(n))?;
    let pid = pid.as_i64().filter(|p| *p > 0)?;
    Some(Some(Claim {
        claimed_at: at,
        host: host.clone(),
        pid: i32::try_from(pid).ok()?,
    }))
}

/// `parseCommandSecrets`: the strings of a JSON array, else none.
fn env_names(raw: Option<String>) -> Option<Vec<String>> {
    let Some(raw) = raw.filter(|s| !s.is_empty()) else {
        return Some(vec![]);
    };
    let v: Value = serde_json::from_str(&raw).ok()?;
    Some(match v {
        Value::Array(a) => a
            .into_iter()
            .filter_map(|x| match x {
                Value::String(s) => Some(s),
                _ => None,
            })
            .collect(),
        _ => vec![],
    })
}

fn task(r: &Row) -> Option<Task> {
    let s = |k: &str| r.get::<_, String>(k).ok();
    let o = |k: &str| r.get::<_, Option<String>>(k).ok();
    let i = |k: &str| r.get::<_, i64>(k).ok().and_then(safe);
    Some(Task {
        id: i("id")?,
        persona: s("persona")?,
        description: s("description")?,
        schedule: s("schedule")?,
        prompt: s("prompt")?,
        created_at: iso_ms(&s("created_at")?)?,
        last_run_at: opt_time(o("last_run_at")?)?,
        next_run_at: iso_ms(&s("next_run_at")?)?,
        run_count: i("run_count")?,
        next_review_at: iso_ms(&s("next_review_at")?)?,
        review_count: i("review_count")?,
        active: i("active")? == 1,
        one_off: i("one_off")? == 1,
        expires_at: opt_time(o("expires_at")?)?,
        max_runs: match r.get::<_, Option<i64>>("max_runs").ok()? {
            None => None,
            Some(n) => Some(safe(n)?),
        },
        command: o("command")?,
        command_env_names: env_names(o("command_secrets")?)?,
        claim: claim(o("claim")?)?,
        trusted: r.get::<_, Option<i64>>("trusted").ok()?.unwrap_or(0) == 1,
    })
}

impl Store {
    fn tasks(&self, sql: &str, p: impl rusqlite::Params) -> Option<Vec<Task>> {
        let mut st = self.db.prepare(sql).ok()?;
        let mut rows = st.query(p).ok()?;
        let mut out = vec![];
        while let Some(r) = rows.next().ok()? {
            out.push(task(r)?);
        }
        Some(out)
    }

    pub fn get(&self, id: i64) -> Option<Option<Task>> {
        let mut st = self.db.prepare("SELECT * FROM tasks WHERE id = ?").ok()?;
        let mut rows = st.query([id]).ok()?;
        match rows.next().ok()? {
            None => Some(None),
            Some(r) => Some(Some(task(r)?)),
        }
    }

    /// `TaskStore.cancel`: `UPDATE tasks SET active = 0 WHERE id = ?`; true
    /// when a row matched (SQLite counts every row the UPDATE reached).
    pub fn cancel(&self, id: i64) -> Option<bool> {
        let n = self
            .db
            .execute("UPDATE tasks SET active = 0 WHERE id = ?", [id])
            .ok()?;
        Some(n > 0)
    }

    /// `TaskStore.list`. Rows with equal sort keys are TypeScript's: SQLite
    /// builds may break the tie differently.
    pub fn list(&self, persona: &str, all: bool) -> Option<Vec<Task>> {
        let ts = if all {
            self.tasks(
                "SELECT * FROM tasks WHERE persona = ? ORDER BY active DESC, next_run_at ASC",
                [persona],
            )?
        } else {
            self.tasks(
                "SELECT * FROM tasks WHERE persona = ? AND active = 1 ORDER BY next_run_at ASC",
                [persona],
            )?
        };
        // The raw keys, as SQLite compared them.
        let keys = self.sort_keys(persona, all)?;
        if keys.len() != ts.len() || keys.windows(2).any(|w| w[0] == w[1]) {
            return None;
        }
        Some(ts)
    }

    fn sort_keys(&self, persona: &str, all: bool) -> Option<Vec<(i64, String)>> {
        let sql = if all {
            "SELECT active, next_run_at FROM tasks WHERE persona = ? ORDER BY active DESC, next_run_at ASC"
        } else {
            "SELECT active, next_run_at FROM tasks WHERE persona = ? AND active = 1 ORDER BY next_run_at ASC"
        };
        let mut st = self.db.prepare(sql).ok()?;
        let rows = st
            .query_map([persona], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })
            .ok()?;
        rows.collect::<Result<Vec<_>, _>>().ok()
    }

    /// `TaskStore.taskRuns`: newest 50. A tie in `fired_at` is TypeScript's.
    pub fn runs(&self, task_id: i64) -> Option<Vec<Run>> {
        let mut st = self
            .db
            .prepare(
                "SELECT id, task_id, fired_at, status, exit_code, output_excerpt, delivered FROM task_runs WHERE task_id = ? ORDER BY fired_at DESC LIMIT 50",
            )
            .ok()?;
        let mut rows = st.query([task_id]).ok()?;
        let mut out: Vec<(String, Run)> = vec![];
        while let Some(r) = rows.next().ok()? {
            let fired: String = r.get("fired_at").ok()?;
            out.push((
                fired.clone(),
                Run {
                    fired_at: iso_ms(&fired)?,
                    status: r.get("status").ok()?,
                    exit_code: safe(r.get("exit_code").ok()?)?,
                    output_excerpt: r.get("output_excerpt").ok()?,
                    delivered: safe(r.get("delivered").ok()?)? == 1,
                },
            ));
        }
        if out.windows(2).any(|w| w[0].0 == w[1].0) {
            return None;
        }
        // A tie with the 51st row would make the cut itself ambiguous.
        if out.len() == 50 {
            let next: Option<String> = self
                .db
                .query_row(
                    "SELECT fired_at FROM task_runs WHERE task_id = ? ORDER BY fired_at DESC LIMIT 1 OFFSET 50",
                    [task_id],
                    |r| r.get(0),
                )
                .optional()
                .ok()?;
            if next.as_deref() == Some(out[49].0.as_str()) {
                return None;
            }
        }
        Some(out.into_iter().map(|(_, r)| r).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claim_times_past_year_9999_are_typescripts() {
        let c = |at: i64| claim(Some(format!(r#"{{"claimed_at":{at},"pid":1,"host":"h"}}"#)));
        let last = ISO_4_DIGIT_END - 1;
        assert_eq!(crate::js::iso(last as f64), "9999-12-31T23:59:59.999Z");
        assert_eq!(c(last).unwrap().unwrap().claimed_at, last);
        // JS prints +010000-01-01T00:00:00.000Z here; Rust must hand over.
        assert_eq!(c(ISO_4_DIGIT_END), None);
        assert_eq!(c(8_640_000_000_000_000 - 1), None);
    }

    #[test]
    fn only_canonical_times() {
        assert_eq!(iso_ms("2026-12-20T16:05:00.000Z"), Some(1_797_782_700_000));
        for s in [
            "2026-12-20T16:05:00Z",
            "2026-12-20T16:05:00.000+00:00",
            "2026-12-20",
            "2026-12-20T16:05:00.0000Z",
            "garbage",
            "",
        ] {
            assert_eq!(iso_ms(s), None, "{s}");
        }
    }

    #[test]
    fn claims_read_as_typescript_reads_them() {
        let c = |s: &str| claim(Some(s.into()));
        assert_eq!(
            c(r#"{"claimed_at":1797782700000,"host":"h","pid":42,"budget_ms":5}"#),
            Some(Some(Claim {
                claimed_at: 1_797_782_700_000,
                host: "h".into(),
                pid: 42
            }))
        );
        // Wrong types: no claim, in both engines.
        assert_eq!(c(r#"{"claimed_at":"x","host":"h","pid":42}"#), Some(None));
        assert_eq!(c(r#"[1]"#), Some(None));
        assert_eq!(c("null"), Some(None));
        assert_eq!(claim(Some(String::new())), Some(None));
        // Values only TypeScript prints or probes exactly.
        for s in [
            r#"{"claimed_at":1.5,"host":"h","pid":42}"#,
            r#"{"claimed_at":1797782700000,"host":"h","pid":0}"#,
            r#"{"claimed_at":1797782700000,"host":"h","pid":-1}"#,
            r#"{"claimed_at":1797782700000,"host":"h","pid":4.5}"#,
            r#"{"claimed_at":1797782700000,"host":"\ud800","pid":4}"#,
            "{not json",
        ] {
            assert_eq!(c(s), None, "{s}");
        }
    }

    #[test]
    fn env_names_keep_only_strings() {
        assert_eq!(
            env_names(Some(r#"["A",1,"B"]"#.into())),
            Some(vec!["A".into(), "B".into()])
        );
        assert_eq!(env_names(Some("{}".into())), Some(vec![]));
        assert_eq!(env_names(None), Some(vec![]));
        assert_eq!(env_names(Some("[".into())), None);
    }
}
