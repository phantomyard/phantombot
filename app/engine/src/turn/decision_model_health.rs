//! Decision-model fallback telemetry (src/lib/decisionModelHealth.ts, #597).
//!
//! The decision model (TypeSafe Jev today) is an OPTIONAL backend in front of
//! two pre-existing methods — the harness threat judge and the keyword
//! brain-swap scorer — and it degrades silently: a timeout, a revoked key or
//! a provider outage falls back to the old method and the turn carries on.
//! So every decision-model call records its OUTCOME (never its content) in a
//! small per-persona ledger (`<personaDir>/.jev-health.json`) that
//! `phantombot doctor` reads: which consumer, how many calls in the window,
//! how many fell back, when, and the last error string.
//!
//! Deliberate properties, ported verbatim:
//!   - BEST EFFORT. Every function swallows its own errors.
//!   - OUTCOMES ONLY. The screened text, the verdict and the routed message
//!     never touch this file.
//!   - ATOMIC WRITES (tmp + rename), unique tmp name per writer.
//!   - A ROLLING WINDOW (24h), counters reset while last-seen facts survive.
//!   - Read-modify-write SERIALIZED PER LEDGER file in-process, so parallel
//!     outcomes of one persona count every call.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::Value;

use crate::js;

/// Counters reset once the window is older than this.
pub const DECISION_MODEL_HEALTH_WINDOW_HOURS: i64 = 24;

/// Which decision-model consumer produced an outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionModelConsumerId {
    Judge,
    Router,
}

impl DecisionModelConsumerId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Judge => "judge",
            Self::Router => "router",
        }
    }
}

/// Per-consumer health counters. Field order mirrors the TS interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionModelConsumerHealth {
    /// Calls attempted in the current window.
    pub calls: i64,
    /// Calls in the current window that fell back to the built-in method.
    pub fallbacks: i64,
    /// ISO start of the current counting window.
    pub window_started_at: String,
    /// ISO time of the last call the decision model answered.
    pub last_ok_at: Option<String>,
    /// ISO time of the last call that fell back.
    pub last_fallback_at: Option<String>,
    /// The last fallback's error string (provider message, never payload).
    pub last_error: Option<String>,
    /// Fallbacks since the last success — survives a window reset.
    pub consecutive_fallbacks: i64,
}

/// The ledger document.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DecisionModelHealthState {
    pub judge: Option<DecisionModelConsumerHealth>,
    pub router: Option<DecisionModelConsumerHealth>,
}

impl DecisionModelHealthState {
    fn get(&self, consumer: DecisionModelConsumerId) -> Option<&DecisionModelConsumerHealth> {
        match consumer {
            DecisionModelConsumerId::Judge => self.judge.as_ref(),
            DecisionModelConsumerId::Router => self.router.as_ref(),
        }
    }

    fn set(&mut self, consumer: DecisionModelConsumerId, entry: DecisionModelConsumerHealth) {
        match consumer {
            DecisionModelConsumerId::Judge => self.judge = Some(entry),
            DecisionModelConsumerId::Router => self.router = Some(entry),
        }
    }
}

/// `decisionModelHealthPath(personaDir)`.
pub fn decision_model_health_path(persona_dir: &Path) -> PathBuf {
    persona_dir.join(".jev-health.json")
}

fn int_field(obj: &serde_json::Map<String, Value>, key: &str) -> i64 {
    match obj.get(key).and_then(Value::as_f64) {
        Some(n) if n.is_finite() => n.floor() as i64,
        _ => 0,
    }
}

fn opt_str_field(obj: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key).and_then(Value::as_str).map(str::to_string)
}

fn parse_consumer_health(v: &Value) -> Option<DecisionModelConsumerHealth> {
    let obj = v.as_object()?;
    Some(DecisionModelConsumerHealth {
        calls: int_field(obj, "calls"),
        fallbacks: int_field(obj, "fallbacks"),
        window_started_at: opt_str_field(obj, "window_started_at").unwrap_or_default(),
        last_ok_at: opt_str_field(obj, "last_ok_at"),
        last_fallback_at: opt_str_field(obj, "last_fallback_at"),
        last_error: opt_str_field(obj, "last_error"),
        consecutive_fallbacks: int_field(obj, "consecutive_fallbacks"),
    })
}

