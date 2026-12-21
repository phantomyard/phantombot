//! Hold notices, relayed into the owner's open threads (src/lib/holdRelay.ts,
//! #768, R4 #861).
//!
//! A judge hold reaches the owner as a DM (`phantombot notify`). This is the
//! shared record that lets any long-lived reader (Telegram/PhantomChat
//! service, TUI, ACP) pick the notice up: whoever holds appends one line to
//! `<personaDir>/hold-notices.jsonl` after the DM went out; each reader's
//! [`HoldThreadRelay`] notes the threads the owner was active in and hands
//! back new notices for those active in the last hour. Groups only ever get a
//! count, never what was held; the record lives in the persona dir, so every
//! stored/shown text is capped.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

pub const HOLD_NOTICES_FILE: &str = "hold-notices.jsonl";
/// A thread counts as open when the owner was active in it this recently.
pub const HOLD_RELAY_ACTIVE_WINDOW_MS: i64 = 60 * 60 * 1000;
/// Notices older than this are pruned on the next write.
pub const HOLD_NOTICE_KEEP_MS: i64 = 2 * 60 * 60 * 1000;
/// How often the long-lived readers poll the record.
pub const HOLD_RELAY_POLL_MS: i64 = 20 * 1000;
/// Cap on one notice's text as stored and as shown.
pub const HOLD_NOTICE_TEXT_CAP: usize = 400;
/// Past this size the record is rewritten with only the recent lines.
const HOLD_NOTICES_MAX_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldNotice {
    /// Epoch ms when the hold was announced.
    pub at: i64,
    /// Only "judge" exists today.
    pub source: String,
    /// How many held actions/requests this notice stands for.
    pub count: i64,
    /// The DM's text, capped. Shown only in the owner's own local sessions.
    pub text: String,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn notices_path(persona_dir: &str) -> std::path::PathBuf {
    Path::new(persona_dir).join(HOLD_NOTICES_FILE)
}

/// `s.slice(0, HOLD_NOTICE_TEXT_CAP)`: JS slices UTF-16 code units.
pub(crate) fn slice_utf16(s: &str, cap: usize) -> String {
    let mut units = 0usize;
    let mut end = s.len();
    for (idx, c) in s.char_indices() {
        let w = c.len_utf16();
        if units + w > cap {
            end = idx;
            break;
        }
        units += w;
    }
    s[..end].to_string()
}

/// JS `\s+` collapse: [\t\n\v\f\r \u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000\ufeff]
/// — not U+0085, which Rust's `\s` includes.
fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0b}' | '\u{0c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// `s.replace(/\s+/g, " ")` then JS `trim()`.
pub(crate) fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = false;
    for c in s.chars() {
        if is_js_space(c) {
            if !in_ws {
                out.push(' ');
            }
            in_ws = true;
        } else {
            in_ws = false;
            out.push(c);
        }
    }
    crate::js::trim(&out).to_string()
}

fn parse_line(line: &str) -> Option<HoldNotice> {
    let v: Value = serde_json::from_str(line).ok()?;
    let v = v.as_object()?;
    let at = v.get("at")?.as_f64()?;
    if !at.is_finite() {
        return None;
    }
    if v.get("source")?.as_str()? != "judge" {
        return None;
    }
    let count = v.get("count")?.as_f64()?;
    if count.is_nan() || count < 1.0 {
        return None;
    }
    let text = v.get("text")?.as_str()?;
    Some(HoldNotice {
        at: at as i64,
        source: "judge".into(),
        count: ((count.floor() as i64).min(999)),
        text: slice_utf16(text, HOLD_NOTICE_TEXT_CAP),
    })
}

/// Every well-formed notice newer than `since_ms`, oldest first. Never fails.
pub fn read_hold_notices(persona_dir: Option<&str>, since_ms: i64) -> Vec<HoldNotice> {
    let Some(dir) = persona_dir else {
        return Vec::new();
    };
    let Ok(text) = fs::read_to_string(notices_path(dir)) else {
        return Vec::new();
    };
    let mut out: Vec<HoldNotice> = text
        .split('\n')
        .filter(|l| !l.trim().is_empty())
        .filter_map(parse_line)
        .filter(|n| n.at > since_ms)
        .collect();
    out.sort_by_key(|n| n.at);
    out
}

