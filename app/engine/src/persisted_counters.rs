//! Persisted counters (`src/lib/persistedCounters.ts`, issue #585).
//!
//! Some facts are only visible as "how many times did X happen" — narration
//! drops (wrong-language lines the gate suppressed, held text flushed by the
//! idle race, shape rejections) and lost deliveries after the whole retry
//! ladder. The store is deliberately boring: one JSON file of flat
//! `key -> count` entries in the XDG state home, appended by anyone with a
//! fact worth keeping.
//!
//! Best-effort by contract, like the audit log: a failed read or write is
//! logged and swallowed — counting must never break or slow a turn. Bumps are
//! serialised through one process-wide lock, and the store path is captured
//! at call time (the TS #588 fix: resolving it later let a queued bump land in
//! whatever `XDG_STATE_HOME` was current when the chain flushed). The write
//! itself is temp-file + rename so a crash mid-write cannot corrupt the store;
//! serialisation is per-process, so two processes sharing the state path race
//! last-writer-wins through the rename.
//!
//! Ordering note: `BTreeMap` iterates keys alphabetically, while the TS object
//! keeps insertion order, so the file's key order differs. The parsed mapping
//! is identical.

use std::collections::BTreeMap;
use std::sync::Mutex;

/// `countersFilePath`: `<state-home>/phantombot/counters.json`.
pub fn counters_file_path() -> std::path::PathBuf {
    counters_file_path_for(&crate::paths::xdg_state_home())
}

/// `countersFilePath()` under an explicit state home (tests, and callers that
/// captured the state home before enqueuing).
pub fn counters_file_path_for(state_home: &std::path::Path) -> std::path::PathBuf {
    crate::paths::join(
        &crate::paths::join(state_home, "phantombot"),
        "counters.json",
    )
}

/// The bump queue. One lock covers read-modify-write so concurrent increments
/// cannot lose each other's updates; the lock is never held across a turn.
static CHAIN: Mutex<()> = Mutex::new(());

/// One more unit on each named key. Fire-and-forget; never panics or throws.
pub fn bump_counters(bumps: &[(&str, f64)]) {
    let path = counters_file_path();
    let guard = match CHAIN.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    apply_bumps(bumps, &path);
    drop(guard);
}

/// Snapshot of every counter, for tests and future surfacing (doctor, CLI).
pub fn read_counters() -> BTreeMap<String, f64> {
    let path = counters_file_path();
    let guard = match CHAIN.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    let out = parse_file(&path);
    drop(guard);
    out
}

fn apply_bumps(bumps: &[(&str, f64)], path: &std::path::Path) {
    let mut current = parse_file(path);
    for (key, by) in bumps {
        if !by.is_finite() || *by <= 0.0 {
            continue;
        }
        *current.entry((*key).to_string()).or_insert(0.0) += *by;
    }
    let Some(parent) = path.parent() else {
        return;
    };
    if let Err(e) = std::fs::create_dir_all(parent) {
        crate::log::warn(
            "counters: mkdir failed",
            &[("error", serde_json::Value::String(e.to_string()))],
        );
        return;
    }
    let tmp = path.with_extension(format!(
        "json.{}.{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    ));
    let body = format!("{}\n", render(&current));
    if let Err(e) = std::fs::write(&tmp, body).and_then(|_| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        crate::log::warn(
            "counters: write failed",
            &[("error", serde_json::Value::String(e.to_string()))],
        );
    }
}

/// `parseFile`: a missing, non-object or unparseable store reads as empty;
/// non-number/non-finite values are dropped.
fn parse_file(path: &std::path::Path) -> BTreeMap<String, f64> {
    if !path.exists() {
        return BTreeMap::new();
    }
    let raw = match std::fs::read_to_string(path) {
        Ok(r) => r,
        Err(e) => {
            crate::log::warn(
                "counters: unreadable store, starting fresh",
                &[
                    (
                        "path",
                        serde_json::Value::String(path.display().to_string()),
                    ),
                    ("error", serde_json::Value::String(e.to_string())),
                ],
            );
            return BTreeMap::new();
        }
    };
    let parsed: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            crate::log::warn(
                "counters: unreadable store, starting fresh",
                &[
                    (
                        "path",
                        serde_json::Value::String(path.display().to_string()),
                    ),
                    ("error", serde_json::Value::String(e.to_string())),
                ],
            );
            return BTreeMap::new();
        }
    };
    let Some(obj) = parsed.as_object() else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for (k, v) in obj {
        if let Some(n) = v.as_f64() {
            if n.is_finite() {
                out.insert(k.clone(), n);
            }
        }
    }
    out
}

