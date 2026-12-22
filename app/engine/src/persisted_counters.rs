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
    crate::paths::join(
        &crate::paths::join(&crate::paths::xdg_state_home(), "phantombot"),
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
//! `lib/persistedCounters.ts` (#585): one small JSON store, many feeds.
//! A single JSON file of flat `key -> count` entries in the XDG state home,
//! appended by anyone who has a fact worth keeping. Keys are namespaced by
//! feed so one query answers "did the gate fire this week, and did we lose
//! anything?":
//!   narration.drop.<expected>.<actual>   wrong-language lines the gate dropped
//!   narration.idle-release.<expected>    held text flushed by the idle race
//!   narration.shape-rejection.<expected> held text released at a boundary
//!   narration.sending-keep.<expected>    held text kept (#587 carve-out)
//!   delivery.lost.<label>                wraps lost after the retry ladder
//! serialised through one lock so concurrent increments cannot lose each
//! other's updates, and the write is temp-file + rename so a crash mid-write
//! cannot corrupt the store.
//! The store path is captured by the caller at bump time (as TypeScript does
//! at enqueue time): a bump lands in the state home it was recorded under,
//! even if `XDG_STATE_HOME` changes before it is written.
use crate::paths;
use serde::de::{MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::Value;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
/// `countersFilePath()`.
pub fn counters_file_path() -> PathBuf {
    counters_file_path_for(&paths::xdg_state_home())
/// `join(xdgStateHome(), "phantombot", "counters.json")` for an explicit
/// state home.
pub fn counters_file_path_for(state_home: &Path) -> PathBuf {
    paths::join(state_home, "phantombot").join("counters.json")
/// One more unit on each named key. Fire-and-forget; never panics.
    let pairs: Vec<(String, f64)> = bumps.iter().map(|(k, v)| (k.to_string(), *v)).collect();
    let _ = apply_bumps(&pairs, &path);
/// Same, for an explicit store path (tests, and callers that captured the
/// state home before enqueuing).
pub fn bump_counters_at(path: &Path, bumps: &[(&str, f64)]) {
    let _ = apply_bumps(&pairs, path);
/// Snapshot of every counter, in file order.
pub fn read_counters() -> Vec<(String, f64)> {
    read_counters_at(&counters_file_path())
/// Same, for an explicit store path.
pub fn read_counters_at(path: &Path) -> Vec<(String, f64)> {
    let _guard = lock();
    parse_file(path)
fn lock() -> std::sync::MutexGuard<'static, ()> {
    static CHAIN: OnceLock<Mutex<()>> = OnceLock::new();
    match CHAIN.get_or_init(|| Mutex::new(())).lock() {
fn apply_bumps(pairs: &[(String, f64)], path: &Path) -> Result<(), String> {
    for (key, by) in pairs {
        match current.iter_mut().find(|(k, _)| k == key) {
            Some((_, count)) => *count += *by,
            None => current.push((key.clone(), *by)),
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let tmp = PathBuf::from(format!(
        "{}.{}.{}.tmp",
        path.display(),
        crate::js::now_ms() as u64
    if let Err(e) = fs::write(&tmp, render(&current)) {
        let _ = fs::remove_file(&tmp);
        let msg = e.to_string();
            "counters: could not write store",
            &[
                ("path", Value::String(path.display().to_string())),
                ("error", Value::String(msg.clone())),
            ],
        return Err(msg);
    if let Err(e) = fs::rename(&tmp, path) {
    Ok(())
/// `JSON.stringify(current, null, 2) + "\n"`, keeping member order.
fn render(counts: &[(String, f64)]) -> String {
    if counts.is_empty() {
        return "{}\n".into();
    for (i, (key, value)) in counts.iter().enumerate() {
        let k = serde_json::to_string(key).unwrap_or_else(|_| "\"\"".into());
        out.push_str(&k);
        out.push_str(&json_number(*value));
        if i + 1 < counts.len() {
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
/// `JSON.stringify`'s number rendering (ECMAScript `Number::toString`): plain
/// decimal inside 1e-6 <= |n| < 1e21, exponent form outside that range.
fn json_number(n: f64) -> String {
    if !n.is_finite() {
        return "null".into();
    }
    if n == 0.0 {
        return "0".into();
    }
    let sign = if n < 0.0 { "-" } else { "" };
    // Rust's Display is the shortest round-trip decimal — the same digits JS
    // prints, only the layout (decimal point, exponent form) differs.
    let plain = format!("{}", n.abs());
    let (int_part, frac_part) = plain.split_once('.').unwrap_or((&plain, ""));
    let digits: Vec<u8> = int_part.bytes().chain(frac_part.bytes()).collect();
    let lead = digits
        .iter()
        .position(|&c| c != b'0')
        .unwrap_or(digits.len());
    let mut end = digits.len();
    while end > lead && digits[end - 1] == b'0' {
        end -= 1;
    }
    let d = &digits[lead..end];
    let k = d.len() as i32;
    let n_exp = int_part.len() as i32 - lead as i32;
    let s = String::from_utf8_lossy(d);
    let out = if k <= n_exp && n_exp <= 21 {
        let mut x = s.to_string();
        x.push_str(&"0".repeat((n_exp - k) as usize));
        x
    } else if 0 < n_exp && n_exp <= 21 {
        format!("{}.{}", &s[..n_exp as usize], &s[n_exp as usize..])
    } else if -6 < n_exp && n_exp <= 0 {
        format!("0.{}{}", "0".repeat((-n_exp) as usize), s)
    } else {
        let esign = if n_exp - 1 < 0 { "-" } else { "+" };
        if k == 1 {
            format!("{s}e{esign}{}", (n_exp - 1).abs())
        } else {
            format!("{}.{}e{esign}{}", &s[..1], &s[1..], (n_exp - 1).abs())
        }
    };
    format!("{sign}{out}")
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
    out.push_str("}\n");
fn json_number(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e21 {
        format!("{n:.0}")
        format!("{n}")
/// Counts as parsed from disk, in member order. `JSON.parse` keeps insertion
/// order, and `Object.entries` walks an array's indices as string keys, so an
/// array in the file behaves like an object here too.
struct OrderedCounts(Vec<(String, f64)>);
impl<'de> Deserialize<'de> for OrderedCounts {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = OrderedCounts;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a JSON value")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<OrderedCounts, A::Error> {
                let mut out: Vec<(String, f64)> = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    let value: Value = map.next_value()?;
                    let Some(n) = value.as_f64() else { continue };
                    if !n.is_finite() {
                        continue;
                    }
                    match out.iter_mut().find(|(k, _)| *k == key) {
                        Some((_, count)) => *count = n,
                        None => out.push((key, n)),
                }
                Ok(OrderedCounts(out))
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<OrderedCounts, A::Error> {
                let mut out = Vec::new();
                let mut i = 0usize;
                while let Some(value) = seq.next_element::<Value>()? {
                    if let Some(n) = value.as_f64() {
                        if n.is_finite() {
                            out.push((i.to_string(), n));
                        }
                    i += 1;
            fn visit_unit<E>(self) -> Result<OrderedCounts, E> {
                Ok(OrderedCounts(Vec::new()))
            fn visit_bool<E>(self, _: bool) -> Result<OrderedCounts, E> {
            fn visit_i64<E>(self, _: i64) -> Result<OrderedCounts, E> {
            fn visit_u64<E>(self, _: u64) -> Result<OrderedCounts, E> {
            fn visit_f64<E>(self, _: f64) -> Result<OrderedCounts, E> {
            fn visit_str<E>(self, _: &str) -> Result<OrderedCounts, E> {
        }
        d.deserialize_any(V)
fn parse_file(path: &Path) -> Vec<(String, f64)> {
    if !path.exists() {
        return Vec::new();
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            warn_unreadable(path, &e.to_string());
            return Vec::new();
    match serde_json::from_str::<OrderedCounts>(&text) {
        Ok(OrderedCounts(counts)) => counts,
            // Corrupt store — start a fresh one rather than wedge every
            // future bump on a file we can no longer parse.
            Vec::new()
fn warn_unreadable(path: &Path, error: &str) {
    crate::log::warn(
        "counters: unreadable store, starting fresh",
        &[
            ("path", Value::String(path.display().to_string())),
            ("error", Value::String(error.to_string())),
        ],
    );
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
    fn store(dir: &tempfile::TempDir) -> PathBuf {
        counters_file_path_for(dir.path())
    fn sorted(mut v: Vec<(String, f64)>) -> Vec<(String, f64)> {
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    fn pairs(items: &[(&str, f64)]) -> Vec<(String, f64)> {
        items.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    fn empty_store_reads_as_empty() {
        assert!(read_counters_at(&store(&dir)).is_empty());
    fn bumps_accumulate_under_the_same_key() {
        let p = store(&dir);
        bump_counters_at(&p, &[("narration.drop.nl.en", 1.0)]);
        bump_counters_at(&p, &[("narration.drop.nl.en", 2.0)]);
            read_counters_at(&p),
            pairs(&[("narration.drop.nl.en", 4.0)])
    fn distinct_keys_count_independently() {
            &[("narration.drop.nl.en", 1.0), ("delivery.lost.dm", 1.0)],
        bump_counters_at(&p, &[("narration.idle-release.nl", 1.0)]);
            sorted(read_counters_at(&p)),
            sorted(pairs(&[
                ("narration.drop.nl.en", 1.0),
                ("delivery.lost.dm", 1.0),
                ("narration.idle-release.nl", 1.0),
            ]))
    fn the_store_file_lives_in_xdg_state_home_under_phantombot() {
            counters_file_path_for(Path::new("/tmp/state-x")),
            PathBuf::from("/tmp/state-x")
                .join("phantombot")
                .join("counters.json")
    fn zero_and_negative_bumps_are_ignored() {
        bump_counters_at(&p, &[("a.b", 0.0), ("c.d", -3.0)]);
    fn a_corrupt_store_resets_instead_of_wedging_every_future_bump() {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, "{not json").unwrap();
            pairs(&[("narration.drop.nl.en", 1.0)])
    fn non_numeric_junk_in_the_store_is_dropped_on_read() {
        fs::write(&p, r#"{"narration.drop.nl.en": 2, "junk": "hello"}"#).unwrap();
            pairs(&[("narration.drop.nl.en", 2.0)])
    fn concurrent_bumps_do_not_lose_each_others_updates() {
        let handles: Vec<_> = (0..20)
            .map(|_| {
                let p = p.clone();
                std::thread::spawn(move || bump_counters_at(&p, &[("race.test", 1.0)]))
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        assert_eq!(read_counters_at(&p), pairs(&[("race.test", 20.0)]));
    fn member_order_is_preserved_in_the_written_file() {
        bump_counters_at(&p, &[("z.first", 1.0)]);
        bump_counters_at(&p, &[("a.second", 1.0)]);
        let text = fs::read_to_string(&p).unwrap();
        assert_eq!(text, "{\n  \"z.first\": 1,\n  \"a.second\": 1\n}\n");
    }

    #[test]
    fn numbers_are_rendered_the_way_json_stringify_does() {
        for (n, expected) in [
            (0.0, "0"),
            (-0.0, "0"),
            (1.0, "1"),
            (42.0, "42"),
            (1.5, "1.5"),
            (0.1 + 0.2, "0.30000000000000004"),
            (1e-6, "0.000001"),
            (1e-7, "1e-7"),
            (1e20, "100000000000000000000"),
            (1e21, "1e+21"),
            (123456789012345680000.0, "123456789012345680000"),
            (5e-324, "5e-324"),
            (1.7976931348623157e308, "1.7976931348623157e+308"),
            (-1e21, "-1e+21"),
        ] {
            assert_eq!(json_number(n), expected, "for {n:e}");
        }
        let rendered = render(&[("count".to_string(), 1e21)]);
        assert_eq!(rendered.as_str(), "{\n  \"count\": 1e+21\n}\n");
    fn a_bump_lands_in_the_store_it_was_recorded_under() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let a = store(&dir_a);
        let b = store(&dir_b);
        bump_counters_at(&a, &[("test.redirect", 1.0)]);
        assert!(read_counters_at(&b).is_empty());
        assert_eq!(read_counters_at(&a), pairs(&[("test.redirect", 1.0)]));
    }
}
