//! Outage hold-notification window (src/lib/holdNotifyWindow.ts, #665).
//!
//! A screen nobody answered holds every untrusted turn and notifies the
//! principal. During a full judge outage each autonomous turn would produce
//! its own near-identical ping, so the outage-hold NOTIFICATIONS are batched
//! per persona: at most one per [`HOLD_NOTIFY_WINDOW_MS`], its header carrying
//! the count of holds it stands for. The holds themselves are untouched —
//! the screener records and grounds every one of them; only the ping waits.
//!
//! State is a small JSON file per persona (`<personaDir>/.hold-notify.json`):
//! outcomes only — counts and timestamps, never untrusted text. Reads are
//! best-effort (a corrupt ledger reads as empty state = fresh outage = an
//! alert); WRITE failures propagate, so the screener fails toward notifying.
//! Every read-modify-write is serialized per ledger file in-process and the
//! write is atomic (tmp + rename). The alert window commits in two phases:
//! `record_outage_hold` decides and hands out a `seq`; after delivery the
//! caller settles with `confirm_alert_delivered` (delivered, covers a
//! cumulative high-water mark) or `note_alert_delivery_failed` (retry next).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::Value;

use crate::js;

/// At most one outage-hold notification per persona per window.
pub const HOLD_NOTIFY_WINDOW_MS: i64 = 60 * 60 * 1000;

/// The ledger (all fields optional as in TS; absent = unset).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HoldNotifyState {
    /// True while the current "nobody answered" streak is open.
    pub outage_ongoing: bool,
    /// ISO time the last outage alert was decided (window anchor).
    pub last_notified_at: Option<String>,
    /// Outage holds not yet covered by a delivered alert.
    pub suppressed: i64,
    /// High-water mark of holds covered by delivered alerts (monotonic).
    pub covered_holds: Option<i64>,
    /// Last alert generation handed out (bumped on every notify decision).
    pub alert_seq: Option<i64>,
    /// Highest generation whose delivery failed, not yet covered.
    pub failed_seq: Option<i64>,
    /// Highest generation confirmed delivered.
    pub settled_seq: Option<i64>,
}

/// The batch decision for ONE outage hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutageHoldDecision {
    /// True → the caller sends the notification for this hold; false → suppress.
    pub notify: bool,
    /// How many outage holds the notification stands for (>= 1 when notify).
    pub count: i64,
    /// The alert generation to settle with (present only when notify).
    pub seq: Option<i64>,
    /// Cumulative count of outage holds covered once this alert delivers.
    pub covers: Option<i64>,
}

/// `holdNotifyPath(personaDir)`.
pub fn hold_notify_path(persona_dir: &Path) -> PathBuf {
    persona_dir.join(".hold-notify.json")
}

/// JS `typeof v === "number" && Number.isFinite(v) && v > 0 ? Math.floor(v)`.
fn positive_int(value: Option<&Value>) -> Option<i64> {
    let n = value?.as_f64()?;
    if n.is_finite() && n > 0.0 {
        Some(n.floor() as i64)
    } else {
        None
    }
}

/// Read the ledger. Empty state when absent or unreadable — never errors.
pub fn load_hold_notify_state(persona_dir: &Path) -> HoldNotifyState {
    let p = hold_notify_path(persona_dir);
    if !p.exists() {
        return HoldNotifyState::default();
    }
    let raw = match fs::read_to_string(&p) {
        Ok(r) => r,
        Err(_) => return HoldNotifyState::default(),
    };
    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => return HoldNotifyState::default(),
    };
    let Value::Object(obj) = parsed else {
        return HoldNotifyState::default();
    };
    let last_notified_at = obj
        .get("lastNotifiedAt")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let suppressed = match obj.get("suppressed").and_then(Value::as_f64) {
        Some(n) if n.is_finite() => (n.floor() as i64).max(0),
        _ => 0,
    };
    HoldNotifyState {
        outage_ongoing: obj.get("outageOngoing").and_then(Value::as_bool) == Some(true),
        last_notified_at,
        suppressed,
        covered_holds: positive_int(obj.get("coveredHolds")),
        alert_seq: positive_int(obj.get("alertSeq")),
        failed_seq: positive_int(obj.get("failedSeq")),
        settled_seq: positive_int(obj.get("settledSeq")),
    }
}

