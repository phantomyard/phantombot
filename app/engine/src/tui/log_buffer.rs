//! The log pane's store: a bounded ring of recent log lines
//! (`src/tui/logBuffer.ts`), R8.
//!
//! While the TUI runs, log output is CAPTURED rather than printed (see
//! `lib/logSink.ts`) — otherwise the orchestrator's JSON lines land on top of
//! the frame, which is what made the app look like a widget pasted into a
//! shell. Captured is not discarded, though: `^l` shows this buffer, so "what
//! is it doing?" is still answerable without leaving the app or tailing a
//! file.
//!
//! Bounded on purpose. A long-running session with debug logging on would
//! otherwise grow without limit in a process the user never restarts. The cap
//! is deliberately generous (#478 asks for "too much rather than too little")
//! and tunable with `PHANTOMBOT_TUI_LOG_LINES` for a debugging session that
//! wants more.
//!
//! A line that does not parse as logger JSON is kept verbatim at level `raw`:
//! a harness's stderr goes into the same buffer, and dropping what did not
//! parse would hide exactly the failure the pane exists to show.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::js;

/// Default ring size, overridable with `PHANTOMBOT_TUI_LOG_LINES`.
pub const DEFAULT_BUFFER_LIMIT: usize = 5000;

/// `Number.parseInt(raw, 10)` for the forms an env var carries: leading
/// ECMAScript whitespace, optional sign, then as many decimal digits as are
/// there (anything after them is ignored). `None` is `NaN`.
fn parse_int_10(raw: &str) -> Option<f64> {
    let s = js::trim(raw);
    let b = s.as_bytes();
    let mut i = 0;
    let mut sign = 1.0f64;
    if let Some(&c) = b.first() {
        if c == b'+' || c == b'-' {
            if c == b'-' {
                sign = -1.0;
            }
            i = 1;
        }
    }
    let start = i;
    while b.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    if i == start {
        return None;
    }
    let digits = &s[start..i];
    let magnitude = digits.parse::<f64>().unwrap_or(f64::INFINITY);
    Some(sign * magnitude)
}

pub fn configured_buffer_limit() -> usize {
    let env = |name: &str| std::env::var(name).ok();
    configured_buffer_limit_from(&env)
}

pub fn configured_buffer_limit_from(env: &dyn Fn(&str) -> Option<String>) -> usize {
    let n = env("PHANTOMBOT_TUI_LOG_LINES")
        .as_deref()
        .and_then(parse_int_10)
        .filter(|n| n.is_finite() && *n > 0.0);
    match n {
        Some(n) => {
            if n >= usize::MAX as f64 {
                usize::MAX
            } else {
                n as usize
            }
        }
        None => DEFAULT_BUFFER_LIMIT,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LogLine {
    /// Epoch milliseconds (`f64`, like `Date.parse`; `NaN` for an unreadable
    /// `ts`).
    pub at: f64,
    pub level: String,
    pub msg: String,
    /// Structured logger context used by the System log filters.
    pub r#type: Option<String>,
    pub persona: Option<String>,
    /// The original line, for anything the parse missed.
    pub raw: String,
}

/// `^([\w-]+):` — `\w` is `[A-Za-z0-9_]` (no `u` flag).
fn leading_type(msg: &str) -> Option<String> {
    let mut end = 0;
    for (i, ch) in msg.char_indices() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            end = i + ch.len_utf8();
        } else {
            break;
        }
    }
    if end == 0 {
        return None;
    }
    msg[end..].starts_with(':').then(|| msg[..end].to_string())
}

/// The nullish-coalescing chain `a ?? b ?? c`: the first non-null value, as a
/// string.
fn string_or_none(v: Option<&Value>) -> Option<String> {
    match v {
        None | Some(Value::Null) => None,
        other => Some(js::to_string(other)),
    }
}

/// Parse a logger line. The logger writes JSON, but a harness's stderr is
/// captured into the same buffer and is free-form — so a line that is not
/// JSON is kept verbatim rather than dropped, at level `raw`.
pub fn parse_log_line(raw: &str, now_ms: f64) -> LogLine {
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) {
        if let Some(msg_value) = map.get("msg") {
            // `Date.parse(ts)` when `ts` is truthy. A numeric stamp is the one
            // form not mirrored: Node coerces it to a year string
            // (`Date.parse(12345)` = year 12345), while this reads NaN.
            let at = match map.get("ts") {
                Some(v) if js::truthy(Some(v)) => js::date_parse(Some(v)).unwrap_or(f64::NAN),
                _ => now_ms,
            };
            let level = match map.get("level") {
                None | Some(Value::Null) => "info".to_string(),
                other => js::to_string(other),
            };
            let msg = js::to_string(Some(msg_value));
            let r#type = string_or_none(map.get("type"))
                .or_else(|| string_or_none(map.get("component")))
                .or_else(|| string_or_none(map.get("process")))
                .or_else(|| leading_type(&msg));
            let persona = string_or_none(map.get("persona"));
            return LogLine {
                at,
                level,
                msg,
                r#type,
                persona,
                raw: raw.to_string(),
            };
        }
    }
    LogLine {
        at: now_ms,
        level: "raw".to_string(),
        msg: raw.to_string(),
        r#type: None,
        persona: None,
        raw: raw.to_string(),
    }
}

