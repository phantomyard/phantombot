//! Bounded on-disk log of harness failure diagnostics (src/lib/harnessFailureLog.ts,
//! issue #638).
//!
//! One JSON line per harness failure, appended best-effort to
//! `<agentDir>/harness-failures/<YYYY-MM-DD>.jsonl`. Every text field is
//! bounded so a chatty stderr cannot balloon the file; persona-attributed so a
//! multi-persona host can answer "which bot's harness is dying?". Sinks never
//! throw: evidence capture sits on the failure path of a turn that is already
//! failing.

use std::fs;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};

use crate::js;
use crate::log;
use crate::tasks::format::utf16_prefix;
use crate::turn::fallback::HarnessFailureRecord;

/// Cap on retained stderr lines per record.
pub const MAX_STDERR_LINES: usize = 20;
/// Cap on each retained stderr line (chars).
pub const MAX_STDERR_LINE_CHARS: usize = 400;

/// One harness failure, as recorded by the orchestrator.
#[derive(Debug, Clone, PartialEq)]
pub struct HarnessFailureLogRecord {
    /// RFC-3339 timestamp of the failure.
    pub ts: String,
    pub persona: Option<String>,
    pub harness_id: String,
    pub error: String,
    pub http_status: Option<u16>,
    pub exit_code: Option<i32>,
    pub kill_cause: Option<String>,
    pub cause: Option<String>,
    pub stderr_tail: Vec<String>,
}

impl HarnessFailureLogRecord {
    /// From the orchestrator's evidence record (the failure clock is the
    /// fallback's, which follows the turn's injected test clock).
    pub fn from_failure(rec: &HarnessFailureRecord) -> Self {
        Self {
            ts: js::iso(rec.ts_ms as f64),
            persona: rec.persona.clone().filter(|p| !p.is_empty()),
            harness_id: rec.harness_id.clone(),
            error: rec.error.clone(),
            http_status: rec.http_status,
            exit_code: rec.exit_code,
            kill_cause: rec.kill_cause.clone().filter(|k| !k.is_empty()),
            cause: rec.cause.map(|c| c.as_str().to_string()),
            stderr_tail: rec.stderr_tail.clone(),
        }
    }
}

/// Clamp a stderr tail to the record bounds. Empty tails collapse to `None`.
pub fn bound_stderr_tail(tail: &[String]) -> Option<Vec<String>> {
    if tail.is_empty() {
        return None;
    }
    let start = tail.len().saturating_sub(MAX_STDERR_LINES);
    Some(
        tail[start..]
            .iter()
            .map(|l| utf16_prefix(l, MAX_STDERR_LINE_CHARS))
            .collect(),
    )
}

/// The JSON shape of one record: fields absent when empty, `stderrTail`
/// bounded when present.
pub fn record_json(rec: &HarnessFailureLogRecord) -> Value {
    let mut m = serde_json::Map::new();
    m.insert("ts".into(), Value::String(rec.ts.clone()));
    if let Some(p) = rec.persona.as_ref().filter(|p| !p.is_empty()) {
        m.insert("persona".into(), Value::String(p.clone()));
    }
    m.insert("harnessId".into(), Value::String(rec.harness_id.clone()));
    m.insert("error".into(), Value::String(rec.error.clone()));
    if let Some(v) = rec.http_status {
        m.insert("httpStatus".into(), json!(v));
    }
    if let Some(v) = rec.exit_code {
        m.insert("exitCode".into(), json!(v));
    }
    if let Some(v) = rec.kill_cause.as_ref().filter(|k| !k.is_empty()) {
        m.insert("killCause".into(), Value::String(v.clone()));
    }
    if let Some(v) = rec.cause.as_ref().filter(|c| !c.is_empty()) {
        m.insert("cause".into(), Value::String(v.clone()));
    }
    if let Some(tail) = bound_stderr_tail(&rec.stderr_tail) {
        m.insert("stderrTail".into(), json!(tail));
    }
    Value::Object(m)
}

fn write_record(agent_dir: &Path, rec: &HarnessFailureLogRecord) -> std::io::Result<()> {
    let dir = agent_dir.join("harness-failures");
    fs::create_dir_all(&dir)?;
    let date: String = js::iso(js::now_ms()).chars().take(10).collect();
    let file = dir.join(format!("{date}.jsonl"));
    let line = format!("{}\n", record_json(rec));
    let mut f = OpenOptions::new().create(true).append(true).open(file)?;
    f.write_all(line.as_bytes())
}

