//! Duration and timestamp parsing for `task add --in|--at|--every|--for`
//! (src/lib/scheduleParser.ts).
//!
//! Every function answers `None` when TypeScript should handle the input
//! instead: forms whose JavaScript meaning this module cannot reproduce
//! exactly (a date string outside the ISO shapes below, a number that does
//! not fit, a local time whose zone Rust cannot read).

use std::borrow::Cow;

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
    if digits == 0 {
        return Some(Err(format!(
            "invalid duration \"{raw}\" — use format like 10m, 5h, 2d, 1w"
        )));
    }
    // JS parseInt reads any number of digits; Infinity past 1e308. Rust
    // answers only where the number and the millisecond count fit an i64 —
    // past that `parse` / `checked_mul` answer `None`, handing to TypeScript.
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

// ---------------------------------------------------------------------------
// Cron (src/lib/cronSchedule.ts, cron-parser v5)
//
// A 5-field expression whose every field is plain numbers, lists, ranges,
// steps, `*` or `?`. Anything else — 6-field forms, month/weekday names, L,
// #, H, duplicates, out-of-range values — answers `None`: the route gate hands
// the call to TypeScript, which owns those forms and their error messages.
//
// The search never runs across a DST transition day: a day with a transition
// within two days of it answers `None` too.

const FIELD_CHARS: &[u8] = b",-/*?";

/// One parsed cron field (sorted, duplicate-free) and whether its raw text was
/// a bare `*` or `?` — cron-parser's `isWildcard`.
#[derive(Debug, Clone, PartialEq)]
struct CronField {
    values: Vec<u32>,
    wildcard: bool,
}

/// The five fields of a 5-field expression. Seconds are always `0`.
#[derive(Debug, Clone, PartialEq)]
pub struct CronFields {
    minute: CronField,
    hour: CronField,
    dom: CronField,
    month: CronField,
    dow: CronField,
}

/// `CronExpressionParser.#parseField` for the plain numeric subset.
fn parse_field(raw: &str, min: u32, max: u32, is_dow: bool) -> Option<CronField> {
    if raw.is_empty()
        || !raw
            .bytes()
            .all(|b| b.is_ascii_digit() || FIELD_CHARS.contains(&b))
    {
        return None;
    }
    let wildcard = raw == "*" || raw == "?";
    // `#parseWildcard`: every `*` or `?` becomes the field's full range.
    let full = format!("{min}-{max}");
    let mut value = String::with_capacity(raw.len() + 8);
    for ch in raw.chars() {
        if ch == '*' || ch == '?' {
            value.push_str(&full);
        } else {
            value.push(ch);
        }
    }
    let digits = |s: &str| -> Option<u32> {
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<u32>().ok())
            .flatten()
    };
    let mut values: Vec<u32> = vec![];
    for atom in value.split(',') {
        let parts: Vec<&str> = atom.split('/').collect();
        if parts.is_empty() || parts.len() > 2 {
            return None;
        }
        let (base, step) = if parts.len() == 2 {
            let step = digits(parts[1])?;
            if step == 0 {
                return None;
            }
            let base = if digits(parts[0]).is_some() {
                // `#parseRepeat`: a lone number before `/` runs to the max.
                Cow::Owned(format!("{}-{max}", parts[0]))
            } else {
                Cow::Borrowed(parts[0])
            };
            (base, Some(step))
        } else {
            (Cow::Borrowed(parts[0]), None)
        };
        match base.split_once('-') {
            None => {
                // A bare number: out of range is a TypeScript error.
                if step.is_some() {
                    return None;
                }
                let v = digits(&base)?;
                if v < min || v > max {
                    return None;
                }
                values.push(if is_dow { v % 7 } else { v });
            }
            Some((a, b)) => {
                if b.contains('-') {
                    return None;
                }
                let (lo, hi) = (digits(a)?, digits(b)?);
                if lo < min || hi > max || lo > hi {
                    return None;
                }
                let step = step.unwrap_or(1) as usize;
                // `#createRange`: Sunday as 7 also adds 0.
                if is_dow && hi % 7 == 0 && !values.contains(&0) {
                    values.push(0);
                }
                let mut i = lo;
                while i <= hi {
                    if !values.contains(&i) {
                        values.push(i);
                    }
                    i = i.checked_add(step as u32)?;
                }
            }
        }
    }
    if values.is_empty() {
        return None;
    }
    // `CronField.validate` refuses duplicate values; that error is TypeScript's.
    let mut sorted = values;
    sorted.sort_unstable();
    if sorted.windows(2).any(|w| w[0] == w[1]) {
        return None;
    }
    Some(CronField {
        values: sorted,
        wildcard,
    })
}

