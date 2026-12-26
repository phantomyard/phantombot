//! Nightly cognitive pass (src/lib/nightly.ts): the ledger, the sweep, health
//! and the stage prompts.
//!
//! Every run is a SWEEP: list `memory/YYYY-MM-DD.md` files on disk, diff each
//! against `memory/.nightly-state.json` (mtime, then content hash) and queue
//! every date that is new, grew, or whose last pass did not finish. A date is
//! processed by two concurrent harness turns — `distill` (drawers + MEMORY.md)
//! and `kb` (kb/) — whose prompts this module builds. The driver that runs
//! them lives with the nightly CLI port (R7); compaction and the commitment
//! review follow in this module in the next step.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::js;
use crate::liveness;
use crate::log;
use crate::memory::journal;

const NIGHTLY_PROMPT_OVERRIDE: &str = "nightly-prompt.md";
/// `DAILY_FILE_RE`: daily files are named strictly `YYYY-MM-DD.md`.
const DAILY_FILE_RE_SRC: &str = r"^(\d{4}-\d{2}-\d{2})\.md$";

/// A sweep that hasn't touched its `current` block in this long is treated as
/// dead (crashed process, powered-off box) rather than running.
pub const STALE_RUN_MS: f64 = 45.0 * 60_000.0;
/// A backlog only becomes an error once it is STAGNANT: pending dates and no
/// sweep for this long.
pub const BACKLOG_STAGNANT_MS: f64 = 24.0 * 60.0 * 60_000.0;

/// `NIGHTLY_CONVERSATION_PREFIX`: namespace for the sweep's own turns.
pub const NIGHTLY_CONVERSATION_PREFIX: &str = "system:nightly:";

fn daily_file_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(DAILY_FILE_RE_SRC).unwrap())
}

// ---------------------------------------------------------------------------
// Stage model
// ---------------------------------------------------------------------------

/// The two stages of a nightly pass: `distill` writes drawers + MEMORY.md and
/// `kb` writes `kb/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NightlyStage {
    Distill,
    Kb,
}

impl NightlyStage {
    pub const ALL: [NightlyStage; 2] = [NightlyStage::Distill, NightlyStage::Kb];

    pub fn as_str(self) -> &'static str {
        match self {
            NightlyStage::Distill => "distill",
            NightlyStage::Kb => "kb",
        }
    }
}

/// Conversation-key namespace for the sweep's own turns.
pub fn nightly_conversation_key(date: &str) -> String {
    format!("{NIGHTLY_CONVERSATION_PREFIX}{date}")
}

/// Is this conversation one of the nightly sweep's own?
pub fn is_nightly_conversation(conversation: &str) -> bool {
    conversation.starts_with(NIGHTLY_CONVERSATION_PREFIX)
}

/// `recordDistilled`: the ledger RECORD claims this date is fully distilled
/// (`ok` plus every stage). Says nothing about whether the file changed since.
pub fn record_distilled(rec: Option<&Value>) -> bool {
    let Some(rec) = rec else { return false };
    if !js::eq_str(rec.get("status"), "ok") {
        return false;
    }
    let Some(stages) = rec.get("stages_done").and_then(Value::as_array) else {
        return false;
    };
    journal::NIGHTLY_STAGES
        .iter()
        .all(|s| stages.iter().any(|v| v.as_str() == Some(*s)))
}

fn mtime_ms_of(st: &fs::Metadata) -> Option<f64> {
    st.modified().ok().map(|t| js::ms_of(t).floor())
}

/// `isDailyDistilled`: the record AND the file's mtime+size still match.
pub fn is_daily_distilled(path: &Path, rec: Option<&Value>) -> bool {
    if !record_distilled(rec) {
        return false;
    }
    let rec = rec.expect("checked");
    let Ok(st) = fs::metadata(path) else {
        return false;
    };
    let mtime = mtime_ms_of(&st);
    let num = |k: &str| rec.get(k).and_then(Value::as_f64);
    mtime.is_some() && num("mtime_ms") == mtime && num("size") == Some(st.len() as f64)
}

// ---------------------------------------------------------------------------
// Ledger
// ---------------------------------------------------------------------------

pub fn nightly_state_path(persona_dir: &Path) -> PathBuf {
    persona_dir.join("memory").join(".nightly-state.json")
}

/// Absolute path of one daily file. The filename IS the primary key.
pub fn daily_file_path(persona_dir: &Path, date: &str) -> PathBuf {
    persona_dir.join("memory").join(format!("{date}.md"))
}

/// Read the ledger. Returns `{}` if no prior run (or an unreadable file).
pub fn load_nightly_state(persona_dir: &Path) -> Value {
    let p = nightly_state_path(persona_dir);
    if !p.exists() {
        return Value::Object(Map::new());
    }
    match fs::read_to_string(&p)
        .map_err(|e| e.to_string())
        .and_then(|t| serde_json::from_str::<Value>(&t).map_err(|e| e.to_string()))
    {
        Ok(v) => v,
        Err(e) => {
            log::warn(
                "nightly: state file unreadable; treating as empty",
                &[("error", Value::from(e))],
            );
            Value::Object(Map::new())
        }
    }
}

/// Key order of `JSON.stringify` for the ledger's objects. One list serves
/// every shape: no key name appears in two shapes at different positions.
const KEY_ORDER: &[&str] = &[
    "date",
    "path",
    "kind",
    "mtime_ms",
    "size",
    "hash",
    "stages_done",
    "completed_at",
    "bytesBefore",
    "bytesAfter",
    "status",
    "note",
    "error",
    "index",
    "total",
    "started_at",
    "updated_at",
    "pid",
    "pid_start",
    "last_run",
    "last_status",
    "items_promoted",
    "kb_notes_updated",
    "kb_notes_created",
    "errors",
    "processed",
    "current",
    "compaction",
    "ran_at",
    "archive_dir",
    "files",
    "bytes_before",
    "bytes_after",
];