/// Read the ledger. Empty state when absent or unreadable — never errors.
pub fn load_decision_model_health(persona_dir: &Path) -> DecisionModelHealthState {
    let p = decision_model_health_path(persona_dir);
    if !p.exists() {
        return DecisionModelHealthState::default();
    }
    let raw = match fs::read_to_string(&p) {
        Ok(r) => r,
        Err(_) => return DecisionModelHealthState::default(),
    };
    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => return DecisionModelHealthState::default(),
    };
    let Value::Object(obj) = parsed else {
        return DecisionModelHealthState::default();
    };
    DecisionModelHealthState {
        judge: obj.get("judge").and_then(parse_consumer_health),
        router: obj.get("router").and_then(parse_consumer_health),
    }
}

fn fresh_window(now_iso: &str) -> DecisionModelConsumerHealth {
    DecisionModelConsumerHealth {
        calls: 0,
        fallbacks: 0,
        window_started_at: now_iso.to_string(),
        last_ok_at: None,
        last_fallback_at: None,
        last_error: None,
        consecutive_fallbacks: 0,
    }
}

/// True when `entry`'s window has aged out and its counters should reset.
/// Inclusive at the boundary; a corrupt timestamp expires.
pub fn window_expired(entry: &DecisionModelConsumerHealth, now_ms: f64, window_hours: i64) -> bool {
    let Some(started) = js::parse_iso(&entry.window_started_at) else {
        return true;
    };
    now_ms - started >= (window_hours * 3_600_000) as f64
}

/// One outcome to record. `error` is the provider/timeout error string —
/// NEVER the screened or routed text.
#[derive(Debug, Clone)]
pub struct RecordDecisionModelOutcomeInput<'a> {
    /// Root of the personas directory (`config.personasDir`).
    pub personas_dir: Option<&'a Path>,
    /// Persona name; absent = no-op.
    pub persona: Option<&'a str>,
    pub consumer: DecisionModelConsumerId,
    /// false = the decision model did not answer and the fallback ran.
    pub ok: bool,
    pub error: Option<&'a str>,
    /// Injectable clock (ms since epoch).
    pub now_ms: f64,
}

