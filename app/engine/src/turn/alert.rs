//! Failure classification and retry hints
//! (src/lib/harnessAlert.ts: classifyFailure, parseRetryAfterMs,
//! parseRetryDeadlineMs, ALERT_SEND_TIMEOUT_MS).
//!
//! The alerter itself (incident state, degradation thresholds, channel
//! sending) arrives with the orchestrator's fallback chain; the runner needs
//! these three pure functions at the non-zero-exit path.

use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::js;
use crate::tasks::format::utf16_prefix;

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

/** Consecutive failures on one harness before a DEGRADED alert fires. */
pub const DEGRADE_AFTER_FAILURES: usize = 3;

/** Floor between repeat alerts of the same kind within one open incident. */
pub const REALERT_MS: i64 = 6 * 60 * 60 * 1000;

/// Sends one alert line to the owner; `persona` is the persona whose turn
/// produced the alert (#638). Contracted to never throw (a panic is caught at
/// the thread boundary).
pub type AlertSender = Arc<dyn Fn(&str, Option<&str>) + Send + Sync>;

#[derive(Clone)]
struct IncidentState {
    consecutive_failures: usize,
    cause: HarnessFailureCause,
    alerted_at: HashMap<&'static str, i64>,
}

/// `HarnessAlertOptions` + `HarnessAlerter`: decides when to SPEAK about a
/// degraded or exhausted harness. Not a scheduler and not a retry policy.
pub struct HarnessAlerter {
    incidents: Mutex<HashMap<String, IncidentState>>,
    send: Mutex<Option<AlertSender>>,
    host: Mutex<Option<String>>,
    now: Box<dyn Fn() -> i64 + Send + Sync>,
    send_timeout_ms: u64,
}

impl Default for HarnessAlerter {
    fn default() -> Self {
        Self::new()
    }
}

impl HarnessAlerter {
    pub fn new() -> Self {
        Self {
            incidents: Mutex::new(HashMap::new()),
            send: Mutex::new(None),
            host: Mutex::new(None),
            now: Box::new(|| js::now_ms().round() as i64),
            send_timeout_ms: ALERT_SEND_TIMEOUT_MS,
        }
    }

    /// Test seam — clock, host, sender and deadline injected.
    pub fn with_options(
        send: Option<AlertSender>,
        now: Option<Box<dyn Fn() -> i64 + Send + Sync>>,
        host: Option<&str>,
        send_timeout_ms: Option<u64>,
    ) -> Self {
        Self {
            incidents: Mutex::new(HashMap::new()),
            send: Mutex::new(send),
            host: Mutex::new(host.map(str::to_string)),
            now: now.unwrap_or_else(|| Box::new(|| js::now_ms().round() as i64)),
            send_timeout_ms: send_timeout_ms.unwrap_or(ALERT_SEND_TIMEOUT_MS),
        }
    }

    /// Install the sender once host config is loaded. Until then every alert
    /// is a no-op — `ask`, tests and one-shot CLI paths have no channel.
    pub fn configure(&self, send: AlertSender, host: Option<&str>) {
        *self.send.lock().unwrap() = Some(send);
        *self.host.lock().unwrap() = host.map(str::to_string);
    }

    pub fn enabled(&self) -> bool {
        self.send.lock().unwrap().is_some()
    }

    /// Record a recoverable failure; returns the incident's failure count.
    pub fn note_failure(
        &self,
        harness_id: &str,
        error: &str,
        http_status: Option<u16>,
        stderr_tail: Option<&[String]>,
    ) -> usize {
        let joined = stderr_tail.map(|l| l.join("\n"));
        let cause = classify_failure(error, http_status, joined.as_deref());
        let mut incidents = self.incidents.lock().unwrap();
        let state = incidents
            .entry(harness_id.to_string())
            .or_insert_with(|| IncidentState {
                consecutive_failures: 0,
                cause,
                alerted_at: HashMap::new(),
            });
        // A run is per-CAUSE: changing cause starts a fresh count, while
        // alerted_at SURVIVES so a flapping cause is no way around the floor.
        if state.cause != cause {
            state.consecutive_failures = 0;
        }
        state.consecutive_failures += 1;
        state.cause = cause;
        state.consecutive_failures
    }

    /// Close the incident — the harness answered a turn.
    pub fn note_success(&self, harness_id: &str) {
        self.incidents.lock().unwrap().remove(harness_id);
    }