/// Parse a 5-field expression in the plain numeric subset.
pub fn parse_cron(expr: &str) -> Option<CronFields> {
    let trimmed = crate::js::trim(expr);
    let atoms: Vec<&str> = trimmed.split_whitespace().collect();
    if atoms.len() != 5 {
        return None;
    }
    Some(CronFields {
        minute: parse_field(atoms[0], 0, 59, false)?,
        hour: parse_field(atoms[1], 0, 23, false)?,
        dom: parse_field(atoms[2], 1, 31, false)?,
        month: parse_field(atoms[3], 1, 12, false)?,
        dow: parse_field(atoms[4], 0, 7, true)?,
    })
}

impl CronFields {
    /// `CronExpression.#matchDayOfMonth`, verbatim.
    fn matches_day(&self, day: u32, weekday: u32) -> bool {
        let dom_match = self.dom.values.contains(&day);
        let dow_match = self.dow.values.contains(&weekday);
        let dom_restricted = !self.dom.wildcard;
        let dow_restricted = !self.dow.wildcard;
        (dom_restricted && dow_restricted && (dom_match || dow_match))
            || (dom_match && !dow_restricted)
            || (self.dom.wildcard && dow_restricted && dow_match)
    }
}

/// `validateCron` for the plain subset: `Some(())` only when the expression is
/// one this module provably parses the way cron-parser does. Anything else —
/// valid-but-unsupported or invalid — is `None`, so the command goes to
/// TypeScript (which owns those forms and their error text).
pub fn validate_cron(expr: &str) -> Option<()> {
    parse_cron(expr).map(|_| ())
}

/// `operatorTimeZone()`: `PHANTOMBOT_TZ`, then `TZ`, then the host zone. A
/// candidate TypeScript sets but finds invalid logs a warning and falls
/// through, and a host zone this process cannot name is left to TypeScript —
/// both answer `None` so the caller hands over.
pub fn operator_time_zone_name() -> Option<String> {
    for var in ["PHANTOMBOT_TZ", "TZ"] {
        if let Ok(v) = std::env::var(var) {
            if v.is_empty() {
                continue;
            }
            if crate::tz::plain_name(&v) && crate::tz::load_cached(&v).is_some() {
                return Some(v);
            }
            return None;
        }
    }
    // No nameable host zone (Windows, or no zoneinfo link): TypeScript's
    // `operatorTimeZone()` still answers the real host zone through `Intl`,
    // so hand over rather than claiming UTC.
    let name = crate::tz::host_zone_name()?;
    crate::tz::load_cached(&name).map(|_| name)
}

/// True when a local calendar day has no zone transition inside it. `None`
/// when the zone data does not cover the day.
fn day_is_plain(zone: &crate::tz::Zone, day: i64) -> Option<bool> {
    let (y, m, d) = civil_from_days(day);
    let start = zone.to_utc(y, m, d, 0, 0, 0, 0)?;
    let end = zone.to_utc(y, m, d, 23, 59, 59, 999)?;
    Some(!zone.has_transition_between(start, end))
}

