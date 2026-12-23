//! The tasks and task_runs rows (src/lib/tasks.ts `TaskStore`), read-only.
//!
//! Every value is read with its exact SQLite type; a row TypeScript would
//! coerce (a number stored as text, a time it would reparse into another
//! string, a JSON cell `JSON.parse` and serde_json might read differently)
//! answers `None` and the command goes to TypeScript.

use crate::tasks::dispatch::{SELFTEST_CREATED_BY, SELFTEST_PROMPT};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row};
use serde_json::Value;
use std::path::Path;

/// 2^53: past it a JavaScript number no longer holds every integer.
const SAFE: i64 = 9_007_199_254_740_992;

pub struct Store {
    db: Connection,
    path: std::path::PathBuf,
}

/// A time cell as the engine wrote it (`toISOString()`), in ms.
pub type Ms = i64;

#[derive(Debug, Clone, PartialEq)]
pub struct Claim {
    pub claimed_at: Ms,
    pub host: String,
    pub pid: i32,
    /// `budget_ms`: the run's wall-clock budget, once its runner recorded one
    /// (#668, schema v1 JSON extra).
    pub budget_ms: Option<i64>,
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
    /// `deliver_to ?? undefined`: a group-bound task's PhantomChat group.
    pub deliver_to: Option<String>,
    /// `created_by`: who wrote the row (`selftest` = the runtime's own, `cli` = a caller).
    pub created_by: String,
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
    Some(Store {
        db,
        path: path.to_path_buf(),
    })
}

/// The row [`Store::add`] inserts (`TaskAddInput`, resolved).
pub struct NewTask<'a> {
    pub persona: &'a str,
    pub description: &'a str,
    pub schedule: &'a str,
    pub prompt: &'a str,
    pub now: Ms,
    pub next_run_at: Ms,
    pub next_review_at: Ms,
    pub one_off: bool,
    pub expires_at: Option<Ms>,
    pub max_runs: Option<i64>,
    pub silent: bool,
    pub created_by: &'a str,
    pub command: Option<&'a str>,
    pub command_secrets: &'a [String],
    pub trusted: bool,
    pub deliver_to: Option<&'a str>,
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
    ok.then_some(Store {
        db,
        path: path.to_path_buf(),
    })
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
    // budget_ms is optional and tolerant: a missing or nonsense value reads
    // as "unknown budget" (the default TTL applies), never as an invalid
    // claim. A value Rust could not carry exactly is TypeScript's.
    let budget_ms = match o.get("budget_ms") {
        None => None,
        Some(Value::Number(n)) => {
            let f = n.as_f64()?;
            if f.is_finite() && f > 0.0 && f.fract() == 0.0 && f <= SAFE as f64 {
                Some(f as i64)
            } else {
                None
            }
        }
        Some(_) => None,
    };
    Some(Some(Claim {
        claimed_at: at,
        host: host.clone(),
        pid: i32::try_from(pid).ok()?,
        budget_ms,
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
        deliver_to: o("deliver_to")?,
        created_by: s("created_by")?,
    })
}

impl Store {
    /// The SQLite file backing this store (the task-cancellation authority
    /// opens its own handle from it).
    pub fn path(&self) -> &Path {
        &self.path
    }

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

// ── R4 tick write side: the TaskStore mutations (src/lib/tasks.ts) ──
// Wired into `phantombot tick` by the next R4 chunks.
#[allow(dead_code)]
impl Store {
    /// `DEFAULT_CLAIM_BUDGET_MS` (#668): the budget a claim without one is
    /// assumed to hold.
    pub const DEFAULT_CLAIM_BUDGET_MS: Ms = 30 * 60 * 1000;
    /// `CLAIM_STALE_TTL_MS`: the stale TTL floor, twice the default budget.
    pub const CLAIM_STALE_TTL_MS: Ms = 2 * Self::DEFAULT_CLAIM_BUDGET_MS;

    /// One IMMEDIATE transaction (SQLite's write lock held throughout), like
    /// TypeScript's `.transaction(() => …).immediate()`: `None` rolls back.
    fn immediate<T>(&self, f: impl FnOnce(&Self) -> Option<T>) -> Option<T> {
        self.db.execute_batch("BEGIN IMMEDIATE").ok()?;
        match f(self) {
            Some(v) => {
                if self.db.execute_batch("COMMIT").is_err() {
                    let _ = self.db.execute_batch("ROLLBACK");
                    return None;
                }
                Some(v)
            }
            None => {
                let _ = self.db.execute_batch("ROLLBACK");
                None
            }
        }
    }

