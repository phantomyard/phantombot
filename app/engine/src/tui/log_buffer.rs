//! The log pane's store: a bounded ring of recent log lines
//! (`src/tui/logBuffer.ts`).
//!
//! While the TUI runs, log output is CAPTURED rather than printed — otherwise
//! the orchestrator's JSON lines land on top of the frame. Captured is not
//! discarded: `^l` shows this buffer, so "what is it doing?" is still
//! answerable without leaving the app.
//!
//! Bounded on purpose: a long-running session with debug logging on would
//! otherwise grow without limit. The default cap is 5000 lines, tunable with
//! `PHANTOMBOT_TUI_LOG_LINES`.
//!
//! `subscribe` in the TS module is the React store hook; the Rust TUI redraws
//! from its own state each tick, so only the store and the parser are ported.

use crate::js;
use regex::Regex;
use serde_json::Value;
use std::sync::{Mutex, OnceLock};

/// Default ring size, overridable with `PHANTOMBOT_TUI_LOG_LINES`.
pub const DEFAULT_BUFFER_LIMIT: usize = 5000;

/// The session ring: the process-wide `logBuffer` of `src/tui/logBuffer.ts`.
///
/// The TUI installs its log sink over this ring before the first snapshot
/// (`startTui`, #478), so startup noise is captured instead of printed onto
/// the frame, and the System Logs tab's `session` source reads it back.
static SESSION: OnceLock<Mutex<LogBuffer>> = OnceLock::new();

fn session_ring() -> &'static Mutex<LogBuffer> {
    SESSION.get_or_init(|| Mutex::new(LogBuffer::with_configured_limit()))
}

/// Append one already-formatted log chunk to the session ring.
pub fn push_session_line(chunk: &str) {
    let mut ring = session_ring().lock().unwrap_or_else(|e| e.into_inner());
    ring.push(chunk);
}

/// The session ring as it stands (a copy for whoever reads it next).
pub fn session_snapshot() -> LogBuffer {
    session_ring()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// `configuredBufferLimit`: `Number.parseInt(raw, 10)`, and only a finite,
/// positive result wins. A non-numeric or non-positive value falls back to 5000.
pub fn configured_buffer_limit_with(lookup: impl Fn(&str) -> Option<String>) -> usize {
    match lookup("PHANTOMBOT_TUI_LOG_LINES") {
        None => DEFAULT_BUFFER_LIMIT,
        Some(raw) => match parse_int_radix10(&raw) {
            Some(n) if n > 0.0 && n.is_finite() => n as usize,
            _ => DEFAULT_BUFFER_LIMIT,
        },
    }
}

/// `configuredBufferLimit()` reading the process environment.
pub fn configured_buffer_limit() -> usize {
    configured_buffer_limit_with(|name| std::env::var(name).ok())
}

/// One parsed log line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    /// Epoch milliseconds (`Date.parse(ts)`; 0 when an unparseable `ts` was
    /// written, where JS would carry NaN through as the number `at`).
    pub at: i64,
    pub level: String,
    pub msg: String,
    /// Structured logger context used by the System log filters.
    pub r#type: Option<String>,
    pub persona: Option<String>,
    /// The original line, for anything the parse missed.
    pub raw: String,
}

/// A bounded ring of recent log lines, most recent last.
#[derive(Debug, Clone)]
pub struct LogBuffer {
    lines: Vec<LogLine>,
    limit: usize,
}

impl LogBuffer {
    pub fn new(limit: usize) -> Self {
        Self {
            lines: Vec::new(),
            limit,
        }
    }

    /// The process-wide buffer limit (`configuredBufferLimit()`).
    pub fn with_configured_limit() -> Self {
        Self::new(configured_buffer_limit())
    }

    /// Accepts a raw sink line (may contain several newline-separated lines).
    /// Blank lines are dropped, and the ring is trimmed from the FRONT so the
    /// newest `limit` lines survive.
    pub fn push(&mut self, chunk: &str) {
        for raw in chunk.split('\n') {
            if raw.trim().is_empty() {
                continue;
            }
            self.lines.push(parse_log_line(raw));
        }
        if self.lines.len() > self.limit {
            let drop = self.lines.len() - self.limit;
            self.lines.drain(0..drop);
        }
    }

