//! Every log stream this host keeps, unified for the TUI's log pane
//! (`src/tui/logSources.ts`, #478).
//!
//! The pane used to show ONE source: a 100-line, process-local ring fed by the
//! TUI's own logger and, once a chat was open, the harness's stderr. Opening the
//! TUI over SSH purely to look at logs therefore showed `0/0` by construction —
//! the daemon that answers Telegram is a DIFFERENT process, and its lines go to
//! journald (or the launchd/Task Scheduler files), never to this buffer.
//!
//! So this module inverts the design: the pane no longer displays what happened
//! to be captured, it READS the real sinks on demand.
//!
//!   session      the in-process ring (TUI + harness stderr) — still live, still
//!                the only source that updates without a refresh
//!   service      the daemon: journalctl on Linux, the out/err files on
//!                macOS/Windows
//!   audit        the per-persona tool-call audit trail, `<persona>/audit/<day>.log`
//!   state        the append-only persona-switch audit, `state-audit.log`
//!   tasks        `task_runs` rows — every scheduled fire, with its status
//!
//! Two rules hold for all of them:
//!
//!   1. EVERY source reports its `location` — the concrete path, the journald
//!      unit, or the table — and a copy-pasteable `command` for the full,
//!      unfiltered stream. "Where do I find the audit logs?" is answerable from
//!      the screen, which is the question that motivated the issue.
//!   2. A source that cannot be read is `available: false` WITH a reason, and is
//!      still listed. Hiding it would make a missing log indistinguishable from
//!      a quiet one, which is exactly the failure mode #478 was filed for.
//!
//! Reads are bounded (`limit`) and never return an error: a log viewer that
//! crashes the terminal because journalctl is absent in a container is worse
//! than one that says so in a row.
//!
//! The TS `read(limit, signal)` aborts a child that is still running when the
//! pane is gone. Here `read_with_cancel` carries the same cancellation as a
//! [`CancelToken`]: the service read runs the same argv with `follow: false`
//! through [`CommandRunner::run`], and a child still running when the token
//! fires is killed and reaped rather than left behind as a tailer.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::js;
use crate::services::lifecycle::Platform;
use crate::services::platform::{logs_location, logs_spec, LogsSpecOpts};
use crate::tui::log_buffer::{parse_log_line, LogBuffer, LogLine};

/// How many lines each source is asked for by default.
pub const DEFAULT_SOURCE_LIMIT: usize = 2000;

/// How much of a log FILE is read before parsing. `limit` bounds the rows we
/// RETURN; without a byte bound we would still slurp and JSON-parse an entire
/// busy audit file (retention deletes old files, it does not cap today's) for
/// every persona, on every reload. 1 MiB of JSON lines is far more than any
/// `limit` can render.
pub const MAX_TAIL_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LogSourceId {
    Session,
    Service,
    Audit,
    State,
    Tasks,
}

impl LogSourceId {
    pub fn as_str(self) -> &'static str {
        match self {
            LogSourceId::Session => "session",
            LogSourceId::Service => "service",
            LogSourceId::Audit => "audit",
            LogSourceId::State => "state",
            LogSourceId::Tasks => "tasks",
        }
    }
}

/// Order is the cycle order in the UI: live first, then broadest to narrowest.
pub const LOG_SOURCE_IDS: [LogSourceId; 5] = [
    LogSourceId::Session,
    LogSourceId::Service,
    LogSourceId::Audit,
    LogSourceId::State,
    LogSourceId::Tasks,
];

/// The output of one child-process run: stdout and stderr, verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub stdout: String,
    pub stderr: String,
}

/// Cancellation flag for a source read: the caller (the TUI, when the pane is
/// switched, reloaded or closed) sets it and a service read that is still
/// waiting on its child kills the child instead of leaving a tailer behind.
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    cancelled: Arc<std::sync::atomic::AtomicBool>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// The child process the `service` source shells out to (journalctl / tail /
/// PowerShell). Injected so the read path is testable off a real host.
pub trait CommandRunner: std::fmt::Debug + Send + Sync {
    /// Runs `cmd args` to completion, or kills and reaps the child if `cancel`
    /// is set while it is still running (returns `Err("cancelled")`).
    fn run(
        &self,
        cmd: &str,
        args: &[String],
        cancel: &CancelToken,
    ) -> Result<CommandOutput, String>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ProcessRunner;

impl CommandRunner for ProcessRunner {
    fn run(
        &self,
        cmd: &str,
        args: &[String],
        cancel: &CancelToken,
    ) -> Result<CommandOutput, String> {
        use std::io::Read;
        use std::process::{Command, Stdio};
        let mut child = Command::new(cmd)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("{e}"))?;
        // Drain both pipes on their own threads so a talkative child can never
        // block on a full pipe while we wait for it to exit.
        let mut out_pipe = child.stdout.take();
        let mut err_pipe = child.stderr.take();
        let out_reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(p) = out_pipe.as_mut() {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        });
        let err_reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(p) = err_pipe.as_mut() {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        });
        let cancelled = loop {
            if cancel.is_cancelled() {
                let _ = child.kill();
                let _ = child.wait();
                break true;
            }
            match child.try_wait() {
                Ok(Some(_)) => break false,
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("{e}"));
                }
            }
        };
        let stdout = out_reader.join().unwrap_or_default();
        let stderr = err_reader.join().unwrap_or_default();
        if cancelled {
            return Err("cancelled".to_string());
        }
        Ok(CommandOutput {
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        })
    }
}

/// `process.platform` as JavaScript names it, for the "no backend" row.
fn platform_name(platform: Platform) -> String {
    match platform {
        Platform::Linux => "linux".to_string(),
        Platform::Darwin => "darwin".to_string(),
        Platform::Windows => "win32".to_string(),
        // JS reports the real platform name (e.g. "freebsd") where the engine
        // has only "unsupported".
        Platform::Unsupported => std::env::consts::OS.to_string(),
    }
}