    /// `expireStaleTasks`: deactivate every active task past its expires_at.
    pub fn expire_stale_tasks(&self, now: Ms) -> Option<usize> {
        self.db
            .execute(
                "UPDATE tasks SET active = 0 WHERE active = 1 AND expires_at IS NOT NULL AND expires_at <= ?",
                [crate::js::iso(now as f64)],
            )
            .ok()
    }

    /// `due`: all active tasks due by `now`, oldest first.
    pub fn due(&self, now: Ms) -> Option<Vec<Task>> {
        self.tasks(
            "SELECT * FROM tasks WHERE active = 1 AND next_run_at <= ? ORDER BY next_run_at ASC",
            [crate::js::iso(now as f64)],
        )
    }

    /// `claimed`: every task with a non-null claim, active or not.
    pub fn claimed(&self) -> Option<Vec<Task>> {
        self.tasks(
            "SELECT * FROM tasks WHERE claim IS NOT NULL",
            rusqlite::params![],
        )
    }

    /// `activeForDelivery`: the active tasks of `persona` bound to the same
    /// delivery target, oldest first.
    pub fn active_for_delivery(&self, persona: &str, deliver_to: &str) -> Option<Vec<Task>> {
        self.tasks(
            "SELECT * FROM tasks WHERE persona = ? AND deliver_to = ? AND active = 1 ORDER BY id ASC",
            [persona, deliver_to],
        )
    }

    /// `allActive`: every active task across personas, oldest first.
    pub fn all_active(&self) -> Option<Vec<Task>> {
        self.tasks(
            "SELECT * FROM tasks WHERE active = 1 ORDER BY id ASC",
            rusqlite::params![],
        )
    }

    /// `claimForRun`: atomically claim a due task, refusing when the row is
    /// gone/inactive/not yet due or holds a LIVE claim; a stale claim is
    /// stolen. `None` is a store error; `Some(None)` a refusal.
    pub fn claim_for_run(
        &self,
        id: i64,
        claimed_at: Ms,
        host: &str,
        pid: i32,
        now_ms: Ms,
    ) -> Option<Option<Task>> {
        let local = crate::tasks::format::hostname()?;
        self.immediate(|s| -> Option<Option<Task>> {
            let t = match s.get(id)? {
                Some(t) => t,
                None => return Some(None),
            };
            if !t.active || t.next_run_at > now_ms {
                return Some(None);
            }
            if let Some(c) = &t.claim {
                if !claim_is_stale(c, Some(now_ms), &local, crate::liveness::is_alive) {
                    return Some(None);
                }
            }
            let raw = claim_json(claimed_at, host, pid, None);
            s.db.execute(
                "UPDATE tasks SET claim = ? WHERE id = ?",
                rusqlite::params![raw, id],
            )
            .ok()?;
            Some(Some(s.get(id)??))
        })
    }

    /// `releaseClaim`: drop the claim.
    pub fn release_claim(&self, id: i64) -> Option<()> {
        self.db
            .execute("UPDATE tasks SET claim = NULL WHERE id = ?", [id])
            .ok()?;
        Some(())
    }

    /// `adoptClaimPid`: re-point a live claim at the process that owns the
    /// run now, recording `budget_ms` when one is given (a handoff with none
    /// preserves whatever is already recorded). A no-op when the claim is
    /// gone — adoption never resurrects a released claim.
    pub fn adopt_claim_pid(&self, id: i64, pid: i32, budget_ms: Option<Ms>) -> Option<()> {
        self.immediate(|s| {
            let t = match s.get(id)? {
                Some(t) => t,
                None => return Some(()),
            };
            let Some(c) = &t.claim else { return Some(()) };
            let budget = match budget_ms {
                Some(b) if b > 0 => Some(b),
                _ => c.budget_ms,
            };
            let raw = claim_json(c.claimed_at, &c.host, pid, budget);
            s.db.execute(
                "UPDATE tasks SET claim = ? WHERE id = ?",
                rusqlite::params![raw, id],
            )
            .ok()?;
            Some(())
        })
    }

