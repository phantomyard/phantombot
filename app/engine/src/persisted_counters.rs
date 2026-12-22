//! `lib/persistedCounters.ts` (#585): one small JSON store, many feeds.
//!
//! A single JSON file of flat `key -> count` entries in the XDG state home,
//! appended by anyone who has a fact worth keeping. Keys are namespaced by
//! feed so one query answers "did the gate fire this week, and did we lose
//! anything?":
//!
//!   narration.drop.<expected>.<actual>   wrong-language lines the gate dropped
//!   narration.idle-release.<expected>    held text flushed by the idle race
//!   narration.shape-rejection.<expected> held text released at a boundary
//!   narration.sending-keep.<expected>    held text kept (#587 carve-out)
//!   delivery.lost.<label>                wraps lost after the retry ladder
//!
//! Best-effort by contract, like the audit log: a failed read or write is
//! logged and swallowed — counting must never break or slow a turn. Bumps are
//! serialised through one lock so concurrent increments cannot lose each
//! other's updates, and the write is temp-file + rename so a crash mid-write
//! cannot corrupt the store.
//!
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
}

/// `join(xdgStateHome(), "phantombot", "counters.json")` for an explicit
/// state home.
pub fn counters_file_path_for(state_home: &Path) -> PathBuf {
    paths::join(state_home, "phantombot").join("counters.json")
}

/// One more unit on each named key. Fire-and-forget; never panics.
pub fn bump_counters(bumps: &[(&str, f64)]) {
    let path = counters_file_path();
    let pairs: Vec<(String, f64)> = bumps.iter().map(|(k, v)| (k.to_string(), *v)).collect();
    let _ = apply_bumps(&pairs, &path);
}

/// Same, for an explicit store path (tests, and callers that captured the
/// state home before enqueuing).
pub fn bump_counters_at(path: &Path, bumps: &[(&str, f64)]) {
    let pairs: Vec<(String, f64)> = bumps.iter().map(|(k, v)| (k.to_string(), *v)).collect();
    let _ = apply_bumps(&pairs, path);
}

/// Snapshot of every counter, in file order.
pub fn read_counters() -> Vec<(String, f64)> {
    read_counters_at(&counters_file_path())
}

/// Same, for an explicit store path.
pub fn read_counters_at(path: &Path) -> Vec<(String, f64)> {
    let _guard = lock();
    parse_file(path)
}

fn lock() -> std::sync::MutexGuard<'static, ()> {
    static CHAIN: OnceLock<Mutex<()>> = OnceLock::new();
    match CHAIN.get_or_init(|| Mutex::new(())).lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn apply_bumps(pairs: &[(String, f64)], path: &Path) -> Result<(), String> {
    let _guard = lock();
    let mut current = parse_file(path);
    for (key, by) in pairs {
        if !by.is_finite() || *by <= 0.0 {
            continue;
        }
        match current.iter_mut().find(|(k, _)| k == key) {
            Some((_, count)) => *count += *by,
            None => current.push((key.clone(), *by)),
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = PathBuf::from(format!(
        "{}.{}.{}.tmp",
        path.display(),
        std::process::id(),
        crate::js::now_ms() as u64
    ));
    if let Err(e) = fs::write(&tmp, render(&current)) {
        let _ = fs::remove_file(&tmp);
        let msg = e.to_string();
        crate::log::warn(
            "counters: could not write store",
            &[
                ("path", Value::String(path.display().to_string())),
                ("error", Value::String(msg.clone())),
            ],
        );
        return Err(msg);
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        let msg = e.to_string();
        crate::log::warn(
            "counters: could not write store",
            &[
                ("path", Value::String(path.display().to_string())),
                ("error", Value::String(msg.clone())),
            ],
        );
        return Err(msg);
    }
    Ok(())
}

/// `JSON.stringify(current, null, 2) + "\n"`, keeping member order.
fn render(counts: &[(String, f64)]) -> String {
    if counts.is_empty() {
        return "{}\n".into();
    }
    let mut out = String::from("{\n");
    for (i, (key, value)) in counts.iter().enumerate() {
        let k = serde_json::to_string(key).unwrap_or_else(|_| "\"\"".into());
        out.push_str("  ");
        out.push_str(&k);
        out.push_str(": ");
        out.push_str(&json_number(*value));
        if i + 1 < counts.len() {
            out.push(',');
        }
        out.push('\n');
    }
    out.push_str("}\n");
    out
}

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
                }
                Ok(OrderedCounts(out))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<OrderedCounts, A::Error> {
                let mut out = Vec::new();
                let mut i = 0usize;
                while let Some(value) = seq.next_element::<Value>()? {
                    if let Some(n) = value.as_f64() {
                        if n.is_finite() {
                            out.push((i.to_string(), n));
                        }
                    }
                    i += 1;
                }
                Ok(OrderedCounts(out))
            }

            fn visit_unit<E>(self) -> Result<OrderedCounts, E> {
                Ok(OrderedCounts(Vec::new()))
            }
            fn visit_bool<E>(self, _: bool) -> Result<OrderedCounts, E> {
                Ok(OrderedCounts(Vec::new()))
            }
            fn visit_i64<E>(self, _: i64) -> Result<OrderedCounts, E> {
                Ok(OrderedCounts(Vec::new()))
            }
            fn visit_u64<E>(self, _: u64) -> Result<OrderedCounts, E> {
                Ok(OrderedCounts(Vec::new()))
            }
            fn visit_f64<E>(self, _: f64) -> Result<OrderedCounts, E> {
                Ok(OrderedCounts(Vec::new()))
            }
            fn visit_str<E>(self, _: &str) -> Result<OrderedCounts, E> {
                Ok(OrderedCounts(Vec::new()))
            }
        }
        d.deserialize_any(V)
    }
}