/// Append one notice. Best-effort: a record that cannot be written only
/// means the open threads are not told; the DM already went out.
pub fn publish_hold_notice(
    persona_dir: Option<&str>,
    source: &str,
    count: i64,
    text: &str,
    now: i64,
) -> bool {
    let Some(dir) = persona_dir else {
        return false;
    };
    let run = || -> std::io::Result<()> {
        fs::create_dir_all(dir)?;
        let path = notices_path(dir);
        let record = json!({
            "at": now,
            "source": source,
            "count": count.max(1),
            "text": slice_utf16(&collapse_ws(text), HOLD_NOTICE_TEXT_CAP),
        });
        let line = record.to_string();
        let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if size > HOLD_NOTICES_MAX_BYTES {
            let keep: Vec<String> = read_hold_notices(Some(dir), now - HOLD_NOTICE_KEEP_MS)
                .into_iter()
                .map(|n| {
                    json!({"at": n.at, "source": n.source, "count": n.count, "text": n.text})
                        .to_string()
                })
                .collect();
            let mut body = keep;
            body.push(line);
            let tmp = format!("{}.{}.tmp", path.display(), std::process::id());
            write_private(&tmp, format!("{}\n", body.join("\n")).as_bytes())?;
            fs::rename(&tmp, &path)?;
        } else {
            let mut f = open_private_append(&path)?;
            f.write_all(format!("{line}\n").as_bytes())?;
        }
        Ok(())
    };
    run().is_ok()
}

fn write_private(path: &str, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(bytes)
    }
    #[cfg(not(unix))]
    {
        fs::write(path, bytes)
    }
}

fn open_private_append(path: &Path) -> std::io::Result<fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        fs::OpenOptions::new().append(true).create(true).open(path)
    }
}

/// The one line a group gets: a count, never what was held.
pub fn group_hold_line(count: i64) -> String {
    if count == 1 {
        "🔒 I held 1 action. Details in my DM.".to_string()
    } else {
        format!("🔒 I held {count} actions. Details in my DM.")
    }
}

/// The line the owner's own local session (TUI, ACP) shows.
pub fn private_hold_line(notices: &[HoldNotice]) -> String {
    let Some(latest) = notices.last() else {
        return String::new();
    };
    let more = notices.len() - 1;
    if more > 0 {
        format!("{} (+{more} more, see DM)", latest.text)
    } else {
        latest.text.clone()
    }
}

/// Total held items across notices.
pub fn hold_count(notices: &[HoldNotice]) -> i64 {
    notices.iter().map(|n| n.count).sum()
}

/// One reader's view: which of its threads are open, and which notices each
/// has already been handed. In memory only — a restart starts a fresh cursor.
pub struct HoldThreadRelay {
    persona_dir: Option<String>,
    last_active: BTreeMap<String, i64>,
    cursor: i64,
    window_ms: i64,
}

impl HoldThreadRelay {
    pub fn new(persona_dir: Option<&str>, started_at: Option<i64>, window_ms: Option<i64>) -> Self {
        Self {
            persona_dir: persona_dir.map(str::to_string),
            last_active: BTreeMap::new(),
            cursor: started_at.unwrap_or_else(now_ms),
            window_ms: window_ms.unwrap_or(HOLD_RELAY_ACTIVE_WINDOW_MS),
        }
    }

    /// The owner was active in this thread just now.
    pub fn touch(&mut self, thread: &str, now: Option<i64>) {
        self.last_active
            .insert(thread.to_string(), now.unwrap_or_else(now_ms));
    }

    /// The notices that arrived since the last poll, per open thread.
    /// Advances the cursor whether or not any thread is open.
    pub fn due(&mut self, now: Option<i64>) -> Vec<(String, Vec<HoldNotice>)> {
        let now = now.unwrap_or_else(now_ms);
        let mut fresh: Vec<HoldNotice> =
            read_hold_notices(self.persona_dir.as_deref(), self.cursor)
                .into_iter()
                .filter(|n| n.at <= now)
                .collect();
        self.last_active.retain(|_, at| now - *at <= self.window_ms);
        if fresh.is_empty() {
            return Vec::new();
        }
        fresh.sort_by_key(|n| n.at);
        if let Some(last) = fresh.last() {
            self.cursor = last.at;
        }
        self.last_active
            .keys()
            .map(|thread| (thread.clone(), fresh.clone()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_then_read_round_trips_and_filters() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_str().unwrap();
        assert!(publish_hold_notice(
            Some(d),
            "judge",
            1,
            "  one\t\n hold  ",
            1000
        ));
        assert!(publish_hold_notice(
            Some(d),
            "judge",
            3,
            "x".repeat(500).as_str(),
            2000
        ));
        let all = read_hold_notices(Some(d), 0);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].text, "one hold");
        assert_eq!(all[1].count, 3);
        assert_eq!(all[1].text.chars().count(), HOLD_NOTICE_TEXT_CAP);
        assert_eq!(read_hold_notices(Some(d), 1000).len(), 1);
        assert!(read_hold_notices(None, 0).is_empty());
        assert!(!publish_hold_notice(None, "judge", 1, "x", 0));
    }