pub struct LogSource {
    pub id: LogSourceId,
    pub label: String,
    /// Where the bytes live: a path, a journald unit, or a table. Always shown.
    pub location: String,
    /// Copy-pasteable command for the full stream, or "" when there is none.
    pub command: String,
    /// False means "nothing to read here", and `note` says why.
    pub available: bool,
    pub note: Option<String>,
    kind: SourceKind,
}

impl std::fmt::Debug for LogSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogSource")
            .field("id", &self.id)
            .field("label", &self.label)
            .field("location", &self.location)
            .field("command", &self.command)
            .field("available", &self.available)
            .field("note", &self.note)
            .finish()
    }
}

#[derive(Debug)]
enum SourceKind {
    Session {
        /// The ring as it stood when the sources were built: the Rust TUI
        /// redraws from its own state each tick, so a snapshot is the ring
        /// `read` would have consulted (the TS closure reads the live buffer).
        lines: Vec<LogLine>,
    },
    Service {
        platform: Platform,
        location_command: String,
        runner: Arc<dyn CommandRunner>,
        now_ms: i64,
    },
    Audit {
        /// `(persona, <persona-dir>/audit)` per persona.
        dirs: Vec<(String, PathBuf)>,
        now_ms: i64,
    },
    State {
        path: PathBuf,
        now_ms: i64,
    },
    Tasks {
        /// `(persona, memory db path)`; personas without a DB are dropped.
        dbs: Vec<(String, String)>,
        now_ms: i64,
    },
    Empty,
}

/// The last `limit` entries of `items`, oldest first (JS `slice(-limit)`).
fn tail_vec<T>(mut items: Vec<T>, limit: usize) -> Vec<T> {
    if items.len() > limit {
        let drop = items.len() - limit;
        items.drain(0..drop);
    }
    items
}

/// The last [`MAX_TAIL_BYTES`] of a file, as whole lines. The first line of a
/// truncated read is dropped: it is a fragment starting mid-record, and a
/// half-parsed JSON object is worse than a missing one.
pub fn read_tail(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    if size <= max_bytes {
        // Decode lossily like the truncated branch: one bad byte must not
        // reject every other valid record in the file (TS `Bun.file().text()`
        // replaces malformed UTF-8 too).
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        return Ok(String::from_utf8_lossy(&bytes).into_owned());
    }
    file.seek(SeekFrom::Start(size - max_bytes))?;
    let mut buf = vec![0u8; max_bytes as usize];
    let mut read = 0usize;
    while read < buf.len() {
        let n = file.read(&mut buf[read..])?;
        if n == 0 {
            break;
        }
        read += n;
    }
    buf.truncate(read);
    let text = String::from_utf8_lossy(&buf).into_owned();
    match text.find('\n') {
        Some(nl) => Ok(text[nl + 1..].to_string()),
        None => Ok(String::new()),
    }
}

#[allow(clippy::too_many_arguments)]
fn line(
    at: i64,
    level: &str,
    msg: impl Into<String>,
    r#type: &str,
    persona: Option<&str>,
    raw: Option<String>,
) -> LogLine {
    let msg = msg.into();
    LogLine {
        at,
        level: level.to_string(),
        raw: raw.unwrap_or_else(|| msg.clone()),
        msg,
        r#type: Some(r#type.to_string()),
        persona: persona.map(str::to_string),
    }
}

