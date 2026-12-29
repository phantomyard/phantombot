//! The read side of `lib/turnRegistry.ts` (#404): which turns are running.
//!
//! Reading prunes, as it does in TypeScript: a record that is not JSON, has
//! no numeric `pid` or string `persona`, or finished (or started, if it never
//! finished) over two hours ago and is not running, is deleted.

use crate::{js, liveness, paths};
use serde_json::Value;
use std::path::PathBuf;

pub const MAX_TURN_LIFETIME_MS: f64 = 60.0 * 60.0 * 1000.0;
const RETENTION_MS: f64 = 2.0 * 60.0 * 60.0 * 1000.0;

/// On unless `PHANTOMBOT_TURN_REGISTRY` says off (`NODE_ENV` is ignored, as in
/// every compiled engine; see `workspace_lock::locks_enabled`).
pub fn enabled() -> bool {
    js::toggle("PHANTOMBOT_TURN_REGISTRY", true)
}

pub fn default_dir() -> PathBuf {
    paths::host_location("PHANTOMBOT_TURN_REGISTRY_DIR", || {
        paths::xdg_state_home().join("phantombot").join("turns")
    })
}

/// `isRunning`.
pub fn is_running(record: &Value, now: f64) -> bool {
    if js::truthy(record.get("finished_at")) {
        return false;
    }
    if let Some(started) = js::date_parse(record.get("started_at")) {
        if now - started > MAX_TURN_LIFETIME_MS {
            return false;
        }
    }
    liveness::is_same_process(record.get("pid"), record.get("pid_start"))
}

fn is_expired(record: &Value, now: f64, running: bool) -> bool {
    if running {
        return false;
    }
    let stamp = match record.get("finished_at") {
        Some(Value::Null) | None => record.get("started_at"),
        some => some,
    };
    match js::date_parse(stamp) {
        None => true,
        Some(t) => now - t > RETENTION_MS,
    }
}

pub struct Snapshot {
    pub running: Vec<Value>,
    pub recent: Vec<Value>,
}

/// `readRegistry`.
pub fn read(dir: &std::path::Path, now: f64) -> Snapshot {
    let mut snap = Snapshot {
        running: vec![],
        recent: vec![],
    };
    if !enabled() {
        return snap;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return snap;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".json") {
            continue;
        }
        let path = paths::join(dir, &name);
        let parsed = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
        let Some(record) = parsed.filter(|r| {
            r.get("pid").is_some_and(Value::is_number)
                && r.get("persona").is_some_and(Value::is_string)
        }) else {
            let _ = std::fs::remove_file(&path);
            continue;
        };
        let live = is_running(&record, now);
        if is_expired(&record, now, live) {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        if live {
            snap.running.push(record);
        } else {
            snap.recent.push(record);
        }
    }
    // TS readRegistry sorts both lists newest-first (started_at).
    let newest_first = |a: &Value, b: &Value| {
        let ta = js::date_parse(a.get("started_at")).unwrap_or(f64::NAN);
        let tb = js::date_parse(b.get("started_at")).unwrap_or(f64::NAN);
        // NaN sorts as 0 in JS `NaN ? NaN : NaN` comparisons -> keep stable order.
        let (ta, tb) = (
            if ta.is_nan() { 0.0 } else { ta },
            if tb.is_nan() { 0.0 } else { tb },
        );
        tb.partial_cmp(&ta).unwrap_or(std::cmp::Ordering::Equal)
    };
    snap.running.sort_by(newest_first);
    snap.recent.sort_by(newest_first);
    snap
}

// ---------------------------------------------------------------------------
// Write side: register a turn, release it, and the sibling notice the turn
// orchestrator injects (#391). `registerTurn` / `siblingTurns` /
// `siblingNotice`.
// ---------------------------------------------------------------------------

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// `TurnOutcome.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeStatus {
    Succeeded,
    Failed,
    Cancelled,
}

impl OutcomeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            OutcomeStatus::Succeeded => "succeeded",
            OutcomeStatus::Failed => "failed",
            OutcomeStatus::Cancelled => "cancelled",
        }
    }
}

/// `TurnOutcome`: how the turn ended, written on release.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnOutcome {
    pub status: OutcomeStatus,
    pub error: Option<String>,
    pub exit_code: Option<i32>,
    pub signal_code: Option<String>,
    pub stderr_tail: Vec<String>,
}