    #[test]
    fn collapse_ws_matches_js_space_set() {
        // U+0085 (NEL) is Rust whitespace but not JS \s: kept verbatim, not a separator.
        assert_eq!(collapse_ws("a\u{85}b"), "a\u{85}b");
        assert_eq!(collapse_ws(" \u{85}x "), "\u{85}x");
        // FEFF is JS \s, not Rust whitespace.
        assert_eq!(collapse_ws(" a\u{feff}b "), "a b");
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_str().unwrap();
        assert!(publish_hold_notice(
            Some(d),
            "judge",
            1,
            "  a\u{85}b\u{a0} \u{feff}",
            10
        ));
        assert_eq!(read_hold_notices(Some(d), 0)[0].text, "a\u{85}b");
    }

    #[test]
    fn malformed_lines_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(HOLD_NOTICES_FILE);
        fs::write(
            &p,
            "not json\n{\"at\":5,\"source\":\"other\",\"count\":1,\"text\":\"x\"}\n{\"at\":7,\"source\":\"judge\",\"count\":0,\"text\":\"x\"}\n{\"at\":9,\"source\":\"judge\",\"count\":2,\"text\":\"ok\"}\n",
        )
        .unwrap();
        let got = read_hold_notices(Some(dir.path().to_str().unwrap()), 0);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].at, 9);
        assert_eq!(got[0].count, 2);
    }

    #[test]
    fn large_record_compacts_to_recent() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_str().unwrap();
        let old = "y".repeat(300);
        // > 64 KiB of old notices, well past the keep window.
        for i in 0..300 {
            assert!(publish_hold_notice(Some(d), "judge", 1, &old, 1000 + i));
        }
        let size = fs::metadata(dir.path().join(HOLD_NOTICES_FILE))
            .unwrap()
            .len();
        assert!(size > HOLD_NOTICES_MAX_BYTES);
        assert!(publish_hold_notice(
            Some(d),
            "judge",
            1,
            "fresh",
            10_000_000
        ));
        let got = read_hold_notices(Some(d), 0);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].text, "fresh");
    }

    #[test]
    fn lines_and_counts() {
        assert_eq!(group_hold_line(1), "🔒 I held 1 action. Details in my DM.");
        assert_eq!(group_hold_line(4), "🔒 I held 4 actions. Details in my DM.");
        assert_eq!(private_hold_line(&[]), "");
        let mk = |t: &str, c: i64| HoldNotice {
            at: 0,
            source: "judge".into(),
            count: c,
            text: t.into(),
        };
        assert_eq!(private_hold_line(&[mk("a", 1)]), "a");
        assert_eq!(
            private_hold_line(&[mk("a", 1), mk("b", 2)]),
            "b (+1 more, see DM)"
        );
        assert_eq!(hold_count(&[mk("a", 2), mk("b", 3)]), 5);
    }

    #[test]
    fn relay_advances_cursor_and_tracks_open_threads() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_str().unwrap();
        let mut relay = HoldThreadRelay::new(Some(d), Some(100), None);
        assert!(publish_hold_notice(Some(d), "judge", 1, "early", 50));
        assert!(publish_hold_notice(Some(d), "judge", 2, "new", 200));
        assert!(relay.due(Some(200)).is_empty()); // no open thread yet
        relay.touch("telegram:1", Some(200));
        assert!(publish_hold_notice(Some(d), "judge", 1, "later", 300));
        let due = relay.due(Some(300));
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].0, "telegram:1");
        assert_eq!(due[0].1.len(), 1);
        assert_eq!(due[0].1[0].text, "later");
        // Cursor advanced: nothing repeats.
        assert!(relay.due(Some(301)).is_empty());
        // Thread idles past the window and is dropped.
        assert!(publish_hold_notice(Some(d), "judge", 1, "old-thread", 400));
        let _ = relay.due(Some(300 + HOLD_RELAY_ACTIVE_WINDOW_MS + 1));
        assert!(!relay.last_active.contains_key("telegram:1"));
    }
}
