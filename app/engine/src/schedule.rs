//! Duration and timestamp parsing for `task add --in|--at|--every|--for`
//! (src/lib/scheduleParser.ts).
//!
//! Every function answers `None` when TypeScript should handle the input
//! instead: forms whose JavaScript meaning this module cannot reproduce
//! exactly (a date string outside the ISO shapes below, a number that does
//! not fit, a local time whose zone Rust cannot read).

/// 90 days, the longest recurring schedule `--force-long-running` does not
/// have to allow (src/lib/scheduleParser.ts `MAX_RECURRING_DURATION_MS`).
pub const MAX_RECURRING_DURATION_MS: i64 = 90 * 24 * 60 * 60 * 1000;

const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
const DAY_MS: i64 = 24 * HOUR_MS;
const WEEK_MS: i64 = 7 * DAY_MS;

#[derive(Debug, Clone, PartialEq)]
pub struct Duration {
    pub ms: i64,
    /// The trimmed input, as `parseDuration` reports it.
    pub label: String,
}

/// `parseDuration`: `"10m"`, `"5h"`, `"2d"`, `"1w"`, `"30s"` (any case).
pub fn parse_duration(raw: &str) -> Option<Result<Duration, String>> {
    let trimmed = crate::js::trim(raw);
    let b = trimmed.as_bytes();
    let digits = b.iter().take_while(|c| c.is_ascii_digit()).count();
    // JS parseInt reads any number of digits; Infinity past 1e308. Rust
    // answers only where the millisecond count fits an i64.
    if digits == 0 || digits > 15 {
        return Some(Err(format!(
            "invalid duration \"{raw}\" — use format like 10m, 5h, 2d, 1w"
        )));
    }
    let num: i64 = trimmed[..digits].parse().ok()?;
    let rest = trimmed[digits..].trim_start();
    let unit = rest.as_bytes();
    if unit.len() != 1 {
        return Some(Err(format!(
            "invalid duration \"{raw}\" — use format like 10m, 5h, 2d, 1w"
        )));
    }
    let unit = (unit[0] as char).to_ascii_lowercase();
    let ms = match unit {
        's' => num.checked_mul(1000)?,
        'm' => num.checked_mul(MINUTE_MS)?,
        'h' => num.checked_mul(HOUR_MS)?,
        'd' => num.checked_mul(DAY_MS)?,
        'w' => num.checked_mul(WEEK_MS)?,
        _ => {
            return Some(Err(format!(
                "invalid duration \"{raw}\" — use format like 10m, 5h, 2d, 1w"
            )));
        }
    };
    if ms <= 0 {
        return Some(Err(format!("duration must be positive: \"{raw}\"")));
    }
    Some(Ok(Duration {
        ms,
        label: trimmed.to_string(),
    }))
}

/// `parseEvery`: a repetition interval to a 5-field cron expression.
pub fn parse_every(raw: &str) -> Option<Result<String, String>> {
    let parsed = match parse_duration(raw)? {
        Ok(d) => d,
        Err(e) => return Some(Err(format!("invalid --every \"{raw}\": {e}"))),
    };
    let Duration { ms, label } = parsed;
    if ms < MINUTE_MS {
        return Some(Err(format!(
            "--every {label} is too frequent — minimum is 1m (60s)"
        )));
    }
    if ms < HOUR_MS {
        return Some(Ok(format!("*/{} * * * *", ms / MINUTE_MS)));
    }
    if ms < DAY_MS {
        return Some(Ok(format!("0 */{} * * *", ms / HOUR_MS)));
    }
    if ms < WEEK_MS {
        return Some(Ok(format!("0 0 */{} * *", ms / DAY_MS)));
    }
    if ms / WEEK_MS == 1 {
        return Some(Ok("0 0 * * 0".to_string()));
    }
    Some(Err(format!(
        "--every {label} drifts at month boundaries — use \"1w\" (every Sunday) or schedule a one-off with --at"
    )))
}

/// `parseFor` is `parseDuration`.
pub fn parse_for(raw: &str) -> Option<Result<Duration, String>> {
    parse_duration(raw)
}

