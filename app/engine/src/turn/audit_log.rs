//! Tool-call audit log (src/lib/auditLog.ts, issue #282).
//!
//! Every tool call a harness surfaces as a `progress` chunk is appended as one
//! JSON line to `<agentDir>/audit/<YYYY-MM-DD>.log`: `{ts, kind, note,
//! locations}`, every field passed through `log::redact` before it touches
//! disk. On by default; `PHANTOMBOT_AUDIT_TOOL_CALLS` = `0`/`off`/`false`/`no`
//! disables it. Old day files are pruned on write (default 30 days,
//! `PHANTOMBOT_AUDIT_RETENTION_DAYS`), and a failed write never breaks or
//! slows a turn.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;

use serde_json::Value;

use crate::js;
use crate::log;
use crate::turn::tool_note::ToolCallDetail;

/// A sink the orchestrator calls once per tool-call `progress` chunk.
pub type AuditSink = dyn Fn(&ToolCallDetail);

const DEFAULT_RETENTION_DAYS: i64 = 30;
const DAY_MS: i64 = 86_400_000;

/// Serialises appends so lines land in the order the calls happened.
static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// Serialises tests that mutate the audit env knobs.
#[cfg(test)]
pub(crate) static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Is the audit log enabled? On unless explicitly turned off.
pub fn audit_enabled() -> bool {
    js::toggle("PHANTOMBOT_AUDIT_TOOL_CALLS", true)
}

/// UTC `YYYY-MM-DD` — the audit file is rotated per calendar day.
fn date_stamp(now_ms: f64) -> String {
    js::iso(now_ms).chars().take(10).collect()
}

/// Retention window in days. Garbage (non-numeric, <= 0, non-finite) falls
/// back to the 30-day default — a bad knob must never disable pruning.
fn retention_days() -> i64 {
    let Ok(raw) = std::env::var("PHANTOMBOT_AUDIT_RETENTION_DAYS") else {
        return DEFAULT_RETENTION_DAYS;
    };
    let trimmed = js::trim(&raw);
    let Ok(n) = trimmed.parse::<f64>() else {
        return DEFAULT_RETENTION_DAYS;
    };
    if !n.is_finite() || n <= 0.0 {
        return DEFAULT_RETENTION_DAYS;
    }
    n.floor() as i64
}

/// `^\d{4}-\d{2}-\d{2}\.log$`
fn is_date_log(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() == 14
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit)
        && &name[10..] == ".log"
}