    /// `deactivateWithReason`: deactivate an active task and record why in
    /// task_runs (not run_count), atomically. False when no row matched.
    pub fn deactivate_with_reason(&self, id: i64, reason: &str, now: Ms) -> Option<bool> {
        self.immediate(|s| {
            let n = s
                .db
                .execute(
                    "UPDATE tasks SET active = 0 WHERE id = ? AND active = 1",
                    [id],
                )
                .ok()?;
            let changed = n > 0;
            if changed {
                let excerpt = crate::tasks::format::utf16_prefix(
                    &crate::log::redact(reason),
                    500,
                );
                s.db.execute(
                    "INSERT INTO task_runs (task_id, fired_at, status, exit_code, output_excerpt, delivered) VALUES (?, ?, ?, ?, ?, 0)",
                    rusqlite::params![id, crate::js::iso(now as f64), "error", 1, excerpt],
                )
                .ok()?;
            }
            Some(changed)
        })
    }

    /// `recordRun`: bump run_count, move last_run_at to `now`, and advance
    /// next_run_at strictly after `now` with `next_fire` (`nextFire`). A
    /// one-off or a task at max_runs deactivates instead. `next_fire`
    /// returning `None` (an unparseable schedule) fails the whole call.
    pub fn record_run(
        &self,
        id: i64,
        now: Ms,
        next_fire: impl FnOnce(&str, Ms) -> Option<Ms>,
    ) -> Option<()> {
        self.immediate(|s| {
            let t = match s.get(id)? {
                Some(t) => t,
                None => return Some(()),
            };
            let now_iso = crate::js::iso(now as f64);
            let next_count = t.run_count + 1;
            if t.one_off || t.max_runs.is_some_and(|m| next_count >= m) {
                s.db.execute(
                    "UPDATE tasks SET last_run_at = ?, run_count = run_count + 1, active = 0 WHERE id = ?",
                    rusqlite::params![now_iso, id],
                )
                .ok()?;
                return Some(());
            }
            let next = next_fire(&t.schedule, now)?;
            s.db.execute(
                "UPDATE tasks SET last_run_at = ?, next_run_at = ?, run_count = run_count + 1 WHERE id = ?",
                rusqlite::params![now_iso, crate::js::iso(next as f64), id],
            )
            .ok()?;
            Some(())
        })
    }

    /// `recordReview`: STOP deactivates (bumping review_count); KEEP doubles
    /// the review interval (floored at 1d, capped at 365d) from `now`.
    pub fn record_review(&self, id: i64, stop: bool, now: Ms) -> Option<()> {
        const DAY: Ms = 24 * 60 * 60 * 1000;
        let t = self.get(id)??;
        if stop {
            self.db
                .execute(
                    "UPDATE tasks SET active = 0, review_count = review_count + 1 WHERE id = ?",
                    [id],
                )
                .ok()?;
            return Some(());
        }
        let prev = (t.next_review_at - t.created_at).max(DAY);
        let next_interval = (prev * 2).min(365 * DAY);
        let next_review = crate::js::iso((now + next_interval) as f64);
        self.db
            .execute(
                "UPDATE tasks SET next_review_at = ?, review_count = review_count + 1 WHERE id = ?",
                rusqlite::params![next_review, id],
            )
            .ok()?;
        Some(())
    }

    /// `logRun`: one task_runs row, redacted and cut to 500 UTF-16 units.
    pub fn log_run(
        &self,
        task_id: i64,
        fired_at: Ms,
        status: &str,
        exit_code: i64,
        output_excerpt: &str,
        delivered: bool,
    ) -> Option<()> {
        let excerpt = crate::tasks::format::utf16_prefix(&crate::log::redact(output_excerpt), 500);
        self.db
            .execute(
                "INSERT INTO task_runs (task_id, fired_at, status, exit_code, output_excerpt, delivered) VALUES (?, ?, ?, ?, ?, ?)",
                rusqlite::params![
                    task_id,
                    crate::js::iso(fired_at as f64),
                    status,
                    exit_code,
                    excerpt,
                    if delivered { 1 } else { 0 }
                ],
            )
            .ok()?;
        Some(())
    }