    /// The harness failed but the turn still ended. Alerts once the run
    /// crosses DEGRADE_AFTER_FAILURES, only for `auth` and `empty`.
    pub fn note_degraded(&self, harness_id: &str, served_by: Option<&str>, persona: Option<&str>) {
        let state = {
            let incidents = self.incidents.lock().unwrap();
            match incidents.get(harness_id) {
                Some(s) => s.clone(),
                None => return,
            }
        };
        if state.cause != HarnessFailureCause::Auth && state.cause != HarnessFailureCause::Empty {
            return;
        }
        if state.consecutive_failures < DEGRADE_AFTER_FAILURES {
            return;
        }
        let served = match served_by {
            Some(s) => format!("{s} serving"),
            None => "no fallback left".to_string(),
        };
        let line = if state.cause == HarnessFailureCause::Auth {
            format!(
                "\u{1f511} {harness_id} auth failure \u{d7}{}{} \u{b7} {served}, run `{harness_id} /login`",
                state.consecutive_failures,
                self.host_tag()
            )
        } else {
            format!(
                "\u{1f507} {harness_id} empty reply \u{d7}{}{} \u{b7} {served}, harness returns no text",
                state.consecutive_failures,
                self.host_tag()
            )
        };
        self.emit(harness_id, "degraded", &line, persona);
    }

    /// Nothing in the chain could answer — always alerts (subject to the
    /// per-kind re-alert floor).
    #[allow(clippy::too_many_arguments)]
    pub fn note_exhausted(
        &self,
        harness_id: &str,
        error: &str,
        http_status: Option<u16>,
        chain: &[&str],
        stderr_tail: Option<&[String]>,
        persona: Option<&str>,
        earlier: Option<(&str, &str)>,
    ) {
        let joined = stderr_tail.map(|l| l.join("\n"));
        let cause = classify_failure(error, http_status, joined.as_deref());
        let label = match cause {
            HarnessFailureCause::RateLimit => "rate limited",
            HarnessFailureCause::Auth => "auth failure",
            HarnessFailureCause::Timeout => "timed out",
            _ => "harness error",
        };
        let detail = match (cause, http_status) {
            (HarnessFailureCause::RateLimit, Some(status)) => format!(" {status}"),
            (HarnessFailureCause::RateLimit, None) => " 429".to_string(),
            _ => String::new(),
        };
        let chain_text = if chain.is_empty() {
            String::new()
        } else {
            format!(" [{}]", chain.join(" \u{2192} "))
        };
        let exhaustion = if chain.len() <= 1 {
            "no usable fallback configured"
        } else {
            "no fallback left"
        };
        let stderr_preview = match stderr_tail {
            Some(lines) if !lines.is_empty() => {
                let start = lines.len().saturating_sub(2);
                let preview: Vec<String> = lines[start..]
                    .iter()
                    .map(|l| utf16_prefix(l, 200))
                    .collect();
                format!(" \u{b7} {}", preview.join(" | "))
            }
            _ => String::new(),
        };
        let earlier_preview = match earlier {
            Some((id, excerpt)) if id != harness_id => {
                format!(" \u{b7} {id}: {}", utf16_prefix(excerpt, 160))
            }
            _ => String::new(),
        };
        let line = format!(
            "\u{1f6a8} {harness_id} {label}{detail}{} \u{b7} {exhaustion}{chain_text}, turn undelivered{stderr_preview}{earlier_preview}",
            self.host_tag()
        );
        self.emit(harness_id, "exhausted", &line, persona);
    }

    /// Drop all state. Tests only.
    pub fn clear(&self) {
        self.incidents.lock().unwrap().clear();
    }

    /// Resolve the send within `send_timeout_ms` — a relay that accepts the
    /// socket and never ACKs must not stall the turn the alert reports on.
    /// The send thread is abandoned on timeout, fire-and-forget.
    fn with_deadline(&self, send: AlertSender, message: String, persona: Option<String>) {
        let (tx, rx) = mpsc::channel::<()>();
        std::thread::spawn(move || {
            send(&message, persona.as_deref());
            let _ = tx.send(());
        });
        let _ = rx.recv_timeout(Duration::from_millis(self.send_timeout_ms));
    }

    /// ` \ud83d\udda5 <host>` — empty when the host is unknown.
    fn host_tag(&self) -> String {
        match self.host.lock().unwrap().as_deref() {
            Some(host) => format!(" \u{1f5a5} {host}"),
            None => String::new(),
        }
    }