impl TurnOutcome {
    pub fn succeeded() -> Self {
        TurnOutcome {
            status: OutcomeStatus::Succeeded,
            error: None,
            exit_code: None,
            signal_code: None,
            stderr_tail: vec![],
        }
    }
    pub fn failed(error: impl Into<String>) -> Self {
        TurnOutcome {
            status: OutcomeStatus::Failed,
            error: Some(error.into()),
            exit_code: None,
            signal_code: None,
            stderr_tail: vec![],
        }
    }
    pub fn cancelled() -> Self {
        TurnOutcome {
            status: OutcomeStatus::Cancelled,
            error: None,
            exit_code: None,
            signal_code: None,
            stderr_tail: vec![],
        }
    }
}

/// JS `\s` (ECMAScript whitespace: every Unicode space except U+0085, plus
/// U+FEFF), matching `js::trim`.
fn is_js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}'
}

/// `error.replace(/\s+/g, " ").trim().slice(0, max)` in UTF-16 units.
fn clean_error(error: &str, max: usize) -> String {
    let collapsed: String = {
        let mut out = String::with_capacity(error.len());
        let mut in_space = false;
        for c in error.chars() {
            if is_js_space(c) {
                if !in_space {
                    out.push(' ');
                    in_space = true;
                }
            } else {
                out.push(c);
                in_space = false;
            }
        }
        out
    };
    let trimmed = js::trim(&collapsed);
    crate::tasks::format::utf16_prefix(trimmed, max)
}

/// `writeRecord`: tmp+rename so a concurrent reader never sees half a file.
fn write_record(dir: &Path, record: &Value) {
    if let Err(e) = std::fs::create_dir_all(dir) {
        crate::log::debug(
            "turnRegistry: register failed",
            &[("error", Value::String(e.to_string()))],
        );
        return;
    }
    let id = record.get("id").and_then(Value::as_str).unwrap_or_default();
    let final_path = dir.join(format!("{id}.json"));
    let tmp_path = dir.join(format!("{id}.json.{}.tmp", std::process::id()));
    if let Ok(body) = serde_json::to_string(record) {
        if std::fs::write(&tmp_path, body).is_ok()
            && std::fs::rename(&tmp_path, &final_path).is_ok()
        {
            return;
        }
        let _ = std::fs::remove_file(&tmp_path);
    }
    crate::log::debug(
        "turnRegistry: register failed",
        &[("error", Value::String("write failed".into()))],
    );
}

/// `TurnHandle`: the id plus an idempotent `release`.
pub struct TurnHandle {
    pub id: String,
    dir: Option<PathBuf>,
    record: Value,
    released: AtomicBool,
}

impl TurnHandle {
    /// `release()`: mark the turn finished. Idempotent, never throws.
    pub fn release(&self, outcome: Option<&TurnOutcome>) {
        self.release_at(outcome, js::now_ms());
    }

    /// `release()` with an injected clock (tests).
    pub fn release_at(&self, outcome: Option<&TurnOutcome>, now_ms: f64) {
        if self.released.swap(true, Ordering::SeqCst) {
            return;
        }
        let Some(dir) = self.dir.as_deref() else {
            return;
        };
        let mut next = self.record.clone();
        if let Some(obj) = next.as_object_mut() {
            obj.insert("finished_at".into(), Value::String(js::iso(now_ms)));
            if let Some(o) = outcome {
                obj.insert("status".into(), Value::String(o.status.as_str().into()));
                if let Some(err) = &o.error {
                    obj.insert("error".into(), Value::String(clean_error(err, 1_000)));
                }
                if let Some(code) = o.exit_code {
                    obj.insert("exit_code".into(), Value::from(code));
                }
                if let Some(sig) = &o.signal_code {
                    obj.insert("signal".into(), Value::String(sig.clone()));
                }
                if !o.stderr_tail.is_empty() {
                    let start = o.stderr_tail.len().saturating_sub(20);
                    obj.insert(
                        "stderr_tail".into(),
                        Value::Array(
                            o.stderr_tail[start..]
                                .iter()
                                .cloned()
                                .map(Value::String)
                                .collect(),
                        ),
                    );
                }
            }
        }
        write_record(dir, &next);
    }
}