fn pretty(v: &Value, indent: usize) -> String {
    let pad = " ".repeat(indent);
    let inner = " ".repeat(indent + 2);
    match v {
        Value::Array(a) if !a.is_empty() => {
            let items: Vec<String> = a
                .iter()
                .map(|x| format!("{inner}{}", pretty(x, indent + 2)))
                .collect();
            format!("[\n{}\n{pad}]", items.join(",\n"))
        }
        Value::Object(m) if !m.is_empty() => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort_by_key(|k| KEY_ORDER.iter().position(|x| x == k).unwrap_or(usize::MAX));
            let items: Vec<String> = keys
                .into_iter()
                .map(|k| {
                    let key = serde_json::to_string(k).unwrap_or_else(|_| "\"\"".into());
                    format!("{inner}{key}: {}", pretty(&m[k], indent + 2))
                })
                .collect();
            format!("{{\n{}\n{pad}}}", items.join(",\n"))
        }
        _ => serde_json::to_string(v).unwrap_or_else(|_| "null".into()),
    }
}

/// Merge a patch into the ledger and write it back. `processed` is merged
/// key-by-key so a patch carrying one date never drops the rest of history;
/// `current: null` explicitly clears the in-flight marker.
pub fn save_nightly_state(persona_dir: &Path, patch: &Value) -> io::Result<()> {
    let cur = load_nightly_state(persona_dir);
    let mut processed = match cur.get("processed") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    let mut next = match cur {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    if let Some(patch_obj) = patch.as_object() {
        for (k, v) in patch_obj {
            next.insert(k.clone(), v.clone());
        }
    }
    if let Some(patch_processed) = patch.get("processed").and_then(Value::as_object) {
        for (k, v) in patch_processed {
            processed.insert(k.clone(), v.clone());
        }
    }
    next.insert("processed".into(), Value::Object(processed));
    if patch.get("current").is_some_and(Value::is_null) {
        next.remove("current");
    }
    let text = format!("{}\n", pretty(&Value::Object(next), 0));
    fs::write(nightly_state_path(persona_dir), text)
}

// ---------------------------------------------------------------------------
// Sweep
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingReason {
    New,
    Changed,
    Incomplete,
}

impl PendingReason {
    pub fn as_str(self) -> &'static str {
        match self {
            PendingReason::New => "new",
            PendingReason::Changed => "changed",
            PendingReason::Incomplete => "incomplete",
        }
    }
}

/// A daily file the sweep has decided needs (re)processing.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingDate {
    pub date: String,
    pub path: PathBuf,
    pub mtime_ms: f64,
    pub size: u64,
    pub hash: String,
    pub reason: PendingReason,
}

/// A date whose file was touched but whose CONTENT is unchanged.
#[derive(Debug, Clone, PartialEq)]
pub struct TouchedDate {
    pub date: String,
    pub mtime_ms: f64,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct SweepResult {
    /// Dates needing harness turns, oldest first.
    pub pending: Vec<PendingDate>,
    /// Dates whose ledger mtime can be refreshed for free.
    pub touched: Vec<TouchedDate>,
    /// Every date file seen on disk, oldest first.
    pub seen: Vec<String>,
}

fn sha256_file(path: &Path) -> io::Result<String> {
    let bytes = fs::read(path)?;
    let digest = Sha256::digest(&bytes);
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

/// Reconcile the daily files on disk against the ledger.
///
/// `before` is exclusive: the day still being written to (today) is never
/// swept. A date whose ledger mtime still matches `stat` is skipped without
/// reading the file at all; only files whose mtime moved get hashed.
pub fn sweep_daily_files(persona_dir: &Path, state: &Value, before: &str) -> SweepResult {
    let mut out = SweepResult::default();
    let mem_dir = persona_dir.join("memory");
    if !mem_dir.exists() {
        return out;
    }
    let re = daily_file_re();
    let Ok(entries) = fs::read_dir(&mem_dir) else {
        return out;
    };
    let mut dates: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let caps = re.captures(&name)?;
            Some(caps.get(1)?.as_str().to_string())
        })
        .filter(|d| d.as_str() < before)
        .collect();
    dates.sort();

    let empty = Map::new();
    let ledger = state
        .get("processed")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    for date in dates {
        out.seen.push(date.clone());
        let path = mem_dir.join(format!("{date}.md"));
        let Ok(st) = fs::metadata(&path) else {
            continue; // vanished between readdir and stat
        };
        let Some(mtime_ms) = mtime_ms_of(&st) else {
            continue;
        };
        let size = st.len();
        let rec = ledger.get(&date);
        let done = record_distilled(rec);

        // Fast path: mtime AND size both unchanged (size catches an append
        // landing inside the mtime's millisecond).
        if done {
            let rec = rec.expect("checked");
            if rec.get("mtime_ms").and_then(Value::as_f64) == Some(mtime_ms)
                && rec.get("size").and_then(Value::as_f64) == Some(size as f64)
            {
                continue;
            }
        }

        let hash = match sha256_file(&path) {
            Ok(h) => h,
            Err(e) => {
                log::warn(
                    "nightly: daily file unreadable during sweep",
                    &[
                        ("date", Value::from(date)),
                        ("error", Value::from(e.to_string())),
                    ],
                );
                continue;
            }
        };
        if done && rec.and_then(|r| r.get("hash")).and_then(Value::as_str) == Some(hash.as_str()) {
            out.touched.push(TouchedDate {
                date,
                mtime_ms,
                size,
            });
            continue;
        }
        let reason = match rec {
            None => PendingReason::New,
            Some(_) if done => PendingReason::Changed,
            Some(_) => PendingReason::Incomplete,
        };
        out.pending.push(PendingDate {
            date,
            path,
            mtime_ms,
            size,
            hash,
            reason,
        });
    }
    out
}