/// `parseAt`: an absolute time in ms.
///
/// Covered: `YYYY-MM-DD` (UTC midnight), and `YYYY-MM-DD[T ]HH:MM[:SS[.fff]]`
/// with `Z`, `±HH:MM`, or no offset at all (then the process's local zone).
/// Any other spelling — legacy forms V8 also accepts, a day past the month's
/// end (V8 rolls those over), an oversized fraction — answers `None`.
pub fn parse_at(raw: &str) -> Option<Result<i64, String>> {
    let t = crate::js::trim(raw);
    let b = t.as_bytes();
    let num = |from: usize, len: usize| -> Option<i64> {
        let part = b.get(from..from + len)?;
        part.iter().all(u8::is_ascii_digit).then(|| {
            part.iter()
                .fold(0i64, |acc, d| acc * 10 + i64::from(d - b'0'))
        })
    };
    let year = num(0, 4)?;
    if b.get(4) != Some(&b'-') {
        return None;
    }
    let month = num(5, 2)?;
    if b.get(7) != Some(&b'-') {
        return None;
    }
    let day = num(8, 2)?;
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        // V8 rolls an impossible day over; not reproducing that.
        return None;
    }
    if b.len() == 10 {
        // Date only — UTC midnight, as JS reads it.
        return Some(Ok(days_from_civil(year, month, day) * 86_400_000));
    }
    let sep = *b.get(10)?;
    if sep != b'T' && sep != b' ' {
        return None;
    }
    let hours = num(11, 2)?;
    if b.get(13) != Some(&b':') {
        return None;
    }
    let mins = num(14, 2)?;
    if hours > 23 || mins > 59 {
        // V8 rejects 24+ hours; hand over rather than guess its message.
        return None;
    }
    let mut i = 16;
    let (mut secs, mut millis) = (0i64, 0i64);
    if b.get(i) == Some(&b':') {
        let s = num(i + 1, 2)?;
        if s > 59 {
            return None;
        }
        secs = s;
        i += 3;
        if b.get(i) == Some(&b'.') {
            let start = i + 1;
            let mut end = start;
            while b.get(end).is_some_and(u8::is_ascii_digit) {
                end += 1;
            }
            if end == start || end - start > 3 {
                return None;
            }
            millis = format!("{:0<3}", &t[start..end]).parse().ok()?;
            i = end;
        }
    }
    // An optional space before the offset (`09:00 +02:00`) is accepted by V8.
    let mut j = i;
    while b.get(j) == Some(&b' ') {
        j += 1;
    }
    let offset_ms: i64 = match b.get(j) {
        None => {
            // No offset: local time in the process's zone.
            if j != i {
                // Trailing spaces in a date-time: V8's reading is not obvious.
                return None;
            }
            let zone = crate::tz::process_zone()?;
            let utc = zone.to_utc(year, month, day, hours, mins, secs, millis)?;
            return Some(Ok(utc));
        }
        Some(b'Z') | Some(b'z') if j + 1 == b.len() => 0,
        Some(sign @ (b'+' | b'-')) => {
            if j + 6 != b.len() || b.get(j + 3) != Some(&b':') {
                return None;
            }
            let oh = num(j + 1, 2)?;
            let om = num(j + 4, 2)?;
            if oh > 23 || om > 59 {
                return None;
            }
            let o = (oh * 60 + om) * 60_000;
            if *sign == b'+' {
                o
            } else {
                -o
            }
        }
        _ => return None,
    };
    let wall = days_from_civil(year, month, day) * 86_400_000
        + hours * 3_600_000
        + mins * 60_000
        + secs * 1000
        + millis;
    Some(Ok(wall - offset_ms))
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        2 if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> serde_json::Value {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/schedule/schedule.json");
        serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
    }

    /// Every recorded TypeScript answer Rust claims must match it; a case
    /// Rust hands over (`None`) is the route gate's business.
    #[test]
    fn recorded_goldens_match_where_rust_answers() {
        let f = fixture();
        let mut answered = 0usize;
        for c in f["duration"].as_array().unwrap() {
            let raw = c["raw"].as_str().unwrap();
            let Some(r) = parse_duration(raw) else {
                continue;
            };
            answered += 1;
            match r {
                Ok(d) => {
                    assert_eq!(c["ok"], true, "{raw}");
                    assert_eq!(d.ms, c["ms"].as_i64().unwrap(), "{raw}");
                    assert_eq!(d.label, c["label"].as_str().unwrap(), "{raw}");
                }
                Err(e) => {
                    assert_eq!(c["ok"], false, "{raw}");
                    assert_eq!(e, c["error"].as_str().unwrap(), "{raw}");
                }
            }
        }
        assert!(answered >= 18, "answered {answered}");
        answered = 0;
        for c in f["every"].as_array().unwrap() {
            let raw = c["raw"].as_str().unwrap();
            let Some(r) = parse_every(raw) else { continue };
            answered += 1;
            match r {
                Ok(cron) => {
                    assert_eq!(c["ok"], true, "{raw}");
                    assert_eq!(cron, c["cron"].as_str().unwrap(), "{raw}");
                }
                Err(e) => {
                    assert_eq!(c["ok"], false, "{raw}");
                    assert_eq!(e, c["error"].as_str().unwrap(), "{raw}");
                }
            }
        }
        assert!(answered >= 25, "answered {answered}");
        answered = 0;
        #[cfg(target_os = "linux")]
        std::env::set_var("TZ", f["tz"].as_str().unwrap());
        for c in f["at"].as_array().unwrap() {
            let raw = c["raw"].as_str().unwrap();
            let Some(r) = parse_at(raw) else { continue };
            answered += 1;
            match r {
                Ok(ms) => {
                    assert_eq!(c["ok"], true, "{raw}");
                    assert_eq!(ms, c["ms"].as_i64().unwrap(), "{raw}");
                }
                Err(e) => {
                    assert_eq!(c["ok"], false, "{raw}");
                    assert_eq!(e, c["error"].as_str().unwrap(), "{raw}");
                }
            }
        }
        assert!(answered >= 20, "answered {answered}");
    }

    #[test]
    fn durations() {
        assert_eq!(
            parse_duration("10m").unwrap().unwrap(),
            Duration {
                ms: 600_000,
                label: "10m".into()
            }
        );
        assert_eq!(parse_duration(" 10M ").unwrap().unwrap().ms, 600_000);
        assert_eq!(parse_duration("1w").unwrap().unwrap().ms, WEEK_MS);
        assert_eq!(
            parse_duration("0m").unwrap().unwrap_err(),
            "duration must be positive: \"0m\""
        );
        assert_eq!(
            parse_duration("not a duration").unwrap().unwrap_err(),
            "invalid duration \"not a duration\" — use format like 10m, 5h, 2d, 1w"
        );
        assert_eq!(
            parse_duration("10x").unwrap().unwrap_err(),
            "invalid duration \"10x\" — use format like 10m, 5h, 2d, 1w"
        );
    }

    #[test]
    fn every_maps_to_cron() {
        let e = |s: &str| parse_every(s).unwrap();
        assert_eq!(e("1h").unwrap(), "0 */1 * * *");
        assert_eq!(e("5m").unwrap(), "*/5 * * * *");
        assert_eq!(e("30m").unwrap(), "*/30 * * * *");
        assert_eq!(e("2d").unwrap(), "0 0 */2 * *");
        assert_eq!(e("1w").unwrap(), "0 0 * * 0");
        assert_eq!(
            e("30s").unwrap_err(),
            "--every 30s is too frequent — minimum is 1m (60s)"
        );
        assert_eq!(
            e("2w").unwrap_err(),
            "--every 2w drifts at month boundaries — use \"1w\" (every Sunday) or schedule a one-off with --at"
        );
        assert_eq!(
            e("bad").unwrap_err(),
            "invalid --every \"bad\": invalid duration \"bad\" — use format like 10m, 5h, 2d, 1w"
        );
    }

    #[test]
    fn absolute_times() {
        let at = |s: &str| parse_at(s).unwrap().unwrap();
        assert_eq!(at("2026-05-07T09:00:00Z"), 1_778_144_400_000);
        assert_eq!(at("2026-05-07T09:00:00+02:00"), 1_778_137_200_000);
        assert_eq!(at("2026-05-07"), 1_778_112_000_000);
        assert_eq!(at("2026-05-07T09:00:00.5Z"), 1_778_144_400_500);
        // Legacy spellings V8 also parses: not Rust's to answer.
        assert!(parse_at("May 7, 2026 09:00").is_none());
        assert!(parse_at("2026/05/07 09:00").is_none());
        assert!(parse_at("whenever").is_none());
        // Impossible day: V8 rolls to March 2; hand over.
        assert!(parse_at("2026-02-30T00:00:00Z").is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn local_times_use_the_process_zone() {
        // Recorded from Bun with TZ=Europe/Amsterdam.
        std::env::set_var("TZ", "Europe/Amsterdam");
        let at = |s: &str| parse_at(s).unwrap().unwrap();
        assert_eq!(at("2026-05-07 09:00"), 1_778_137_200_000);
        assert_eq!(at("2026-05-07T09:00"), 1_778_137_200_000);
        assert_eq!(at("2026-03-29 02:30"), 1_774_747_800_000);
        assert_eq!(at("2026-10-25 02:30"), 1_792_888_200_000);
    }
}
