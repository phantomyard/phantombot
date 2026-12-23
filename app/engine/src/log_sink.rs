//! `src/lib/logSink.ts`: where log lines go.
//!
//! The logger writes JSON lines to stderr, which is correct for a daemon and
//! wrong for a full-screen app: stderr is the same terminal the TUI is drawing
//! on, so every `log.info` lands on top of the frame. The destination is
//! therefore installable; nothing about WHAT is logged changes (levels,
//! redaction and formatting stay in [`crate::log`]). This module owns only the
//! last hop, and the default hop is the same stderr write as before, so every
//! non-TUI entrypoint is byte-identical.
//!
//! A single sink rather than a list: two writers to one terminal is the bug
//! being fixed here, not a feature. `set_log_sink` returns a restore closure
//! holding the previous destination, exactly like TypeScript's returned thunk.
//!
//! Like TypeScript's `writeLogLine`, an active engine scope's `log_sink` (an
//! embedding application's per-call destination) wins over the process-wide
//! sink; outside a scope the process-wide sink applies exactly as before.

use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock};

/// A log destination: one already-formatted, already-redacted line.
pub type LogSink = Arc<dyn Fn(&str) + Send + Sync>;

static CURRENT: OnceLock<Mutex<Option<LogSink>>> = OnceLock::new();

fn current() -> &'static Mutex<Option<LogSink>> {
    CURRENT.get_or_init(|| Mutex::new(None))
}

/// Install a sink; returns a function restoring the previous one.
pub fn set_log_sink(sink: impl Fn(&str) + Send + Sync + 'static) -> impl FnOnce() {
    let previous = {
        let mut slot = current().lock().unwrap_or_else(|e| e.into_inner());
        slot.replace(Arc::new(sink))
    };
    move || {
        let mut slot = current().lock().unwrap_or_else(|e| e.into_inner());
        *slot = previous;
    }
}

/// Route one already-formatted, already-redacted line.
pub fn write_log_line(line: &str) {
    if let Some(scoped) = crate::engine_scope::scoped_log_sink() {
        scoped(line);
        return;
    }
    let sink = {
        let slot = current().lock().unwrap_or_else(|e| e.into_inner());
        slot.clone()
    };
    match sink {
        Some(sink) => sink(line),
        None => {
            let mut err = std::io::stderr().lock();
            let _ = err.write_all(line.as_bytes());
        }
    }
}

/// True when logs are being captured rather than written to the terminal.
pub fn log_sink_is_captured() -> bool {
    let slot = current().lock().unwrap_or_else(|e| e.into_inner());
    slot.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    /// One test at a time: the sink is process-wide, like TypeScript's module
    /// state, and a sibling test's `log::*` call could otherwise land inside
    /// our capture window.
    static SERIAL: StdMutex<()> = StdMutex::new(());

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        SERIAL.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn default_sink_is_not_captured_and_writes_stderr() {
        let _g = lock();
        assert!(!log_sink_is_captured());
        write_log_line("log-sink-test: default line\n");
        assert!(!log_sink_is_captured());
    }

    /// Only our lines: other lib tests log concurrently through the same
    /// process-wide sink (they run on their own threads).
    fn ours(lines: &StdMutex<Vec<String>>) -> Vec<String> {
        lines
            .lock()
            .unwrap()
            .iter()
            .filter(|l| {
                l.starts_with("one\n")
                    || l.starts_with("two\n")
                    || l.starts_with("three\n")
                    || l.starts_with("inner\n")
                    || l.starts_with("outer\n")
            })
            .cloned()
            .collect()
    }

    #[test]
    fn installed_sink_captures_lines_and_restore_returns_to_stderr() {
        let _g = lock();
        let captured = Arc::new(StdMutex::new(Vec::<String>::new()));
        let c = captured.clone();
        let restore = set_log_sink(move |line| {
            c.lock().unwrap().push(line.to_string());
        });
        assert!(log_sink_is_captured());
        write_log_line("one\n");
        write_log_line("two\n");
        assert_eq!(
            ours(&captured),
            vec!["one\n".to_string(), "two\n".to_string()]
        );

        restore();
        assert!(!log_sink_is_captured());
        write_log_line("three\n");
        assert_eq!(
            ours(&captured),
            vec!["one\n".to_string(), "two\n".to_string()]
        );
    }

    #[test]
    fn restoring_an_inner_sink_reinstates_the_outer_one() {
        let _g = lock();
        let first = Arc::new(StdMutex::new(Vec::<String>::new()));
        let second = Arc::new(StdMutex::new(Vec::<String>::new()));

        let f = first.clone();
        let restore_first = set_log_sink(move |line| f.lock().unwrap().push(line.to_string()));
        let s = second.clone();
        let restore_second = set_log_sink(move |line| s.lock().unwrap().push(line.to_string()));

        write_log_line("inner\n");
        restore_second();
        assert!(log_sink_is_captured());
        write_log_line("outer\n");
        restore_first();
        assert!(!log_sink_is_captured());

        assert_eq!(ours(&second), vec!["inner\n".to_string()]);
        assert_eq!(ours(&first), vec!["outer\n".to_string()]);
    }

    #[test]
    fn logger_emit_goes_through_the_installed_sink() {
        let _g = lock();
        let captured = Arc::new(StdMutex::new(Vec::<String>::new()));
        let c = captured.clone();
        let restore = set_log_sink(move |line| c.lock().unwrap().push(line.to_string()));

        crate::log::info("log-sink-test emit", &[("n", serde_json::json!(1))]);
        restore();

        let lines = captured.lock().unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("\"msg\":\"log-sink-test emit\"")
                    && l.ends_with('\n')
                    && l.starts_with('{')),
            "expected the emitted JSON line in {lines:?}"
        );
    }

    #[test]
    fn a_scope_sink_captures_over_the_process_sink_and_restores_after() {
        use crate::engine_scope::{run_in_engine_scope, EngineScope};
        let _g = lock();
        let process = Arc::new(StdMutex::new(Vec::<String>::new()));
        let scoped = Arc::new(StdMutex::new(Vec::<String>::new()));
        let p = process.clone();
        let restore = set_log_sink(move |line| p.lock().unwrap().push(line.to_string()));
        let s = scoped.clone();
        let sink: LogSink = Arc::new(move |line: &str| s.lock().unwrap().push(line.to_string()));
        let scope = EngineScope {
            log_sink: Some(sink),
            ..EngineScope::default()
        };
        run_in_engine_scope(scope, || write_log_line("inner\n"));
        write_log_line("outer\n");
        restore();
        assert_eq!(ours(&scoped), vec!["inner\n".to_string()]);
        assert_eq!(ours(&process), vec!["outer\n".to_string()]);
    }
}
