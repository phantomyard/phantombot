//! Failure classification and retry hints
//! (src/lib/harnessAlert.ts: classifyFailure, parseRetryAfterMs,
//! parseRetryDeadlineMs, ALERT_SEND_TIMEOUT_MS).
//!
//! The alerter itself (incident state, degradation thresholds, channel
//! sending) arrives with the orchestrator's fallback chain; the runner needs
//! these three pure functions at the non-zero-exit path.

use std::sync::OnceLock;

use crate::js;

/// `HarnessFailureCause`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessFailureCause {
    Auth,
    RateLimit,
    Timeout,
    Empty,
    Other,
}

impl HarnessFailureCause {
    pub fn as_str(self) -> &'static str {
        match self {
            HarnessFailureCause::Auth => "auth",
            HarnessFailureCause::RateLimit => "rate_limit",
            HarnessFailureCause::Timeout => "timeout",
            HarnessFailureCause::Empty => "empty",
            HarnessFailureCause::Other => "other",
        }
    }
}

/// `ALERT_SEND_TIMEOUT_MS`.
pub const ALERT_SEND_TIMEOUT_MS: u64 = 20_000;

const AUTH_MARKERS: [&str; 5] = [
    "authentication_failed",
    "oauth_org_not_allowed",
    "billing_error",
    "invalid_api_key",
    "unauthorized",
];

const RATE_LIMIT_MARKERS: [&str; 8] = [
    "rate_limit",
    "rate limit",
    "too many requests",
    "quota",
    "resource_exhausted",
    // Subscription-plan exhaustion (codex "You've hit your usage limit",
    // claude "Claude usage limit reached"): transient, clears on a wall clock.
    "usage limit",
    "upgrade to pro",
    "plan limit",
];

const TIMEOUT_MARKERS: [&str; 2] = ["timed out after", "produced no output within"];

const EMPTY_MARKERS: [&str; 1] = ["empty reply"];

fn rate_limit_429() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"\b429\b").expect("static regex"))
}

/// `classifyFailure`: `httpStatus` wins when present; otherwise lowercased
/// substring markers over the error line plus the stderr tail.
pub fn classify_failure(
    error: &str,
    http_status: Option<u16>,
    stderr_tail: Option<&str>,
) -> HarnessFailureCause {
    if matches!(http_status, Some(401) | Some(403)) {
        return HarnessFailureCause::Auth;
    }
    if http_status == Some(429) {
        return HarnessFailureCause::RateLimit;
    }
    let parts: Vec<&str> = [Some(error), stderr_tail]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect();
    let text = parts.join("\n").to_lowercase();
    if AUTH_MARKERS.iter().any(|m| text.contains(m)) {
        return HarnessFailureCause::Auth;
    }
    if RATE_LIMIT_MARKERS.iter().any(|m| text.contains(m)) || rate_limit_429().is_match(&text) {
        return HarnessFailureCause::RateLimit;
    }
    if TIMEOUT_MARKERS.iter().any(|m| text.contains(m)) {
        return HarnessFailureCause::Timeout;
    }
    if EMPTY_MARKERS.iter().any(|m| text.contains(m)) {
        return HarnessFailureCause::Empty;
    }
    HarnessFailureCause::Other
}

fn retry_after_patterns() -> &'static [regex::Regex; 3] {
    static RE: OnceLock<[regex::Regex; 3]> = OnceLock::new();
    RE.get_or_init(|| {
        // The digit gap excludes '-': a negative number is not a hint.
        [
            r"(?i)\bretry[-\s]after[^0-9-]{0,20}(\d+(?:\.\d+)?)\s*(ms|s|secs?|seconds?|m|mins?|minutes?)?\b",
            r"(?i)\bretry in[^0-9-]{0,20}(\d+(?:\.\d+)?)\s*(ms|s|secs?|seconds?|m|mins?|minutes?)?\b",
            r"(?i)\btry again in[^0-9-]{0,20}(\d+(?:\.\d+)?)\s*(ms|s|secs?|seconds?|m|mins?|minutes?)?\b",
        ]
        .map(|p| regex::Regex::new(p).expect("static regex"))
    })
}

/// `parseRetryAfterMs`: a duration hint in the provider's prose.
pub fn parse_retry_after_ms(text: &str) -> Option<u64> {
    for pattern in retry_after_patterns() {
        let Some(caps) = pattern.captures(text) else {
            continue;
        };
        let Some(n) = caps.get(1).and_then(|m| m.as_str().parse::<f64>().ok()) else {
            continue;
        };
        if !n.is_finite() || n <= 0.0 {
            continue;
        }
        let unit = caps
            .get(2)
            .map(|m| m.as_str().to_lowercase())
            .unwrap_or_else(|| "s".to_string());
        let ms = if unit == "ms" {
            n
        } else if unit.starts_with('m') {
            n * 60_000.0
        } else {
            n * 1000.0
        };
        return Some(ms.round() as u64);
    }
    None
}