/// One in-flight lock per ledger file: every read-modify-write runs under it
/// so concurrent holds of one persona serialize the whole decision. A failure
/// releases the lock for the next caller.
fn queue_for(target: &Path) -> Arc<Mutex<()>> {
    static QUEUES: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let map = QUEUES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(target.to_path_buf())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

fn run_exclusive<T>(
    persona_dir: &Path,
    f: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let lock = queue_for(&hold_notify_path(persona_dir));
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    f()
}

/// Field orders matching each `JSON.stringify` literal in the TS file.
const ORDER_LOAD: &[&str] = &[
    "outageOngoing",
    "suppressed",
    "lastNotifiedAt",
    "coveredHolds",
    "alertSeq",
    "failedSeq",
    "settledSeq",
];
const ORDER_NOTIFY_LITERAL: &[&str] = &[
    "outageOngoing",
    "suppressed",
    "lastNotifiedAt",
    "alertSeq",
    "coveredHolds",
    "settledSeq",
];
const ORDER_CONFIRM: &[&str] = &[
    "outageOngoing",
    "suppressed",
    "lastNotifiedAt",
    "alertSeq",
    "settledSeq",
    "coveredHolds",
    "failedSeq",
];

/// Render `JSON.stringify(state, null, 2) + "\n"` with the given field order.
fn render_state(state: &HoldNotifyState, order: &[&str]) -> String {
    let mut fields: Vec<String> = Vec::new();
    for name in order {
        let value = match *name {
            "outageOngoing" => format!("{}", state.outage_ongoing),
            "suppressed" => state.suppressed.to_string(),
            "lastNotifiedAt" => match &state.last_notified_at {
                Some(s) => serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string()),
                None => continue,
            },
            "coveredHolds" => match state.covered_holds {
                Some(n) => n.to_string(),
                None => continue,
            },
            "alertSeq" => match state.alert_seq {
                Some(n) => n.to_string(),
                None => continue,
            },
            "failedSeq" => match state.failed_seq {
                Some(n) => n.to_string(),
                None => continue,
            },
            "settledSeq" => match state.settled_seq {
                Some(n) => n.to_string(),
                None => continue,
            },
            _ => continue,
        };
        fields.push(format!("  \"{name}\": {value}"));
    }
    if fields.is_empty() {
        return "{}\n".to_string();
    }
    format!("{{\n{}\n}}\n", fields.join(",\n"))
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Atomic write (tmp + rename). Errors propagate: the caller must know the
/// ledger did not move so it can fail toward notifying.
fn write_state(persona_dir: &Path, next: &HoldNotifyState, order: &[&str]) -> Result<(), String> {
    let target = hold_notify_path(persona_dir);
    let mut tmp = target.into_os_string();
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    tmp.push(format!(".{}.{n}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let target = hold_notify_path(persona_dir);
    let body = render_state(next, order);
    let written = fs::write(&tmp, body.as_bytes()).and_then(|_| fs::rename(&tmp, &target));
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        crate::log::debug(
            "hold-notify: could not write ledger",
            &[
                ("path", Value::String(target.display().to_string())),
                ("error", Value::String(e.to_string())),
            ],
        );
        return Err(e.to_string());
    }
    Ok(())
}

/// Record one outage hold ("screening was unavailable") and decide whether
/// THIS hold's notification goes out.
///
/// Notify when the outage streak is new, the window has expired since the
/// last alert, or a decided alert failed to deliver (retry). Otherwise
/// suppress: the hold is counted and the caller closes the episode locally.
/// Write failures return `Err`: uncertainty fails toward notifying.
pub fn record_outage_hold(persona_dir: &Path, now_ms: i64) -> Result<OutageHoldDecision, String> {
    run_exclusive(persona_dir, || {
        let state = load_hold_notify_state(persona_dir);
        let window_expired = match state.last_notified_at.as_deref().and_then(js::parse_iso) {
            Some(last) => now_ms - last as i64 >= HOLD_NOTIFY_WINDOW_MS,
            None => true,
        };
        let fresh_outage = !state.outage_ongoing;
        let notify = fresh_outage || window_expired || state.failed_seq.is_some();
        let count = state.suppressed + 1;

        if !notify {
            let next = HoldNotifyState {
                suppressed: count,
                ..state
            };
            write_state(persona_dir, &next, ORDER_LOAD)?;
            return Ok(OutageHoldDecision {
                notify: false,
                count,
                seq: None,
                covers: None,
            });
        }

        let seq = state.alert_seq.unwrap_or(0) + 1;
        let covered_holds = state.covered_holds.unwrap_or(0);
        let next = HoldNotifyState {
            outage_ongoing: true,
            last_notified_at: Some(js::iso(now_ms as f64)),
            suppressed: count,
            covered_holds: (covered_holds > 0).then_some(covered_holds),
            alert_seq: Some(seq),
            failed_seq: None,
            settled_seq: state.settled_seq,
        };
        write_state(persona_dir, &next, ORDER_NOTIFY_LITERAL)?;
        Ok(OutageHoldDecision {
            notify: true,
            count,
            seq: Some(seq),
            covers: Some(covered_holds + count),
        })
    })
}

/// The alert with generation `seq` went out: cover the holds it stood for.
/// Settlement is a high-water mark (`covers` is the decision's cumulative
/// total), so overlapping deliveries settle safely in either order. A settle
/// for a generation already settled is moot and writes nothing.
pub fn confirm_alert_delivered(persona_dir: &Path, seq: i64, covers: i64) -> Result<(), String> {
    run_exclusive(persona_dir, || {
        let state = load_hold_notify_state(persona_dir);
        if seq <= state.settled_seq.unwrap_or(0) {
            return Ok(());
        }
        let covered = state.covered_holds.unwrap_or(0).max(covers.max(0));
        let suppressed = (state.suppressed - (covered - state.covered_holds.unwrap_or(0))).max(0);
        let next = HoldNotifyState {
            outage_ongoing: state.outage_ongoing,
            last_notified_at: state.last_notified_at.clone(),
            suppressed,
            covered_holds: (covered > 0).then_some(covered),
            alert_seq: Some(state.alert_seq.unwrap_or(0).max(seq)),
            failed_seq: match state.failed_seq {
                Some(f) if seq < f => Some(f),
                _ => None,
            },
            settled_seq: Some(state.settled_seq.unwrap_or(0).max(seq)),
        };
        write_state(persona_dir, &next, ORDER_CONFIRM)
    })
}

/// The decided alert `seq` did NOT reach the principal. Keep its count
/// pending and make the next hold retry it. A failure a later delivered alert
/// already covered is moot and writes nothing.
pub fn note_alert_delivery_failed(persona_dir: &Path, seq: i64) -> Result<(), String> {
    run_exclusive(persona_dir, || {
        let state = load_hold_notify_state(persona_dir);
        if seq <= state.settled_seq.unwrap_or(0) {
            return Ok(());
        }
        let next = HoldNotifyState {
            failed_seq: Some(state.failed_seq.unwrap_or(0).max(seq)),
            ..state
        };
        write_state(persona_dir, &next, ORDER_LOAD)
    })
}

/// A screen ANSWERED — close an open outage streak so the first hold of the
/// next outage notifies immediately. No-op (no write) when nothing is open.
pub fn note_screening_reachable(persona_dir: &Path) -> Result<(), String> {
    run_exclusive(persona_dir, || {
        let state = load_hold_notify_state(persona_dir);
        if !state.outage_ongoing {
            return Ok(());
        }
        let next = HoldNotifyState {
            outage_ongoing: false,
            ..state
        };
        write_state(persona_dir, &next, ORDER_LOAD)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_790_000_000_000;

    #[test]
    fn first_hold_notifies_and_next_hold_inside_window_is_suppressed() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let first = record_outage_hold(d, T0).unwrap();
        assert!(first.notify);
        assert_eq!(first.count, 1);
        assert_eq!(first.seq, Some(1));
        assert_eq!(first.covers, Some(1));

        let second = record_outage_hold(d, T0 + 60_000).unwrap();
        assert!(!second.notify);
        assert_eq!(second.count, 2);
        assert_eq!(second.seq, None);
        assert_eq!(second.covers, None);

        let state = load_hold_notify_state(d);
        assert!(state.outage_ongoing);
        assert_eq!(state.suppressed, 2);
        assert_eq!(state.alert_seq, Some(1));
        assert_eq!(state.covered_holds, None);
        assert_eq!(
            state.last_notified_at.as_deref(),
            Some(js::iso(T0 as f64).as_str())
        );
    }

    #[test]
    fn window_expiry_notifies_with_the_pending_count() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        record_outage_hold(d, T0).unwrap();
        confirm_alert_delivered(d, 1, 1).unwrap();
        assert!(!record_outage_hold(d, T0 + 3_599_999).unwrap().notify);
        let due = record_outage_hold(d, T0 + 3_600_000).unwrap();
        assert!(due.notify);
        assert_eq!(due.count, 2);
        assert_eq!(due.seq, Some(2));
        // covers = already covered (1) + this batch (2).
        assert_eq!(due.covers, Some(3));
    }

    #[test]
    fn failed_alert_is_retried_and_consumes_the_marker() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let first = record_outage_hold(d, T0).unwrap();
        assert_eq!(first.seq, Some(1));
        note_alert_delivery_failed(d, 1).unwrap();
        assert_eq!(load_hold_notify_state(d).failed_seq, Some(1));

        let retry = record_outage_hold(d, T0 + 1000).unwrap();
        assert!(retry.notify);
        assert_eq!(retry.seq, Some(2));
        assert_eq!(retry.count, 2);
        assert_eq!(retry.covers, Some(2));
        let state = load_hold_notify_state(d);
        assert_eq!(state.failed_seq, None);
        assert_eq!(state.alert_seq, Some(2));
    }

    #[test]
    fn confirm_settles_high_water_mark_and_clears_old_failures() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        record_outage_hold(d, T0).unwrap();
        record_outage_hold(d, T0 + 1000).unwrap(); // suppressed -> 2
        confirm_alert_delivered(d, 1, 2).unwrap();
        let state = load_hold_notify_state(d);
        assert_eq!(state.suppressed, 0);
        assert_eq!(state.covered_holds, Some(2));
        assert_eq!(state.settled_seq, Some(1));
        assert_eq!(state.alert_seq, Some(1));

        // A late duplicate settle for the same generation is moot.
        confirm_alert_delivered(d, 1, 2).unwrap();
        assert_eq!(load_hold_notify_state(d), state);
    }

    #[test]
    fn overlapping_deliveries_settle_safely_in_either_order() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        // Hand-write a mid-flight state: seq 1 settled with coveredHolds 2,
        // seq 2 decided (covers would be 5) with 4 suppressed and a seq-2
        // failure marker.
        fs::write(
            hold_notify_path(d),
            "{\n  \"outageOngoing\": true,\n  \"suppressed\": 4,\n  \"lastNotifiedAt\": \"2026-12-21T00:00:00.000Z\",\n  \"coveredHolds\": 2,\n  \"alertSeq\": 2,\n  \"failedSeq\": 2,\n  \"settledSeq\": 1\n}\n",
        )
        .unwrap();
        confirm_alert_delivered(d, 2, 5).unwrap();
        let state = load_hold_notify_state(d);
        assert_eq!(state.suppressed, 1);
        assert_eq!(state.covered_holds, Some(5));
        assert_eq!(state.settled_seq, Some(2));
        assert_eq!(state.alert_seq, Some(2));
        assert_eq!(state.failed_seq, None);

        // A failure note for the now-settled generation is ignored.
        note_alert_delivery_failed(d, 2).unwrap();
        assert_eq!(load_hold_notify_state(d), state);

        // Confirm below a higher failedSeq keeps the failure marker.
        let dir2 = tempfile::tempdir().unwrap();
        let d2 = dir2.path();
        fs::write(
            hold_notify_path(d2),
            "{\"outageOngoing\":true,\"suppressed\":1,\"coveredHolds\":1,\"alertSeq\":2,\"failedSeq\":2,\"settledSeq\":0}",
        )
        .unwrap();
        confirm_alert_delivered(d2, 1, 1).unwrap();
        assert_eq!(load_hold_notify_state(d2).failed_seq, Some(2));
    }

    #[test]
    fn reachable_closes_the_streak_so_the_next_outage_notifies_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        record_outage_hold(d, T0).unwrap();
        record_outage_hold(d, T0 + 1000).unwrap();
        note_screening_reachable(d).unwrap();
        let state = load_hold_notify_state(d);
        assert!(!state.outage_ongoing);
        assert_eq!(state.suppressed, 2);

        let next = record_outage_hold(d, T0 + 5_000).unwrap();
        assert!(next.notify);
        assert_eq!(next.count, 3);
        assert_eq!(next.seq, Some(2));
        assert_eq!(next.covers, Some(3));
    }

    #[test]
    fn reachable_is_a_no_op_when_nothing_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        note_screening_reachable(d).unwrap();
        assert!(!hold_notify_path(d).exists());
    }

    #[test]
    fn corrupt_ledger_reads_as_empty_state_and_notifies() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        fs::write(hold_notify_path(d), "{not json").unwrap();
        assert_eq!(load_hold_notify_state(d), HoldNotifyState::default());
        let decision = record_outage_hold(d, T0).unwrap();
        assert!(decision.notify);
        assert_eq!(decision.count, 1);
    }

    #[test]
    fn write_failure_propagates() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("no-such-persona");
        assert!(record_outage_hold(&missing, T0).is_err());
        // No temp file leaked into the parent either.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn concurrent_holds_serialize_to_one_alert() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_path_buf();
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let d = d.clone();
                std::thread::spawn(move || record_outage_hold(&d, T0).unwrap())
            })
            .collect();
        let results: Vec<OutageHoldDecision> =
            handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| r.notify).count(), 1);
        let max_count = results.iter().map(|r| r.count).max().unwrap();
        assert_eq!(max_count, 8);
        let state = load_hold_notify_state(&d);
        assert_eq!(state.suppressed, 8);
        assert_eq!(state.alert_seq, Some(1));
    }
}
