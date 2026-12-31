//! PhantomChat activity bubble, phantombot's half of the contract
//! (src/channels/phantomchat/activity.ts, R5).
//!
//! While a turn works, the app shows ONE quiet bubble that updates in place
//! ("⟳ Running a command", "◆ Decided: hold prod") and collapses to a oneline
//! summary ("4 steps · 1 decision · 12s") when the answer lands.
//!
//! THE GATE. The app adds `activity:1` to the `["caps", …]` tag on the inner
//! rumor of every message it sends. A turn uses the activity bubble only when
//! it is a trusted TEXT reply and every human reader's latest message carried
//! the capability (`has_activity_cap`).
//!
//! THE WIRE. A NIP-16 EPHEMERAL event (kind 20002). Each event carries the
//! whole current state (`ActivityPayload`), so a dropped event is healed by
//! the next one and order does not matter beyond `seq`.
//!
//! This module is the pure state machine (`ActivityFeed`): no I/O, all times
//! are arguments, so it is tested without a transport. Tool-line wording lives
//! in `crate::turn::tool_activity` (a single source shared with the TUI) and
//! is re-exported here like the TS module re-exports `lib/toolActivity.ts`.

use serde::Serialize;

use crate::log::redact as redact_for_log;
use crate::turn::tool_activity::{clip, collapse};
use crate::turn::tool_note::ToolCallDetail;

// Same public surface as src/channels/phantomchat/activity.ts, which
// re-exports all six names from lib/toolActivity.ts.
pub use crate::turn::tool_activity::{
    friendly_tool_name, safe_description, tool_activity_line, useful_tool_activity_line,
    MAX_DESCRIPTION_CHARS, TOOL_STEP_MIN_MS,
};

/// The capability an app advertises to say it can draw the activity bubble.
pub const ACTIVITY_CAP: &str = "activity:1";

/// NIP-16 ephemeral kind for activity updates. Must match the app.
pub const NOSTR_KIND_ACTIVITY: u32 = phantomyard_chat_protocol::crypto::ACTIVITY_KIND as u32;

/// Re-send an UNCHANGED live state this often (the app drops a live bubble
/// after 45 s without an update).
pub const ACTIVITY_KEEPALIVE_MS: u64 = 15_000;

/// Lines kept in the bubble (the newest). The counters still count all.
pub const MAX_LINES: usize = 12;

/// Longest single line, in characters.
pub const MAX_LINE_CHARS: usize = 140;

/// What the model is told on a turn that uses the activity bubble, IN PLACE OF
/// the pre-tool narration instruction (sha256 aa1b5a62e93651d7a0247d358c9ec5a325a77635bea161722ac25aa628f96733).
pub const ACTIVITY_INSTRUCTION: &str = "# Activity bubble\n\nThe app shows your tool steps live in a small activity bubble, so do NOT\nnarrate before tool calls (\"Checking…\", \"Let me look…\"). Go straight to\nthe tool.\n\nWhen you make a decision mid-task that changes the plan, you MAY write one\nline, under 12 words, starting with \"Decided:\" right before your next tool\ncall (e.g. \"Decided: hold prod, dev pipeline is red.\"). It goes to the\nbubble, not the chat. Most turns need none.";

/// Should the sender put the feed on the wire now? Always for the final `done`
/// event (if there is anything to show); otherwise when the state changed, or
/// when it is unchanged but the last send is ACTIVITY_KEEPALIVE_MS old.
pub fn should_flush_activity(
    done: bool,
    empty: bool,
    dirty: bool,
    ms_since_last_send: u64,
) -> bool {
    if empty {
        return false;
    }
    if done || dirty {
        return true;
    }
    ms_since_last_send >= ACTIVITY_KEEPALIVE_MS
}

