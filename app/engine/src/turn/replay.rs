//! Narration-decay replay (issue #551): replay the model's own reasoning after
//! a quiet window. Ported from src/harnesses/reasoningReplay.ts.
//!
//! The state machine is clock-injected so tests use a fake clock; the shared
//! harness runner (`turn/runner.rs`) owns one instance per subprocess and
//! races its stdout read against `due_in()`.

use crate::js;
use crate::turn::harness::{HarnessChunk, ReasoningCapture};

/// `ReasoningReplayConfig`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReasoningReplayConfig {
    /// Quiet window (no narration/text/progress) before a replay may fire.
    pub quiet_window_ms: u64,
    /// Hard floor between two emissions, even if reasoning keeps flowing.
    pub min_interval_ms: u64,
    /// Fallback content older than this is never replayed (stay silent).
    pub fallback_fresh_ms: u64,
    /// Cap on a single emitted reasoning tail (newest characters kept).
    pub max_emit_chars: usize,
}

pub const DEFAULT_REASONING_REPLAY: ReasoningReplayConfig = ReasoningReplayConfig {
    quiet_window_ms: 10_000,
    min_interval_ms: 10_000,
    fallback_fresh_ms: 60_000,
    max_emit_chars: 500,
};

/// Cap on the text accumulated since the last boundary for the narration
/// fallback slot.
const NARRATION_CAP: usize = 2_000;
/// Cap on the un-emitted rolling buffer.
const PENDING_CAP: usize = 2_000;
/// Max strings remembered in the never-repeat set.
const EMITTED_SEEN_CAP: usize = 50;

/// `HistoryKind` of `visible`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisibleKind {
    Text,
    Progress,
}

/// `Date.now()` in milliseconds.
pub fn now_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// `slice(-n)` in UTF-16 code units, as JavaScript's `String.slice` counts.
fn utf16_tail(s: &str, max_units: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().collect();
    if units.len() <= max_units {
        return s.to_string();
    }
    String::from_utf16_lossy(&units[units.len() - max_units..])
}

/// `codepointTail`: keeps whole code points (never splits a surrogate pair).
pub fn codepoint_tail(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_string();
    }
    chars[chars.len() - max_chars..].iter().collect()
}

/// Injection point for the clock (milliseconds).
pub type ClockFn = Box<dyn Fn() -> u64 + Send + Sync>;

/// One instance per harness subprocess, owned by the shared engine.
pub struct ReasoningReplay {
    cfg: ReasoningReplayConfig,
    now: ClockFn,
    /// Un-emitted model reasoning, newest text wins (rolling, capped).
    pending: String,
    /// User-visible text accumulated since the last boundary (progress).
    narration_accum: String,
    /// When the last user-visible text chunk arrived (freshness).
    last_narration_at: u64,
    /// Set when the parser actually saw a redacted_thinking block.
    fallback_armed: bool,
    /// Last tool progress note + when (second fallback slot).
    last_tool_note: String,
    last_tool_note_at: u64,
    /// Emission bookkeeping.
    last_emit_at: u64,
    last_visible_at: u64,
    /// Every string emitted this turn, insertion-ordered, bounded.
    emitted_seen: Vec<String>,
}

impl ReasoningReplay {
    pub fn new(cfg: Option<ReasoningReplayConfig>, now: Option<ClockFn>) -> Self {
        Self::with_clock(cfg, now.unwrap_or_else(|| Box::new(now_ms)))
    }

    fn with_clock(cfg: Option<ReasoningReplayConfig>, now: ClockFn) -> Self {
        Self {
            cfg: cfg.unwrap_or(DEFAULT_REASONING_REPLAY),
            now,
            pending: String::new(),
            narration_accum: String::new(),
            last_narration_at: 0,
            fallback_armed: false,
            last_tool_note: String::new(),
            last_tool_note_at: 0,
            last_emit_at: 0,
            last_visible_at: 0,
            emitted_seen: Vec::new(),
        }
    }

    fn now(&self) -> u64 {
        (self.now)()
    }

    /// Model reasoning arrived (fragment or complete summary). Appended
    /// byte-for-byte — no invented separators, whitespace preserved.
    pub fn note(&mut self, text: &str) {
        if js::trim(text).is_empty() {
            return;
        }
        self.pending.push_str(text);
        if self.pending.encode_utf16().count() > PENDING_CAP {
            self.pending = utf16_tail(&self.pending, PENDING_CAP);
        }
    }

    /// The parser saw a redacted_thinking block — arm the fallback chain for
    /// the rest of the turn.
    pub fn arm_fallback(&mut self) {
        self.fallback_armed = true;
    }