    /// Most recent last.
    pub fn all(&self) -> &[LogLine] {
        &self.lines
    }

    /// The last `n` lines, oldest first.
    pub fn tail(&self, n: i64) -> &[LogLine] {
        let len = self.lines.len() as i64;
        let from = 0.max(len - n);
        // `slice(from)` clamps past the end to the end, like JS.
        let from = (from as usize).min(self.lines.len());
        &self.lines[from..]
    }
}

/// Parse a logger line. The logger writes JSON, but a harness's stderr is
/// captured into the same buffer and is free-form — so a line that is not JSON
/// is kept verbatim rather than dropped, at level `raw`.
pub fn parse_log_line(raw: &str) -> LogLine {
    // `parsed && typeof parsed === "object" && parsed.msg !== undefined`
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) {
        if let Some(msg) = map.get("msg") {
            let at = match map.get("ts") {
                // `parsed.ts ? Date.parse(parsed.ts) : Date.now()`
                Some(ts) if js::truthy(Some(ts)) => {
                    let text = js::to_string(Some(ts));
                    js::parse_iso(&text).unwrap_or(0.0) as i64
                }
                _ => js::now_ms() as i64,
            };
            let level = match map.get("level") {
                None | Some(Value::Null) => "info".to_string(),
                Some(v) => js::to_string(Some(v)),
            };
            let msg_text = js::to_string(Some(msg));
            let structured =
                ["type", "component", "process"]
                    .iter()
                    .find_map(|k| match map.get(*k) {
                        None | Some(Value::Null) => None,
                        Some(v) => Some(js::to_string(Some(v))),
                    });
            let kind = structured.or_else(|| prefix_of(&msg_text));
            return LogLine {
                at,
                level,
                msg: msg_text,
                r#type: kind,
                persona: match map.get("persona") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(js::to_string(Some(v))),
                },
                raw: raw.to_string(),
            };
        }
    }
    LogLine {
        at: js::now_ms() as i64,
        level: "raw".to_string(),
        msg: raw.to_string(),
        r#type: None,
        persona: None,
        raw: raw.to_string(),
    }
}

/// `/^([\w-]+):/.exec(msg)?.[1]` — the logger's own prefix convention. `\w` in
/// JS is `[A-Za-z0-9_]`, so the crate's unicode-aware `\w` is spelled out.
fn prefix_of(msg: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^([A-Za-z0-9_-]+):").expect("static regex"));
    re.captures(msg).map(|c| c[1].to_string())
}