fn retry_at_iso() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(
            r"(?i)\b(?:try again|retry|resets?|resuming|available again)\s+(?:at|on)\s+(\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}(?::\d{2})?(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?)",
        )
        .expect("static regex")
    })
}

fn retry_at_clock() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(
            r"(?i)\b(?:try again|retry|resets?|resuming|available again)\s+at\s+(\d{1,2})(?::(\d{2}))?\s*(a\.?m\.?|p\.?m\.?)?",
        )
        .expect("static regex")
    })
}

/// Local wall-clock (year, month 1-12, day, hour, minute) of an instant.
#[cfg(unix)]
#[allow(clippy::useless_conversion, clippy::unnecessary_cast)]
fn local_parts(ms: i64) -> Option<(i64, i64, i64, i64, i64)> {
    let t: libc::time_t = ms.div_euclid(1000).try_into().ok()?;
    // SAFETY: localtime_r writes only into the tm we own.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return None;
    }
    Some((
        i64::from(tm.tm_year) + 1900,
        i64::from(tm.tm_mon) + 1,
        i64::from(tm.tm_mday),
        i64::from(tm.tm_hour),
        i64::from(tm.tm_min),
    ))
}

/// Epoch ms of a local wall-clock time (the inverse of `local_parts`).
#[cfg(unix)]
#[allow(clippy::useless_conversion, clippy::unnecessary_cast)]
fn local_wall_ms(year: i64, month: i64, day: i64, hour: i64, minute: i64) -> Option<i64> {
    // SAFETY: mktime reads and writes only the tm we own.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = i32::try_from(year - 1900).ok()?;
    tm.tm_mon = i32::try_from(month - 1).ok()?;
    tm.tm_mday = i32::try_from(day).ok()?;
    tm.tm_hour = i32::try_from(hour).ok()?;
    tm.tm_min = i32::try_from(minute).ok()?;
    tm.tm_sec = 0;
    tm.tm_isdst = -1;
    let t = unsafe { libc::mktime(&mut tm) };
    if t == -1 {
        return None;
    }
    Some(t as i64 * 1000)
}