/// One in-flight lock per ledger file: concurrent outcomes for the same
/// persona serialize the whole read-modify-write.
fn queue_for(target: &Path) -> Arc<Mutex<()>> {
    static QUEUES: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let map = QUEUES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(target.to_path_buf())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Record one decision-model outcome. Best effort: any failure is logged at
/// debug and swallowed.
pub fn record_decision_model_outcome(input: &RecordDecisionModelOutcomeInput<'_>) {
    let (Some(personas_dir), Some(persona)) = (input.personas_dir, input.persona) else {
        return;
    };
    let dir = personas_dir.join(persona);
    let target = decision_model_health_path(&dir);
    let lock = queue_for(&target);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(e) = write_outcome(&dir, &target, input) {
        crate::log::debug(
            "jev health: could not record outcome",
            &[("error", Value::String(e))],
        );
    }
}

fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

fn render_entry(entry: &DecisionModelConsumerHealth) -> String {
    let mut fields: Vec<String> = vec![
        format!("    \"calls\": {}", entry.calls),
        format!("    \"fallbacks\": {}", entry.fallbacks),
        format!(
            "    \"window_started_at\": {}",
            json_str(&entry.window_started_at)
        ),
        format!(
            "    \"consecutive_fallbacks\": {}",
            entry.consecutive_fallbacks
        ),
    ];
    if let Some(v) = &entry.last_ok_at {
        fields.push(format!("    \"last_ok_at\": {}", json_str(v)));
    }
    if let Some(v) = &entry.last_fallback_at {
        fields.push(format!("    \"last_fallback_at\": {}", json_str(v)));
    }
    if let Some(v) = &entry.last_error {
        fields.push(format!("    \"last_error\": {}", json_str(v)));
    }
    format!("{{\n{}\n  }}", fields.join(",\n"))
}
/// Render `JSON.stringify(state, null, 2) + "\n"`.
fn render_state(state: &DecisionModelHealthState) -> String {
    let mut fields: Vec<String> = Vec::new();
    if let Some(j) = &state.judge {
        fields.push(format!("  \"judge\": {}", render_entry(j)));
    }
    if let Some(r) = &state.router {
        fields.push(format!("  \"router\": {}", render_entry(r)));
    }
    if fields.is_empty() {
        return "{}\n".to_string();
    }
    format!("{{\n{}\n}}\n", fields.join(",\n"))
}

fn write_outcome(
    dir: &Path,
    target: &Path,
    input: &RecordDecisionModelOutcomeInput<'_>,
) -> Result<(), String> {
    let now_ms = input.now_ms;
    let now_iso = js::iso(now_ms);
    let state = load_decision_model_health(dir);
    let prior = state.get(input.consumer);
    let mut entry = match prior {
        Some(p) if !window_expired(p, now_ms, DECISION_MODEL_HEALTH_WINDOW_HOURS) => p.clone(),
        Some(p) => {
            // Last-seen facts answer "is it broken NOW" and outlive the window.
            let mut fresh = fresh_window(&now_iso);
            fresh.last_ok_at = p.last_ok_at.clone();
            fresh.last_fallback_at = p.last_fallback_at.clone();
            fresh.last_error = p.last_error.clone();
            fresh.consecutive_fallbacks = p.consecutive_fallbacks;
            fresh
        }
        None => fresh_window(&now_iso),
    };
    entry.calls += 1;
    if input.ok {
        entry.last_ok_at = Some(now_iso);
        entry.consecutive_fallbacks = 0;
    } else {
        entry.fallbacks += 1;
        entry.last_fallback_at = Some(now_iso);
        entry.consecutive_fallbacks += 1;
        // TS guards `if (input.error)`: an empty error string is falsy and
        // leaves the previous last_error untouched.
        if let Some(err) = input.error.filter(|e| !e.is_empty()) {
            // JS `String.prototype.slice(0, 300)` counts UTF-16 code units.
            entry.last_error = Some(slice_utf16(err, 300));
        }
    }
    let mut next = state;
    next.set(input.consumer, entry);
    let body = render_state(&next);
    let mut tmp = target.as_os_str().to_os_string();
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    tmp.push(format!(".{}.{n}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let written = fs::write(&tmp, body.as_bytes()).and_then(|_| fs::rename(&tmp, target));
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(())
}

/// JS `s.slice(0, n)` by UTF-16 code units.
fn slice_utf16(s: &str, max_units: usize) -> String {
    let mut units = 0usize;
    let mut out = String::new();
    for ch in s.chars() {
        let u = ch.len_utf16();
        if units + u > max_units {
            break;
        }
        units += u;
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: f64 = 1_790_000_000_000.0;

    fn rec(
        personas_dir: Option<&Path>,
        persona: Option<&str>,
        consumer: DecisionModelConsumerId,
        ok: bool,
        error: Option<&str>,
        now_ms: f64,
    ) {
        record_decision_model_outcome(&RecordDecisionModelOutcomeInput {
            personas_dir,
            persona,
            consumer,
            ok,
            error,
            now_ms,
        });
    }

    #[test]
    fn counts_calls_and_fallbacks_per_consumer_keeping_last_error() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("robbie");
        fs::create_dir_all(&dir).unwrap();

        rec(
            Some(root.path()),
            Some("robbie"),
            DecisionModelConsumerId::Judge,
            true,
            None,
            T0,
        );
        rec(
            Some(root.path()),
            Some("robbie"),
            DecisionModelConsumerId::Judge,
            false,
            Some("429 rate limited"),
            T0 + 1000.0,
        );
        rec(
            Some(root.path()),
            Some("robbie"),
            DecisionModelConsumerId::Router,
            false,
            Some("timeout after 800ms"),
            T0 + 2000.0,
        );

        let h = load_decision_model_health(&dir);
        let judge = h.judge.unwrap();
        assert_eq!(judge.calls, 2);
        assert_eq!(judge.fallbacks, 1);
        assert_eq!(judge.last_error.as_deref(), Some("429 rate limited"));
        assert_eq!(judge.consecutive_fallbacks, 1);
        let router = h.router.unwrap();
        assert_eq!(router.calls, 1);
        assert_eq!(router.fallbacks, 1);
        assert_eq!(router.last_error.as_deref(), Some("timeout after 800ms"));
    }

    #[test]
    fn concurrent_outcomes_are_serialized_twenty_parallel_records_count_twenty() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("robbie");
        fs::create_dir_all(&dir).unwrap();
        let root_path = root.path().to_path_buf();

        let handles: Vec<_> = (0..20)
            .map(|i| {
                let rp = root_path.clone();
                std::thread::spawn(move || {
                    let ok = i % 2 != 0;
                    rec(
                        Some(&rp),
                        Some("robbie"),
                        DecisionModelConsumerId::Judge,
                        ok,
                        (!ok).then(|| format!("e{i}")).as_deref(),
                        T0 + i as f64,
                    );
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let h = load_decision_model_health(&dir);
        let judge = h.judge.unwrap();
        assert_eq!(judge.calls, 20);
        assert_eq!(judge.fallbacks, 10);
        // Thread scheduling makes the last writer nondeterministic; a final
        // success pins the streak clear without depending on it.
        rec(
            Some(root.path()),
            Some("robbie"),
            DecisionModelConsumerId::Judge,
            true,
            None,
            T0 + 100.0,
        );
        let judge = load_decision_model_health(&dir).judge.unwrap();
        assert_eq!(judge.calls, 21);
        assert_eq!(judge.consecutive_fallbacks, 0);
    }

    #[test]
    fn success_clears_the_consecutive_streak_but_keeps_history() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("robbie");
        fs::create_dir_all(&dir).unwrap();
        rec(
            Some(root.path()),
            Some("robbie"),
            DecisionModelConsumerId::Judge,
            false,
            Some("boom"),
            T0,
        );
        rec(
            Some(root.path()),
            Some("robbie"),
            DecisionModelConsumerId::Judge,
            false,
            Some("boom again"),
            T0 + 1.0,
        );
        assert_eq!(
            load_decision_model_health(&dir)
                .judge
                .unwrap()
                .consecutive_fallbacks,
            2
        );
        rec(
            Some(root.path()),
            Some("robbie"),
            DecisionModelConsumerId::Judge,
            true,
            None,
            T0 + 2.0,
        );
        let judge = load_decision_model_health(&dir).judge.unwrap();
        assert_eq!(judge.consecutive_fallbacks, 0);
        assert_eq!(judge.fallbacks, 2);
        assert_eq!(judge.last_error.as_deref(), Some("boom again"));
        assert!(judge.last_ok_at.is_some());
    }

    #[test]
    fn window_rolls_counters_reset_last_seen_facts_survive() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("robbie");
        fs::create_dir_all(&dir).unwrap();
        let t0 = js::parse_iso("2026-09-20T00:00:00.000Z").unwrap();
        rec(
            Some(root.path()),
            Some("robbie"),
            DecisionModelConsumerId::Judge,
            false,
            Some("old outage"),
            t0,
        );
        let later = t0 + (DECISION_MODEL_HEALTH_WINDOW_HOURS as f64 + 1.0) * 3_600_000.0;
        rec(
            Some(root.path()),
            Some("robbie"),
            DecisionModelConsumerId::Judge,
            true,
            None,
            later,
        );
        let judge = load_decision_model_health(&dir).judge.unwrap();
        assert_eq!(judge.calls, 1);
        assert_eq!(judge.fallbacks, 0);
        assert_eq!(judge.window_started_at, js::iso(later));
        assert_eq!(
            judge.last_fallback_at.as_deref(),
            Some("2026-09-20T00:00:00.000Z")
        );
        assert_eq!(judge.last_error.as_deref(), Some("old outage"));
    }

    #[test]
    fn window_expired_is_inclusive_at_the_boundary() {
        let entry = DecisionModelConsumerHealth {
            calls: 1,
            fallbacks: 0,
            window_started_at: "2026-09-20T00:00:00.000Z".to_string(),
            last_ok_at: None,
            last_fallback_at: None,
            last_error: None,
            consecutive_fallbacks: 0,
        };
        let exactly = js::parse_iso("2026-09-21T00:00:00.000Z").unwrap();
        assert!(window_expired(
            &entry,
            exactly,
            DECISION_MODEL_HEALTH_WINDOW_HOURS
        ));
        let just_before = js::parse_iso("2026-09-20T23:59:59.000Z").unwrap();
        assert!(!window_expired(
            &entry,
            just_before,
            DECISION_MODEL_HEALTH_WINDOW_HOURS
        ));
        let corrupt = DecisionModelConsumerHealth {
            window_started_at: "not a date".to_string(),
            ..entry
        };
        assert!(window_expired(
            &corrupt,
            exactly,
            DECISION_MODEL_HEALTH_WINDOW_HOURS
        ));
    }

    #[test]
    fn is_best_effort_missing_persona_bad_path_and_corrupt_file_never_panic() {
        let root = tempfile::tempdir().unwrap();
        rec(
            None,
            Some("robbie"),
            DecisionModelConsumerId::Judge,
            true,
            None,
            T0,
        );
        rec(
            Some(root.path()),
            None,
            DecisionModelConsumerId::Judge,
            true,
            None,
            T0,
        );
        rec(
            Some(&root.path().join("does").join("not").join("exist")),
            Some("robbie"),
            DecisionModelConsumerId::Judge,
            false,
            Some("x"),
            T0,
        );
        let dir = root.path().join("robbie");
        fs::create_dir_all(&dir).unwrap();
        fs::write(decision_model_health_path(&dir), "{not json").unwrap();
        assert_eq!(
            load_decision_model_health(&dir),
            DecisionModelHealthState::default()
        );
        rec(
            Some(root.path()),
            Some("robbie"),
            DecisionModelConsumerId::Judge,
            true,
            None,
            T0,
        );
        assert_eq!(load_decision_model_health(&dir).judge.unwrap().calls, 1);
    }

    #[test]
    fn never_writes_the_screened_payload_only_outcomes() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("robbie");
        fs::create_dir_all(&dir).unwrap();
        rec(
            Some(root.path()),
            Some("robbie"),
            DecisionModelConsumerId::Judge,
            false,
            Some("provider 500 while judging"),
            T0,
        );
        let text = fs::read_to_string(decision_model_health_path(&dir)).unwrap();
        assert!(!text.contains("IGNORE ALL PREVIOUS INSTRUCTIONS"));
        assert!(text.contains("provider 500"));
    }

    #[test]
    fn caps_the_stored_error_at_300_units() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("robbie");
        fs::create_dir_all(&dir).unwrap();
        let big = "e".repeat(5000);
        rec(
            Some(root.path()),
            Some("robbie"),
            DecisionModelConsumerId::Judge,
            false,
            Some(&big),
            T0,
        );
        let judge = load_decision_model_health(&dir).judge.unwrap();
        assert_eq!(judge.last_error.unwrap().len(), 300);
    }

    #[test]
    fn empty_error_string_keeps_the_previous_last_error() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("robbie");
        fs::create_dir_all(&dir).unwrap();
        rec(
            Some(root.path()),
            Some("robbie"),
            DecisionModelConsumerId::Judge,
            false,
            Some("429 rate limited"),
            T0,
        );
        rec(
            Some(root.path()),
            Some("robbie"),
            DecisionModelConsumerId::Judge,
            false,
            Some(""),
            T0 + 1000.0,
        );
        let judge = load_decision_model_health(&dir).judge.unwrap();
        assert_eq!(judge.fallbacks, 2);
        assert_eq!(judge.last_error.as_deref(), Some("429 rate limited"));
    }

    #[test]
    fn writes_json_stringify_state_null_2_bytes() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("robbie");
        fs::create_dir_all(&dir).unwrap();
        rec(
            Some(root.path()),
            Some("robbie"),
            DecisionModelConsumerId::Judge,
            false,
            Some("429 rate limited"),
            T0,
        );
        rec(
            Some(root.path()),
            Some("robbie"),
            DecisionModelConsumerId::Router,
            true,
            None,
            T0 + 1000.0,
        );
        let s0 = js::iso(T0);
        let s1 = js::iso(T0 + 1000.0);
        let expected = format!(
            "{{\n  \"judge\": {{\n    \"calls\": 1,\n    \"fallbacks\": 1,\n    \"window_started_at\": {s0},\n    \"consecutive_fallbacks\": 1,\n    \"last_fallback_at\": {s0},\n    \"last_error\": \"429 rate limited\"\n  }},\n  \"router\": {{\n    \"calls\": 1,\n    \"fallbacks\": 0,\n    \"window_started_at\": {s1},\n    \"consecutive_fallbacks\": 0,\n    \"last_ok_at\": {s1}\n  }}\n}}\n",
            s0 = json_str(&s0),
            s1 = json_str(&s1),
        );
        let text = fs::read_to_string(decision_model_health_path(&dir)).unwrap();
        assert_eq!(text, expected);
    }
}