/// Build a best-effort JSONL appender under `<agentDir>/harness-failures/`.
/// A write or mkdir failure is logged once per sink (not per call) and the
/// sink degrades to a no-op.
pub fn create_harness_failure_sink(
    agent_dir: &Path,
) -> Box<dyn Fn(HarnessFailureRecord) + Send + Sync> {
    let agent_dir = agent_dir.to_path_buf();
    let broken = Arc::new(AtomicBool::new(false));
    Box::new(move |rec: HarnessFailureRecord| {
        if broken.load(Ordering::Relaxed) {
            return;
        }
        let log_rec = HarnessFailureLogRecord::from_failure(&rec);
        if let Err(err) = write_record(&agent_dir, &log_rec) {
            broken.store(true, Ordering::Relaxed);
            log::warn(
                "harnessFailureLog: write failed — sink disabled",
                &[
                    (
                        "agentDir",
                        Value::String(agent_dir.to_string_lossy().into_owned()),
                    ),
                    ("error", Value::String(err.to_string())),
                ],
            );
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bound_stderr_tail_keeps_last_20_lines_capped_at_400() {
        let lines: Vec<String> = (0..30).map(|i| format!("line {i}")).collect();
        let out = bound_stderr_tail(&lines).unwrap();
        assert_eq!(out.len(), 20);
        assert_eq!(out[0], "line 10");
        assert_eq!(out[19], "line 29");

        let long = vec!["y".repeat(1000)];
        let out = bound_stderr_tail(&long).unwrap();
        assert_eq!(out[0].len(), 400);
    }

    #[test]
    fn bound_stderr_tail_empty_or_missing_is_none() {
        assert_eq!(bound_stderr_tail(&[]), None);
    }

    #[test]
    fn record_json_omits_empty_fields_and_keeps_the_wire_shape() {
        let rec = HarnessFailureLogRecord {
            ts: "2026-10-01T10:36:00.000Z".into(),
            persona: Some("kai".into()),
            harness_id: "codex".into(),
            error: "codex exited with code 1".into(),
            http_status: None,
            exit_code: Some(1),
            kill_cause: None,
            cause: Some("rate_limit".into()),
            stderr_tail: vec!["ERROR: You've hit your usage limit.".into()],
        };
        let v = record_json(&rec);
        assert_eq!(v["ts"], "2026-10-01T10:36:00.000Z");
        assert_eq!(v["persona"], "kai");
        assert_eq!(v["harnessId"], "codex");
        assert_eq!(v["error"], "codex exited with code 1");
        assert_eq!(v["exitCode"], 1);
        assert_eq!(v["cause"], "rate_limit");
        assert_eq!(v["stderrTail"][0], "ERROR: You've hit your usage limit.");
        assert!(v.get("httpStatus").is_none());
        assert!(v.get("killCause").is_none());

        let minimal = HarnessFailureLogRecord {
            ts: "2026-10-01T10:37:00.000Z".into(),
            persona: None,
            harness_id: "native".into(),
            error: "timed out".into(),
            http_status: None,
            exit_code: None,
            kill_cause: None,
            cause: None,
            stderr_tail: vec![],
        };
        let v = record_json(&minimal);
        assert_eq!(v["harnessId"], "native");
        assert!(v.get("persona").is_none());
        assert!(v.get("stderrTail").is_none());
    }

    #[test]
    fn sink_appends_one_json_line_per_failure() {
        let dir = tempfile::tempdir().unwrap();
        let sink = create_harness_failure_sink(dir.path());
        sink(HarnessFailureRecord {
            ts_ms: 1_759_314_960_000,
            persona: Some("kai".into()),
            harness_id: "codex".into(),
            error: "codex exited with code 1".into(),
            http_status: None,
            exit_code: Some(1),
            kill_cause: None,
            cause: Some(crate::turn::alert::HarnessFailureCause::RateLimit),
            stderr_tail: vec!["ERROR: You've hit your usage limit.".into()],
        });
        sink(HarnessFailureRecord {
            ts_ms: 1_759_315_020_000,
            persona: None,
            harness_id: "native".into(),
            error: "timed out".into(),
            http_status: None,
            exit_code: None,
            kill_cause: None,
            cause: None,
            stderr_tail: vec![],
        });
        let dir_path = dir.path().join("harness-failures");
        let file = std::fs::read_dir(&dir_path)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let raw = std::fs::read_to_string(file).unwrap();
        let rows: Vec<Value> = raw
            .trim()
            .split('\n')
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["persona"], "kai");
        assert_eq!(rows[0]["harnessId"], "codex");
        assert_eq!(rows[0]["exitCode"], 1);
        assert_eq!(
            rows[0]["stderrTail"][0],
            "ERROR: You've hit your usage limit."
        );
        assert_eq!(rows[1]["harnessId"], "native");
    }

    #[test]
    fn broken_sink_degrades_to_a_silent_no_op() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("harness-failures"), "not a directory").unwrap();
        let sink = create_harness_failure_sink(dir.path());
        sink(HarnessFailureRecord {
            ts_ms: 0,
            persona: None,
            harness_id: "codex".into(),
            error: "e".into(),
            http_status: None,
            exit_code: None,
            kill_cause: None,
            cause: None,
            stderr_tail: vec![],
        });
        // second call is a no-op (broken latch) and never throws
        sink(HarnessFailureRecord {
            ts_ms: 0,
            persona: None,
            harness_id: "codex".into(),
            error: "e".into(),
            http_status: None,
            exit_code: None,
            kill_cause: None,
            cause: None,
            stderr_tail: vec![],
        });
    }
}