/// `Number.parseInt(raw, 10)` for the shapes that matter here: leading
/// whitespace, an optional sign, then digits (the rest of the trailing text is
/// ignored, as `parseInt` does).
pub(crate) fn parse_int_radix10(raw: &str) -> Option<f64> {
    let s = raw.trim_start_matches(|c: char| c.is_whitespace());
    let mut chars = s.chars().peekable();
    let mut negative = false;
    match chars.peek() {
        Some('+') => {
            chars.next();
        }
        Some('-') => {
            negative = true;
            chars.next();
        }
        _ => {}
    }
    let digits: String = chars.take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let n: f64 = digits.parse().ok()?;
    Some(if negative { -n } else { n })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limit_with(raw: Option<&str>) -> usize {
        configured_buffer_limit_with(|_| raw.map(|s| s.to_string()))
    }

    #[test]
    fn default_limit_is_5000() {
        assert_eq!(limit_with(None), 5000);
        assert_eq!(limit_with(Some("")), 5000);
        assert_eq!(limit_with(Some("abc")), 5000);
        assert_eq!(limit_with(Some("0")), 5000);
        assert_eq!(limit_with(Some("-3")), 5000);
    }

    #[test]
    fn limit_reads_parse_int_semantics() {
        assert_eq!(limit_with(Some("250")), 250);
        assert_eq!(limit_with(Some(" 42 ")), 42);
        assert_eq!(limit_with(Some("12abc")), 12);
        assert_eq!(limit_with(Some("3.7")), 3);
    }

    #[test]
    fn parses_a_logger_line() {
        let raw = r#"{"ts":"2026-12-22T04:00:00.000Z","level":"warn","msg":"turn: slow","type":"judge","persona":"robbie"}"#;
        let line = parse_log_line(raw);
        assert_eq!(
            line.at,
            js::parse_iso("2026-12-22T04:00:00.000Z").unwrap() as i64
        );
        assert_eq!(line.level, "warn");
        assert_eq!(line.msg, "turn: slow");
        assert_eq!(line.r#type.as_deref(), Some("judge"));
        assert_eq!(line.persona.as_deref(), Some("robbie"));
        assert_eq!(line.raw, raw);
    }

    #[test]
    fn type_falls_back_component_then_process_then_message_prefix() {
        let comp = parse_log_line(r#"{"msg":"x","component":"gateway"}"#);
        assert_eq!(comp.r#type.as_deref(), Some("gateway"));
        let proc = parse_log_line(r#"{"msg":"x","process":"tick"}"#);
        assert_eq!(proc.r#type.as_deref(), Some("tick"));
        let prefix = parse_log_line(r#"{"msg":"sandbox-broker: ready"}"#);
        assert_eq!(prefix.r#type.as_deref(), Some("sandbox-broker"));
        let none = parse_log_line(r#"{"msg":"never mind"}"#);
        assert_eq!(none.r#type, None);
        assert_eq!(none.level, "info");
    }

    #[test]
    fn non_json_and_msgless_lines_are_kept_raw() {
        let raw = parse_log_line("Error: ECONNREFUSED");
        assert_eq!(raw.level, "raw");
        assert_eq!(raw.msg, "Error: ECONNREFUSED");
        assert_eq!(raw.raw, "Error: ECONNREFUSED");
        // JSON without a `msg` field falls through to raw too.
        let object = parse_log_line(r#"{"hello":"world"}"#);
        assert_eq!(object.level, "raw");
        let arr = parse_log_line("[1,2,3]");
        assert_eq!(arr.level, "raw");
        let null = parse_log_line("null");
        assert_eq!(null.level, "raw");
    }

    #[test]
    fn missing_ts_uses_now() {
        let before = js::now_ms() as i64;
        let line = parse_log_line(r#"{"msg":"hi"}"#);
        let after = js::now_ms() as i64;
        assert!(line.at >= before && line.at <= after, "at {}", line.at);
    }

    #[test]
    fn non_string_msg_is_stringified_like_js() {
        let line = parse_log_line(r#"{"msg":42}"#);
        assert_eq!(line.msg, "42");
        let obj = parse_log_line(r#"{"msg":{"a":1}}"#);
        assert_eq!(obj.msg, "[object Object]");
    }

    #[test]
    fn push_splits_chunks_drops_blanks_and_bounds_the_ring() {
        let mut buf = LogBuffer::new(3);
        buf.push("one\n\ntwo\n   \nthree\nfour\n");
        let msgs: Vec<&str> = buf.all().iter().map(|l| l.msg.as_str()).collect();
        assert_eq!(msgs, vec!["two", "three", "four"]);
    }

    #[test]
    fn tail_returns_the_last_lines_oldest_first() {
        let mut buf = LogBuffer::new(10);
        buf.push("a\nb\nc\nd");
        let tail: Vec<&str> = buf.tail(2).iter().map(|l| l.msg.as_str()).collect();
        assert_eq!(tail, vec!["c", "d"]);
        assert_eq!(buf.tail(0).len(), 0);
        assert_eq!(buf.tail(-1).len(), 0);
        assert_eq!(buf.tail(50).len(), 4);
    }

    #[test]
    fn the_session_ring_keeps_what_the_tui_sink_pushes() {
        push_session_line(r#"{"msg":"session-ring-test-first"}"#);
        push_session_line("session-ring-test-second\nsession-ring-test-third");
        let snapshot = session_snapshot();
        let msgs: Vec<&str> = snapshot.all().iter().map(|l| l.msg.as_str()).collect();
        assert!(msgs.contains(&"session-ring-test-first"));
        assert!(msgs.contains(&"session-ring-test-second"));
        assert!(msgs.contains(&"session-ring-test-third"));
    }
}