/// A single row explaining why a source is empty, so the pane is never blank.
fn unavailable(reason: &str, r#type: &str, now_ms: i64) -> Vec<LogLine> {
    vec![line(now_ms, "warn", reason, r#type, None, None)]
}

/// UTC day stamps, newest first, matching auditLog.ts's file naming.
fn recent_days(now_ms: f64, count: usize) -> Vec<String> {
    (0..count)
        .map(|i| {
            let iso = js::iso(now_ms - (i as f64) * 86_400_000.0);
            iso.get(..10).unwrap_or("").to_string()
        })
        .collect()
}

/// The `service` source's location: the journald label, or the two file paths.
fn service_location(platform: Platform) -> String {
    let loc = logs_location(Some(platform));
    if loc.journal {
        loc.label
    } else {
        loc.paths.join("  ·  ")
    }
}

fn service_source(platform: Platform, runner: Arc<dyn CommandRunner>, now_ms: i64) -> LogSource {
    let loc = logs_location(Some(platform));
    let location_command = loc.command.clone();
    LogSource {
        id: LogSourceId::Service,
        label: "service (daemon)".to_string(),
        location: service_location(platform),
        command: loc.command,
        available: true,
        note: None,
        kind: SourceKind::Service {
            platform,
            location_command,
            runner,
            now_ms,
        },
    }
}

fn read_service(
    platform: Platform,
    location_command: &str,
    runner: &dyn CommandRunner,
    cancel: &CancelToken,
    now_ms: i64,
    limit: usize,
) -> Vec<LogLine> {
    let Some(spec) = logs_spec(
        Some(platform),
        LogsSpecOpts {
            follow: Some(false),
            lines: Some(limit),
        },
    ) else {
        return unavailable(
            &format!(
                "no log backend on {} — see: {}",
                platform_name(platform),
                location_command
            ),
            "service",
            now_ms,
        );
    };
    match runner.run(&spec.cmd, &spec.args, cancel) {
        Ok(out) => {
            let parsed: Vec<LogLine> = out
                .stdout
                .split('\n')
                .filter(|l| !js::trim(l).is_empty())
                .map(parse_log_line)
                .collect();
            if !parsed.is_empty() {
                return tail_vec(parsed, limit);
            }
            // Nothing on stdout: say WHY. A tailer that failed (bad unit,
            // missing file, PowerShell error record) explains itself on
            // stderr, and an empty pane must never be indistinguishable from a
            // quiet daemon.
            let trimmed = js::trim(&out.stderr);
            let err_lines: Vec<&str> = trimmed.split('\n').filter(|l| !l.is_empty()).collect();
            let from = err_lines.len().saturating_sub(3);
            let why = err_lines[from..].join(" | ");
            if why.is_empty() {
                unavailable(
                    &format!("no lines yet — see: {location_command}"),
                    "service",
                    now_ms,
                )
            } else {
                unavailable(
                    &format!("{}: {} — see: {}", spec.cmd, why, location_command),
                    "service",
                    now_ms,
                )
            }
        }
        Err(err) => unavailable(
            &format!(
                "could not run '{}': {} — see: {}",
                spec.cmd, err, location_command
            ),
            "service",
            now_ms,
        ),
    }
}

/// The tool-call audit trail, per persona. This is the one Ronald could not
/// find: `<persona-dir>/audit/<YYYY-MM-DD>.log`, JSON lines written by
/// `lib/auditLog.ts`. We read the whole audit directory rather than only
/// today's file so a pane opened at 00:05 is not empty.
fn audit_source(personas: &[LogSourcePersona], now_ms: i64) -> LogSource {
    let dirs: Vec<(String, PathBuf)> = personas
        .iter()
        .map(|p| (p.name.clone(), p.dir.join("audit")))
        .collect();
    let today = recent_days(now_ms as f64, 1).pop().unwrap_or_default();
    let location = if dirs.is_empty() {
        "(no personas)".to_string()
    } else {
        dirs.iter()
            .map(|(_, dir)| format!("{}/{}.log", dir.display(), today))
            .collect::<Vec<_>>()
            .join("  ·  ")
    };
    let command = match dirs.first() {
        Some((_, dir)) => format!("tail -f {}/*.log", dir.display()),
        None => String::new(),
    };
    LogSource {
        id: LogSourceId::Audit,
        label: "audit (tool calls)".to_string(),
        location,
        command,
        available: !dirs.is_empty(),
        note: dirs
            .is_empty()
            .then(|| "no personas on this host".to_string()),
        kind: SourceKind::Audit { dirs, now_ms },
    }
}

/// `v ?? fallback` for a JSON record field.
fn coalesce_str(v: Option<&Value>, fallback: &str) -> String {
    match v {
        None | Some(Value::Null) => fallback.to_string(),
        Some(v) => js::to_string(Some(v)),
    }
}

fn read_audit(dirs: &[(String, PathBuf)], now_ms: i64, limit: usize) -> Vec<LogLine> {
    let mut out: Vec<LogLine> = Vec::new();
    for (persona, dir) in dirs {
        // no audit yet for this persona: not an error
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut names: Vec<String> = entries
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.ends_with(".log"))
            .collect();
        names.sort();
        let from = names.len().saturating_sub(3);
        for name in &names[from..] {
            let Ok(body) = read_tail(&dir.join(name), MAX_TAIL_BYTES) else {
                continue;
            };
            for raw in body.split('\n') {
                if js::trim(raw).is_empty() {
                    continue;
                }
                let parsed = serde_json::from_str::<Value>(raw);
                let rec = match parsed {
                    Ok(v) => v,
                    _ => {
                        out.push(line(
                            now_ms,
                            "raw",
                            raw,
                            "audit",
                            Some(persona),
                            Some(raw.to_string()),
                        ));
                        continue;
                    }
                };
                let at = match rec.get("ts") {
                    Some(v) if js::truthy(Some(v)) => {
                        js::parse_iso(&js::to_string(Some(v))).unwrap_or(0.0) as i64
                    }
                    _ => now_ms,
                };
                let where_ = match rec.get("locations").and_then(Value::as_array) {
                    Some(items) if !items.is_empty() => format!(
                        " [{}]",
                        items
                            .iter()
                            .map(|i| js::to_string(Some(i)))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    _ => String::new(),
                };
                let kind = coalesce_str(rec.get("kind"), "tool");
                let note = coalesce_str(rec.get("note"), "");
                out.push(line(
                    at,
                    "info",
                    format!("{kind}: {note}{where_}"),
                    "audit",
                    Some(persona),
                    Some(raw.to_string()),
                ));
            }
        }
    }
    out.sort_by_key(|l| l.at);
    if out.is_empty() {
        return unavailable(
            "no tool calls recorded yet (PHANTOMBOT_AUDIT_TOOL_CALLS may be off)",
            "audit",
            now_ms,
        );
    }
    tail_vec(out, limit)
}

/// The append-only persona-switch audit written by `saveState`.
fn state_source(path: PathBuf, now_ms: i64) -> LogSource {
    LogSource {
        id: LogSourceId::State,
        label: "state (persona switches)".to_string(),
        location: path.display().to_string(),
        command: format!("tail -f {}", path.display()),
        available: true,
        note: None,
        kind: SourceKind::State { path, now_ms },
    }
}

fn read_state(path: &Path, now_ms: i64, limit: usize) -> Vec<LogLine> {
    let body = match read_tail(path, MAX_TAIL_BYTES) {
        Ok(body) => body,
        Err(_) => {
            return unavailable(
                &format!("nothing recorded yet at {}", path.display()),
                "state",
                now_ms,
            )
        }
    };
    let out: Vec<LogLine> = body
        .split('\n')
        .filter(|l| !js::trim(l).is_empty())
        .map(|raw| {
            let mut parsed = parse_log_line(raw);
            parsed.r#type = Some("state".to_string());
            parsed
        })
        .collect();
    if out.is_empty() {
        unavailable(&format!("empty: {}", path.display()), "state", now_ms)
    } else {
        tail_vec(out, limit)
    }
}

/// One `task_runs` row as a readable line. Columns are the PRODUCTION schema
/// (`src/lib/tasks.ts` -> `TaskStore.logRun`): status, exit_code and
/// output_excerpt. There is no `detail` column; querying one throws
/// `no such column`, which an over-broad catch turns into a permanently empty
/// pane, so the shape of this row is covered by a test built on the real store.
fn task_run_text(
    status: &Value,
    exit_code: &Value,
    output_excerpt: &Value,
    task_id: &Value,
) -> String {
    let code = match exit_code {
        // `typeof r.exit_code === "number" && r.exit_code !== 0`
        Value::Number(n) => n
            .as_f64()
            .filter(|f| *f != 0.0)
            .map(|_| format!(" exit {}", js::to_string(Some(exit_code))))
            .unwrap_or_default(),
        _ => String::new(),
    };
    let excerpt = match output_excerpt {
        Value::Null => String::new(),
        other => {
            let text = js::to_string(Some(other));
            let trimmed = js::trim(&text);
            if trimmed.is_empty() {
                String::new()
            } else {
                format!(": {trimmed}")
            }
        }
    };
    format!(
        "task {} {}{}{}",
        coalesce_str(Some(task_id), "?"),
        coalesce_str(Some(status), "?"),
        code,
        excerpt
    )
}

fn sql_to_json(v: SqlValue) -> Value {
    match v {
        SqlValue::Null => Value::Null,
        SqlValue::Integer(i) => Value::from(i),
        SqlValue::Real(f) => serde_json::Number::from_f64(f)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        SqlValue::Text(s) => Value::String(s),
        SqlValue::Blob(b) => Value::String(String::from_utf8_lossy(&b).into_owned()),
    }
}

/// Scheduled-task fires. Not a log FILE at all — `task_runs` in each persona's
/// memory DB — which is exactly why it belongs here: it is a stream an operator
/// would otherwise have to know SQL to see.
fn task_source(personas: &[LogSourcePersona], now_ms: i64) -> LogSource {
    let dbs: Vec<(String, String)> = personas
        .iter()
        .filter_map(|p| {
            p.memory_db_path
                .as_ref()
                .filter(|path| !path.is_empty())
                .map(|path| (p.name.clone(), path.clone()))
        })
        .collect();
    let location = if dbs.is_empty() {
        "(no persona databases)".to_string()
    } else {
        dbs.iter()
            .map(|(_, path)| format!("{path} · table task_runs"))
            .collect::<Vec<_>>()
            .join("  ·  ")
    };
    let command = if dbs.is_empty() {
        String::new()
    } else {
        "phantombot task list".to_string()
    };
    LogSource {
        id: LogSourceId::Tasks,
        label: "tasks (scheduled fires)".to_string(),
        location,
        command,
        available: !dbs.is_empty(),
        note: dbs
            .is_empty()
            .then(|| "no persona databases on this host".to_string()),
        kind: SourceKind::Tasks { dbs, now_ms },
    }
}

fn read_tasks(dbs: &[(String, String)], now_ms: i64, limit: usize) -> Vec<LogLine> {
    let mut out: Vec<LogLine> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    for (persona, path) in dbs {
        let result: Result<Vec<[SqlValue; 5]>, rusqlite::Error> = (|| {
            let conn = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            let mut stmt = conn.prepare(
                "SELECT fired_at, status, exit_code, output_excerpt, task_id FROM task_runs ORDER BY fired_at DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map([limit as i64], |r| {
                Ok([
                    r.get::<_, SqlValue>(0)?,
                    r.get::<_, SqlValue>(1)?,
                    r.get::<_, SqlValue>(2)?,
                    r.get::<_, SqlValue>(3)?,
                    r.get::<_, SqlValue>(4)?,
                ])
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })();
        match result {
            Ok(rows) => {
                for r in rows {
                    let fired_at = sql_to_json(r[0].clone());
                    let status = sql_to_json(r[1].clone());
                    let exit_code = sql_to_json(r[2].clone());
                    let excerpt = sql_to_json(r[3].clone());
                    let task_id = sql_to_json(r[4].clone());
                    let at = if js::truthy(Some(&fired_at)) {
                        js::parse_iso(&js::to_string(Some(&fired_at))).unwrap_or(0.0) as i64
                    } else {
                        now_ms
                    };
                    let level = if matches!(&status, Value::String(s) if s == "error") {
                        "error"
                    } else {
                        "info"
                    };
                    out.push(line(
                        at,
                        level,
                        task_run_text(&status, &exit_code, &excerpt, &task_id),
                        "tasks",
                        Some(persona),
                        None,
                    ));
                }
            }
            // A missing or older table is unavailable data, never a broken
            // pane -- but it is never SILENT either: a swallowed schema error
            // and a genuinely quiet scheduler must not render identically.
            Err(e) => failures.push(format!("{persona}: {e}")),
        }
    }
    out.sort_by_key(|l| l.at);
    if !out.is_empty() {
        return tail_vec(out, limit);
    }
    if failures.is_empty() {
        unavailable("no task fires recorded", "tasks", now_ms)
    } else {
        unavailable(
            &format!("could not read task_runs ({})", failures.join("; ")),
            "tasks",
            now_ms,
        )
    }
}

/// The live in-process ring: the TUI's own logger plus harness stderr.
fn session_source(buffer: &LogBuffer) -> LogSource {
    LogSource {
        id: LogSourceId::Session,
        label: "session (this TUI)".to_string(),
        location: "in-memory ring (this TUI process; not persisted)".to_string(),
        command: String::new(),
        available: true,
        note: None,
        kind: SourceKind::Session {
            lines: buffer.all().to_vec(),
        },
    }
}

impl LogSource {
    /// Newest last, at most `limit` lines. Never fails: a source that cannot be
    /// read explains itself in a single `warn` row.
    pub fn read(&self, limit: usize) -> Vec<LogLine> {
        self.read_with_cancel(limit, &CancelToken::new())
    }

    /// Newest last, at most `limit` lines. Never fails: a source that cannot be
    /// read explains itself in a single `warn` row. A service read whose child
    /// is still running when `cancel` is set kills and reaps that child.
    pub fn read_with_cancel(&self, limit: usize, cancel: &CancelToken) -> Vec<LogLine> {
        match &self.kind {
            SourceKind::Session { lines } => {
                let picked = tail_vec(lines.clone(), limit);
                if picked.is_empty() {
                    unavailable(
                        "this TUI process has logged nothing yet — the daemon's own log is the 'service' source",
                        "session",
                        js::now_ms() as i64,
                    )
                } else {
                    picked
                }
            }
            SourceKind::Service {
                platform,
                location_command,
                runner,
                now_ms,
            } => read_service(
                *platform,
                location_command,
                runner.as_ref(),
                cancel,
                *now_ms,
                limit,
            ),
            SourceKind::Audit { dirs, now_ms } => read_audit(dirs, *now_ms, limit),
            SourceKind::State { path, now_ms } => read_state(path, *now_ms, limit),
            SourceKind::Tasks { dbs, now_ms } => read_tasks(dbs, *now_ms, limit),
            SourceKind::Empty => Vec::new(),
        }
    }
}

/// Stand-in for "this host offers no sources at all". Never returned by
/// [`log_sources`] — it exists so the pane has something to render rather than
/// indexing off the end of an empty list, which would crash the terminal.
pub fn empty_source() -> LogSource {
    LogSource {
        id: LogSourceId::Session,
        label: "none".to_string(),
        location: "(no log sources on this host)".to_string(),
        command: String::new(),
        available: false,
        note: Some("no log sources".to_string()),
        kind: SourceKind::Empty,
    }
}

/// `PersonaSnapshot` fields the log sources read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogSourcePersona {
    pub name: String,
    pub dir: PathBuf,
    /// `memory.dbPath`, where `task_runs` lives.
    pub memory_db_path: Option<String>,
}

pub struct LogSourcesInput {
    pub personas: Vec<LogSourcePersona>,
    pub now_ms: f64,
    /// The ring behind the `session` source (TS: `sessionBuffer`, defaulting
    /// to the process-wide one).
    pub session: LogBuffer,
    pub platform: Platform,
    pub runner: Arc<dyn CommandRunner>,
    /// `auditPath()` by default; overridable so the state source is testable.
    pub audit_path: PathBuf,
}

impl LogSourcesInput {
    pub fn new(personas: Vec<LogSourcePersona>) -> Self {
        LogSourcesInput {
            personas,
            now_ms: js::now_ms(),
            session: LogBuffer::new(crate::tui::log_buffer::DEFAULT_BUFFER_LIMIT),
            platform: Platform::current(),
            runner: Arc::new(ProcessRunner),
            audit_path: crate::state::audit_path(),
        }
    }

    pub fn with_now(mut self, now_ms: f64) -> Self {
        self.now_ms = now_ms;
        self
    }

    pub fn with_session(mut self, buffer: LogBuffer) -> Self {
        self.session = buffer;
        self
    }

    pub fn with_platform(mut self, platform: Platform) -> Self {
        self.platform = platform;
        self
    }

    pub fn with_runner(mut self, runner: Arc<dyn CommandRunner>) -> Self {
        self.runner = runner;
        self
    }

    pub fn with_audit_path(mut self, path: PathBuf) -> Self {
        self.audit_path = path;
        self
    }
}

/// Every source on this host, in cycle order. Pure: no I/O until `read`.
pub fn log_sources(input: LogSourcesInput) -> Vec<LogSource> {
    let now_ms = input.now_ms as i64;
    LOG_SOURCE_IDS
        .iter()
        .map(|id| match id {
            LogSourceId::Session => session_source(&input.session),
            LogSourceId::Service => service_source(input.platform, input.runner.clone(), now_ms),
            LogSourceId::Audit => audit_source(&input.personas, now_ms),
            LogSourceId::State => state_source(input.audit_path.clone(), now_ms),
            LogSourceId::Tasks => task_source(&input.personas, now_ms),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::store::SCHEMA_V1;
    use std::fs;
    use std::sync::Mutex;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "pbot-log-sources-{tag}-{}-{}",
                std::process::id(),
                crate::memory::store::random_uuid()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fixture_now() -> f64 {
        js::parse_iso("2026-09-01T10:00:00.000Z").unwrap()
    }

    fn host_with_persona(tag: &str) -> (TempDir, Vec<LogSourcePersona>, PathBuf) {
        let tmp = TempDir::new(tag);
        let dir = tmp.path().join("kai");
        fs::create_dir_all(dir.join("audit")).unwrap();
        let personas = vec![LogSourcePersona {
            name: "kai".to_string(),
            dir: dir.clone(),
            memory_db_path: Some(dir.join("memory.sqlite").display().to_string()),
        }];
        (tmp, personas, dir)
    }

    fn sources(input: LogSourcesInput) -> Vec<LogSource> {
        log_sources(input)
    }

    fn find(list: &[LogSource], id: LogSourceId) -> &LogSource {
        list.iter().find(|s| s.id == id).unwrap()
    }

    fn ids(list: &[LogSource]) -> Vec<&'static str> {
        list.iter().map(|s| s.id.as_str()).collect()
    }

    const ALL_IDS: [&str; 5] = ["session", "service", "audit", "state", "tasks"];

    #[test]
    fn offers_every_source_in_cycle_order_each_naming_where_its_bytes_live() {
        let (_tmp, personas, _dir) = host_with_persona("order");
        let list = sources(LogSourcesInput::new(personas).with_now(fixture_now()));
        assert_eq!(ids(&list), ALL_IDS);
        for source in &list {
            assert!(!source.location.is_empty(), "{:?}", source.id);
            assert!(!source.label.is_empty(), "{:?}", source.id);
        }
    }

    #[test]
    fn audit_source_points_at_the_personas_own_audit_file() {
        let (_tmp, personas, dir) = host_with_persona("audit-loc");
        let now = fixture_now();
        let list = sources(LogSourcesInput::new(personas).with_now(now));
        let audit = find(&list, LogSourceId::Audit);
        assert!(audit
            .location
            .contains(&format!("{}", dir.join("audit").display())));
        let day = &js::iso(now)[..10];
        assert!(audit.location.ends_with(&format!("{day}.log")));
        assert!(audit.available);
    }

    #[test]
    fn audit_reads_the_json_lines_audit_log_writes_with_tool_locations() {
        let (_tmp, personas, dir) = host_with_persona("audit-read");
        let now = fixture_now();
        let day = &js::iso(now)[..10];
        fs::write(
            dir.join("audit").join(format!("{day}.log")),
            concat!(
                r#"{"ts":"2026-09-01T10:00:00.000Z","kind":"bash","note":"list the vault","locations":["/home/kai/.config"]}"#,
                "\n"
            ),
        )
        .unwrap();
        let list = sources(LogSourcesInput::new(personas).with_now(now));
        let audit = find(&list, LogSourceId::Audit);
        let lines = audit.read(DEFAULT_SOURCE_LIMIT);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].msg.contains("bash: list the vault"));
        assert!(lines[0].msg.contains("/home/kai/.config"));
        assert_eq!(lines[0].persona.as_deref(), Some("kai"));
        assert_eq!(
            lines[0].at,
            js::parse_iso("2026-09-01T10:00:00.000Z").unwrap() as i64
        );
    }

    #[test]
    fn read_tail_returns_whole_small_files_and_a_bounded_tail_of_big_ones() {
        let tmp = TempDir::new("tail");
        let path = tmp.path().join("big.log");
        let all: String = (0..200)
            .map(|i| format!(r#"{{"i":{i},"pad":"{}"}}"#, "x".repeat(80)))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(&path, &all).unwrap();

        // Under the bound: byte-for-byte, nothing clever.
        assert_eq!(read_tail(&path, all.len() as u64 + 1).unwrap(), all);

        // Over it: at most maxBytes, starting on a LINE BOUNDARY — the first
        // line of a raw byte-slice is a fragment, and half a JSON record parses
        // as garbage.
        let tail = read_tail(&path, 1000).unwrap();
        assert!(tail.len() <= 1000);
        assert!(!tail.is_empty());
        assert!(all.ends_with(&tail));
        for l in tail.split('\n').filter(|v| !js::trim(v).is_empty()) {
            serde_json::from_str::<Value>(l).expect("whole JSON record");
        }
    }

    #[test]
    fn a_huge_audit_file_is_read_as_a_bounded_suffix_never_a_partial_record() {
        let (_tmp, personas, dir) = host_with_persona("audit-huge");
        let now = fixture_now();
        let day = &js::iso(now)[..10];
        let mut records: Vec<String> = Vec::new();
        let mut total = 0u64;
        let target = (MAX_TAIL_BYTES as f64 * 1.5) as u64;
        let mut i = 0usize;
        while total < target {
            let rec = serde_json::json!({
                "ts": "2026-09-01T10:00:00.000Z",
                "kind": "bash",
                "note": format!("call-{i} {}", "x".repeat(200)),
            })
            .to_string();
            total += rec.len() as u64 + 1;
            records.push(rec);
            i += 1;
        }
        fs::write(
            dir.join("audit").join(format!("{day}.log")),
            format!("{}\n", records.join("\n")),
        )
        .unwrap();

        let list = sources(LogSourcesInput::new(personas).with_now(now));
        let audit = find(&list, LogSourceId::Audit);
        let lines = audit.read(50);
        assert_eq!(lines.len(), 50);
        // The newest records survive the truncation...
        assert!(lines
            .last()
            .unwrap()
            .msg
            .contains(&format!("call-{} ", records.len() - 1)));
        // ...and no line is a mid-record fragment: a truncated read that kept
        // its first partial line would show up here as an unparsed "raw" row.
        assert!(!lines.iter().any(|l| l.level == "raw"));
    }

    #[test]
    fn an_empty_audit_trail_explains_itself_rather_than_returning_nothing() {
        let (_tmp, personas, _dir) = host_with_persona("audit-empty");
        let list = sources(LogSourcesInput::new(personas).with_now(fixture_now()));
        let audit = find(&list, LogSourceId::Audit);
        let lines = audit.read(10);
        // Not [] — an empty pane is what made the old design unreadable.
        assert_eq!(lines.len(), 1);
        assert!(lines[0].msg.contains("no tool calls recorded"));
    }

    #[test]
    fn a_host_with_no_personas_still_lists_audit_and_tasks_marked_unavailable() {
        let list = sources(LogSourcesInput::new(Vec::new()).with_now(fixture_now()));
        let audit = find(&list, LogSourceId::Audit);
        let tasks = find(&list, LogSourceId::Tasks);
        assert!(!audit.available);
        assert!(audit.note.is_some());
        assert!(!tasks.available);
        // Still LISTED: hiding it makes "no source" look like "no logs".
        assert_eq!(ids(&list), ALL_IDS);
    }

    #[test]
    fn the_service_source_names_the_platforms_real_sink_and_a_full_stream_command() {
        let (_tmp, personas, _dir) = host_with_persona("service");
        let list = sources(
            LogSourcesInput::new(personas)
                .with_now(fixture_now())
                .with_platform(Platform::Linux),
        );
        let service = find(&list, LogSourceId::Service);
        assert!(!service.command.is_empty());
        assert!(service.location.contains("journald"));
        assert!(service.command.contains("journalctl"));
    }

    #[test]
    fn the_session_source_is_honest_that_it_is_this_process_only() {
        let (_tmp, personas, _dir) = host_with_persona("session-empty");
        // Its own empty ring: the process-wide one is shared by every test.
        let list = sources(
            LogSourcesInput::new(personas)
                .with_now(fixture_now())
                .with_session(LogBuffer::new(5000)),
        );
        let session = find(&list, LogSourceId::Session);
        assert!(session.location.contains("in-memory"));
        let lines = session.read(10);
        // The old pane's silent `0/0`, now a row that points at `service`.
        assert!(lines[0].msg.contains("service"));
    }

    #[test]
    fn the_session_source_reads_the_ring_it_is_given_not_a_hint_row() {
        let (_tmp, personas, _dir) = host_with_persona("session-ring");
        let mut ring = LogBuffer::new(5000);
        ring.push(r#"{"level":"info","msg":"hello from this process"}"#);
        let list = sources(
            LogSourcesInput::new(personas)
                .with_now(fixture_now())
                .with_session(ring),
        );
        let session = find(&list, LogSourceId::Session);
        let lines = session.read(10);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].msg, "hello from this process");
    }

    #[test]
    fn empty_source_reads_clean_so_an_empty_source_list_cannot_crash_the_pane() {
        let empty = empty_source();
        assert!(empty.read(10).is_empty());
        assert!(!empty.available);
    }

    #[test]
    fn tasks_source_renders_real_fires_written_against_the_production_schema() {
        // The bug this guards: the source was written against a `detail`
        // column that does not exist. TaskStore writes `output_excerpt`.
        // SQLite raises `no such column` only at query time, so a fixture that
        // invents its own table proves nothing — this one builds the schema
        // from the production `schema_v1.sql` and writes rows in the shape
        // `TaskStore.logRun` writes them.
        let (_tmp, personas, dir) = host_with_persona("tasks");
        let db = dir.join("memory.sqlite");
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch("PRAGMA journal_mode = WAL").unwrap();
            c.execute_batch(SCHEMA_V1).unwrap();
            c.execute(
                "INSERT INTO tasks (persona, description, schedule, prompt, created_at, next_run_at, next_review_at) VALUES ('kai', 'fixture', '*/5 * * * *', 'check something', '2026-09-01T12:00:00.000Z', '2026-09-01T12:05:00.000Z', '2026-09-02T12:00:00.000Z')",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO task_runs (task_id, fired_at, status, exit_code, output_excerpt, delivered) VALUES (1, '2026-09-01T12:00:00.000Z', 'ok', 0, 'all quiet', 1)",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO task_runs (task_id, fired_at, status, exit_code, output_excerpt, delivered) VALUES (1, '2026-09-01T12:05:00.000Z', 'error', 2, 'boom', 0)",
                [],
            )
            .unwrap();
        }

        let list = sources(LogSourcesInput::new(personas).with_now(fixture_now()));
        let tasks = find(&list, LogSourceId::Tasks);
        assert!(tasks.available);
        let lines = tasks.read(DEFAULT_SOURCE_LIMIT);
        let text = lines
            .iter()
            .map(|l| l.msg.clone())
            .collect::<Vec<_>>()
            .join("\n");
        // Not the "no task fires recorded" placeholder a broken query produced.
        assert!(!text.contains("no task fires recorded"));
        assert!(!text.contains("could not read task_runs"));
        assert!(text.contains("all quiet"));
        assert!(text.contains("boom"));
        assert!(text.contains("exit 2"));
        assert!(lines.iter().any(|l| l.level == "error"));
        // Oldest first, as the pane renders them.
        assert!(lines[0].at < lines[1].at);
    }

    #[test]
    fn a_database_whose_task_runs_cannot_be_read_explains_itself_never_renders_empty() {
        let (_tmp, personas, dir) = host_with_persona("tasks-bad");
        {
            let c = Connection::open(dir.join("memory.sqlite")).unwrap();
            c.execute_batch("CREATE TABLE unrelated (id INTEGER)")
                .unwrap();
        }
        let list = sources(LogSourcesInput::new(personas).with_now(fixture_now()));
        let tasks = find(&list, LogSourceId::Tasks);
        let lines = tasks.read(DEFAULT_SOURCE_LIMIT);
        assert!(!lines.is_empty());
        assert!(lines[0].msg.contains("task_runs"));
    }

    #[derive(Debug)]
    struct FakeRunner {
        result: Result<(String, String), String>,
        /// Waits until the cancel token fires, like a child that is still
        /// running when the operator switches or closes the pane.
        block: bool,
        calls: Mutex<Vec<String>>,
    }

    impl FakeRunner {
        fn ok(stdout: &str, stderr: &str) -> Arc<Self> {
            Arc::new(FakeRunner {
                result: Ok((stdout.to_string(), stderr.to_string())),
                block: false,
                calls: Mutex::new(Vec::new()),
            })
        }
        fn err(message: &str) -> Arc<Self> {
            Arc::new(FakeRunner {
                result: Err(message.to_string()),
                block: false,
                calls: Mutex::new(Vec::new()),
            })
        }
        fn blocking() -> Arc<Self> {
            Arc::new(FakeRunner {
                result: Err("cancelled".to_string()),
                block: true,
                calls: Mutex::new(Vec::new()),
            })
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(
            &self,
            cmd: &str,
            args: &[String],
            cancel: &CancelToken,
        ) -> Result<CommandOutput, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("{cmd} {}", args.join(" ")));
            if self.block {
                while !cancel.is_cancelled() {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                return Err("cancelled".to_string());
            }
            match &self.result {
                Ok((stdout, stderr)) => Ok(CommandOutput {
                    stdout: stdout.clone(),
                    stderr: stderr.clone(),
                }),
                Err(e) => Err(e.clone()),
            }
        }
    }

    fn service_with(runner: Arc<FakeRunner>) -> Vec<LogLine> {
        let (_tmp, personas, _dir) = host_with_persona("service-runner");
        let list = sources(
            LogSourcesInput::new(personas)
                .with_now(fixture_now())
                .with_platform(Platform::Linux)
                .with_runner(runner),
        );
        find(&list, LogSourceId::Service).read(10)
    }

    #[test]
    fn service_read_parses_the_tailers_stdout_through_the_log_parser() {
        let runner = FakeRunner::ok("line one\n\nline two\n", "");
        let lines = service_with(runner.clone());
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].msg, "line one");
        assert_eq!(lines[1].msg, "line two");
        // follow:false with the row limit — the child exits on its own.
        let calls = runner.calls.lock().unwrap();
        assert_eq!(calls[0], "journalctl --user -u phantombot -n 10");
    }

    #[test]
    fn service_read_with_no_stdout_says_why_from_stderr() {
        let runner = FakeRunner::ok("", "Failed to get unit\nhint: something\n");
        let lines = service_with(runner);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].level, "warn");
        assert!(lines[0].msg.contains("Failed to get unit"));
        assert!(lines[0]
            .msg
            .contains("see: journalctl --user -u phantombot -f"));
    }

    #[test]
    fn service_read_reports_a_spawn_failure_rather_than_a_quiet_daemon() {
        let runner = FakeRunner::err("No such file or directory");
        let lines = service_with(runner);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].msg.contains("could not run 'journalctl'"));
        assert!(lines[0].msg.contains("No such file or directory"));
    }

    #[test]
    fn service_read_cancels_a_blocking_child_and_returns_promptly() {
        let (_tmp, personas, _dir) = host_with_persona("service-cancel");
        let runner = FakeRunner::blocking();
        let list = sources(
            LogSourcesInput::new(personas)
                .with_now(fixture_now())
                .with_platform(Platform::Linux)
                .with_runner(runner),
        );
        let source = find(&list, LogSourceId::Service);
        let cancel = CancelToken::new();
        let token = cancel.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let lines = source.read_with_cancel(10, &token);
                let _ = tx.send(lines);
            });
            std::thread::sleep(std::time::Duration::from_millis(50));
            cancel.cancel();
            let lines = rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("cancelled read must return promptly");
            assert_eq!(lines.len(), 1);
            assert_eq!(lines[0].level, "warn");
            assert!(lines[0].msg.contains("cancelled"));
        });
    }

    #[cfg(unix)]
    #[test]
    fn process_runner_kills_a_running_child_instead_of_leaving_a_tailer_behind() {
        // A real child that stays running until cancelled — without the kill it
        // would keep the read blocked for the full 5 seconds.
        let cmd = "sleep";
        let args = vec!["5".to_string()];
        let cancel = CancelToken::new();
        let token = cancel.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let started = std::time::Instant::now();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let result = ProcessRunner.run(cmd, &args, &token);
                let _ = tx.send(result);
            });
            std::thread::sleep(std::time::Duration::from_millis(150));
            cancel.cancel();
            let result = rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("runner must kill the child and return promptly");
            assert!(result.is_err());
            assert_eq!(result.unwrap_err(), "cancelled");
        });
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
    }

    #[test]
    fn read_tail_keeps_valid_records_after_a_bad_byte_in_a_small_file() {
        let tmp = TempDir::new("lossy-tail");
        let path = tmp.path().join("state-audit.log");
        let mut bytes = b"corrupt \xff byte\n".to_vec();
        bytes.extend_from_slice(
            b"{\"ts\":\"2026-09-01T10:00:00.000Z\",\"kind\":\"switch\",\"note\":\"to kai\"}\n",
        );
        fs::write(&path, &bytes).unwrap();
        let body = read_tail(&path, MAX_TAIL_BYTES).unwrap();
        assert!(body.contains('\u{fffd}'));
        assert!(body.contains("to kai"));
        let list = sources(
            LogSourcesInput::new(Vec::new())
                .with_now(fixture_now())
                .with_audit_path(path),
        );
        let lines = find(&list, LogSourceId::State).read(10);
        assert!(lines.len() >= 2);
        assert!(lines.iter().any(|l| l.msg.contains("to kai")));
    }

    #[test]
    fn state_source_reads_the_persona_switch_audit_with_type_state() {
        let tmp = TempDir::new("state");
        let path = tmp.path().join("state-audit.log");
        fs::write(&path, "line one\n\nline two\n").unwrap();
        let list = sources(
            LogSourcesInput::new(Vec::new())
                .with_now(fixture_now())
                .with_audit_path(path),
        );
        let state = find(&list, LogSourceId::State);
        let lines = state.read(10);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].r#type.as_deref(), Some("state"));
        assert_eq!(lines[1].msg, "line two");
    }

    #[test]
    fn state_source_with_nothing_recorded_says_so() {
        let tmp = TempDir::new("state-empty");
        let path = tmp.path().join("state-audit.log");
        let list = sources(
            LogSourcesInput::new(Vec::new())
                .with_now(fixture_now())
                .with_audit_path(path.clone()),
        );
        let lines = find(&list, LogSourceId::State).read(10);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].msg.contains("nothing recorded yet"));
    }
}