/// `JSON.stringify(current, null, 2)`: two-space indent, keys in map order,
/// a whole number written without a decimal point.
fn render(store: &BTreeMap<String, f64>) -> String {
    if store.is_empty() {
        return "{}".to_string();
    }
    let mut out = String::from("{\n");
    let last = store.len() - 1;
    for (i, (key, value)) in store.iter().enumerate() {
        out.push_str("  ");
        out.push_str(&serde_json::Value::String(key.clone()).to_string());
        out.push_str(": ");
        out.push_str(&render_number(*value));
        if i != last {
            out.push(',');
        }
        out.push('\n');
    }
    out.push('}');
    out
}

fn render_number(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 9_007_199_254_740_992.0 {
        format!("{}", v as i64)
    } else {
        serde_json::Number::from_f64(v)
            .map(|n| n.to_string())
            .unwrap_or_else(|| "null".to_string())
    }
}

/// A path-taking bump, used by `bump_counters` and exposed for tests and
/// callers that already resolved the store path.
pub fn bump_counters_at(bumps: &[(&str, f64)], path: &std::path::Path) {
    let guard = match CHAIN.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    apply_bumps(bumps, path);
    drop(guard);
}

/// A path-taking snapshot, for tests.
pub fn read_counters_at(path: &std::path::Path) -> BTreeMap<String, f64> {
    let guard = match CHAIN.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    let out = parse_file(path);
    drop(guard);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_path_is_under_xdg_state_home() {
        let prev = std::env::var_os("XDG_STATE_HOME");
        std::env::set_var("XDG_STATE_HOME", "/tmp/xdg-state-test");
        assert_eq!(
            counters_file_path(),
            std::path::PathBuf::from("/tmp/xdg-state-test/phantombot/counters.json")
        );
        match prev {
            Some(v) => std::env::set_var("XDG_STATE_HOME", v),
            None => std::env::remove_var("XDG_STATE_HOME"),
        }
    }

    #[test]
    fn bump_then_read_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("counters.json");
        bump_counters_at(&[("narration.drop.en.pt", 2.0)], &p);
        bump_counters_at(
            &[("narration.drop.en.pt", 1.0), ("delivery.lost.wrap", 1.0)],
            &p,
        );
        let got = read_counters_at(&p);
        assert_eq!(got.get("narration.drop.en.pt"), Some(&3.0));
        assert_eq!(got.get("delivery.lost.wrap"), Some(&1.0));
    }

    #[test]
    fn non_finite_and_non_positive_bumps_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("counters.json");
        bump_counters_at(
            &[
                ("zero", 0.0),
                ("neg", -4.0),
                ("nan", f64::NAN),
                ("inf", f64::INFINITY),
                ("ok", 1.0),
            ],
            &p,
        );
        let got = read_counters_at(&p);
        assert_eq!(got.len(), 1);
        assert_eq!(got.get("ok"), Some(&1.0));
    }

    #[test]
    fn missing_and_corrupt_stores_read_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("counters.json");
        assert!(read_counters_at(&p).is_empty());
        std::fs::write(&p, "{\"codex\": {\"count").unwrap();
        assert!(read_counters_at(&p).is_empty());
        std::fs::write(&p, "null").unwrap();
        assert!(read_counters_at(&p).is_empty());
        std::fs::write(&p, "[]").unwrap();
        assert!(read_counters_at(&p).is_empty());
    }

    #[test]
    fn non_numeric_and_non_finite_entries_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("counters.json");
        std::fs::write(&p, r#"{"a": 2, "b": "3", "c": true, "d": null, "e": 1.5}"#).unwrap();
        let got = read_counters_at(&p);
        assert_eq!(got.get("a"), Some(&2.0));
        assert_eq!(got.get("e"), Some(&1.5));
        assert_eq!(got.len(), 2);
    }

    #[test]
    fn written_file_is_json_stringify_pretty_with_trailing_newline() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("counters.json");
        bump_counters_at(&[("b", 1.0), ("a", 2.0)], &p);
        let text = std::fs::read_to_string(&p).unwrap();
        assert_eq!(text, "{\n  \"a\": 2,\n  \"b\": 1\n}\n");
        let dir2 = tempfile::tempdir().unwrap();
        let p2 = dir2.path().join("counters.json");
        bump_counters_at(&[("f", 0.5), ("g", 10.0)], &p2);
        assert_eq!(
            std::fs::read_to_string(&p2).unwrap(),
            "{\n  \"f\": 0.5,\n  \"g\": 10\n}\n"
        );
    }

    #[test]
    fn corrupt_store_is_replaced_on_the_next_bump() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("counters.json");
        std::fs::write(&p, "not json at all").unwrap();
        bump_counters_at(&[("fresh", 1.0)], &p);
        let got = read_counters_at(&p);
        assert_eq!(got.len(), 1);
        assert_eq!(got.get("fresh"), Some(&1.0));
    }

    #[test]
    fn a_fractional_bump_accumulates_and_keeps_its_fraction() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("counters.json");
        bump_counters_at(&[("x", 0.5)], &p);
        bump_counters_at(&[("x", 0.25)], &p);
        assert_eq!(read_counters_at(&p).get("x"), Some(&0.75));
    }
}