    /// `TaskStore.add`'s INSERT; the caller has already validated the schedule
    /// and worked out both times. Returns the new row's id.
    pub fn add(&self, t: &NewTask<'_>) -> Result<i64, rusqlite::Error> {
        let iso = |ms: Ms| crate::js::iso(ms as f64);
        self.db.execute(
            "INSERT INTO tasks (
               persona, description, schedule, prompt,
               created_at, next_run_at, next_review_at, active,
               one_off, expires_at, max_runs, silent, created_by, command, command_secrets,
               trusted, deliver_to
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            rusqlite::params![
                t.persona,
                t.description,
                t.schedule,
                t.prompt,
                iso(t.now),
                iso(t.next_run_at),
                iso(t.next_review_at),
                i64::from(t.one_off),
                t.expires_at.map(iso),
                t.max_runs,
                i64::from(t.silent),
                t.created_by,
                t.command,
                serde_json::json!(t.command_secrets).to_string(),
                i64::from(t.trusted),
                t.deliver_to,
            ],
        )?;
        Ok(self.db.last_insert_rowid())
    }

    /// `TaskStore.selftest(persona, now)`: create the scheduler selftest row —
    /// a one-off task 60s out that calls `phantombot notify` — returning its
    /// id and the instant it fires. Named columns and bound parameters, so a
    /// new task column cannot silently shift a value.
    pub fn selftest(&self, persona: &str, now: Ms) -> Result<(i64, Ms), rusqlite::Error> {
        let fires_at = now + 60_000;
        let next_review_at = now + 7 * 24 * 60 * 60 * 1000;
        self.db.execute(
            "INSERT INTO tasks (
               persona, description, schedule, prompt,
               created_at, next_run_at, next_review_at, active,
               one_off, expires_at, max_runs, silent, created_by, command, command_secrets
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            rusqlite::params![
                persona,
                "selftest",
                "",
                SELFTEST_PROMPT,
                crate::js::iso(now as f64),
                crate::js::iso(fires_at as f64),
                crate::js::iso(next_review_at as f64),
                1i64,
                1i64,
                None::<String>,
                None::<i64>,
                0i64,
                SELFTEST_CREATED_BY,
                None::<String>,
                "[]",
            ],
        )?;
        Ok((self.db.last_insert_rowid(), fires_at))
    }
}

/// `claimIsStale`: a foreign-host claim is stale only past its TTL; a local
/// one is stale past the TTL even when its pid still probes alive (a hung
/// runner), or when the pid is gone (`alive` is Node's `process.kill(pid,0)`
/// — true for alive or EPERM).
#[allow(dead_code)]
pub fn claim_is_stale(
    claim: &Claim,
    now_ms: Option<Ms>,
    local_host: &str,
    alive: impl Fn(i32) -> bool,
) -> bool {
    let ttl = Store::CLAIM_STALE_TTL_MS
        .max(2 * claim.budget_ms.unwrap_or(Store::DEFAULT_CLAIM_BUDGET_MS));
    let expired = now_ms.is_some_and(|now| now - claim.claimed_at > ttl);
    if claim.host != local_host {
        return expired;
    }
    if expired {
        return true;
    }
    !alive(claim.pid)
}

/// The claim JSON cell exactly as `JSON.stringify` writes it: keys in that
/// order, `budget_ms` only when known.
#[allow(dead_code)]
fn claim_json(claimed_at: Ms, host: &str, pid: i32, budget_ms: Option<Ms>) -> String {
    let host = serde_json::to_string(host).unwrap_or_else(|_| "\"\"".into());
    let mut s = format!("{{\"claimed_at\":{claimed_at},\"host\":{host},\"pid\":{pid}");
    if let Some(b) = budget_ms {
        s.push_str(&format!(",\"budget_ms\":{b}"));
    }
    s.push('}');
    s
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
                pid: 42,
                budget_ms: Some(5),
            }))
        );
        // A nonsense budget reads as no budget, never an invalid claim.
        assert_eq!(
            c(r#"{"claimed_at":1797782700000,"host":"h","pid":42,"budget_ms":"x"}"#),
            Some(Some(Claim {
                claimed_at: 1_797_782_700_000,
                host: "h".into(),
                pid: 42,
                budget_ms: None,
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

    // ── R4 tick write side ──

    const T0: i64 = 1_797_782_700_000; // 2026-12-20T16:05:00.000Z

    fn db() -> Store {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::memory::store::SCHEMA_V1).unwrap();
        Store {
            db: c,
            path: std::path::PathBuf::from(":memory:"),
        }
    }

    /// One active recurring task, due at `next_run` (an ISO instant).
    fn add_task(s: &Store, next_run: &str) -> i64 {
        s.db.execute(
            "INSERT INTO tasks (persona, description, schedule, prompt, created_at, next_run_at, next_review_at) VALUES ('omar', 'd', '*/10 * * * *', 'p', '2026-12-01T00:00:00.000Z', ?, '2026-12-01T00:00:00.000Z')",
            [next_run],
        )
        .unwrap();
        s.db.last_insert_rowid()
    }

    #[test]
    fn claim_cell_is_written_like_json_stringify() {
        assert_eq!(
            claim_json(T0, "me", 42, None),
            r#"{"claimed_at":1797782700000,"host":"me","pid":42}"#
        );
        assert_eq!(
            claim_json(T0, "a\"b", 7, Some(900)),
            r#"{"claimed_at":1797782700000,"host":"a\"b","pid":7,"budget_ms":900}"#
        );
    }

    #[test]
    fn claim_is_stale_reads_like_typescript() {
        let c = |host: &str, at: i64, budget: Option<i64>| Claim {
            claimed_at: at,
            host: host.into(),
            pid: 42,
            budget_ms: budget,
        };
        assert_eq!(Store::CLAIM_STALE_TTL_MS, 3_600_000); // 2 × 30 min
        let now = Some(T0 + 10_000);
        // Local: alive within TTL is live; dead is stale.
        assert!(!claim_is_stale(&c("me", T0, None), now, "me", |_| true));
        assert!(claim_is_stale(&c("me", T0, None), now, "me", |_| false));
        // Foreign: only the TTL decides; the pid is never probed.
        assert!(!claim_is_stale(&c("other", T0, None), now, "me", |_| false));
        assert!(claim_is_stale(
            &c("other", T0 - 4_000_000_000, None),
            now,
            "me",
            |_| true
        ));
        // Past the TTL a still-alive pid is a hung runner: stale.
        let ttl = Store::CLAIM_STALE_TTL_MS;
        assert!(!claim_is_stale(
            &c("me", T0 - ttl, None),
            Some(T0),
            "me",
            |_| true
        ));
        assert!(claim_is_stale(
            &c("me", T0 - ttl - 1, None),
            Some(T0),
            "me",
            |_| true
        ));
        // A larger recorded budget raises the TTL (2× the budget).
        assert!(!claim_is_stale(
            &c("me", T0 - ttl - 1, Some(2 * ttl)),
            Some(T0),
            "me",
            |_| true
        ));
        // No nowMs: never expired by time.
        assert!(!claim_is_stale(&c("other", 0, None), None, "me", |_| false));
    }

    #[test]
    fn claim_for_run_refuses_live_claims_and_steals_stale_ones() {
        let s = db();
        let me = crate::tasks::format::hostname().unwrap();
        let pid = std::process::id() as i32;
        let id = add_task(&s, "2026-12-20T16:00:00.000Z");

        let first = s.claim_for_run(id, T0, &me, pid, T0).unwrap().unwrap();
        assert_eq!(first.claim.unwrap().pid, pid);
        let raw: String =
            s.db.query_row("SELECT claim FROM tasks WHERE id = ?", [id], |r| r.get(0))
                .unwrap();
        assert_eq!(
            raw,
            format!(r#"{{"claimed_at":{T0},"host":"{me}","pid":{pid}}}"#)
        );
        // A LIVE claim holds the row against a second tick.
        assert!(s.claim_for_run(id, T0, &me, pid, T0).unwrap().is_none());
        // A STALE claim (past its TTL) is transparently stolen.
        s.db.execute(
            "UPDATE tasks SET claim = ? WHERE id = ?",
            rusqlite::params![claim_json(T0 - 4_000_000_000, &me, pid, None), id],
        )
        .unwrap();
        let stolen = s.claim_for_run(id, T0, &me, 99, T0).unwrap().unwrap();
        assert_eq!(stolen.claim.unwrap().pid, 99);

        // Not yet due, and inactive, both refuse.
        let future = add_task(&s, "2026-12-21T00:00:00.000Z");
        assert!(s.claim_for_run(future, T0, &me, pid, T0).unwrap().is_none());
        s.db.execute("UPDATE tasks SET active = 0 WHERE id = ?", [future])
            .unwrap();
        assert!(s.claim_for_run(future, T0, &me, pid, T0).unwrap().is_none());
    }

    #[test]
    fn adopt_repoints_and_never_resurrects_a_released_claim() {
        let s = db();
        let me = crate::tasks::format::hostname().unwrap();
        let pid = std::process::id() as i32;
        let id = add_task(&s, "2026-12-20T16:00:00.000Z");
        s.claim_for_run(id, T0, &me, pid, T0).unwrap().unwrap();

        s.adopt_claim_pid(id, 43, Some(1234)).unwrap();
        let c = s.get(id).unwrap().unwrap().claim.unwrap();
        assert_eq!(
            (c.pid, c.claimed_at, c.host.as_str()),
            (43, T0, me.as_str())
        );
        assert_eq!(c.budget_ms, Some(1234));
        // A handoff that names no budget preserves the recorded one.
        s.adopt_claim_pid(id, 44, None).unwrap();
        let c = s.get(id).unwrap().unwrap().claim.unwrap();
        assert_eq!((c.pid, c.budget_ms), (44, Some(1234)));
        // Zero/negative budget is "no budget", never recorded.
        s.adopt_claim_pid(id, 45, Some(0)).unwrap();
        assert_eq!(
            s.get(id).unwrap().unwrap().claim.unwrap().budget_ms,
            Some(1234)
        );

        s.release_claim(id).unwrap();
        assert!(s.get(id).unwrap().unwrap().claim.is_none());
        s.adopt_claim_pid(id, 46, Some(5)).unwrap();
        assert!(s.get(id).unwrap().unwrap().claim.is_none());
    }

    #[test]
    fn record_run_advances_or_deactivates_atomically() {
        let s = db();
        let id = add_task(&s, "2026-12-20T16:00:00.000Z");
        s.record_run(id, T0, |_, now| Some(now + 600_000)).unwrap();
        let t = s.get(id).unwrap().unwrap();
        assert_eq!(
            (t.run_count, t.last_run_at, t.next_run_at, t.active),
            (1, Some(T0), T0 + 600_000, true)
        );

        // An unparseable schedule fails the call and writes nothing.
        let bad = add_task(&s, "2026-12-20T16:00:00.000Z");
        assert!(s.record_run(bad, T0, |_, _| None).is_none());
        let t = s.get(bad).unwrap().unwrap();
        assert_eq!((t.run_count, t.last_run_at), (0, None));

        // One-off: deactivates after the run.
        let one = add_task(&s, "2026-12-20T16:00:00.000Z");
        s.db.execute("UPDATE tasks SET one_off = 1 WHERE id = ?", [one])
            .unwrap();
        s.record_run(one, T0, |_, now| Some(now + 1)).unwrap();
        let t = s.get(one).unwrap().unwrap();
        assert_eq!((t.run_count, t.active), (1, false));

        // max_runs 1 reached: deactivates instead of scheduling again.
        let capped = add_task(&s, "2026-12-20T16:00:00.000Z");
        s.db.execute("UPDATE tasks SET max_runs = 1 WHERE id = ?", [capped])
            .unwrap();
        s.record_run(capped, T0, |_, now| Some(now + 1)).unwrap();
        assert!(!s.get(capped).unwrap().unwrap().active);
    }

    #[test]
    fn deactivate_with_reason_records_one_error_run() {
        let s = db();
        let id = add_task(&s, "2026-12-20T16:00:00.000Z");
        assert!(s
            .deactivate_with_reason(id, "orphaned: persona dir missing — task deactivated", T0)
            .unwrap());
        assert!(!s.deactivate_with_reason(id, "again", T0).unwrap());
        let t = s.get(id).unwrap().unwrap();
        assert_eq!((t.active, t.run_count), (false, 0));
        let runs = s.runs(id).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(
            (
                runs[0].fired_at,
                runs[0].status.as_str(),
                runs[0].exit_code,
                runs[0].delivered
            ),
            (T0, "error", 1, false)
        );
        assert!(runs[0].output_excerpt.starts_with("orphaned"));
    }

    #[test]
    fn log_run_redacts_and_cuts_to_500_utf16_units() {
        let s = db();
        let id = add_task(&s, "2026-12-20T16:00:00.000Z");
        let long = format!("ghp_abcdefghijklmnop1234 {}", "x".repeat(600));
        s.log_run(id, T0, "ok", 0, &long, true).unwrap();
        let runs = s.runs(id).unwrap();
        assert_eq!(runs[0].output_excerpt.len(), 500);
        assert!(runs[0].output_excerpt.starts_with("ghp_[REDACTED]"));
        assert!(runs[0].delivered);
        // UTF-16 units, not bytes or chars: 2 units for each astral char.
        let emoji = "😀".repeat(400);
        s.log_run(id, T0 + 1, "ok", 0, &emoji, false).unwrap();
        let runs = s.runs(id).unwrap();
        assert_eq!(runs[0].output_excerpt.encode_utf16().count(), 500);
    }

    #[test]
    fn expire_then_due_orders_by_next_run() {
        let s = db();
        let a = add_task(&s, "2026-12-20T15:00:00.000Z");
        let b = add_task(&s, "2026-12-20T16:00:00.000Z");
        let _c = add_task(&s, "2026-12-20T17:00:00.000Z");
        s.db.execute(
            "UPDATE tasks SET expires_at = ? WHERE id = ?",
            ["2026-12-20T16:00:00.000Z", a.to_string().as_str()],
        )
        .unwrap();
        assert_eq!(s.expire_stale_tasks(T0).unwrap(), 1);
        let due: Vec<i64> = s.due(T0).unwrap().into_iter().map(|t| t.id).collect();
        assert_eq!(due, vec![b]);
        assert!(s.claimed().unwrap().is_empty());
        let me = crate::tasks::format::hostname().unwrap();
        let pid = std::process::id() as i32;
        s.claim_for_run(b, T0, &me, pid, T0).unwrap().unwrap();
        assert_eq!(s.claimed().unwrap().len(), 1);
    }

    #[test]
    fn active_for_delivery_and_all_active() {
        let s = db();
        let a = add_task(&s, "2026-12-20T16:00:00.000Z");
        let _b = add_task(&s, "2026-12-20T16:00:00.000Z");
        s.db.execute(
            "UPDATE tasks SET deliver_to = 'group:g1', active = 0 WHERE id = ?",
            [a],
        )
        .unwrap();
        // Active only: the deactivated group-bound row is not returned.
        assert!(s
            .active_for_delivery("omar", "group:g1")
            .unwrap()
            .is_empty());
        assert_eq!(s.all_active().unwrap().len(), 1);
    }

    #[test]
    fn record_review_keep_doubles_and_stop_deactivates() {
        let s = db();
        const DAY: i64 = 24 * 60 * 60 * 1000;
        let id = add_task(&s, "2026-12-20T16:00:00.000Z");
        // created_at == next_review_at: the interval floor is 1 day -> 2 days.
        s.record_review(id, false, T0).unwrap();
        let t = s.get(id).unwrap().unwrap();
        assert_eq!(
            (t.next_review_at, t.review_count, t.active),
            (T0 + 2 * DAY, 1, true)
        );
        // A huge interval is capped at 365 days.
        s.db.execute(
            "UPDATE tasks SET next_review_at = ? WHERE id = ?",
            [
                crate::js::iso((1_797_782_700_000i64 + 400 * DAY) as f64).as_str(),
                id.to_string().as_str(),
            ],
        )
        .unwrap();
        s.record_review(id, false, T0).unwrap();
        let t = s.get(id).unwrap().unwrap();
        assert_eq!(t.next_review_at, T0 + 365 * DAY);
        assert_eq!(t.review_count, 2);

        let stop = add_task(&s, "2026-12-20T16:00:00.000Z");
        s.record_review(stop, true, T0).unwrap();
        let t = s.get(stop).unwrap().unwrap();
        assert_eq!((t.active, t.review_count), (false, 1));
    }

    #[test]
    fn selftest_writes_the_runtimes_own_one_off_row() {
        let s = db();
        let (id, fires_at) = s.selftest("robbie", T0).unwrap();
        assert_eq!(fires_at, T0 + 60_000);
        let t = s.get(id).unwrap().unwrap();
        assert_eq!(t.persona, "robbie");
        assert_eq!(t.description, "selftest");
        assert_eq!(t.schedule, "");
        assert_eq!(t.prompt, SELFTEST_PROMPT);
        assert_eq!(t.created_by, SELFTEST_CREATED_BY);
        assert_eq!((t.active, t.one_off), (true, true));
        assert_eq!(t.created_at, T0);
        assert_eq!(t.next_run_at, fires_at);
        assert_eq!(t.next_review_at, T0 + 7 * 24 * 60 * 60 * 1000);
        assert_eq!((t.expires_at, t.max_runs), (None, None));
        assert_eq!(t.command, None);
        assert!(t.command_env_names.is_empty());
        assert_eq!(t.run_count, 0);
    }
}