/// `registerTurn`. `dir` defaults to [`default_dir`]; `now_ms` defaults to
/// wall clock. Never fails: a registry failure degrades to no visibility.
///
/// The id is always minted (the orchestrator needs one even when the
/// registry is off, as in TypeScript).
pub fn register(
    persona: &str,
    conversation: &str,
    origin: &str,
    dir: Option<&Path>,
    now_ms: Option<f64>,
) -> TurnHandle {
    register_turn(persona, conversation, origin, false, dir, now_ms)
}

/// Whether the running turn `id` was started by the principal's own message.
/// Unknown (registry off, record gone, turn over) is no.
pub fn by_principal(dir: &Path, id: &str, now: f64) -> bool {
    if id.is_empty() || id.contains(['/', '\\', '.']) {
        return false;
    }
    std::fs::read_to_string(dir.join(format!("{id}.json")))
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .is_some_and(|r| r.get("by_principal") == Some(&Value::Bool(true)) && is_running(&r, now))
}

/// [`register`], saying whether the principal himself started the turn.
pub fn register_turn(
    persona: &str,
    conversation: &str,
    origin: &str,
    by_principal: bool,
    dir: Option<&Path>,
    now_ms: Option<f64>,
) -> TurnHandle {
    let id = crate::memory::store::random_uuid();
    if !enabled() {
        return TurnHandle {
            id,
            dir: None,
            record: Value::Null,
            released: AtomicBool::new(false),
        };
    }
    let dir = dir.map(Path::to_path_buf).unwrap_or_else(default_dir);
    let mut obj = serde_json::Map::new();
    obj.insert("id".into(), Value::String(id.clone()));
    obj.insert("persona".into(), Value::String(persona.into()));
    obj.insert("conversation".into(), Value::String(conversation.into()));
    obj.insert("origin".into(), Value::String(origin.into()));
    if by_principal {
        obj.insert("by_principal".into(), Value::Bool(true));
    }
    obj.insert("pid".into(), Value::from(std::process::id() as i64));
    if let Some(token) = liveness::self_start_token() {
        obj.insert("pid_start".into(), Value::String(token));
    }
    obj.insert(
        "started_at".into(),
        Value::String(js::iso(now_ms.unwrap_or_else(js::now_ms))),
    );
    let record = Value::Object(obj);
    write_record(&dir, &record);
    TurnHandle {
        id,
        dir: Some(dir),
        record,
        released: AtomicBool::new(false),
    }
}

/// `siblingTurns`: running turns for `persona`, excluding `self_id`.
pub fn sibling_turns(
    persona: &str,
    self_id: Option<&str>,
    dir: Option<&Path>,
    now: Option<f64>,
) -> Vec<Value> {
    let dir = dir.map(Path::to_path_buf).unwrap_or_else(default_dir);
    let snap = read(&dir, now.unwrap_or_else(js::now_ms));
    snap.running
        .into_iter()
        .filter(|r| {
            r.get("persona").and_then(Value::as_str) == Some(persona)
                && r.get("id").and_then(Value::as_str) != self_id
        })
        .collect()
}

/// `siblingNotice`: the behavioural hint injected into the prompt while a
/// sibling turn is in flight. None when there is none.
pub fn sibling_notice(siblings: &[Value]) -> Option<String> {
    if siblings.is_empty() {
        return None;
    }
    let list = siblings
        .iter()
        .map(|s| {
            let conversation = s.get("conversation").and_then(Value::as_str).unwrap_or("");
            let started = s.get("started_at").and_then(Value::as_str).unwrap_or("");
            format!("`{conversation}` (started {started})")
        })
        .collect::<Vec<_>>()
        .join(", ");
    let plural = if siblings.len() == 1 {
        "turn is"
    } else {
        "turns are"
    };
    Some(
        [
            "# Concurrent turn in progress",
            "",
            &format!("Another {plural} running for this persona right now: {list}."),
            "You cannot see its context and it cannot see yours, so you may both be",
            "working the same thing — the same git checkout, the same PR or issue, the",
            "same file — without either of you noticing.",
            "",
            "Before you take any action that CHANGES SHARED STATE (a commit, a push, a",
            "PR comment or review, a merge, an external message, an edit to a file",
            "outside this persona's own memory), assume the sibling may have already",
            "done it. Check the current state first and verify its work rather than",
            "racing it. A duplicate comment to a contributor is worse than a late one.",
            "Read-only work needs no such care — carry on.",
        ]
        .join("\n"),
    )
}