/// Build a [`PendingDate`] for ONE explicit date, ignoring the ledger.
/// Returns `None` when there is no daily file for that date.
pub fn pending_for_date(persona_dir: &Path, date: &str) -> Option<PendingDate> {
    let path = daily_file_path(persona_dir, date);
    if !path.exists() {
        return None;
    }
    let r = (|| -> io::Result<PendingDate> {
        let st = fs::metadata(&path)?;
        let Some(mtime_ms) = mtime_ms_of(&st) else {
            return Err(io::Error::other("no mtime"));
        };
        let hash = sha256_file(&path)?;
        Ok(PendingDate {
            date: date.to_string(),
            path: path.clone(),
            mtime_ms,
            size: st.len(),
            hash,
            reason: PendingReason::New,
        })
    })();
    match r {
        Ok(p) => Some(p),
        Err(e) => {
            log::warn(
                "nightly: daily file unreadable",
                &[
                    ("date", Value::from(date)),
                    ("error", Value::from(e.to_string())),
                ],
            );
            None
        }
    }
}

fn json_num(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9.0e15 {
        Value::from(n as i64)
    } else {
        serde_json::Number::from_f64(n)
            .map(Value::Number)
            .unwrap_or(Value::Null)
    }
}

/// Build the ledger entry for a date the driver has just finished.
pub fn date_record(
    p: &PendingDate,
    stages_done: &[String],
    error: Option<&str>,
    now_ms: f64,
) -> Value {
    let mut m = Map::new();
    m.insert("mtime_ms".into(), json_num(p.mtime_ms));
    m.insert("size".into(), json_num(p.size as f64));
    m.insert("hash".into(), Value::from(p.hash.clone()));
    m.insert(
        "stages_done".into(),
        Value::Array(stages_done.iter().map(|s| Value::from(s.clone())).collect()),
    );
    m.insert("completed_at".into(), Value::from(js::iso(now_ms)));
    let status = match error {
        None => "ok",
        Some(_) if !stages_done.is_empty() => "partial",
        Some(_) => "error",
    };
    m.insert("status".into(), Value::from(status));
    if let Some(e) = error {
        m.insert("error".into(), Value::from(e));
    }
    Value::Object(m)
}

// ---------------------------------------------------------------------------
// In-flight marker liveness
// ---------------------------------------------------------------------------

/// What a sweep marker means right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SweepLiveness {
    Running,
    Dead,
    Stalled,
}

/// Classify an in-flight marker: a dead owner is dead the instant we look,
/// whatever the clock says; the clock only separates a live owner beating
/// from a live owner that is wedged.
pub fn sweep_liveness(
    current: &Value,
    now_ms: f64,
    is_alive: Option<&dyn Fn(i32) -> bool>,
    start_token: Option<&dyn Fn(i32) -> Option<String>>,
) -> SweepLiveness {
    if let Some(pid) = liveness::pid_of(current.get("pid")) {
        let alive = match is_alive {
            Some(f) => f(pid),
            None => liveness::is_alive(pid),
        };
        if !alive {
            return SweepLiveness::Dead;
        }
        if js::truthy(current.get("pid_start")) {
            let seen = match start_token {
                Some(f) => f(pid),
                None => liveness::start_token(pid),
            };
            if let Some(seen) = seen {
                if !liveness::same_start_token(current.get("pid_start"), &seen) {
                    return SweepLiveness::Dead;
                }
            }
        }
    }
    let beat = match current.get("updated_at") {
        Some(v) if !v.is_null() => js::date_parse(Some(v)),
        _ => js::date_parse(current.get("started_at")),
    };
    let fresh = beat.is_some_and(|b| now_ms - b <= STALE_RUN_MS);
    if fresh {
        SweepLiveness::Running
    } else {
        SweepLiveness::Stalled
    }
}

// ---------------------------------------------------------------------------
// Health
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NightlyHealthStatus {
    Ok,
    Running,
    Warning,
    Error,
}

impl NightlyHealthStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            NightlyHealthStatus::Ok => "ok",
            NightlyHealthStatus::Running => "running",
            NightlyHealthStatus::Warning => "warning",
            NightlyHealthStatus::Error => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct NightlyHealth {
    pub status: NightlyHealthStatus,
    pub detail: String,
    pub backlog: usize,
    pub oldest_pending: Option<String>,
    pub last_run: Option<String>,
}

fn num_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::Number(n)) => {
            let f = n.as_f64().unwrap_or(0.0);
            if f.fract() == 0.0 && f.abs() < 1e15 {
                format!("{}", f as i64)
            } else {
                format!("{f}")
            }
        }
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
        None => "undefined".into(),
    }
}

fn plural_dates(n: usize) -> String {
    format!("{n} date{}", if n == 1 { "" } else { "s" })
}

