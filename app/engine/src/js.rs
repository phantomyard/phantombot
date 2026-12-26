//! The JavaScript semantics the TypeScript engine relies on, where a ported
//! command has to give the same answer: truthiness, `String(x)`, `trim()`,
//! `Date.parse` / `toISOString`, and the `0/off/false/no` toggle rule.
//!
//! Records on disk are read as `serde_json::Value` and judged with these, so
//! a hand-edited file (a number where a string belongs, a missing field) gets
//! the same verdict from both engines.

use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};

/// `Boolean(x)`. `None` is `undefined`.
pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// `String(x)` / template interpolation. `None` is `undefined`.
pub fn to_string(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => number(n),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|i| match i {
                Value::Null => String::new(),
                other => to_string(Some(other)),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
    }
}

fn number(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        return i.to_string();
    }
    if let Some(u) = n.as_u64() {
        return u.to_string();
    }
    let f = n.as_f64().unwrap_or(f64::NAN);
    if f.fract() == 0.0 && f.abs() < 1e21 {
        format!("{f:.0}")
    } else {
        f.to_string()
    }
}

/// `===` between a record field and a string we hold.
pub fn eq_str(v: Option<&Value>, s: &str) -> bool {
    matches!(v, Some(Value::String(x)) if x == s)
}

/// ECMAScript `\s`: Unicode white space except U+0085 (NEL), plus U+FEFF.
pub fn is_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}'
}

/// ECMAScript `\s` as a regex character-class body: includes U+FEFF and
/// excludes U+0085 (Rust's `\s` follows Unicode, so it does the opposite).
pub const WS: &str = r"\t\n\x0B\x0C\r \u{00A0}\u{FEFF}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}";

/// `String.prototype.trim`: ECMAScript white space and line terminators.
/// Not Rust's `trim`, which also strips U+0085 and keeps U+FEFF.
pub fn trim(s: &str) -> &str {
    s.trim_matches(is_space)
}

/// `process.env.X?.trim() || undefined`.
pub fn env_trimmed(name: &str) -> Option<String> {
    let v = std::env::var(name).ok()?;
    let t = trim(&v);
    (!t.is_empty()).then(|| t.to_string())
}

/// The engine's toggle rule: unset means `default`, otherwise anything but
/// `0`, `off`, `false` or `no` (any case, trimmed) is on.
pub fn toggle(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Ok(v) => !matches!(
            trim(&v).to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        ),
        Err(_) => default,
    }
}

/// `Date.now()`.
pub fn now_ms() -> f64 {
    ms_of(SystemTime::now())
}

pub fn ms_of(t: SystemTime) -> f64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_millis() as f64,
        Err(e) => -(e.duration().as_millis() as f64),
    }
}

/// `new Date(ms).toISOString()`: `YYYY-MM-DDTHH:MM:SS.sssZ`, UTC.
pub fn iso(ms: f64) -> String {
    let ms = ms as i64;
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3_600_000,
        rem / 60_000 % 60,
        rem / 1000 % 60,
        rem % 1000
    )
}

/// `Date.parse(x)` for the forms the engine writes and anyone would type:
/// ISO 8601 date (`2026-12-19`, UTC) or date-time with optional seconds and
/// fraction, `Z` or `±HH:MM`. `None` is `NaN`. A date-time with no offset is
/// local time in JavaScript; it is read as UTC here (every record the engine
/// writes carries `Z`). A non-string is `NaN`.
pub fn date_parse(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::String(s)) => parse_iso(s),
        _ => None,
    }
}