// ---------------------------------------------------------------------------
// #391 deferral: is the principal mid-conversation with this persona?
// `interactiveActivity` / `shouldDeferWake` (src/lib/turnRegistry.ts).
// ---------------------------------------------------------------------------

/// `INTERACTIVE_COOLDOWN_MS`: how long after a clean interactive finish a
/// scheduled wake still defers.
#[allow(dead_code)]
pub const INTERACTIVE_COOLDOWN_MS: f64 = 3.0 * 60.0 * 1000.0;
/// `MAX_DEFERRAL_MS`: the starvation ceiling — past it a wake runs anyway.
#[allow(dead_code)]
pub const MAX_DEFERRAL_MS: f64 = 15.0 * 60.0 * 1000.0;
const INTERACTIVE_ORIGINS: [&str; 1] = ["channel"];

#[allow(dead_code)]
pub struct InteractiveActivity {
    pub in_flight: bool,
    pub recent: bool,
    pub record: Option<Value>,
}

/// `interactiveActivity`: an interactive (channel) turn for `persona` running
/// right now, or one that finished cleanly within the cooldown. A crashed
/// entry (no `finished_at`, owner gone) earns no cooldown.
#[allow(dead_code)]
pub fn interactive_activity(
    persona: &str,
    dir: Option<&Path>,
    now: Option<f64>,
) -> InteractiveActivity {
    let now = now.unwrap_or_else(js::now_ms);
    let snap = read(dir.unwrap_or(&default_dir()), now);
    let mine = |r: &Value| {
        r.get("persona").and_then(Value::as_str) == Some(persona)
            && r.get("origin")
                .and_then(Value::as_str)
                .is_some_and(|o| INTERACTIVE_ORIGINS.contains(&o))
    };
    if let Some(live) = snap.running.iter().find(|r| mine(r)) {
        return InteractiveActivity {
            in_flight: true,
            recent: false,
            record: Some(live.clone()),
        };
    }
    let cooling = snap.recent.iter().find(|r| {
        if !mine(r) {
            return false;
        }
        let Some(finished) = r.get("finished_at").and_then(Value::as_str) else {
            return false;
        };
        match js::date_parse(Some(&Value::String(finished.into()))) {
            Some(stamp) => now - stamp <= INTERACTIVE_COOLDOWN_MS,
            None => false,
        }
    });
    if let Some(rec) = cooling {
        return InteractiveActivity {
            in_flight: false,
            recent: true,
            record: Some(rec.clone()),
        };
    }
    InteractiveActivity {
        in_flight: false,
        recent: false,
        record: None,
    }
}

/// `shouldDeferWake`: hold a due task wake back while the principal is
/// mid-conversation, up to [`MAX_DEFERRAL_MS`] past `due_at`.
#[allow(dead_code)]
pub struct DeferVerdict {
    pub defer: bool,
    pub reason: Option<&'static str>,
}