type ListenerId = u64;

/// The bounded ring of recent log lines. Listeners are plain `Fn()` with no
/// door back into the buffer, so a repaint cannot re-enter the store.
pub struct LogBuffer {
    lines: Vec<LogLine>,
    limit: usize,
    listeners: BTreeMap<ListenerId, Box<dyn Fn()>>,
    next_id: ListenerId,
}

impl Default for LogBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_BUFFER_LIMIT)
    }
}

impl LogBuffer {
    pub fn new(limit: usize) -> Self {
        LogBuffer {
            lines: Vec::new(),
            limit,
            listeners: BTreeMap::new(),
            next_id: 1,
        }
    }

    /// Accepts a raw sink line (may contain several newline-separated lines).
    /// Blank lines (after JS trim) are dropped.
    pub fn push(&mut self, chunk: &str, now_ms: f64) {
        for raw in chunk.split('\n') {
            if js::trim(raw).is_empty() {
                continue;
            }
            self.lines.push(parse_log_line(raw, now_ms));
        }
        if self.lines.len() > self.limit {
            let excess = self.lines.len() - self.limit;
            self.lines.drain(0..excess);
        }
        self.notify();
    }

    /// Most recent last.
    pub fn all(&self) -> &[LogLine] {
        &self.lines
    }

    /// The last `n` lines, oldest first.
    pub fn tail(&self, n: usize) -> Vec<LogLine> {
        let start = self.lines.len().saturating_sub(n);
        self.lines[start..].to_vec()
    }

    pub fn subscribe(&mut self, listener: impl Fn() + 'static) -> ListenerId {
        let id = self.next_id;
        self.next_id += 1;
        self.listeners.insert(id, Box::new(listener));
        id
    }

    pub fn unsubscribe(&mut self, id: ListenerId) {
        self.listeners.remove(&id);
    }

    fn notify(&self) {
        for listener in self.listeners.values() {
            listener();
        }
    }

    pub fn listener_count(&self) -> usize {
        self.listeners.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |name: &str| map.get(name).cloned()
    }

    #[test]
    fn configured_limit_defaults_far_above_the_old_100_and_honours_the_env_override() {
        assert_eq!(configured_buffer_limit_from(&env_of(&[])), 5000);
        assert_eq!(
            configured_buffer_limit_from(&env_of(&[("PHANTOMBOT_TUI_LOG_LINES", "42")])),
            42
        );
        // Garbage must not silently produce a zero-length buffer.
        assert_eq!(
            configured_buffer_limit_from(&env_of(&[("PHANTOMBOT_TUI_LOG_LINES", "nope")])),
            5000
        );
        assert_eq!(
            configured_buffer_limit_from(&env_of(&[("PHANTOMBOT_TUI_LOG_LINES", "-1")])),
            5000
        );
        assert_eq!(
            configured_buffer_limit_from(&env_of(&[("PHANTOMBOT_TUI_LOG_LINES", "0")])),
            5000
        );
        // parseInt stops at the first non-digit and accepts a sign/whitespace.
        assert_eq!(
            configured_buffer_limit_from(&env_of(&[("PHANTOMBOT_TUI_LOG_LINES", "  120xyz")])),
            120
        );
        assert_eq!(
            configured_buffer_limit_from(&env_of(&[("PHANTOMBOT_TUI_LOG_LINES", "+7")])),
            7
        );
    }