    /// Apply a parser `ReasoningCapture`: arm the fallback if redacted, note
    /// any reasoning text. Returns the chunk to continue downstream with.
    pub fn capture(&mut self, capture: ReasoningCapture) -> Option<HarnessChunk> {
        if capture.redacted {
            self.arm_fallback();
        }
        if let Some(reasoning) = capture.reasoning.as_deref() {
            self.note(reasoning);
        }
        capture.chunk
    }

    /// User-visible output happened — the channel is NOT quiet.
    pub fn visible(&mut self, kind: VisibleKind, text: Option<&str>) {
        let t = self.now();
        self.last_visible_at = t;
        match kind {
            VisibleKind::Text => {
                let Some(text) = text.filter(|t| !t.is_empty()) else {
                    return;
                };
                self.narration_accum.push_str(text);
                if self.narration_accum.encode_utf16().count() > NARRATION_CAP {
                    self.narration_accum = utf16_tail(&self.narration_accum, NARRATION_CAP);
                }
                self.last_narration_at = t;
            }
            VisibleKind::Progress => {
                let note = text.map(js::trim).filter(|n| !n.is_empty());
                if let Some(note) = note {
                    self.last_tool_note = note.to_string();
                    self.last_tool_note_at = t;
                    self.narration_accum.clear();
                }
            }
        }
    }

    /// Milliseconds until the next `due()` could return content, or None when
    /// nothing can ever emit again without new input.
    pub fn due_in(&self) -> Option<i64> {
        let t = self.now();
        let can_reason = !js::trim(&self.pending).is_empty();
        let narration = self.fallback_narration();
        let fresh_unemitted_fallback = self.fallback_armed
            && ((!narration.is_empty()
                && !self.emitted_seen.contains(&narration)
                && t.saturating_sub(self.last_narration_at) <= self.cfg.fallback_fresh_ms)
                || (!self.last_tool_note.is_empty()
                    && !self.emitted_seen.contains(&self.last_tool_note)
                    && t.saturating_sub(self.last_tool_note_at) <= self.cfg.fallback_fresh_ms));
        if !can_reason && !fresh_unemitted_fallback {
            return None;
        }
        let deadline = (self.last_visible_at + self.cfg.quiet_window_ms)
            .max(self.last_emit_at + self.cfg.min_interval_ms);
        Some(deadline as i64 - t as i64)
    }

    /// The string to emit right now, if due. Mutates the emit bookkeeping.
    pub fn due(&mut self) -> Option<String> {
        let t = self.now();
        if t.saturating_sub(self.last_visible_at) < self.cfg.quiet_window_ms {
            return None;
        }
        if t.saturating_sub(self.last_emit_at) < self.cfg.min_interval_ms {
            return None;
        }
        let pending = js::trim(&self.pending).to_string();
        if !pending.is_empty() {
            self.pending.clear();
            self.last_emit_at = t;
            self.last_visible_at = t;
            self.remember_emitted(&pending);
            return Some(codepoint_tail(&pending, self.cfg.max_emit_chars));
        }
        if !self.fallback_armed {
            return None;
        }
        let narration = self.fallback_narration();
        if !narration.is_empty()
            && !self.emitted_seen.contains(&narration)
            && t.saturating_sub(self.last_narration_at) <= self.cfg.fallback_fresh_ms
        {
            self.last_emit_at = t;
            self.last_visible_at = t;
            self.remember_emitted(&narration);
            self.narration_accum.clear();
            return Some(narration);
        }
        if !self.last_tool_note.is_empty()
            && !self.emitted_seen.contains(&self.last_tool_note)
            && t.saturating_sub(self.last_tool_note_at) <= self.cfg.fallback_fresh_ms
        {
            self.last_emit_at = t;
            self.last_visible_at = t;
            let note = self.last_tool_note.clone();
            self.remember_emitted(&note);
            return Some(note);
        }
        None
    }

    fn remember_emitted(&mut self, text: &str) {
        self.emitted_seen.push(text.to_string());
        if self.emitted_seen.len() > EMITTED_SEEN_CAP {
            let drop = self.emitted_seen.len() - EMITTED_SEEN_CAP;
            self.emitted_seen.drain(..drop);
        }
    }

    fn fallback_narration(&self) -> String {
        codepoint_tail(js::trim(&self.narration_accum), self.cfg.max_emit_chars)
    }
}