#[allow(dead_code)]
pub fn should_defer_wake(persona: &str, due_at: f64, dir: Option<&Path>, now: f64) -> DeferVerdict {
    if now - due_at >= MAX_DEFERRAL_MS {
        return DeferVerdict {
            defer: false,
            reason: None,
        };
    }
    let activity = interactive_activity(persona, dir, Some(now));
    if activity.in_flight {
        return DeferVerdict {
            defer: true,
            reason: Some("interactive turn in flight"),
        };
    }
    if activity.recent {
        return DeferVerdict {
            defer: true,
            reason: Some("interactive turn within cooldown"),
        };
    }
    DeferVerdict {
        defer: false,
        reason: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "pbot-registry-{tag}-{}-{}",
            std::process::id(),
            crate::memory::store::random_uuid()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn register_then_release_writes_outcome() {
        let dir = tmp_dir("rel");
        let started = 1_000_000.0;
        let h = register("omar", "cli:default", "channel", Some(&dir), Some(started));
        let live = read(&dir, started + 10.0);
        assert_eq!(live.running.len(), 1);
        assert_eq!(live.running[0]["id"].as_str(), Some(h.id.as_str()));
        assert_eq!(live.running[0]["origin"].as_str(), Some("channel"));

        let mut outcome = TurnOutcome::failed("  boom\n\toops  ");
        outcome.exit_code = Some(2);
        outcome.signal_code = Some("SIGKILL".into());
        outcome.stderr_tail = (0..25).map(|i| format!("line {i}")).collect();
        h.release_at(Some(&outcome), started + 20.0);
        // Idempotent: a second release does not move finished_at.
        h.release_at(Some(&TurnOutcome::succeeded()), started + 30.0);

        let after = read(&dir, started + 40.0);
        assert!(after.running.is_empty());
        assert_eq!(after.recent.len(), 1);
        let r = &after.recent[0];
        assert_eq!(r["status"].as_str(), Some("failed"));
        assert_eq!(r["error"].as_str(), Some("boom oops"));
        assert_eq!(r["exit_code"].as_i64(), Some(2));
        assert_eq!(r["signal"].as_str(), Some("SIGKILL"));
        assert_eq!(r["stderr_tail"].as_array().unwrap().len(), 20);
        assert_eq!(
            r["finished_at"].as_str(),
            Some(js::iso(started + 20.0).as_str())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sibling_turns_excludes_self_and_other_personas() {
        let dir = tmp_dir("sib");
        let now = 2_000_000.0;
        let mine = register("omar", "cli:default", "channel", Some(&dir), Some(now));
        let _other_turn = register("omar", "telegram:1", "channel", Some(&dir), Some(now + 1.0));
        let _other_persona = register("kai", "cli:default", "channel", Some(&dir), Some(now + 2.0));
        let sibs = sibling_turns("omar", Some(&mine.id), Some(&dir), Some(now + 5.0));
        assert_eq!(sibs.len(), 1);
        assert_eq!(sibs[0]["conversation"].as_str(), Some("telegram:1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sibling_notice_is_none_when_empty_and_names_conversations() {
        assert!(sibling_notice(&[]).is_none());
        let one = serde_json::json!({
            "id": "a", "conversation": "cli:default", "started_at": "2026-12-21T16:00:00.000Z"
        });
        let n = sibling_notice(&[one]).unwrap();
        assert!(n.starts_with("# Concurrent turn in progress\n\nAnother turn is running for this persona right now: `cli:default` (started 2026-12-21T16:00:00.000Z)."));
        let two = serde_json::json!({
            "id": "b", "conversation": "telegram:1", "started_at": "2026-12-21T16:00:01.000Z"
        });
        let n2 = sibling_notice(&[
            serde_json::json!({"conversation":"cli:default","started_at":"x"}),
            two,
        ])
        .unwrap();
        assert!(n2.contains("Another turns are running"));
    }

    #[test]
    fn interactive_activity_defers_in_flight_and_recent_clean_finish_only() {
        let dir = tmp_dir("defer");
        let now = 5_000_000.0;
        // No turns at all: nothing to defer to.
        assert!(!should_defer_wake("omar", now, Some(&dir), now).defer);

        // A live interactive turn defers until MAX_DEFERRAL_MS past due_at.
        let live = register("omar", "cli:default", "channel", Some(&dir), Some(now));
        let v = should_defer_wake("omar", now - 60_000.0, Some(&dir), now);
        assert!(v.defer);
        assert_eq!(v.reason, Some("interactive turn in flight"));
        // Starvation ceiling: overdue past MAX_DEFERRAL_MS runs anyway.
        let old = should_defer_wake("omar", now - MAX_DEFERRAL_MS - 1.0, Some(&dir), now);
        assert!(!old.defer);
        // Another persona's turn never defers mine.
        assert!(!should_defer_wake("kai", now - 60_000.0, Some(&dir), now).defer);
        live.release_at(None, now - 10_000.0);

        // A clean finish within the cooldown still defers...
        let v = should_defer_wake("omar", now - 60_000.0, Some(&dir), now);
        assert!(v.defer);
        assert_eq!(v.reason, Some("interactive turn within cooldown"));
        // ...but not past it.
        assert!(
            !should_defer_wake(
                "omar",
                now - 60_000.0,
                Some(&dir),
                now + INTERACTIVE_COOLDOWN_MS + 1.0
            )
            .defer
        );

        // A crashed turn (no finished_at, owner gone) earns no cooldown.
        let dead = serde_json::json!({
            "id": "crashed", "persona": "omar", "conversation": "cli:default",
            "origin": "channel", "pid": 999_999_999_i64, "pid_start": "x",
            "started_at": js::iso(now - 1000.0)
        });
        std::fs::write(dir.join("crashed.json"), dead.to_string()).unwrap();
        let _ = std::fs::remove_file(dir.join(format!("{}.json", live.id)));
        assert!(!should_defer_wake("omar", now - 60_000.0, Some(&dir), now).defer);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