/// Judge nightly health from the ledger + what's on disk.
pub fn nightly_health(
    persona_dir: &Path,
    now_ms: f64,
    state: Option<&Value>,
    is_alive: Option<&dyn Fn(i32) -> bool>,
) -> NightlyHealth {
    let loaded;
    let state = match state {
        Some(s) => s,
        None => {
            loaded = load_nightly_state(persona_dir);
            &loaded
        }
    };
    let before = js::iso(now_ms)[..10].to_string();
    let sweep = sweep_daily_files(persona_dir, state, &before);
    let backlog = sweep.pending.len();
    let oldest = sweep.pending.first().map(|p| p.date.clone());
    let last_run = state
        .get("last_run")
        .filter(|v| js::truthy(Some(v)))
        .and_then(Value::as_str)
        .map(str::to_string);
    let mk = |status: NightlyHealthStatus, detail: String| NightlyHealth {
        status,
        detail,
        backlog,
        oldest_pending: oldest.clone(),
        last_run: last_run.clone(),
    };

    if let Some(cur) = state.get("current").filter(|v| js::truthy(Some(v))) {
        match sweep_liveness(cur, now_ms, is_alive, None) {
            SweepLiveness::Running => {
                return mk(
                    NightlyHealthStatus::Running,
                    format!(
                        "{}/{} dates, on {}",
                        num_str(cur.get("index")),
                        num_str(cur.get("total")),
                        num_str(cur.get("date"))
                    ),
                );
            }
            l => {
                let since = match cur.get("updated_at") {
                    Some(v) if !v.is_null() => num_str(Some(v)),
                    _ => num_str(cur.get("started_at")),
                };
                let detail = if l == SweepLiveness::Dead {
                    format!(
                        "sweep died on {} — owner pid {} is gone (last beat {})",
                        num_str(cur.get("date")),
                        num_str(cur.get("pid")),
                        since
                    )
                } else {
                    format!(
                        "sweep stalled on {} since {}",
                        num_str(cur.get("date")),
                        since
                    )
                };
                return mk(NightlyHealthStatus::Error, detail);
            }
        }
    }

    let failed: Vec<String> = state
        .get("processed")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter(|(_, r)| {
                    js::eq_str(r.get("status"), "error") || js::eq_str(r.get("status"), "partial")
                })
                .map(|(d, _)| d.clone())
                .collect::<Vec<_>>()
        })
        .map(|mut v| {
            v.sort();
            v
        })
        .unwrap_or_default();

    if js::eq_str(state.get("last_status"), "error") {
        let first = state
            .get("errors")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .filter(|v| js::truthy(Some(v)));
        let tail = match first {
            Some(e) => format!(" — {}", num_str(Some(e))),
            None => String::new(),
        };
        return mk(
            NightlyHealthStatus::Error,
            format!("last sweep errored{tail}"),
        );
    }
    if backlog > 0 {
        let last = last_run
            .as_deref()
            .and_then(js::parse_iso)
            .filter(|v| !v.is_nan());
        if let Some(last) = last {
            if now_ms - last > BACKLOG_STAGNANT_MS {
                return mk(
                    NightlyHealthStatus::Error,
                    format!(
                        "{} pending, no sweep since {}",
                        plural_dates(backlog),
                        last_run.as_deref().unwrap_or("")
                    ),
                );
            }
        }
        return mk(
            NightlyHealthStatus::Warning,
            format!(
                "{} pending (oldest {})",
                plural_dates(backlog),
                oldest.as_deref().unwrap_or("")
            ),
        );
    }
    if !failed.is_empty() {
        return mk(
            NightlyHealthStatus::Warning,
            format!(
                "{} date(s) processed with errors ({})",
                failed.len(),
                failed.last().map(String::as_str).unwrap_or("")
            ),
        );
    }
    mk(
        NightlyHealthStatus::Ok,
        match &last_run {
            Some(lr) => format!("nothing pending (last sweep {lr})"),
            None => "nothing pending".into(),
        },
    )
}

// ---------------------------------------------------------------------------
// Prompts
// ---------------------------------------------------------------------------

fn prompt_with(template: &str, persona: &str, today: &str) -> String {
    template
        .replace("%PERSONA%", persona)
        .replace("%TODAY%", today)
}

pub(crate) fn nightly_preamble(persona_name: &str, today: &str) -> String {
    prompt_with(NIGHTLY_PREAMBLE, persona_name, today)
}

fn stage_body(stage: NightlyStage, today: &str) -> String {
    let tpl = match stage {
        NightlyStage::Distill => NIGHTLY_STAGE_BODY_DISTILL,
        NightlyStage::Kb => NIGHTLY_STAGE_BODY_KB,
    };
    prompt_with(tpl, "", today)
}

/// Build the user-message for ONE nightly stage.
pub fn build_nightly_stage_prompt(persona_name: &str, today: &str, stage: NightlyStage) -> String {
    format!(
        "{}\n\n{}",
        nightly_preamble(persona_name, today),
        stage_body(stage, today)
    )
}

/// Monolithic prompt — same two jobs, one turn.
pub fn build_nightly_prompt(persona_name: &str, today: &str) -> String {
    format!(
        "{}\n\nRun BOTH stages below, in order, in this single turn.\n\n{}\n\n{}",
        nightly_preamble(persona_name, today),
        stage_body(NightlyStage::Distill, today),
        stage_body(NightlyStage::Kb, today)
    )
}

/// If the persona dir holds a `nightly-prompt.md`, use it as the template
/// (with `{{persona}}` and `{{today}}` substituted); otherwise the built-in
/// prompt.
pub fn build_nightly_prompt_for_persona(
    persona_dir: &Path,
    persona_name: &str,
    today: &str,
) -> String {
    let override_path = persona_dir.join(NIGHTLY_PROMPT_OVERRIDE);
    if override_path.exists() {
        match fs::read_to_string(&override_path) {
            Ok(tpl) => {
                return tpl
                    .replace("{{persona}}", persona_name)
                    .replace("{{today}}", today);
            }
            Err(e) => {
                log::warn(
                    "nightly: override unreadable, falling back to default",
                    &[
                        ("path", Value::from(override_path.display().to_string())),
                        ("error", Value::from(e.to_string())),
                    ],
                );
            }
        }
    }
    build_nightly_prompt(persona_name, today)
}
const NIGHTLY_PREAMBLE: &str = r###"You are running your nightly cognitive maintenance pass for persona '%PERSONA%'. Processing date: %TODAY% (a day that has closed).

This conversation is ISOLATED (conversation key system:nightly:%TODAY%); nothing you say here will appear in Telegram or any user-facing chat. Speak in summaries, not replies.

You have access to phantombot's memory tools via Bash:

  phantombot memory get memory/%TODAY%.md      # the daily file being processed (do NOT use 'memory today' — that resolves to the real current day, not %TODAY%)
  phantombot memory search "<query>"            # FTS5 + (if configured) semantic search
  phantombot memory get <persona-relative-path> # cat a file
  phantombot memory list <persona-relative-dir> # ls a dir

You also have your normal Read / Write / Edit tools — use them on files inside this persona's working directory. The KB vault is under kb/ and MEMORY.md is at the root. The five structured drawers are NOT files: they are rows in the memory database, written with `phantombot memory drawers --file` and read with `phantombot memory drawers`.