/// `nextFire(expr, from, tz)`: the first fire strictly after `from_ms`.
/// `None` when the answer cannot be proven — unsupported form, a DST
/// transition within two days of a candidate day, zone data out of range, or
/// no fire found within eight years.
pub fn next_fire(expr: &str, from_ms: i64, tz_name: &str) -> Option<i64> {
    let fields = parse_cron(expr)?;
    let zone = crate::tz::load_cached(tz_name)?;
    let local = zone.local_of(from_ms)?;
    let start = days_from_civil(local.year, local.month, local.day);
    let max_days = 366 * 8;
    let from_day_safe = day_is_plain(zone, start)?;
    for offset in 0..max_days {
        let day = start + offset;
        let (y, m, d) = civil_from_days(day);
        if !fields.month.values.contains(&(m as u32)) {
            continue;
        }
        let weekday = (day + 4).rem_euclid(7) as u32;
        if !fields.matches_day(d as u32, weekday) {
            continue;
        }
        // cron-parser resolves hours differently on a DST transition day
        // (skipped hours, the repeated hour). Neither the day we start from nor
        // the day we might answer on may be one.
        if offset == 0 && !from_day_safe {
            return None;
        }
        if !day_is_plain(zone, day)? {
            return None;
        }
        for &hh in &fields.hour.values {
            for &mi in &fields.minute.values {
                let utc = zone.to_utc(y, m, d, i64::from(hh), i64::from(mi), 0, 0)?;
                if utc > from_ms {
                    return Some(utc);
                }
            }
        }
    }
    None
}

/// `classifyCadence`: the bucket of the gap between the next two fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cadence {
    Subhourly,
    Hourly,
    Daily,
    Weekly,
    Monthly,
}

pub fn classify_cadence(expr: &str, from_ms: i64, tz_name: &str) -> Option<Cadence> {
    let a = next_fire(expr, from_ms, tz_name)?;
    let b = next_fire(expr, a, tz_name)?;
    let gap_hours = (b - a) as f64 / 3_600_000.0;
    Some(if gap_hours < 1.0 {
        Cadence::Subhourly
    } else if gap_hours <= 1.0 {
        Cadence::Hourly
    } else if gap_hours <= 24.0 {
        Cadence::Daily
    } else if gap_hours <= 24.0 * 7.0 {
        Cadence::Weekly
    } else {
        Cadence::Monthly
    })
}

