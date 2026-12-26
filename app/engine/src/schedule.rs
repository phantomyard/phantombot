//! Duration, timestamp and cron handling for `task add --in|--at|--every|--for`
//! (src/lib/scheduleParser.ts) and the scheduler's next fire
//! (src/lib/cronSchedule.ts).

use crate::cron::Cron;
use crate::tz::{load_cached, plain_name, process_zone_name};

/// 90 days, the longest recurring schedule `--force-long-running` does not
/// have to allow (src/lib/scheduleParser.ts `MAX_RECURRING_DURATION_MS`).
pub const MAX_RECURRING_DURATION_MS: i64 = 90 * 24 * 60 * 60 * 1000;

/// A duration no JavaScript date can be moved by.
pub const TOO_FAR: i64 = 17_280_000_000_000_000;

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
pub fn parse_duration(raw: &str) -> Result<Duration, String> {
    let invalid = || format!("invalid duration \"{raw}\" — use format like 10m, 5h, 2d, 1w");
    let trimmed = crate::js::trim(raw);
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return Err(invalid());
    }
    let unit = match trimmed[digits..].trim_start().as_bytes() {
        [b's' | b'S'] => 1000,
        [b'm' | b'M'] => MINUTE_MS,
        [b'h' | b'H'] => HOUR_MS,
        [b'd' | b'D'] => DAY_MS,
        [b'w' | b'W'] => WEEK_MS,
        _ => return Err(invalid()),
    };
    // A number past what a date can hold stops at `TOO_FAR`: every caller
    // refuses it there.
    let ms = trimmed[..digits]
        .parse::<i64>()
        .ok()
        .and_then(|n| n.checked_mul(unit))
        .map_or(TOO_FAR, |ms| ms.min(TOO_FAR));
    if ms <= 0 {
        return Err(format!("duration must be positive: \"{raw}\""));
    }
    Ok(Duration {
        ms,
        label: trimmed.to_string(),
    })
}

/// `parseEvery`: a repetition interval to a 5-field cron expression.
pub fn parse_every(raw: &str) -> Result<String, String> {
    let Duration { ms, label } =
        parse_duration(raw).map_err(|e| format!("invalid --every \"{raw}\": {e}"))?;
    if ms < MINUTE_MS {
        Err(format!(
            "--every {label} is too frequent — minimum is 1m (60s)"
        ))
    } else if ms < HOUR_MS {
        Ok(format!("*/{} * * * *", ms / MINUTE_MS))
    } else if ms < DAY_MS {
        Ok(format!("0 */{} * * *", ms / HOUR_MS))
    } else if ms < WEEK_MS {
        Ok(format!("0 0 */{} * *", ms / DAY_MS))
    } else if ms / WEEK_MS == 1 {
        Ok("0 0 * * 0".to_string())
    } else {
        Err(format!(
            "--every {label} drifts at month boundaries — use \"1w\" (every Sunday) or schedule a one-off with --at"
        ))
    }
}

/// `parseAt`: an absolute time in ms, in any spelling JavaScript's `Date`
/// takes ([`crate::js_date`]).
pub fn parse_at(raw: &str) -> Result<i64, String> {
    crate::js_date::parse(crate::js::trim(raw)).ok_or_else(|| {
        format!(
            "cannot parse \"{raw}\" as a date — use ISO 8601 like \"2026-05-07T09:00:00Z\" or \"2026-05-07 09:00\""
        )
    })
}

/// `operatorTimeZone()`: the zone schedules are read in. `PHANTOMBOT_TZ`, then
/// `TZ`, then the host zone; a name that is no zone is skipped with a warning.
pub fn operator_time_zone_name() -> String {
    for var in ["PHANTOMBOT_TZ", "TZ"] {
        let Ok(tz) = std::env::var(var) else { continue };
        if tz.is_empty() {
            continue;
        }
        if plain_name(&tz) && load_cached(&tz).is_some() {
            return tz;
        }
        crate::log::warn(&format!("cron: ignoring invalid timezone \"{tz}\""), &[]);
    }
    process_zone_name()
}