fn parse_file(path: &Path) -> Vec<(String, f64)> {
    if !path.exists() {
        return Vec::new();
    }
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            warn_unreadable(path, &e.to_string());
            return Vec::new();
        }
    };
    match serde_json::from_str::<OrderedCounts>(&text) {
        Ok(OrderedCounts(counts)) => counts,
        Err(e) => {
            // Corrupt store — start a fresh one rather than wedge every
            // future bump on a file we can no longer parse.
            warn_unreadable(path, &e.to_string());
            Vec::new()
        }
    }
}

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

    fn store(dir: &tempfile::TempDir) -> PathBuf {
        counters_file_path_for(dir.path())
    }

    fn sorted(mut v: Vec<(String, f64)>) -> Vec<(String, f64)> {
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    fn pairs(items: &[(&str, f64)]) -> Vec<(String, f64)> {
        items.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    }

    #[test]
    fn empty_store_reads_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_counters_at(&store(&dir)).is_empty());
    }

    #[test]
    fn bumps_accumulate_under_the_same_key() {
        let dir = tempfile::tempdir().unwrap();
        let p = store(&dir);
        bump_counters_at(&p, &[("narration.drop.nl.en", 1.0)]);
        bump_counters_at(&p, &[("narration.drop.nl.en", 1.0)]);
        bump_counters_at(&p, &[("narration.drop.nl.en", 2.0)]);
        assert_eq!(
            read_counters_at(&p),
            pairs(&[("narration.drop.nl.en", 4.0)])
        );
    }

    #[test]
    fn distinct_keys_count_independently() {
        let dir = tempfile::tempdir().unwrap();
        let p = store(&dir);
        bump_counters_at(
            &p,
            &[("narration.drop.nl.en", 1.0), ("delivery.lost.dm", 1.0)],
        );
        bump_counters_at(&p, &[("narration.idle-release.nl", 1.0)]);
        assert_eq!(
            sorted(read_counters_at(&p)),
            sorted(pairs(&[
                ("narration.drop.nl.en", 1.0),
                ("delivery.lost.dm", 1.0),
                ("narration.idle-release.nl", 1.0),
            ]))
        );
    }

    #[test]
    fn the_store_file_lives_in_xdg_state_home_under_phantombot() {
        assert_eq!(
            counters_file_path_for(Path::new("/tmp/state-x")),
            PathBuf::from("/tmp/state-x")
                .join("phantombot")
                .join("counters.json")
        );
    }

    #[test]
    fn zero_and_negative_bumps_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let p = store(&dir);
        bump_counters_at(&p, &[("a.b", 0.0), ("c.d", -3.0)]);
        assert!(read_counters_at(&p).is_empty());
    }

    #[test]
    fn a_corrupt_store_resets_instead_of_wedging_every_future_bump() {
        let dir = tempfile::tempdir().unwrap();
        let p = store(&dir);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, "{not json").unwrap();
        bump_counters_at(&p, &[("narration.drop.nl.en", 1.0)]);
        assert_eq!(
            read_counters_at(&p),
            pairs(&[("narration.drop.nl.en", 1.0)])
        );
    }

    #[test]
    fn non_numeric_junk_in_the_store_is_dropped_on_read() {
        let dir = tempfile::tempdir().unwrap();
        let p = store(&dir);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, r#"{"narration.drop.nl.en": 2, "junk": "hello"}"#).unwrap();
        assert_eq!(
            read_counters_at(&p),
            pairs(&[("narration.drop.nl.en", 2.0)])
        );
    }

    #[test]
    fn concurrent_bumps_do_not_lose_each_others_updates() {
        let dir = tempfile::tempdir().unwrap();
        let p = store(&dir);
        let handles: Vec<_> = (0..20)
            .map(|_| {
                let p = p.clone();
                std::thread::spawn(move || bump_counters_at(&p, &[("race.test", 1.0)]))
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(read_counters_at(&p), pairs(&[("race.test", 20.0)]));
    }

    #[test]
    fn member_order_is_preserved_in_the_written_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = store(&dir);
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
    }

    #[test]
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