Two rules that apply to every stage:
  - NEVER write to memory/%TODAY%.md. Daily files are append-only inputs; phantombot tracks them by content hash and an edit here makes the day look unprocessed forever.
  - Do NOT run `phantombot memory index`. Phantombot refreshes the index itself in code once your stage and its sibling have both finished."###;

const NIGHTLY_STAGE_BODY_DISTILL: &str = r###"STAGE: DISTILL (drawers + MEMORY.md)

You are running ONE of two concurrent stages. Yours writes to the structured
drawers and MEMORY.md — nothing else. A sibling turn is handling kb/ right
now, so do not touch kb/ files.

1. Read the daily file (memory/%TODAY%.md). If it is missing or empty, say so
   and make no edits.
2. FILE the promote-able items the heartbeat has not already picked up, with
   `phantombot memory drawers --file --kind <kind> "<one entry>"`:
     - People / relationships   → people
     - Decisions with rationale → decisions
     - Mistakes and learnings   → lessons
     - Deadlines / obligations  → commitments
     - What is ROUTINE in your owner's world → norms
   The drawers are DATABASE ROWS, not files: there is no memory/decisions.md to
   append to, and you must not create one. Filing the same entry twice is a
   no-op (ids are derived from the entry text), so you do NOT need to read the
   drawer first to avoid duplicates — but do keep each entry short and
   self-contained, because entries are ranked and injected individually.
   `phantombot memory drawers --kind <kind>` shows what is already filed.
3. CLOSE COMMITMENTS. Run
   `phantombot memory drawers --kind commitments --limit 50` (each line
   shows its id); for more, page with `--offset 50`, `--offset 100`, and
   stop after four pages — later nights reach the rest. The top-ranked open
   commitments are injected into every turn, so a finished one left open
   crowds out a live one. For each one the daily file or your own memory
   shows is settled:
     - met, done or no longer wanted → `phantombot memory drawers --discharge <id>`
     - its date or window passed unmet → `phantombot memory drawers --expire <id>`
   Leave a commitment open when you cannot tell; never close one on a guess.
4. MAINTAIN MEMORY.md — the always-in-context orientation layer. Fill AND trim:
     - FILL: add a few SHORT one-line bullets under "## Recent" for durable,
       still-relevant facts worth having in context every turn. Summarise and
       point at the drawer or KB note holding the detail; never paste entries.
     - TRIM: remove "## Recent" bullets that are stale or now have a permanent
       home. If a section has bloated into prose, move the detail into a KB
       note and leave a one-line pointer.
Finish with a one-line summary of what you filed and closed."###;

const NIGHTLY_STAGE_BODY_KB: &str = r###"STAGE: KB (durable knowledge)

You are running ONE of two concurrent stages. Yours writes to kb/ — nothing
else. A sibling turn is filing drawers and MEMORY.md right now, so do not
touch memory/ files.

Read the daily file (memory/%TODAY%.md) for durable knowledge (procedures,
configs, runbooks, concepts, decisions worth keeping). For each candidate:
  a) Search for existing coverage — and search it from MORE THAN ONE ANGLE.
     Run `phantombot memory search` two or three times per candidate, varying
     the vocabulary: the symptom as you'd describe it today, the component or
     service name, and the literal error string or command. Today's wording and
     the existing note's wording are often disjoint ("CI agents refusing jobs"
     vs "runner version deprecated"), and a single-phrase search will miss the
     note you are about to duplicate. A duplicate is worse than a long search:
     it splits one truth across two notes and dilutes every future query.
  b) If a note already covers the area, open it and RECONCILE — don't just append:
     - ADDS (new case, edge case, link): update in place.
     - CONTRADICTS / INVALIDATES it (a fact changed, something was decommissioned,
       an old assumption proved wrong): rewrite the body so it states the CURRENT
       truth, bump `updated:`, and append a dated line under a "## Changelog"
       section — "%TODAY%: was X → now Y, because Z". Don't leave the stale claim
       standing beside the new one; the old belief survives only as history.
     - Whole subject DECOMMISSIONED: set frontmatter `status: obsolete` with a
       dated one-line reason (+ [[wikilink]] to any replacement) instead of deleting.
  c) Otherwise create a new atomic note in the right kb/<category>/ subdir from a
     kb/templates/ scaffold. OKF frontmatter, all of it required:
       type         — one of: concept | runbook | procedure | reference | postmortem | project | person | infrastructure | index
                              lesson | decision | norm | account
                      Pick the closest. Never invent a new type.
       title        — what the note is
       description  — one sentence: the question this note answers
       tags         — [lowercase-hyphenated]
       aliases      — [other names for this thing, including the wrong-but-
                      plausible ones someone might search for later]
       created / updated — YYYY-MM-DD
     Then LINK IT: every new note gets [[wikilinks]] to its nearest existing
     neighbours, and where a neighbour should point back, add the return link
     too. Recall expands outward along this graph from a lexical match, so an
     unlinked note is reachable only by exact wording — you are not decorating
     the note, you are wiring it into the index. A note with no links is a note
     you will fail to find.