/// Prune-on-write: unlink every `<agentDir>/audit/<date>.log` older than the
/// retention window. Best-effort: per-file errors are swallowed.
fn prune_old_logs(dir: &Path, now_ms: f64) {
    let cutoff = now_ms - (retention_days() as f64) * (DAY_MS as f64);
    let cutoff_stamp = date_stamp(cutoff);
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if is_date_log(&name) && name[..10] < cutoff_stamp[..] {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(unix)]
fn create_dir_mode(dir: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().recursive(true).mode(mode).create(dir)
}

#[cfg(not(unix))]
fn create_dir_mode(dir: &Path, _mode: u32) -> std::io::Result<()> {
    fs::create_dir_all(dir)
}

#[cfg(unix)]
fn append_file_mode(file: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(mode)
        .open(file)?;
    f.write_all(bytes)
}

#[cfg(not(unix))]
fn append_file_mode(file: &Path, bytes: &[u8], _mode: u32) -> std::io::Result<()> {
    use std::fs::OpenOptions;
    let mut f = OpenOptions::new().create(true).append(true).open(file)?;
    f.write_all(bytes)
}

/// Record one tool call. Best-effort: any failure degrades to a debug log and
/// never throws or slows the turn.
pub fn record_tool_call(agent_dir: &Path, detail: &ToolCallDetail, now_ms: f64) {
    let dir = agent_dir.join("audit");
    let file = dir.join(format!("{}.log", date_stamp(now_ms)));
    let locations: Vec<Value> = detail
        .locations
        .iter()
        .map(|l| Value::String(log::redact(&l.path)))
        .collect();
    let line = format!(
        "{}\n",
        serde_json::json!({
            "ts": js::iso(now_ms),
            "kind": detail.kind,
            "note": log::redact(&detail.title),
            "locations": locations,
        })
    );
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let result = (|| -> std::io::Result<()> {
        create_dir_mode(&dir, 0o700)?;
        append_file_mode(&file, line.as_bytes(), 0o600)?;
        Ok(())
    })();
    match result {
        Ok(()) => prune_old_logs(&dir, now_ms),
        Err(err) => log::debug(
            "audit: failed to record tool call",
            &[("err", Value::String(err.to_string()))],
        ),
    }
}

/// Build the sink the orchestrator wires into a turn, or `None` when auditing
/// is disabled or there is no persona dir to write into.
pub fn create_audit_sink(agent_dir: Option<&Path>) -> Option<Box<AuditSink>> {
    let dir = agent_dir.filter(|p| !p.as_os_str().is_empty())?;
    if !audit_enabled() {
        return None;
    }
    let dir = dir.to_path_buf();
    Some(Box::new(move |detail: &ToolCallDetail| {
        record_tool_call(&dir, detail, js::now_ms());
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::tool_note::ToolLocation;
    use serde_json::Value;

    fn detail(title: &str) -> ToolCallDetail {
        ToolCallDetail {
            title: title.to_string(),
            kind: "execute".into(),
            ..Default::default()
        }
    }

    fn ms(iso: &str) -> f64 {
        js::parse_iso(iso).unwrap()
    }

    fn read_lines(agent_dir: &Path) -> Vec<Value> {
        let dir = agent_dir.join("audit");
        let files: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(files.len(), 1, "one file, today's date");
        let raw = fs::read_to_string(&files[0]).unwrap();
        raw.trim()
            .split('\n')
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn records_a_tool_call_as_one_jsonl_line_with_ts_kind_note() {
        let dir = tempfile::tempdir().unwrap();
        let now = ms("2026-07-09T12:00:00.000Z");
        record_tool_call(dir.path(), &detail("Bash: git status"), now);
        let lines = read_lines(dir.path());
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["ts"], "2026-07-09T12:00:00.000Z");
        assert_eq!(lines[0]["kind"], "execute");
        assert_eq!(lines[0]["note"], "Bash: git status");
    }

    #[test]
    fn preserves_order_across_serialized_appends() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..5 {
            record_tool_call(
                dir.path(),
                &detail(&format!("Bash: step {i}")),
                js::now_ms(),
            );
        }
        let lines = read_lines(dir.path());
        let notes: Vec<&str> = lines.iter().map(|l| l["note"].as_str().unwrap()).collect();
        assert_eq!(
            notes,
            vec![
                "Bash: step 0",
                "Bash: step 1",
                "Bash: step 2",
                "Bash: step 3",
                "Bash: step 4"
            ]
        );
    }

    #[test]
    fn redacts_secrets_in_the_note_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        record_tool_call(
            dir.path(),
            &detail("Bash: export GITHUB_TOKEN=ghp_abcdef0123456789abcd"),
            js::now_ms(),
        );
        let lines = read_lines(dir.path());
        let note = lines[0]["note"].as_str().unwrap();
        assert!(!note.contains("ghp_abcdef0123456789abcd"));
        assert!(note.contains("[REDACTED]"));
    }

    #[test]
    fn redacts_secrets_embedded_in_file_locations_too() {
        let dir = tempfile::tempdir().unwrap();
        let mut d = detail("Read: config");
        d.kind = "read".into();
        d.locations = vec![ToolLocation {
            path: "/home/user@example.com/notes.md".into(),
            line: None,
        }];
        record_tool_call(dir.path(), &d, js::now_ms());
        let lines = read_lines(dir.path());
        let loc = lines[0]["locations"][0].as_str().unwrap();
        assert!(loc.contains("[EMAIL_REDACTED]"));
    }

    #[test]
    fn never_throws_on_an_unwritable_agent_dir() {
        let dir = tempfile::tempdir().unwrap();
        let bogus = dir.path().join("afile");
        fs::write(&bogus, "x").unwrap();
        record_tool_call(&bogus.join("nested"), &detail("Bash: x"), js::now_ms());
    }

    #[test]
    fn retention_prunes_old_files_and_keeps_the_window_edge() {
        let dir = tempfile::tempdir().unwrap();
        let audit = dir.path().join("audit");
        fs::create_dir_all(&audit).unwrap();
        fs::write(audit.join("2026-05-01.log"), "seed\n").unwrap();
        fs::write(audit.join("2026-06-16.log"), "seed\n").unwrap();
        fs::write(audit.join("2026-07-01.log"), "seed\n").unwrap();
        fs::write(audit.join("README.txt"), "keep me\n").unwrap();

        let now = ms("2026-07-16T12:00:00.000Z");
        record_tool_call(dir.path(), &detail("Bash: git status"), now);

        let mut files: Vec<String> = fs::read_dir(&audit)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        files.sort();
        assert_eq!(
            files,
            vec![
                "2026-06-16.log".to_string(),
                "2026-07-01.log".to_string(),
                "2026-07-16.log".to_string(),
                "README.txt".to_string()
            ]
        );
    }

    #[test]
    fn env_toggles_retention_override_and_garbage_fallback() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_days = std::env::var("PHANTOMBOT_AUDIT_RETENTION_DAYS").ok();
        let prev_toggle = std::env::var("PHANTOMBOT_AUDIT_TOOL_CALLS").ok();

        // default 30 days
        std::env::remove_var("PHANTOMBOT_AUDIT_RETENTION_DAYS");
        std::env::remove_var("PHANTOMBOT_AUDIT_TOOL_CALLS");
        assert!(audit_enabled());
        assert_eq!(retention_days(), 30);

        // override 7 days: 2026-07-01 (15d) pruned, 2026-07-12 (4d) kept
        std::env::set_var("PHANTOMBOT_AUDIT_RETENTION_DAYS", "7");
        let dir = tempfile::tempdir().unwrap();
        let audit = dir.path().join("audit");
        fs::create_dir_all(&audit).unwrap();
        fs::write(audit.join("2026-07-01.log"), "seed\n").unwrap();
        fs::write(audit.join("2026-07-12.log"), "seed\n").unwrap();
        record_tool_call(
            dir.path(),
            &detail("Bash: git status"),
            ms("2026-07-16T12:00:00.000Z"),
        );
        let mut files: Vec<String> = fs::read_dir(&audit)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        files.sort();
        assert_eq!(files, vec!["2026-07-12.log", "2026-07-16.log"]);

        // garbage falls back to 30
        for v in ["", "  ", "abc", "-5", "0", "NaN"] {
            std::env::set_var("PHANTOMBOT_AUDIT_RETENTION_DAYS", v);
            assert_eq!(retention_days(), 30, "value {v:?}");
        }

        // toggle: off by 0/off/false/no (any case, trimmed), on otherwise
        for v in ["0", "off", "false", "no", "OFF", " false "] {
            std::env::set_var("PHANTOMBOT_AUDIT_TOOL_CALLS", v);
            assert!(!audit_enabled(), "value {v:?}");
            assert!(create_audit_sink(Some(Path::new("/tmp/p"))).is_none());
        }
        std::env::set_var("PHANTOMBOT_AUDIT_TOOL_CALLS", "1");
        assert!(audit_enabled());
        assert!(create_audit_sink(Some(Path::new("/tmp/p"))).is_some());
        assert!(create_audit_sink(None).is_none());
        assert!(create_audit_sink(Some(Path::new(""))).is_none());

        match prev_days {
            Some(v) => std::env::set_var("PHANTOMBOT_AUDIT_RETENTION_DAYS", v),
            None => std::env::remove_var("PHANTOMBOT_AUDIT_RETENTION_DAYS"),
        }
        match prev_toggle {
            Some(v) => std::env::set_var("PHANTOMBOT_AUDIT_TOOL_CALLS", v),
            None => std::env::remove_var("PHANTOMBOT_AUDIT_TOOL_CALLS"),
        }
    }

    #[test]
    fn sink_writes_through_to_disk() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("PHANTOMBOT_AUDIT_TOOL_CALLS");
        let dir = tempfile::tempdir().unwrap();
        let sink = create_audit_sink(Some(dir.path())).expect("sink");
        sink(&detail("Grep: needle"));
        let lines = read_lines(dir.path());
        assert_eq!(lines[0]["note"], "Grep: needle");
    }
}