/// Does this rumor say the sending app can draw the activity bubble?
pub fn has_activity_cap(tags: &[Vec<String>]) -> bool {
    tags.iter().any(|t| {
        t.first().map(String::as_str) == Some("caps") && t.iter().skip(1).any(|v| v == ACTIVITY_CAP)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ActivityLineKind {
    Tool,
    Note,
    Decision,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActivityLine {
    pub k: ActivityLineKind,
    pub t: String,
    /// Repeat count for back-to-back identical tool lines (absent = 1).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub n: Option<u32>,
}

/// One activity event's decrypted content. Field order matches the TS object
/// literal (v, id, seq, done, lines, steps, decisions, ms).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ActivityPayload {
    pub v: u8,
    pub id: String,
    pub seq: u32,
    pub done: bool,
    pub lines: Vec<ActivityLine>,
    pub steps: u32,
    pub decisions: u32,
    pub ms: u64,
}

/// ECMAScript `\s`: White_Space minus U+0085, plus U+FEFF.
fn is_js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}'
}

/// `text.split(/\n{2,}/)`.
fn split_paragraphs(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            let mut j = i;
            while j < bytes.len() && bytes[j] == b'\n' {
                j += 1;
            }
            if j - i >= 2 {
                out.push(&text[start..i]);
                start = j;
            }
            i = j;
        } else {
            i += 1;
        }
    }
    out.push(&text[start..]);
    out
}

/// Length of the `/^(?:◆\s*)?decided\s*[:\-–—]\s*/i` prefix match, if any.
/// ASCII-only case folding, matching JS `/i` on these letters (verified: U+0131
/// and dotted İ do not match).
fn decision_prefix_len(s: &str) -> Option<usize> {
    let ch = |i: usize| s[i..].chars().next();
    let bump = |i: usize, c: char| i + c.len_utf8();
    let mut i = 0usize;
    // optional ◆\s*
    if let Some(c) = ch(i) {
        if c == '◆' {
            i = bump(i, c);
            while let Some(c) = ch(i) {
                if is_js_space(c) {
                    i = bump(i, c);
                } else {
                    break;
                }
            }
        }
    }
    // "decided" case-insensitive
    for want in "decided".chars() {
        let c = ch(i)?;
        if !c.is_ascii() || !c.eq_ignore_ascii_case(&want) {
            return None;
        }
        i = bump(i, c);
    }
    // \s*
    while let Some(c) = ch(i) {
        if is_js_space(c) {
            i = bump(i, c);
        } else {
            break;
        }
    }
    // [:\-–—]
    let c = ch(i)?;
    if !matches!(c, ':' | '-' | '–' | '—') {
        return None;
    }
    i = bump(i, c);
    // \s*
    while let Some(c) = ch(i) {
        if is_js_space(c) {
            i = bump(i, c);
        } else {
            break;
        }
    }
    Some(i)
}

/// A tool call in flight: waiting to see whether it runs long enough to show.
#[derive(Debug, Clone)]
struct PendingTool {
    /// The line to show once it has run TOOL_STEP_MIN_MS; None = never.
    line: Option<String>,
    started_at: u64,
    /// Already moved into `lines` (it is still running).
    shown: bool,
}

/// A turn's activity: lines, counters and a dirty flag the sender reads. Pure
/// state, no I/O (all times are arguments), so it is tested without a
/// transport.
#[derive(Debug, Clone)]
pub struct ActivityFeed {
    id: String,
    started_at: u64,
    lines: Vec<ActivityLine>,
    steps: u32,
    decisions: u32,
    seq: u32,
    dirty: bool,
    finished: bool,
    pending: Option<PendingTool>,
}