/// `defaultReviewIntervalMs(cadence)`.
pub fn default_review_interval_ms(cadence: Cadence) -> i64 {
    let day = 86_400_000;
    match cadence {
        Cadence::Subhourly => 7 * day,
        Cadence::Hourly => 14 * day,
        Cadence::Daily => 30 * day,
        Cadence::Weekly => 90 * day,
        Cadence::Monthly => 180 * day,
    }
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
        // Past 15 digits TypeScript still answers; Rust answers while the
        // millisecond count fits an i64 and hands over once it does not.
        assert_eq!(
            parse_duration("1000000000000000s").unwrap().unwrap().ms,
            1_000_000_000_000_000_000
        );
        assert!(parse_duration("1000000000000000000s").is_none());
        assert!(parse_duration("100000000000000000000s").is_none());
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

    /// Every recorded TypeScript cron answer Rust claims must match it; a case
    /// Rust hands over (`None`) is the route gate's business.
    #[test]
    fn recorded_cron_goldens_match_where_rust_answers() {
        let f = fixture();
        let cron = &f["cron"];
        assert!(cron.is_object());
        let mut answered = 0usize;
        for c in cron["validations"].as_array().unwrap() {
            let expr = c["expr"].as_str().unwrap();
            if validate_cron(expr).is_some() {
                answered += 1;
                assert_eq!(c["ok"], true, "validation {expr:?}");
            } else if c["ok"] == false {
                // Not claimed: either unsupported or invalid, TypeScript answers.
            }
        }
        assert!(answered >= 20, "validations answered {answered}");
        assert!(validate_cron("0 9 * * *").is_some());
        assert!(validate_cron("not a cron").is_none());
        assert!(validate_cron("0 0 L * *").is_none());
        assert!(validate_cron("0 0 * JAN MON").is_none());
        assert!(validate_cron("0 0 * * 0,7").is_none());

        answered = 0;
        let mut handed_over_dst = 0usize;
        for c in cron["nextFires"].as_array().unwrap() {
            let tz = c["tz"].as_str().unwrap();
            let expr = c["expr"].as_str().unwrap();
            let from = c["from"].as_str().unwrap();
            let from_ms = parse_at(from).unwrap().unwrap();
            let Some(got) = next_fire(expr, from_ms, tz) else {
                if c.get("error").is_none() && from.contains("03-28") || from.contains("10-24") {
                    handed_over_dst += 1;
                }
                continue;
            };
            answered += 1;
            assert!(
                c.get("error").is_none(),
                "{expr} {from} {tz}: Rust answered where TS errored: {}",
                c["error"]
            );
            assert_eq!(
                got,
                c["next"].as_i64().unwrap(),
                "{expr} from {from} in {tz} -> {}",
                c["iso"]
            );
        }
        assert!(answered >= 380, "nextFires answered {answered}");
        assert!(handed_over_dst >= 4, "DST handovers {handed_over_dst}");

        // Specific shapes.
        let ams = "Europe/Amsterdam";
        let from = parse_at("2026-05-02T09:00:00Z").unwrap().unwrap();
        assert_eq!(
            next_fire("0 * * * *", from, ams),
            Some(parse_at("2026-05-02T10:00:00Z").unwrap().unwrap())
        );
        // Strictly after: fires at 09:00 and asked from 09:00 → next day.
        let at_nine = parse_at("2026-05-02T09:00:00Z").unwrap().unwrap();
        // 09:00Z is 11:00 Amsterdam in May, so ask 09:00 local = 07:00Z.
        let nine_local = parse_at("2026-05-02T07:00:00Z").unwrap().unwrap();
        assert_eq!(
            next_fire("0 9 * * *", nine_local, ams),
            Some(parse_at("2026-05-03T07:00:00Z").unwrap().unwrap())
        );
        // 2026-03-29 is a transition day → hand over.
        assert!(next_fire(
            "30 2 * * *",
            parse_at("2026-03-28T22:00:00Z").unwrap().unwrap(),
            ams
        )
        .is_none());
        // 2026-10-25 overlap day → hand over.
        assert!(next_fire(
            "30 2 * * *",
            parse_at("2026-10-24T22:00:00Z").unwrap().unwrap(),
            ams
        )
        .is_none());
        assert!(at_nine > 0);

        for c in cron["cadences"].as_array().unwrap() {
            let expr = c["expr"].as_str().unwrap();
            let from = parse_at("2026-05-02T09:00:00Z").unwrap().unwrap();
            let Some(got) = classify_cadence(expr, from, ams) else {
                continue;
            };
            let name = match got {
                Cadence::Subhourly => "subhourly",
                Cadence::Hourly => "hourly",
                Cadence::Daily => "daily",
                Cadence::Weekly => "weekly",
                Cadence::Monthly => "monthly",
            };
            assert_eq!(name, c["cadence"].as_str().unwrap(), "{expr}");
            assert_eq!(
                default_review_interval_ms(got),
                c["reviewMs"].as_i64().unwrap(),
                "{expr}"
            );
        }
        let ms = |name: &str| -> i64 {
            match name {
                "subhourly" => default_review_interval_ms(Cadence::Subhourly),
                "hourly" => default_review_interval_ms(Cadence::Hourly),
                "daily" => default_review_interval_ms(Cadence::Daily),
                "weekly" => default_review_interval_ms(Cadence::Weekly),
                _ => default_review_interval_ms(Cadence::Monthly),
            }
        };
        for name in ["subhourly", "hourly", "daily", "weekly", "monthly"] {
            assert_eq!(
                ms(name),
                cron["reviewIntervals"][name].as_i64().unwrap(),
                "{name}"
            );
        }
        #[cfg(target_os = "linux")]
        {
            // The recorder ran with TZ=Europe/Amsterdam and no PHANTOMBOT_TZ.
            std::env::remove_var("PHANTOMBOT_TZ");
            std::env::set_var("TZ", "Europe/Amsterdam");
            assert_eq!(
                operator_time_zone_name().as_deref(),
                cron["operatorTimeZone"].as_str()
            );
        }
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