/// `validateCron(expr)`: cron-parser's message when it will not parse.
pub fn validate_cron(expr: &str) -> Result<(), String> {
    Cron::parse(expr).map(|_| ())
}

fn zone(name: &str) -> Result<&'static crate::tz::Zone, String> {
    load_cached(name).ok_or_else(|| format!("unknown time zone {name}"))
}

/// `nextFire(expr, from, tz)`: the first fire strictly after `from_ms`.
pub fn next_fire(expr: &str, from_ms: i64, tz_name: &str) -> Result<i64, String> {
    Cron::parse(expr)?
        .fires(from_ms, zone(tz_name)?)
        .next_fire()
}

/// [`next_fire`] in the operator's zone, as the tick advances a task.
pub fn next_operator_fire(expr: &str, from_ms: i64) -> Option<i64> {
    next_fire(expr, from_ms, &operator_time_zone_name())
        .map_err(|e| {
            crate::log::warn(
                "cron: no next fire",
                &[("schedule", expr.into()), ("error", e.into())],
            )
        })
        .ok()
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

pub fn classify_cadence(expr: &str, from_ms: i64, tz_name: &str) -> Result<Cadence, String> {
    let cron = Cron::parse(expr)?;
    let mut fires = cron.fires(from_ms, zone(tz_name)?);
    let (a, b) = (fires.next_fire()?, fires.next_fire()?);
    let gap_hours = (b - a) as f64 / 3_600_000.0;
    Ok(if gap_hours < 1.0 {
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
    use serde_json::Value;

    fn fixture() -> Value {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/schedule/schedule.json");
        serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
    }

    /// The recorded cases under `key`, against `answer(case)`.
    fn check(cases: &Value, ok_key: &str, answer: impl Fn(&Value) -> Result<Value, String>) {
        let cases = cases.as_array().unwrap();
        assert!(cases.len() >= 7);
        for c in cases {
            match answer(c) {
                Ok(v) => assert_eq!(Some(&v), c.get(ok_key), "{c}"),
                Err(e) => assert_eq!(Some(e.as_str()), c["error"].as_str(), "{c}"),
            }
        }
    }

    /// Every answer recorded from TypeScript, errors included.
    #[test]
    fn recorded_goldens_match() {
        // The recorder ran with TZ=Europe/Amsterdam and no PHANTOMBOT_TZ.
        std::env::remove_var("PHANTOMBOT_TZ");
        std::env::set_var("TZ", "Europe/Amsterdam");
        let f = fixture();
        let text = |c: &Value, k: &str| c[k].as_str().unwrap().to_string();
        check(&f["duration"], "ms", |c| {
            let d = parse_duration(&text(c, "raw"))?;
            assert_eq!(d.label, text(c, "label"));
            Ok(d.ms.into())
        });
        check(&f["every"], "cron", |c| {
            parse_every(&text(c, "raw")).map(Into::into)
        });
        check(&f["at"], "ms", |c| {
            parse_at(&text(c, "raw")).map(Into::into)
        });

        let cron = &f["cron"];
        check(&cron["validations"], "ok", |c| {
            validate_cron(&text(c, "expr")).map(|()| true.into())
        });
        check(&cron["nextFires"], "next", |c| {
            let from = parse_at(&text(c, "from")).unwrap();
            next_fire(&text(c, "expr"), from, &text(c, "tz")).map(Into::into)
        });
        let from = parse_at("2026-05-02T09:00:00Z").unwrap();
        check(&cron["cadences"], "reviewMs", |c| {
            let got = classify_cadence(&text(c, "expr"), from, "Europe/Amsterdam")?;
            assert_eq!(format!("{got:?}").to_lowercase(), text(c, "cadence"));
            Ok(default_review_interval_ms(got).into())
        });
        assert_eq!(
            Some(operator_time_zone_name().as_str()),
            cron["operatorTimeZone"].as_str()
        );
    }

    #[test]
    fn a_huge_duration_is_capped_not_wrapped() {
        for raw in ["1000000000000000000s", "100000000000000000000w"] {
            assert_eq!(parse_duration(raw).unwrap().ms, TOO_FAR, "{raw}");
        }
    }
}