impl ActivityFeed {
    pub fn new(id: impl Into<String>, started_at: u64) -> Self {
        Self {
            id: id.into(),
            started_at,
            lines: Vec::new(),
            steps: 0,
            decisions: 0,
            seq: 0,
            dirty: false,
            finished: false,
            pending: None,
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// A tool call started. Only its line is recorded here; it becomes a
    /// visible line once it has run TOOL_STEP_MIN_MS (see `snapshot`).
    pub fn tool(&mut self, detail: &ToolCallDetail, now: u64) {
        if self.finished {
            return;
        }
        self.steps += 1;
        self.end_tool(now);
        self.pending = Some(PendingTool {
            line: useful_tool_activity_line(detail),
            started_at: now,
            shown: false,
        });
    }

    /// The tool call in flight ended (model replying / next step).
    pub fn tool_done(&mut self, now: u64) {
        if self.finished {
            return;
        }
        self.end_tool(now);
    }

    /// Has the in-flight tool run long enough to be worth showing?
    fn showable_pending(&self, now: u64) -> bool {
        match &self.pending {
            Some(p) => {
                !p.shown && p.line.is_some() && now.saturating_sub(p.started_at) >= TOOL_STEP_MIN_MS
            }
            None => false,
        }
    }

    /// Finish the in-flight tool: show it only if it ran long enough.
    fn end_tool(&mut self, now: u64) {
        if let Some(p) = self.pending.take() {
            if !p.shown && p.line.is_some() && now.saturating_sub(p.started_at) >= TOOL_STEP_MIN_MS
            {
                if let Some(line) = p.line {
                    self.push(ActivityLineKind::Tool, &line);
                }
            }
        }
    }

    /// Promote an in-flight tool that has now run long enough to show.
    fn reveal_pending(&mut self, now: u64) {
        let line = match &self.pending {
            Some(p) => {
                if p.shown || p.line.is_none() {
                    return;
                }
                if now.saturating_sub(p.started_at) < TOOL_STEP_MIN_MS {
                    return;
                }
                p.line.clone()
            }
            None => return,
        };
        if let Some(line) = line {
            self.push(ActivityLineKind::Tool, &line);
            if let Some(p) = self.pending.as_mut() {
                p.shown = true;
            }
        }
    }

    /// Text the model wrote before a tool. A line starting "Decided:" is a
    /// decision; anything else is a note. Each paragraph becomes one clipped
    /// line, so a stray essay cannot flood the bubble.
    pub fn note(&mut self, text: &str) {
        if self.finished {
            return;
        }
        for para in split_paragraphs(text) {
            let line = collapse(para);
            if line.is_empty() {
                continue;
            }
            let safe = clip(&collapse(&redact_for_log(&line)), MAX_LINE_CHARS);
            if let Some(n) = decision_prefix_len(&safe) {
                let body = safe[n..].to_string();
                if body.is_empty() {
                    continue;
                }
                self.decisions += 1;
                self.push(ActivityLineKind::Decision, &body);
            } else {
                self.push(ActivityLineKind::Note, &safe);
            }
        }
    }

    /// Nothing happened worth an event since the last snapshot?
    pub fn is_dirty(&self, now: u64) -> bool {
        self.dirty || self.showable_pending(now)
    }

    /// Did anything happen at all? (A turn with no tool needs no bubble.)
    pub fn is_empty(&self, now: u64) -> bool {
        self.lines.is_empty() && !self.showable_pending(now)
    }

    /// The state to send now; clears the dirty flag. `done` ends the turn.
    pub fn snapshot(&mut self, done: bool, now: u64) -> ActivityPayload {
        self.reveal_pending(now);
        if done {
            self.end_tool(now);
            self.finished = true;
        }
        self.dirty = false;
        self.seq += 1;
        ActivityPayload {
            v: 1,
            id: self.id.clone(),
            seq: self.seq,
            done,
            lines: self.lines.clone(),
            steps: self.steps,
            decisions: self.decisions,
            ms: now.saturating_sub(self.started_at),
        }
    }

    fn push(&mut self, k: ActivityLineKind, t: &str) {
        let bump_last = matches!(self.lines.last(), Some(last) if k == ActivityLineKind::Tool && last.k == ActivityLineKind::Tool && last.t == t);
        if bump_last {
            if let Some(last) = self.lines.last_mut() {
                last.n = Some(last.n.unwrap_or(1) + 1);
            }
        } else {
            self.lines.push(ActivityLine {
                k,
                t: t.to_string(),
                n: None,
            });
            if self.lines.len() > MAX_LINES {
                let drop = self.lines.len() - MAX_LINES;
                self.lines.drain(0..drop);
            }
        }
        self.dirty = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn described(desc: &str) -> ToolCallDetail {
        ToolCallDetail {
            title: "t".to_string(),
            kind: "other".to_string(),
            description: Some(desc.to_string()),
            ..Default::default()
        }
    }

    fn bare(kind: &str) -> ToolCallDetail {
        ToolCallDetail {
            title: "t".to_string(),
            kind: kind.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn instruction_is_pinned_to_the_ts_bytes() {
        // node 24: sha256 of the template literal in activity.ts.
        let hex: String = Sha256::digest(ACTIVITY_INSTRUCTION.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(ACTIVITY_INSTRUCTION.encode_utf16().count(), 439);
        assert_eq!(
            hex,
            "aa1b5a62e93651d7a0247d358c9ec5a325a77635bea161722ac25aa628f96733"
        );
    }

    #[test]
    fn should_flush_truth_table() {
        assert!(!should_flush_activity(false, true, false, 0));
        assert!(!should_flush_activity(true, true, true, 99_999));
        assert!(should_flush_activity(true, false, false, 0));
        assert!(should_flush_activity(false, false, true, 0));
        assert!(!should_flush_activity(false, false, false, 14_999));
        assert!(should_flush_activity(false, false, false, 15_000));
    }

    #[test]
    fn capability_tag_gate() {
        let t = |tags: &[&[&str]]| -> bool {
            has_activity_cap(
                &tags
                    .iter()
                    .map(|row| row.iter().map(|s| s.to_string()).collect())
                    .collect::<Vec<Vec<String>>>(),
            )
        };
        assert!(t(&[&["caps", "activity:1"]]));
        assert!(t(&[&["p", "x"], &["caps", "openui:1", "activity:1"]]));
        assert!(!t(&[&["caps", "openui:1"]]));
        assert!(!t(&[&["activity:1"]]));
        assert!(!t(&[&["caps"]]));
        assert!(!t(&[]));
    }

    #[test]
    fn pending_tool_shows_only_after_the_minimum() {
        let mut f = ActivityFeed::new("turn-1", 1_000);
        f.tool(&described("run tests"), 1_000);
        assert!(f.is_empty(1_000));
        assert!(f.is_empty(3_999));
        assert!(!f.is_dirty(3_999));
        assert!(f.is_dirty(4_000));
        assert!(!f.is_empty(4_000));
        let p = f.snapshot(false, 4_000);
        assert_eq!(p.v, 1);
        assert_eq!(p.id, "turn-1");
        assert_eq!(p.seq, 1);
        assert!(!p.done);
        assert_eq!(p.steps, 1);
        assert_eq!(p.decisions, 0);
        assert_eq!(p.ms, 3_000);
        assert_eq!(
            p.lines,
            vec![ActivityLine {
                k: ActivityLineKind::Tool,
                t: "run tests".to_string(),
                n: None
            }]
        );
        // Already revealed: tool_done adds nothing, and the snapshot clears dirty.
        f.tool_done(4_100);
        assert!(!f.is_dirty(4_100));
        let p2 = f.snapshot(false, 4_100);
        assert_eq!(p2.seq, 2);
        assert_eq!(p2.lines.len(), 1);
    }

    #[test]
    fn short_and_useless_tools_never_show() {
        let mut f = ActivityFeed::new("turn-2", 0);
        f.tool(&described("run tests"), 0);
        f.tool_done(2_999);
        assert!(f.is_empty(2_999));
        let p = f.snapshot(true, 2_999);
        assert!(p.lines.is_empty());
        assert_eq!(p.steps, 1);
        assert!(p.done);

        let mut g = ActivityFeed::new("turn-3", 0);
        g.tool(&bare("search"), 0); // "Searching" is not useful
        g.tool_done(10_000);
        assert!(g.is_empty(10_000));
        assert!(g.snapshot(true, 10_000).lines.is_empty());
    }

    #[test]
    fn repeated_identical_tool_lines_collapse_with_a_count() {
        let mut f = ActivityFeed::new("turn-4", 0);
        f.tool(&described("run tests"), 0);
        f.snapshot(false, 3_000);
        f.tool(&described("run tests"), 4_000);
        f.snapshot(false, 7_000);
        f.tool(&described("run tests"), 8_000);
        let p = f.snapshot(false, 11_000);
        assert_eq!(p.steps, 3);
        assert_eq!(
            p.lines,
            vec![ActivityLine {
                k: ActivityLineKind::Tool,
                t: "run tests".to_string(),
                n: Some(3)
            }]
        );
        // A different line breaks the run.
        f.tool(&described("check the diff"), 12_000);
        let p2 = f.snapshot(false, 15_000);
        assert_eq!(p2.lines.len(), 2);
        assert_eq!(p2.lines[0].n, Some(3));
        assert_eq!(p2.lines[1].t, "check the diff");
        assert_eq!(p2.lines[1].n, None);
    }

    #[test]
    fn lines_cap_at_twelve_keeping_the_newest() {
        let mut f = ActivityFeed::new("turn-5", 0);
        for i in 0..15 {
            f.note(&format!("note {i}"));
        }
        let p = f.snapshot(false, 0);
        assert_eq!(p.lines.len(), MAX_LINES);
        assert_eq!(p.lines[0].t, "note 3");
        assert_eq!(p.lines[11].t, "note 14");
    }

    #[test]
    fn notes_split_paragraphs_and_recognise_decisions() {
        let mut f = ActivityFeed::new("turn-6", 0);
        f.note("Decided: hold prod\n\nChecked the queue.\n\n\n◆ Decided - ship it\n\ndecided — also this");
        let p = f.snapshot(false, 0);
        assert_eq!(p.decisions, 3);
        let got: Vec<(ActivityLineKind, &str)> =
            p.lines.iter().map(|l| (l.k, l.t.as_str())).collect();
        assert_eq!(
            got,
            vec![
                (ActivityLineKind::Decision, "hold prod"),
                (ActivityLineKind::Note, "Checked the queue."),
                (ActivityLineKind::Decision, "ship it"),
                (ActivityLineKind::Decision, "also this"),
            ]
        );
    }

    #[test]
    fn decision_regex_edges() {
        // Anchored at the start, ASCII case-insensitive, JS whitespace only.
        let mut f = ActivityFeed::new("turn-7", 0);
        f.note(" Decided: leading space is a note");
        f.note("DECIDED: caps ok");
        f.note("Decided:");
        f.note("Decided:\u{FEFF}nbsp-ish");
        f.note("decided\u{85}: nEL is not JS space");
        let p = f.snapshot(false, 0);
        // collapse() trims the leading space, so the first line is a decision too.
        assert_eq!(p.decisions, 3);
        assert_eq!(p.lines[0].k, ActivityLineKind::Decision);
        assert_eq!(p.lines[0].t, "leading space is a note");
        assert_eq!(p.lines[1].t, "caps ok");
        assert_eq!(p.lines[2].t, "nbsp-ish");
        assert_eq!(p.lines[3].k, ActivityLineKind::Note);
        assert_eq!(p.lines[3].t, "decided\u{85}: nEL is not JS space");
    }

    #[test]
    fn note_text_is_redacted_and_clipped() {
        let mut f = ActivityFeed::new("turn-8", 0);
        f.note("ghp_abcdefghijklmnop1234567890");
        f.note(&"x".repeat(200));
        let p = f.snapshot(false, 0);
        assert!(!p.lines[0].t.contains("abcdefghijklmnop"));
        assert!(p.lines[0].t.contains("[REDACTED]"));
        // clip() keeps 139 UTF-16 units + the ellipsis.
        assert_eq!(p.lines[1].t.encode_utf16().count(), MAX_LINE_CHARS);
        assert!(p.lines[1].t.ends_with('…'));
    }

    #[test]
    fn done_ends_the_feed_and_clamps_ms() {
        let mut f = ActivityFeed::new("turn-9", 5_000);
        f.tool(&described("run tests"), 5_000);
        let p = f.snapshot(true, 4_000); // clock jumped backwards
        assert_eq!(p.ms, 0);
        assert!(p.done);
        // The tool had "run" -1000 ms at the snapshot: not shown, and done stops the feed.
        assert!(p.lines.is_empty());
        f.tool(&described("late tool"), 100_000);
        f.note("late note");
        let p2 = f.snapshot(true, 100_000);
        assert_eq!(p2.steps, 1);
        assert!(p2.lines.is_empty());
        assert_eq!(p2.seq, 2);
        assert_eq!(p2.ms, 95_000);
    }

    #[test]
    fn payload_serialises_like_json_stringify() {
        let mut f = ActivityFeed::new("turn-10", 1_000);
        f.tool(&described("run tests"), 1_000);
        let p = f.snapshot(true, 4_000);
        assert_eq!(
            serde_json::to_string(&p).unwrap(),
            "{\"v\":1,\"id\":\"turn-10\",\"seq\":1,\"done\":true,\"lines\":[{\"k\":\"tool\",\"t\":\"run tests\"}],\"steps\":1,\"decisions\":0,\"ms\":3000}"
        );
    }
}