    #[test]
    fn parses_logger_json_into_level_msg_and_context() {
        let raw = r#"{"ts":"2026-08-28T10:00:00.000Z","level":"warn","msg":"hello"}"#;
        let line = parse_log_line(raw, 1.0);
        assert_eq!(line.level, "warn");
        assert_eq!(line.msg, "hello");
        assert_eq!(line.raw, raw);
        assert_eq!(line.at, js::parse_iso("2026-08-28T10:00:00.000Z").unwrap());
        assert_eq!(line.r#type, None);
        assert_eq!(line.persona, None);
    }

    #[test]
    fn keeps_free_form_harness_stderr_verbatim_at_level_raw() {
        let raw = "Error: spawn claude ENOENT";
        let line = parse_log_line(raw, 42.0);
        assert_eq!(line.level, "raw");
        assert_eq!(line.msg, raw);
        assert_eq!(line.raw, raw);
        assert_eq!(line.at, 42.0);
        assert_eq!(line.r#type, None);
    }

    #[test]
    fn missing_level_and_ts_fall_back_to_info_and_now() {
        let line = parse_log_line(r#"{"msg":"no stamp"}"#, 77.0);
        assert_eq!(line.level, "info");
        assert_eq!(line.msg, "no stamp");
        assert_eq!(line.at, 77.0);
    }

    #[test]
    fn type_comes_from_type_then_component_then_process_then_the_msg_prefix() {
        let explicit = parse_log_line(
            r#"{"msg":"x","type":"audit","component":"c","process":"p"}"#,
            0.0,
        );
        assert_eq!(explicit.r#type.as_deref(), Some("audit"));

        let component = parse_log_line(r#"{"msg":"x","component":"c","process":"p"}"#, 0.0);
        assert_eq!(component.r#type.as_deref(), Some("c"));

        let process = parse_log_line(r#"{"msg":"x","process":"p"}"#, 0.0);
        assert_eq!(process.r#type.as_deref(), Some("p"));

        let from_msg = parse_log_line(r#"{"msg":"bash: ran the doctor"}"#, 0.0);
        assert_eq!(from_msg.r#type.as_deref(), Some("bash"));

        // `[\w-]+` only: a space or punctuation before the colon never matches.
        let spaced = parse_log_line(r#"{"msg":"not a type: nope"}"#, 0.0);
        assert_eq!(spaced.r#type, None);
        let empty_prefix = parse_log_line(r#"{"msg":": leading colon"}"#, 0.0);
        assert_eq!(empty_prefix.r#type, None);
        let dashed = parse_log_line(r#"{"msg":"my-task_1: done"}"#, 0.0);
        assert_eq!(dashed.r#type.as_deref(), Some("my-task_1"));
    }

    #[test]
    fn a_json_line_without_msg_or_a_non_object_falls_back_to_raw() {
        assert_eq!(parse_log_line(r#"{"level":"info"}"#, 9.0).level, "raw");
        assert_eq!(parse_log_line(r#"["a","b"]"#, 9.0).level, "raw");
        assert_eq!(parse_log_line(r#""just a string""#, 9.0).level, "raw");
        assert_eq!(parse_log_line("null", 9.0).level, "raw");
    }

    #[test]
    fn splits_multi_line_chunks_skips_blank_lines_and_stays_bounded() {
        let mut buffer = LogBuffer::new(3);
        buffer.push("a\nb\n\nc\n", 0.0);
        buffer.push("d\n", 0.0);
        let msgs: Vec<String> = buffer.all().iter().map(|l| l.msg.clone()).collect();
        assert_eq!(msgs, vec!["b", "c", "d"]);
        let tail: Vec<String> = buffer.tail(2).iter().map(|l| l.msg.clone()).collect();
        assert_eq!(tail, vec!["c", "d"]);
        assert_eq!(buffer.tail(99).len(), 3);
    }

    #[test]
    fn the_ring_evicts_oldest_first_at_its_limit() {
        let mut buffer = LogBuffer::new(3);
        for n in [1, 2, 3, 4] {
            buffer.push(&format!("line {n}"), 0.0);
        }
        let msgs: Vec<String> = buffer.all().iter().map(|l| l.msg.clone()).collect();
        assert_eq!(msgs, vec!["line 2", "line 3", "line 4"]);
    }

    #[test]
    fn notifies_subscribers_in_order_and_stops_after_unsubscribe() {
        let mut buffer = LogBuffer::new(10);
        let calls = Rc::new(RefCell::new(0usize));
        let seen = calls.clone();
        let id = buffer.subscribe(move || *seen.borrow_mut() += 1);
        buffer.push("one\n", 0.0);
        assert_eq!(*calls.borrow(), 1);
        buffer.unsubscribe(id);
        buffer.unsubscribe(id);
        buffer.unsubscribe(999);
        buffer.push("two\n", 0.0);
        assert_eq!(*calls.borrow(), 1);
        assert_eq!(buffer.listener_count(), 0);
    }

    #[test]
    fn a_chunk_of_only_blank_lines_still_notifies() {
        let mut buffer = LogBuffer::new(10);
        let calls = Rc::new(RefCell::new(0usize));
        let seen = calls.clone();
        buffer.subscribe(move || *seen.borrow_mut() += 1);
        buffer.push("\n\n", 0.0);
        assert_eq!(buffer.all().len(), 0);
        assert_eq!(*calls.borrow(), 1);
    }

    #[test]
    fn persona_and_msg_use_js_stringification() {
        let line = parse_log_line(r#"{"msg":42,"persona":"kai"}"#, 0.0);
        assert_eq!(line.msg, "42");
        assert_eq!(line.persona.as_deref(), Some("kai"));
        let null_msg = parse_log_line(r#"{"msg":null}"#, 5.0);
        assert_eq!(null_msg.level, "info");
        assert_eq!(null_msg.msg, "null");
        let numeric_ts = parse_log_line(r#"{"msg":"m","ts":0}"#, 5.0);
        // `ts: 0` is falsy in JS, so Date.now() is used.
        assert_eq!(numeric_ts.at, 5.0);
    }
}