/// `parseRetryDeadlineMs`: a wall-clock deadline in "try again at 8:58 PM"
/// phrasing, returned as milliseconds from `now` (positive).
///
/// As in TypeScript, a bare clock is read in LOCAL time and rolls to tomorrow
/// when it has already passed. Unix only: on Windows every wall-clock hint is
/// `None` (the same trade-off as `localtime.rs`), leaving the jittered ladder.
pub fn parse_retry_deadline_ms(text: &str, now: i64) -> Option<u64> {
    if let Some(caps) = retry_at_iso().captures(text) {
        let raw = caps.get(1)?.as_str().replacen(' ', "T", 1);
        let at = js::parse_iso(&raw)?.round() as i64;
        if at > now {
            return Some((at - now) as u64);
        }
        // A parsed-but-past deadline means the window already closed.
        return None;
    }
    let caps = retry_at_clock().captures(text)?;
    let mut hour: i64 = caps.get(1)?.as_str().parse().ok()?;
    let minute: i64 = caps.get(2).map_or(Some(0), |m| m.as_str().parse().ok())?;
    let meridiem = caps
        .get(3)
        .map(|m| m.as_str().to_lowercase().replace('.', ""));
    if minute > 59 {
        return None;
    }
    match meridiem.as_deref() {
        Some("pm") if hour < 12 => hour += 12,
        Some("am") if hour == 12 => hour = 0,
        _ => {}
    }
    if hour > 23 {
        return None;
    }
    #[cfg(unix)]
    {
        let (year, month, day, _, _) = local_parts(now)?;
        let target = local_wall_ms(year, month, day, hour, minute)?;
        let mut delta = target - now;
        // Already past today → the provider means tomorrow.
        if delta <= 0 {
            delta += 24 * 60 * 60 * 1000;
        }
        Some(delta as u64)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_markers_and_status() {
        assert_eq!(
            classify_failure("claude api error: authentication_failed", None, None),
            HarnessFailureCause::Auth
        );
        assert_eq!(
            classify_failure("claude api error: rate_limit", None, None),
            HarnessFailureCause::RateLimit
        );
        assert_eq!(
            classify_failure("something vague", Some(429), None),
            HarnessFailureCause::RateLimit
        );
        assert_eq!(
            classify_failure("something vague", Some(401), None),
            HarnessFailureCause::Auth
        );
        assert_eq!(
            classify_failure("processed 1429 tokens, then died", None, None),
            HarnessFailureCause::Other
        );
        assert_eq!(
            classify_failure("error at log line 4290", None, None),
            HarnessFailureCause::Other
        );
        assert_eq!(
            classify_failure("claude exited with code 1", None, None),
            HarnessFailureCause::Other
        );
        assert_eq!(
            classify_failure("empty reply", None, None),
            HarnessFailureCause::Empty
        );
        assert_eq!(
            classify_failure("claude exited with code 1: empty file", None, None),
            HarnessFailureCause::Other
        );
    }

    #[test]
    fn auth_wins_over_timeout_wording() {
        assert_eq!(
            classify_failure(
                "claude timed out after 5ms: authentication_failed",
                None,
                None
            ),
            HarnessFailureCause::Auth
        );
    }

    #[test]
    fn timeout_markers() {
        assert_eq!(
            classify_failure(
                "claude timed out after 600000ms (hard wall-clock cap)",
                None,
                None
            ),
            HarnessFailureCause::Timeout
        );
        assert_eq!(
            classify_failure(
                "pi produced no output within 30000ms of startup (likely wedged on the MCP/init handshake)",
                None,
                None
            ),
            HarnessFailureCause::Timeout
        );
    }

    #[test]
    fn failure_is_classified_from_the_stderr_tail_too() {
        let stderr = [
            "Error: You've hit your usage limit. Upgrade to Pro or try again at 8:58 PM",
            "retry after 25s",
        ]
        .join("\n");
        assert_eq!(
            classify_failure("codex exited with code 1", None, Some(&stderr)),
            HarnessFailureCause::RateLimit
        );
        assert_eq!(parse_retry_after_ms(&stderr), Some(25_000));
        assert_eq!(
            classify_failure("codex exited with code 1", Some(401), Some(&stderr)),
            HarnessFailureCause::Auth
        );
    }

    #[test]
    fn retry_after_durations() {
        assert_eq!(parse_retry_after_ms("retry-after: 30"), Some(30_000));
        assert_eq!(parse_retry_after_ms("Retry-After: 120"), Some(120_000));
        assert_eq!(
            parse_retry_after_ms("429 Too Many Requests — retry after 25s"),
            Some(25_000)
        );
        assert_eq!(
            parse_retry_after_ms("Error: rate limit reached, retry in 2 minutes"),
            Some(120_000)
        );
        assert_eq!(
            parse_retry_after_ms("try again in 90 seconds"),
            Some(90_000)
        );
        assert_eq!(
            parse_retry_after_ms("quota exceeded, retry after 3 mins"),
            Some(180_000)
        );
        assert_eq!(parse_retry_after_ms("retry in 500ms"), Some(500));
    }

    #[test]
    fn retry_after_ignores_non_hints() {
        assert_eq!(parse_retry_after_ms("429 Too Many Requests"), None);
        assert_eq!(
            parse_retry_after_ms("Rate limit exceeded, retry later"),
            None
        );
        assert_eq!(parse_retry_after_ms("claude exited with code 1"), None);
        assert_eq!(parse_retry_after_ms(""), None);
        assert_eq!(parse_retry_after_ms("retry after 0s"), None);
        assert_eq!(parse_retry_after_ms("retry-after: -5"), None);
    }

    #[test]
    fn deadline_duration_phrasing_is_left_to_the_other_parser() {
        assert_eq!(parse_retry_after_ms("or try again at 8:58 PM."), None);
        assert_eq!(parse_retry_deadline_ms("try again in 90 seconds", 0), None);
    }

    #[test]
    fn iso_deadline_is_honoured_and_past_iso_is_dropped() {
        // 2026-09-19T14:58:00Z
        let now = js::parse_iso("2026-09-19T14:58:00Z").unwrap() as i64;
        assert_eq!(
            parse_retry_deadline_ms("quota resets at 2026-09-19T16:28:00Z", now),
            Some(90 * 60_000)
        );
        assert_eq!(
            parse_retry_deadline_ms("quota resets at 2026-09-19T14:00:00Z", now),
            None
        );
    }

    #[test]
    fn bare_clock_without_a_retry_verb_is_ignored() {
        assert_eq!(
            parse_retry_deadline_ms("request started at 8:58 PM and failed", 0),
            None
        );
        assert_eq!(parse_retry_deadline_ms("try again at 99:99", 0), None);
    }

    #[cfg(unix)]
    #[test]
    fn bare_clock_reads_local_time_and_rolls_to_tomorrow() {
        // 16:58 local on 2026-09-19.
        let now = local_wall_ms(2026, 9, 19, 16, 58).unwrap();
        assert_eq!(
            parse_retry_deadline_ms("or try again at 8:58 PM.", now),
            Some(4 * 3_600_000)
        );
        assert_eq!(
            parse_retry_deadline_ms("rate limit resets at 20:58", now),
            Some(4 * 3_600_000)
        );
        // 09:00 AM already passed today → tomorrow: 16h02m from 16:58.
        assert_eq!(
            parse_retry_deadline_ms("try again at 9:00 AM", now),
            Some(16 * 3_600_000 + 2 * 60_000)
        );
    }
}