/// The chunk the engine yields for a due replay.
pub fn replay_chunk(text: &str) -> HarnessChunk {
    HarnessChunk::Replay(text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    struct Harness {
        r: ReasoningReplay,
        now: Arc<AtomicU64>,
    }

    impl Harness {
        fn new() -> Self {
            let now = Arc::new(AtomicU64::new(0));
            let c = Arc::clone(&now);
            let r = ReasoningReplay::new(None, Some(Box::new(move || c.load(Ordering::SeqCst))));
            Self { r, now }
        }
        fn set(&self, ms: u64) {
            self.now.store(ms, Ordering::SeqCst);
        }
    }

    #[test]
    fn no_emission_before_quiet_window() {
        let mut h = Harness::new();
        h.r.note("thinking about the calendar");
        h.set(5_000);
        assert_eq!(h.r.due(), None);
        h.set(10_000);
        assert_eq!(h.r.due().as_deref(), Some("thinking about the calendar"));
    }

    #[test]
    fn emits_newest_reasoning_once_then_stays_silent() {
        let mut h = Harness::new();
        h.r.note("first thought");
        h.set(10_000);
        assert_eq!(h.r.due().as_deref(), Some("first thought"));
        assert_eq!(h.r.due(), None);
        assert_eq!(h.r.due(), None);
        h.set(20_000);
        assert_eq!(h.r.due(), None);
    }

    #[test]
    fn new_reasoning_rearms_after_min_interval() {
        let mut h = Harness::new();
        h.r.note("first thought");
        h.set(10_000);
        assert_eq!(h.r.due().as_deref(), Some("first thought"));
        h.set(12_000);
        h.r.note("second thought");
        h.set(20_000);
        assert_eq!(h.r.due().as_deref(), Some("second thought"));
    }

    #[test]
    fn min_interval_bounds_constant_reasoning() {
        let mut h = Harness::new();
        h.r.note("a");
        h.set(10_000);
        assert_eq!(h.r.due().as_deref(), Some("a"));
        h.set(10_500);
        h.r.note("b");
        assert_eq!(h.r.due(), None);
        h.set(20_000);
        assert_eq!(h.r.due().as_deref(), Some("b"));
    }

    #[test]
    fn long_tail_capped_keeping_newest() {
        let mut h = Harness::new();
        h.r.note(&format!("{}TAIL", "x".repeat(600)));
        h.set(10_000);
        let out = h.r.due().unwrap();
        assert!(out.chars().count() <= 500);
        assert!(out.ends_with("TAIL"));
    }

    #[test]
    fn accumulates_delta_fragments_verbatim() {
        let mut h = Harness::new();
        h.r.note("check ");
        h.r.note("the ");
        h.r.note("calendar");
        h.set(10_000);
        assert_eq!(h.r.due().as_deref(), Some("check the calendar"));
    }

    #[test]
    fn split_mid_token_deltas_never_gain_whitespace() {
        let mut h = Harness::new();
        h.r.note("investig");
        h.r.note("ating");
        h.r.note(" the logs");
        h.set(10_000);
        assert_eq!(h.r.due().as_deref(), Some("investigating the logs"));
    }

    #[test]
    fn delta_whitespace_survives_untouched() {
        let mut h = Harness::new();
        h.r.note("word");
        h.r.note("  more  ");
        h.set(10_000);
        assert_eq!(h.r.due().as_deref(), Some("word  more"));
    }

    #[test]
    fn complete_summary_items_append_verbatim() {
        let mut h = Harness::new();
        h.r.note("First idea.");
        h.r.note("Second idea.");
        h.set(10_000);
        assert_eq!(h.r.due().as_deref(), Some("First idea.Second idea."));
    }

    // --- fallback chain (armed by redacted_thinking only) ---

    #[test]
    fn not_armed_fresh_tool_note_never_replays() {
        let mut h = Harness::new();
        h.r.visible(VisibleKind::Progress, Some("tool: Bash"));
        h.set(10_000);
        assert_eq!(h.r.due(), None);
        h.set(65_000);
        assert_eq!(h.r.due(), None);
    }

    #[test]
    fn not_armed_fresh_narration_never_echoes() {
        let mut h = Harness::new();
        h.r.visible(VisibleKind::Text, Some("Checking your calendar..."));
        h.set(10_000);
        assert_eq!(h.r.due(), None);
    }

    #[test]
    fn not_armed_delta_fragments_never_replay() {
        let mut h = Harness::new();
        for frag in ["Checking", " the", " config", " fi", "le."] {
            h.r.visible(VisibleKind::Text, Some(frag));
        }
        h.set(10_000);
        assert_eq!(h.r.due(), None);
    }

    #[test]
    fn armed_fresh_narration_replays_once() {
        let mut h = Harness::new();
        h.r.arm_fallback();
        h.r.visible(VisibleKind::Text, Some("checking your calendar"));
        h.set(10_000);
        assert_eq!(h.r.due().as_deref(), Some("checking your calendar"));
        h.set(25_000);
        assert_eq!(h.r.due(), None);
    }

    #[test]
    fn armed_narration_slot_is_accumulated_text() {
        let mut h = Harness::new();
        h.r.arm_fallback();
        for frag in ["Checking", " the", " config", " fi", "le."] {
            h.r.visible(VisibleKind::Text, Some(frag));
        }
        h.set(10_000);
        assert_eq!(h.r.due().as_deref(), Some("Checking the config file."));
    }

    #[test]
    fn armed_stale_narration_never_replays() {
        let mut h = Harness::new();
        h.r.arm_fallback();
        h.r.visible(VisibleKind::Text, Some("checking your calendar"));
        h.set(70_000);
        assert_eq!(h.r.due(), None);
    }

    #[test]
    fn armed_progress_boundary_resets_narration_slot() {
        let mut h = Harness::new();
        h.r.arm_fallback();
        h.r.visible(VisibleKind::Text, Some("narration before the tool"));
        h.r.visible(VisibleKind::Progress, Some("bash: ls -la"));
        h.set(10_000);
        assert_eq!(h.r.due().as_deref(), Some("bash: ls -la"));
    }

    #[test]
    fn armed_new_narration_after_emit_replays_once_more() {
        let mut h = Harness::new();
        h.r.arm_fallback();
        h.r.visible(VisibleKind::Text, Some("first narration"));
        h.set(10_000);
        assert_eq!(h.r.due().as_deref(), Some("first narration"));
        h.set(15_000);
        h.r.visible(VisibleKind::Text, Some("second narration"));
        h.set(30_000);
        assert_eq!(h.r.due().as_deref(), Some("second narration"));
        h.set(45_000);
        assert_eq!(h.r.due(), None);
    }

    #[test]
    fn never_repeat_re_streamed_narration_or_tool_note() {
        let mut h = Harness::new();
        h.r.arm_fallback();
        h.r.visible(VisibleKind::Text, Some("same narration"));
        h.set(10_000);
        assert_eq!(h.r.due().as_deref(), Some("same narration"));
        h.r.visible(VisibleKind::Progress, Some("tool: bash"));
        h.r.visible(VisibleKind::Text, Some("same narration"));
        h.set(25_000);
        assert_eq!(h.r.due().as_deref(), Some("tool: bash"));
        h.set(65_000);
        assert_eq!(h.r.due(), None);
    }

    #[test]
    fn visible_output_resets_quiet_window() {
        let mut h = Harness::new();
        h.r.note("some reasoning");
        h.r.visible(VisibleKind::Text, Some("narration"));
        h.set(9_000);
        h.r.visible(VisibleKind::Progress, Some("tool: bash"));
        h.set(18_000);
        assert_eq!(h.r.due(), None);
        h.set(28_500);
        assert_eq!(h.r.due().as_deref(), Some("some reasoning"));
    }

    // --- due_in ---

    #[test]
    fn due_in_none_when_nothing_can_emit() {
        let h = Harness::new();
        assert_eq!(h.r.due_in(), None);
    }

    #[test]
    fn due_in_positive_until_deadline_then_none() {
        let mut h = Harness::new();
        h.r.note("thought");
        assert!(h.r.due_in().unwrap() > 0);
        h.set(10_000);
        assert!(h.r.due().is_some());
        h.set(12_000);
        assert_eq!(h.r.due_in(), None);
    }

    #[test]
    fn fresh_emitted_fallback_does_not_rearm() {
        let mut h = Harness::new();
        h.r.arm_fallback();
        h.r.visible(VisibleKind::Text, Some("narration"));
        h.set(10_000);
        assert_eq!(h.r.due().as_deref(), Some("narration"));
        h.set(11_000);
        assert_eq!(h.r.due_in(), None);
    }

    #[test]
    fn capture_arms_and_notes_and_passes_chunk() {
        let mut r = ReasoningReplay::new(None, Some(Box::new(|| 0)));
        r.capture(ReasoningCapture {
            reasoning: Some("thinking".into()),
            redacted: true,
            chunk: Some(HarnessChunk::Heartbeat),
        });
        assert!(r.fallback_armed);
        assert_eq!(r.pending, "thinking");
    }

    #[test]
    fn codepoint_tail_keeps_whole_codepoints() {
        assert_eq!(codepoint_tail("ab😀cd", 3), "😀cd");
        assert_eq!(codepoint_tail("abc", 10), "abc");
    }

    #[test]
    fn replay_chunk_is_dedicated_kind() {
        assert_eq!(
            replay_chunk("some reasoning"),
            HarnessChunk::Replay("some reasoning".into())
        );
    }
}