Then sweep kb/inbox/: file each stub into the right category, or delete it if it
is no longer relevant.
Finish with a one-line summary of notes created / updated."###;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn persona_dir(t: &tempfile::TempDir) -> PathBuf {
        let d = t.path().join("persona");
        fs::create_dir_all(d.join("memory")).unwrap();
        d
    }

    fn write_daily(dir: &Path, date: &str, content: &str) {
        fs::write(dir.join("memory").join(format!("{date}.md")), content).unwrap();
    }

    fn rec(mtime_ms: i64, size: i64, hash: &str, stages: &[&str]) -> Value {
        json!({
            "mtime_ms": mtime_ms,
            "size": size,
            "hash": hash,
            "stages_done": stages,
            "completed_at": "2026-12-21T00:00:00.000Z",
            "status": "ok",
        })
    }

    #[test]
    fn namespace_is_system_nightly() {
        assert_eq!(
            nightly_conversation_key("2026-06-01"),
            "system:nightly:2026-06-01"
        );
        assert!(is_nightly_conversation("system:nightly:2026-06-01"));
        assert!(!is_nightly_conversation("cli:default"));
    }

    #[test]
    fn state_paths() {
        let p = Path::new("/tmp/persona");
        assert_eq!(
            nightly_state_path(p),
            Path::new("/tmp/persona/memory/.nightly-state.json")
        );
        assert_eq!(
            daily_file_path(p, "2026-06-01"),
            Path::new("/tmp/persona/memory/2026-06-01.md")
        );
    }

    #[test]
    fn load_missing_state_is_empty_object() {
        let t = tmp();
        let dir = persona_dir(&t);
        assert_eq!(load_nightly_state(&dir), json!({}));
    }

    #[test]
    fn save_then_load_round_trips_and_writes_pretty_json() {
        let t = tmp();
        let dir = persona_dir(&t);
        save_nightly_state(
            &dir,
            &json!({"last_run": "2026-12-21T02:00:00.000Z", "last_status": "ok"}),
        )
        .unwrap();
        let raw = fs::read_to_string(nightly_state_path(&dir)).unwrap();
        assert!(raw.contains("\n  \"last_run\": \"2026-12-21T02:00:00.000Z\",\n"));
        assert!(raw.ends_with("\n"));
        let r = load_nightly_state(&dir);
        assert_eq!(r["last_run"], json!("2026-12-21T02:00:00.000Z"));
        assert_eq!(r["last_status"], json!("ok"));
    }

    #[test]
    fn processed_entries_merge_key_by_key() {
        let t = tmp();
        let dir = persona_dir(&t);
        save_nightly_state(
            &dir,
            &json!({"processed": {"2026-06-01": rec(1, 10, "aa", &["distill", "kb"])}}),
        )
        .unwrap();
        save_nightly_state(
            &dir,
            &json!({"processed": {"2026-06-02": rec(2, 20, "bb", &["distill", "kb"])}}),
        )
        .unwrap();
        let r = load_nightly_state(&dir);
        let p = r["processed"].as_object().unwrap();
        assert!(p.contains_key("2026-06-01"));
        assert!(p.contains_key("2026-06-02"));
    }

    #[test]
    fn current_null_clears_the_marker() {
        let t = tmp();
        let dir = persona_dir(&t);
        save_nightly_state(&dir, &json!({"current": {"date": "2026-06-01", "index": 1, "total": 1, "started_at": "2026-12-21T02:00:00.000Z", "updated_at": "2026-12-21T02:00:00.000Z"}})).unwrap();
        assert!(load_nightly_state(&dir).get("current").is_some());
        save_nightly_state(&dir, &json!({"current": null})).unwrap();
        assert!(load_nightly_state(&dir).get("current").is_none());
    }

    #[test]
    fn every_daily_file_is_pending_on_a_virgin_ledger_oldest_first() {
        let t = tmp();
        let dir = persona_dir(&t);
        write_daily(&dir, "2026-06-02", "b");
        write_daily(&dir, "2026-06-01", "a");
        let r = sweep_daily_files(&dir, &json!({}), "2026-06-03");
        let dates: Vec<&str> = r.pending.iter().map(|p| p.date.as_str()).collect();
        assert_eq!(dates, vec!["2026-06-01", "2026-06-02"]);
        assert!(r.pending.iter().all(|p| p.reason == PendingReason::New));
        assert_eq!(r.seen, dates);
    }

    #[test]
    fn boundary_date_is_exclusive() {
        let t = tmp();
        let dir = persona_dir(&t);
        write_daily(&dir, "2026-06-01", "a");
        write_daily(&dir, "2026-06-02", "b");
        let r = sweep_daily_files(&dir, &json!({}), "2026-06-02");
        assert_eq!(r.seen, vec!["2026-06-01"]);
    }

    #[test]
    fn processed_unchanged_date_is_skipped_by_mtime_and_size() {
        let t = tmp();
        let dir = persona_dir(&t);
        write_daily(&dir, "2026-06-01", "a");
        let p = pending_for_date(&dir, "2026-06-01").unwrap();
        let ledger = json!({"processed": {"2026-06-01": rec(p.mtime_ms as i64, p.size as i64, &p.hash, &["distill", "kb"])}});
        let r = sweep_daily_files(&dir, &ledger, "2026-06-02");
        assert!(r.pending.is_empty());
        assert!(r.touched.is_empty());
    }

    #[test]
    fn grown_content_is_pending_with_reason_changed() {
        let t = tmp();
        let dir = persona_dir(&t);
        write_daily(&dir, "2026-06-01", "a");
        let p0 = pending_for_date(&dir, "2026-06-01").unwrap();
        let ledger = json!({"processed": {"2026-06-01": rec(p0.mtime_ms as i64, p0.size as i64, &p0.hash, &["distill", "kb"])}});
        write_daily(&dir, "2026-06-01", "a and more");
        let r = sweep_daily_files(&dir, &ledger, "2026-06-02");
        assert_eq!(r.pending.len(), 1);
        assert_eq!(r.pending[0].reason, PendingReason::Changed);
    }

    #[test]
    fn touched_but_identical_file_is_touched_not_pending() {
        let t = tmp();
        let dir = persona_dir(&t);
        write_daily(&dir, "2026-06-01", "a");
        let p0 = pending_for_date(&dir, "2026-06-01").unwrap();
        // Same hash, stale mtime/size in the ledger (as if touched).
        let ledger = json!({"processed": {"2026-06-01": rec(1, 1, &p0.hash, &["distill", "kb"])}});
        let r = sweep_daily_files(&dir, &ledger, "2026-06-02");
        assert!(r.pending.is_empty());
        assert_eq!(r.touched.len(), 1);
        assert_eq!(r.touched[0].date, "2026-06-01");
    }

    #[test]
    fn partial_date_is_pending_incomplete() {
        let t = tmp();
        let dir = persona_dir(&t);
        write_daily(&dir, "2026-06-01", "a");
        let p0 = pending_for_date(&dir, "2026-06-01").unwrap();
        let ledger = json!({"processed": {"2026-06-01": rec(1, 1, "zzz", &["distill"])}});
        let r = sweep_daily_files(&dir, &ledger, "2026-06-02");
        assert_eq!(r.pending.len(), 1);
        assert_eq!(r.pending[0].reason, PendingReason::Incomplete);
        let _ = p0;
    }

    #[test]
    fn non_daily_files_and_missing_dir_are_ignored() {
        let t = tmp();
        let dir = persona_dir(&t);
        fs::write(dir.join("memory").join("notes.md"), "x").unwrap();
        fs::write(dir.join("memory").join("2026-06-01.md.bak"), "x").unwrap();
        assert!(sweep_daily_files(&dir, &json!({}), "2026-06-02")
            .pending
            .is_empty());
        let empty = t.path().join("nope");
        assert_eq!(
            sweep_daily_files(&empty, &json!({}), "2026-06-02"),
            SweepResult::default()
        );
    }

    #[test]
    fn pending_for_date_ignores_ledger_and_returns_none_when_missing() {
        let t = tmp();
        let dir = persona_dir(&t);
        write_daily(&dir, "2026-06-01", "hello");
        let p = pending_for_date(&dir, "2026-06-01").unwrap();
        assert_eq!(p.reason, PendingReason::New);
        assert_eq!(p.size, 5);
        assert_eq!(p.hash.len(), 64);
        assert!(pending_for_date(&dir, "2026-06-02").is_none());
    }

    #[test]
    fn date_record_status_ok_partial_error() {
        let p = PendingDate {
            date: "2026-06-01".into(),
            path: PathBuf::from("/x"),
            mtime_ms: 100.0,
            size: 10,
            hash: "h".into(),
            reason: PendingReason::New,
        };
        let now = js::parse_iso("2026-12-21T02:00:00.000Z").unwrap();
        let ok = date_record(&p, &["distill".into(), "kb".into()], None, now);
        assert_eq!(ok["status"], json!("ok"));
        assert_eq!(ok["completed_at"], json!("2026-12-21T02:00:00.000Z"));
        assert!(ok.get("error").is_none());
        let partial = date_record(&p, &["distill".into()], Some("boom"), now);
        assert_eq!(partial["status"], json!("partial"));
        assert_eq!(partial["error"], json!("boom"));
        let err = date_record(&p, &[], Some("boom"), now);
        assert_eq!(err["status"], json!("error"));
    }

    fn cur(pid: Option<i64>, pid_start: Option<&str>, updated: &str) -> Value {
        let mut v = json!({
            "date": "2026-06-01", "index": 1, "total": 2,
            "started_at": "2026-06-01T02:00:00.000Z",
            "updated_at": updated,
        });
        if let Some(pid) = pid {
            v["pid"] = json!(pid);
        }
        if let Some(s) = pid_start {
            v["pid_start"] = json!(s);
        }
        v
    }

    #[test]
    fn liveness_rules() {
        let now = js::parse_iso("2026-06-01T02:10:00.000Z").unwrap();
        let beat = "2026-06-01T02:05:00.000Z";
        let alive = |_: i32| true;
        let dead = |_: i32| false;
        let tok = |_: i32| Some("tok".to_string());
        let none_tok = |_: i32| None;

        assert_eq!(
            sweep_liveness(&cur(Some(42), None, beat), now, Some(&dead), None),
            SweepLiveness::Dead
        );
        assert_eq!(
            sweep_liveness(&cur(Some(42), None, beat), now, Some(&alive), None),
            SweepLiveness::Running
        );
        let stale = js::parse_iso("2026-06-01T00:00:00.000Z").unwrap();
        assert_eq!(
            sweep_liveness(
                &cur(Some(42), None, "2026-05-31T23:00:00.000Z"),
                stale,
                Some(&alive),
                None
            ),
            SweepLiveness::Stalled
        );
        assert_eq!(
            sweep_liveness(&cur(None, None, beat), now, Some(&dead), None),
            SweepLiveness::Running
        );
        assert_eq!(
            sweep_liveness(&cur(None, None, "not a date"), now, None, None),
            SweepLiveness::Stalled
        );
        assert_eq!(
            sweep_liveness(
                &cur(Some(42), Some("old"), beat),
                now,
                Some(&alive),
                Some(&tok)
            ),
            SweepLiveness::Dead
        );
        assert_eq!(
            sweep_liveness(
                &cur(Some(42), Some("tok"), beat),
                now,
                Some(&alive),
                Some(&tok)
            ),
            SweepLiveness::Running
        );
        assert_eq!(
            sweep_liveness(
                &cur(Some(42), Some("old"), beat),
                now,
                Some(&alive),
                Some(&none_tok)
            ),
            SweepLiveness::Running
        );
    }

    #[test]
    fn health_nothing_pending_ok() {
        let t = tmp();
        let dir = persona_dir(&t);
        let now = js::parse_iso("2026-06-02T00:00:00.000Z").unwrap();
        let h = nightly_health(&dir, now, None, None);
        assert_eq!(h.status, NightlyHealthStatus::Ok);
        assert_eq!(h.detail, "nothing pending");
        let state =
            json!({"last_run": "2026-06-01T02:00:00.000Z", "last_status": "ok", "processed": {}});
        let h = nightly_health(&dir, now, Some(&state), None);
        assert_eq!(
            h.detail,
            "nothing pending (last sweep 2026-06-01T02:00:00.000Z)"
        );
    }

    #[test]
    fn health_pending_warning_and_stagnant_error() {
        let t = tmp();
        let dir = persona_dir(&t);
        write_daily(&dir, "2026-06-01", "a");
        let now = js::parse_iso("2026-06-02T12:00:00.000Z").unwrap();
        let h = nightly_health(&dir, now, None, None);
        assert_eq!(h.status, NightlyHealthStatus::Warning);
        assert_eq!(h.detail, "1 date pending (oldest 2026-06-01)");
        assert_eq!(h.backlog, 1);
        assert_eq!(h.oldest_pending.as_deref(), Some("2026-06-01"));

        let state = json!({"last_run": "2026-06-01T02:00:00.000Z"});
        let h = nightly_health(&dir, now, Some(&state), None);
        assert_eq!(h.status, NightlyHealthStatus::Error);
        assert_eq!(
            h.detail,
            "1 date pending, no sweep since 2026-06-01T02:00:00.000Z"
        );
        assert_eq!(h.last_run.as_deref(), Some("2026-06-01T02:00:00.000Z"));
    }

    #[test]
    fn health_in_flight_running_and_dead() {
        let t = tmp();
        let dir = persona_dir(&t);
        let now = js::parse_iso("2026-06-01T02:10:00.000Z").unwrap();
        let state = json!({"current": cur(Some(42), None, "2026-06-01T02:05:00.000Z")});
        let alive = |_: i32| true;
        let dead = |_: i32| false;
        let h = nightly_health(&dir, now, Some(&state), Some(&alive));
        assert_eq!(h.status, NightlyHealthStatus::Running);
        assert_eq!(h.detail, "1/2 dates, on 2026-06-01");
        let h = nightly_health(&dir, now, Some(&state), Some(&dead));
        assert_eq!(h.status, NightlyHealthStatus::Error);
        assert_eq!(
            h.detail,
            "sweep died on 2026-06-01 — owner pid 42 is gone (last beat 2026-06-01T02:05:00.000Z)"
        );
        let stale_state = json!({"current": cur(Some(42), None, "2026-06-01T00:00:00.000Z")});
        let h = nightly_health(&dir, now, Some(&stale_state), Some(&alive));
        assert_eq!(
            h.detail,
            "sweep stalled on 2026-06-01 since 2026-06-01T00:00:00.000Z"
        );
    }

    #[test]
    fn health_last_sweep_errored_and_partial_warning() {
        let t = tmp();
        let dir = persona_dir(&t);
        let now = js::parse_iso("2026-06-02T00:00:00.000Z").unwrap();
        let state =
            json!({"last_status": "error", "errors": ["stage 'kb' failed"], "processed": {}});
        let h = nightly_health(&dir, now, Some(&state), None);
        assert_eq!(h.status, NightlyHealthStatus::Error);
        assert_eq!(h.detail, "last sweep errored — stage 'kb' failed");

        let state = json!({"last_status": "ok", "processed": {"2026-05-01": {"status": "partial"}, "2026-05-02": {"status": "error"}}});
        let h = nightly_health(&dir, now, Some(&state), None);
        assert_eq!(h.status, NightlyHealthStatus::Warning);
        assert_eq!(h.detail, "2 date(s) processed with errors (2026-05-02)");
    }

    #[test]
    fn stage_prompts_embed_persona_date_and_rules() {
        for stage in NightlyStage::ALL {
            let p = build_nightly_stage_prompt("omar", "2026-06-01", stage);
            assert!(p.contains("persona 'omar'"));
            assert!(p.contains("Processing date: 2026-06-01"));
            assert!(p.contains("conversation key system:nightly:2026-06-01"));
            assert!(p.contains("NEVER write to memory/2026-06-01.md"));
            assert!(p.contains("Do NOT run `phantombot memory index`"));
            assert!(!p.contains("%PERSONA%"));
            assert!(!p.contains("%TODAY%"));
        }
        let d = build_nightly_stage_prompt("omar", "2026-06-01", NightlyStage::Distill);
        assert!(d.contains("STAGE: DISTILL"));
        assert!(d.contains("database"));
        assert!(d.contains("MAINTAIN MEMORY.md"));
        let k = build_nightly_stage_prompt("omar", "2026-06-01", NightlyStage::Kb);
        assert!(k.contains("STAGE: KB"));
        assert!(k.contains("kb/"));
        let m = build_nightly_prompt("omar", "2026-06-01");
        assert!(m.contains("Run BOTH stages below"));
        assert!(m.contains("STAGE: DISTILL"));
        assert!(m.contains("STAGE: KB"));
    }

    #[test]
    fn prompt_bytes_match_the_typescript_module() {
        // sha256 of buildNightlyStagePrompt/buildNightlyPrompt from
        // src/lib/nightly.ts with persona "__PERSONA__" and today "__TODAY__".
        let hex = |s: &str| -> String {
            Sha256::digest(s.as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect()
        };
        assert_eq!(
            hex(&build_nightly_stage_prompt(
                "__PERSONA__",
                "__TODAY__",
                NightlyStage::Distill
            )),
            "4fb49e310d28882a6a025655992034bb9eea97d2b881f455ccd4cadd218204a9"
        );
        assert_eq!(
            hex(&build_nightly_stage_prompt(
                "__PERSONA__",
                "__TODAY__",
                NightlyStage::Kb
            )),
            "15157a43ca386782e3d7eee5a50dbe37dd8b69ba6b131780a8b1fb0cb3afcd12"
        );
        assert_eq!(
            hex(&build_nightly_prompt("__PERSONA__", "__TODAY__")),
            "81abf9bf3172e70f038c02118c94d9c0eca2ae50f5d162f8327f68c962ff8480"
        );
    }

    #[test]
    fn override_file_substitutes_persona_and_today() {
        let t = tmp();
        let dir = persona_dir(&t);
        fs::write(
            dir.join("nightly-prompt.md"),
            "Hi {{persona}} on {{today}} / {{persona}}",
        )
        .unwrap();
        assert_eq!(
            build_nightly_prompt_for_persona(&dir, "omar", "2026-06-01"),
            "Hi omar on 2026-06-01 / omar"
        );
        let t2 = tmp();
        let dir2 = persona_dir(&t2);
        assert_eq!(
            build_nightly_prompt_for_persona(&dir2, "omar", "2026-06-01"),
            build_nightly_prompt("omar", "2026-06-01")
        );
    }
}