    /// Send, honouring per-incident dedup. Missing (exhausted path) is treated
    /// as a fresh incident so the alert still goes out.
    fn emit(&self, harness_id: &str, kind: &'static str, message: &str, persona: Option<&str>) {
        let Some(send) = self.send.lock().unwrap().clone() else {
            return;
        };
        let now = (self.now)();
        {
            let mut incidents = self.incidents.lock().unwrap();
            let state = incidents
                .entry(harness_id.to_string())
                .or_insert_with(|| IncidentState {
                    consecutive_failures: 1,
                    cause: HarnessFailureCause::Other,
                    alerted_at: HashMap::new(),
                });
            if let Some(&last) = state.alerted_at.get(kind) {
                if now - last < REALERT_MS {
                    return;
                }
            }
            state.alerted_at.insert(kind, now);
        }
        self.with_deadline(send, message.to_string(), persona.map(str::to_string));
    }
}

/// Process-wide alerter, mirroring `cooldownStore`. Silent until `phantombot
/// run` installs a sender.
pub fn global_alerter() -> &'static HarnessAlerter {
    static ALERTER: OnceLock<HarnessAlerter> = OnceLock::new();
    ALERTER.get_or_init(HarnessAlerter::new)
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

    fn new_alerter(clock: Arc<Mutex<i64>>) -> (Arc<HarnessAlerter>, Arc<Mutex<Vec<String>>>) {
        let sent: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = sent.clone();
        let c = clock.clone();
        let alerter = Arc::new(HarnessAlerter::with_options(
            Some(Arc::new(move |m: &str, _p: Option<&str>| {
                sink.lock().unwrap().push(m.to_string());
            })),
            Some(Box::new(move || *c.lock().unwrap())),
            Some("robbie"),
            None,
        ));
        (alerter, sent)
    }

    fn fail_n_times(alerter: &HarnessAlerter, n: usize, error: &str, served_by: Option<&str>) {
        for _ in 0..n {
            alerter.note_failure("claude", error, None, None);
            alerter.note_degraded("claude", served_by, None);
        }
    }

    #[test]
    fn degraded_stays_silent_below_threshold() {
        let clock = Arc::new(Mutex::new(0));
        let (alerter, sent) = new_alerter(clock);
        fail_n_times(
            &alerter,
            DEGRADE_AFTER_FAILURES - 1,
            "claude api error: authentication_failed",
            Some("pi"),
        );
        assert!(sent.lock().unwrap().is_empty());
    }

    #[test]
    fn degraded_fires_once_for_a_dead_credential() {
        let clock = Arc::new(Mutex::new(0));
        let (alerter, sent) = new_alerter(clock);
        fail_n_times(
            &alerter,
            DEGRADE_AFTER_FAILURES + 5,
            "claude api error: authentication_failed",
            Some("pi"),
        );
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("claude"));
        assert!(sent[0].contains("robbie"));
        assert!(sent[0].contains("pi"));
        assert!(sent[0].contains("\u{1f511} claude auth failure \u{d7}3"));
    }

    #[test]
    fn rate_limit_absorbed_by_fallback_stays_silent() {
        let clock = Arc::new(Mutex::new(0));
        let (alerter, sent) = new_alerter(clock);
        fail_n_times(
            &alerter,
            DEGRADE_AFTER_FAILURES + 3,
            "claude api error: rate_limit",
            Some("pi"),
        );
        assert!(sent.lock().unwrap().is_empty());
    }

    #[test]
    fn success_closes_incident_so_next_outage_alerts_again() {
        let clock = Arc::new(Mutex::new(0));
        let (alerter, sent) = new_alerter(clock.clone());
        let err = "claude api error: authentication_failed";
        fail_n_times(&alerter, DEGRADE_AFTER_FAILURES, err, Some("pi"));
        assert_eq!(sent.lock().unwrap().len(), 1);
        alerter.note_success("claude");
        *clock.lock().unwrap() += 60_000;
        fail_n_times(&alerter, DEGRADE_AFTER_FAILURES, err, Some("pi"));
        assert_eq!(sent.lock().unwrap().len(), 2);
    }

    #[test]
    fn unbroken_incident_honours_realert_floor() {
        let clock = Arc::new(Mutex::new(0));
        let (alerter, sent) = new_alerter(clock.clone());
        let err = "claude api error: authentication_failed";
        fail_n_times(&alerter, DEGRADE_AFTER_FAILURES, err, Some("pi"));
        assert_eq!(sent.lock().unwrap().len(), 1);
        *clock.lock().unwrap() += REALERT_MS - 1;
        fail_n_times(&alerter, 1, err, Some("pi"));
        assert_eq!(sent.lock().unwrap().len(), 1);
        *clock.lock().unwrap() += 2;
        fail_n_times(&alerter, 1, err, Some("pi"));
        assert_eq!(sent.lock().unwrap().len(), 2);
    }

    #[test]
    fn wedged_timeout_absorbed_stays_silent() {
        let clock = Arc::new(Mutex::new(0));
        let (alerter, sent) = new_alerter(clock);
        for _ in 0..DEGRADE_AFTER_FAILURES + 2 {
            alerter.note_failure("claude", "pi timed out after 300000ms", None, None);
        }
        alerter.note_degraded("claude", Some("pi"), None);
        assert!(sent.lock().unwrap().is_empty());
    }

    #[test]
    fn persistent_empty_replies_degrade_like_auth() {
        let clock = Arc::new(Mutex::new(0));
        let (alerter, sent) = new_alerter(clock);
        fail_n_times(&alerter, 1, "empty reply", Some("pi"));
        assert_eq!(sent.lock().unwrap().len(), 0);
        fail_n_times(
            &alerter,
            DEGRADE_AFTER_FAILURES - 1,
            "empty reply",
            Some("pi"),
        );
        {
            let sent = sent.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert!(sent[0].contains("empty reply"));
            assert!(sent[0].contains("pi serving"));
            assert!(sent[0].contains("\u{1f507} claude empty reply"));
        }
        alerter.note_success("claude");
        fail_n_times(
            &alerter,
            DEGRADE_AFTER_FAILURES - 1,
            "empty reply",
            Some("pi"),
        );
        assert_eq!(sent.lock().unwrap().len(), 1);
    }

    #[test]
    fn no_served_by_says_no_fallback_left() {
        let clock = Arc::new(Mutex::new(0));
        let (alerter, sent) = new_alerter(clock);
        for _ in 0..DEGRADE_AFTER_FAILURES {
            alerter.note_failure("pi", "empty reply", None, None);
            alerter.note_degraded("pi", None, None);
        }
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("pi empty reply"));
        assert!(sent[0].contains("no fallback left"));
        assert!(!sent[0].contains("serving"));
    }

    #[test]
    fn mixed_causes_do_not_inflate_an_auth_count() {
        let clock = Arc::new(Mutex::new(0));
        let (alerter, sent) = new_alerter(clock);
        fail_n_times(
            &alerter,
            DEGRADE_AFTER_FAILURES - 1,
            "claude api error: rate_limit",
            Some("pi"),
        );
        fail_n_times(
            &alerter,
            1,
            "claude api error: authentication_failed",
            Some("pi"),
        );
        assert!(sent.lock().unwrap().is_empty());

        fail_n_times(&alerter, 4, "claude api error: rate_limit", Some("pi"));
        fail_n_times(
            &alerter,
            DEGRADE_AFTER_FAILURES,
            "claude api error: authentication_failed",
            Some("pi"),
        );
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains(&format!("\u{d7}{DEGRADE_AFTER_FAILURES}")));
    }

    #[test]
    fn stray_non_auth_failure_resets_run_but_not_floor() {
        let clock = Arc::new(Mutex::new(0));
        let (alerter, sent) = new_alerter(clock);
        fail_n_times(
            &alerter,
            DEGRADE_AFTER_FAILURES + 2,
            "claude api error: authentication_failed",
            Some("pi"),
        );
        assert_eq!(sent.lock().unwrap().len(), 1);
        alerter.note_success("claude");
        fail_n_times(
            &alerter,
            2,
            "claude api error: authentication_failed",
            Some("pi"),
        );
        fail_n_times(&alerter, 1, "empty reply", Some("pi"));
        assert_eq!(sent.lock().unwrap().len(), 1);
        fail_n_times(
            &alerter,
            DEGRADE_AFTER_FAILURES,
            "claude api error: authentication_failed",
            Some("pi"),
        );
        assert_eq!(sent.lock().unwrap().len(), 2);
    }

    #[test]
    fn hanging_sender_cannot_stall_the_turn() {
        let alerter = HarnessAlerter::with_options(
            Some(Arc::new(|_: &str, _: Option<&str>| {
                std::thread::sleep(Duration::from_secs(5));
            })),
            None,
            None,
            Some(50),
        );
        let started = std::time::Instant::now();
        alerter.note_exhausted(
            "claude",
            "claude api error: rate_limit",
            None,
            &["claude"],
            None,
            None,
            None,
        );
        assert!(started.elapsed() < Duration::from_millis(1000));
    }

    #[test]
    fn exhausted_names_rate_limit_and_missing_fallback() {
        let clock = Arc::new(Mutex::new(0));
        let (alerter, sent) = new_alerter(clock);
        alerter.note_exhausted(
            "claude",
            "claude api error: rate_limit",
            None,
            &["claude"],
            None,
            None,
            None,
        );
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(!sent[0].contains('\n'));
        assert!(sent[0].contains("\u{1f6a8} claude rate limited 429"));
        assert!(sent[0].contains("no usable fallback configured [claude]"));
    }

    #[test]
    fn exhausted_generic_outage_reports_chain() {
        let clock = Arc::new(Mutex::new(0));
        let (alerter, sent) = new_alerter(clock);
        alerter.note_exhausted(
            "pi",
            "pi exited with code 1",
            None,
            &["claude", "pi"],
            None,
            None,
            None,
        );
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("harness error"));
        assert!(!sent[0].contains("rate limited"));
        assert!(sent[0].contains("[claude \u{2192} pi]"));
        assert!(sent[0].contains("no fallback left"));
        assert!(!sent[0].contains("no usable fallback configured"));
    }

    #[test]
    fn exhausted_names_a_wedged_harness() {
        let clock = Arc::new(Mutex::new(0));
        let (alerter, sent) = new_alerter(clock);
        alerter.note_exhausted(
            "pi",
            "pi timed out after 300000ms",
            None,
            &["pi"],
            None,
            None,
            None,
        );
        let sent = sent.lock().unwrap();
        assert!(sent[0].contains("\u{1f6a8} pi timed out"));
        assert!(!sent[0].contains("harness error"));
        assert!(sent[0].contains("no usable fallback configured [pi]"));
        assert!(!sent[0].contains("no fallback left"));
    }

    #[test]
    fn exhausted_surfaces_last_two_stderr_lines_and_earlier_failure() {
        let clock = Arc::new(Mutex::new(0));
        let (alerter, sent) = new_alerter(clock);
        let tail: Vec<String> = vec![
            "some old line".into(),
            "rate limit exceeded".into(),
            "retrying in 60s".into(),
        ];
        alerter.note_exhausted(
            "pi",
            "pi exited with code 1",
            None,
            &["claude", "pi"],
            Some(&tail),
            Some("omar"),
            Some(("claude", "claude api error: rate_limit")),
        );
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("rate limit exceeded | retrying in 60s"));
        assert!(!sent[0].contains("some old line"));
        assert!(!sent[0].contains('\n'));
        assert!(sent[0].contains(" \u{b7} claude: claude api error: rate_limit"));
    }

    #[test]
    fn exhausted_silent_without_sender_and_survives_a_panicking_sender() {
        let alerter = HarnessAlerter::new();
        assert!(!alerter.enabled());
        alerter.note_exhausted(
            "claude",
            "claude api error: rate_limit",
            None,
            &["claude"],
            None,
            None,
            None,
        );

        let alerter = HarnessAlerter::with_options(
            Some(Arc::new(|_: &str, _: Option<&str>| panic!("telegram down"))),
            None,
            None,
            None,
        );
        alerter.note_exhausted(
            "claude",
            "claude api error: rate_limit",
            None,
            &["claude"],
            None,
            None,
            None,
        );
    }

    #[test]
    fn alert_truncates_in_utf16_units() {
        let clock = Arc::new(Mutex::new(0));
        let (alerter, sent) = new_alerter(clock);
        // 159 a's + a 2-unit emoji: slice(0,160) cuts it mid-pair — bun
        // writes the lone surrogate as U+FFFD.
        let excerpt = format!("{}{}", "a".repeat(159), "\u{1f600}");
        alerter.note_exhausted(
            "pi",
            "pi exited with code 1",
            None,
            &["claude", "pi"],
            None,
            None,
            Some(("claude", excerpt.as_str())),
        );
        let sent = sent.lock().unwrap();
        assert!(sent[0].contains(&format!("\u{b7} claude: {}\u{fffd}", "a".repeat(159))));
        assert!(!sent[0].contains("\u{1f600}"));
    }
}