pub fn parse_iso(s: &str) -> Option<f64> {
    let b = s.as_bytes();
    let num = |from: usize, len: usize| -> Option<i64> {
        let part = b.get(from..from + len)?;
        part.iter().all(u8::is_ascii_digit).then(|| {
            part.iter()
                .fold(0i64, |acc, d| acc * 10 + i64::from(d - b'0'))
        })
    };
    let year = num(0, 4)?;
    let mut i = 4;
    let (mut month, mut day) = (1, 1);
    if b.get(i) == Some(&b'-') {
        month = num(i + 1, 2)?;
        i += 3;
        if b.get(i) == Some(&b'-') {
            day = num(i + 1, 2)?;
            i += 3;
        }
    }
    if !(1..=12).contains(&month) || !(1..=days_in_month(year, month)).contains(&day) {
        return None;
    }
    let (mut hh, mut mm, mut ss, mut frac) = (0, 0, 0, 0i64);
    let mut offset_min = 0i64;
    if i < b.len() {
        if b[i] != b'T' {
            return None;
        }
        hh = num(i + 1, 2)?;
        if b.get(i + 3) != Some(&b':') {
            return None;
        }
        mm = num(i + 4, 2)?;
        i += 6;
        if b.get(i) == Some(&b':') {
            ss = num(i + 1, 2)?;
            i += 3;
            if b.get(i) == Some(&b'.') {
                let start = i + 1;
                let mut end = start;
                while b.get(end).is_some_and(u8::is_ascii_digit) {
                    end += 1;
                }
                if end == start {
                    return None;
                }
                // First three digits are the milliseconds; the rest is dropped
                // (JavaScript truncates, it does not round).
                let digits = format!("{:0<3}", &s[start..end]);
                frac = digits[..3].parse().ok()?;
                i = end;
            }
        }
        match b.get(i) {
            None => {}
            Some(b'Z') if i + 1 == b.len() => {}
            Some(sign @ (b'+' | b'-')) if i + 6 == b.len() && b[i + 3] == b':' => {
                let o = num(i + 1, 2)? * 60 + num(i + 4, 2)?;
                offset_min = if *sign == b'+' { o } else { -o };
            }
            _ => return None,
        }
        if hh > 24 || mm > 59 || ss > 59 || (hh == 24 && (mm, ss, frac) != (0, 0, 0)) {
            return None;
        }
    }
    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + hh * 3600 + mm * 60 + ss - offset_min * 60;
    Some((secs * 1000 + frac) as f64)
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        2 if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

// Howard Hinnant's civil calendar algorithms.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if m <= 2 {
            yoe + era * 400 + 1
        } else {
            yoe + era * 400
        },
        m,
        d,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn iso_round_trips_like_to_iso_string() {
        assert_eq!(iso(0.0), "1970-01-01T00:00:00.000Z");
        // Values from Bun's Date.parse.
        assert_eq!(iso(1_797_693_506_343.0), "2026-12-19T15:18:26.343Z");
        assert_eq!(
            parse_iso("2026-12-19T15:18:26.343Z"),
            Some(1_797_693_506_343.0)
        );
        assert_eq!(
            parse_iso("2026-12-19T15:18:26.3456Z"),
            Some(1_797_693_506_345.0)
        );
        assert_eq!(
            parse_iso("2026-12-19T15:18:26.29Z"),
            Some(1_797_693_506_290.0)
        );
        assert_eq!(parse_iso("2026"), Some(1_767_225_600_000.0));
        assert_eq!(iso(951_782_400_000.0), "2000-02-29T00:00:00.000Z");
    }

    #[test]
    fn date_parse_forms() {
        assert_eq!(
            parse_iso("2026-12-19"),
            parse_iso("2026-12-19T00:00:00.000Z")
        );
        assert_eq!(
            parse_iso("2026-12-19T16:18:26+01:00"),
            parse_iso("2026-12-19T15:18:26Z")
        );
        for bad in [
            "",
            "yesterday",
            "2026-13-01",
            "2026-02-30",
            "2026-12-19T25:00Z",
            "2026-12-19 10:00Z",
        ] {
            assert_eq!(parse_iso(bad), None, "{bad}");
        }
        assert_eq!(date_parse(Some(&json!(5))), None);
    }

    #[test]
    fn js_string_and_truthiness() {
        assert_eq!(to_string(None), "undefined");
        assert_eq!(to_string(Some(&json!(null))), "null");
        assert_eq!(to_string(Some(&json!(7))), "7");
        assert_eq!(to_string(Some(&json!(1.5))), "1.5");
        assert_eq!(to_string(Some(&json!(["a", null, 1]))), "a,,1");
        assert_eq!(to_string(Some(&json!({}))), "[object Object]");
        assert!(!truthy(Some(&json!(""))));
        assert!(!truthy(Some(&json!(0))));
        assert!(truthy(Some(&json!("0"))));
        assert!(truthy(Some(&json!([]))));
    }

    #[test]
    fn trim_is_ecmascript_trim() {
        assert_eq!(trim("\u{FEFF} a \n"), "a");
        assert_eq!(trim("\u{85}a"), "\u{85}a");
    }
}
