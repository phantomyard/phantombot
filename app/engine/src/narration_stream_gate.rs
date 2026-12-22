//! `lib/narrationStreamGate.ts` (#580, second half): the stream-level
//! narration language gate.
//!
//! #583 put the gate in the two CHAT channels, where narration is already
//! classified. ACP (Zed/VS Code/JetBrains), the TUI and `phantombot ask` stream
//! `text` chunks straight through, so the gate moves UP to the chunk stream out
//! of `runTurn`. One implementation, five consumers.
//!
//! THE HARD PART is that "this text is narration" is only knowable in
//! retrospect: text is narration iff a tool call follows it. So we hold text
//! only while its language is UNKNOWN or WRONG:
//!
//! - unknown → buffer the current line until it scores, or until
//!   `CLASSIFY_CAP` bytes prove it unscoreable.
//! - right → emit, and mark the line clear so the REST of it streams
//!   token-by-token with no further delay.
//! - wrong → hold. Resolved at the very next chunk boundary:
//!   `progress` → a tool call followed, so it WAS narration → drop the
//!   offending lines; `done`/`error`/overflow → no tool call followed, so it
//!   was the reply BODY → release it verbatim.
//!
//! The body is never gated. A wrong-language line that turns out to be body is
//! released UNCHANGED — the hold is a delay, not a filter, until a tool
//! boundary says otherwise. Dropped lines are also removed from
//! `done.finalText`, which is what gets persisted to history and re-sent.
//!
//! The TypeScript wrapper is an async generator that races each pull against
//! an idle timer; the Rust engine's `ChunkStream` is a synchronous iterator,
//! so [`gate_narration_stream`] pumps the source on a thread and races
//! `recv_timeout` instead. Idle release, ordering and the "never block
//! teardown on a stalled source" rule are the same; dropping the returned
//! iterator abandons the pump thread without waiting for it.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Value};

use crate::js;
use crate::language_gate::{detect_language, expected_language_of};
use crate::log;
use crate::persisted_counters::{bump_counters, bump_counters_at};
use crate::turn::harness::{ChunkStream, HarnessChunk};
use crate::turn::tool_note::tool_transmits_content;

/// Clone of the line length past which classifying is abandoned (bytes of the
/// JS string, i.e. UTF-16 code units).
const CLASSIFY_CAP: usize = 160;
/// Release a hold this large without waiting for a boundary.
const HOLD_RELEASE_CAP: usize = 2000;
/// A narration LINE is one short sentence; past this it is prose.
const NARRATION_MAX_CHARS: usize = 200;
/// A narration BURST is at most a couple of those sentences.
const NARRATION_BURST_MAX_CHARS: usize = 400;
/// Release buffered text after this long with no upstream chunk.
pub const NARRATION_IDLE_RELEASE_MS: u64 = 500;
/// How long the TypeScript wrapper waits for the source's `return()` before
/// abandoning a stalled stream. The Rust wrapper does not wait at all: its
/// pump thread is detached and dropping the iterator returns immediately.
pub const TEARDOWN_GRACE_MS: u64 = 50;

/// ECMAScript `\s`: Rust's `\s` includes U+0085 and excludes U+FEFF.
const JS_SPACE: &str = r"[\t\n\x{0b}\x{0c}\r \u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}]";

/// JS `.length`: UTF-16 code units.
fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn markdown_structure_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(&format!(
            r"^(?:[#>|=-]|[0-9]+[.)]|[*+-]{}|```|~~~)",
            JS_SPACE
        ))
        .unwrap()
    })
}

fn link_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[[^\]]*\]\(").unwrap())
}

fn paragraph_break_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(&format!(r"\n{}*\n", JS_SPACE)).unwrap())
}

fn three_newlines_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n{3,}").unwrap())
}

/// Is one LINE shaped like narration? Narration is plain, short, unquoted
/// prose — the narration instruction says so itself.
fn looks_like_narration_line(line: &str) -> bool {
    let t = js::trim(line);
    if t.is_empty() {
        return true; // blank lines carry no language
    }
    if utf16_len(t) > NARRATION_MAX_CHARS {
        return false;
    }
    // Markdown structure: heading, list item, quote, table row, fence, rule.
    if markdown_structure_re().is_match(t) {
        return false;
    }
    // Emphasis/links/code are formatting a narration line never carries.
    if t.contains("**") || t.contains("__") || link_re().is_match(t) || t.contains('`') {
        return false;
    }
    // A quoted string is something being SHOWN to the user, not said to them.
    if matches!(t.chars().next(), Some('"' | '\'' | '«' | '“' | '„' | '‘')) {
        return false;
    }
    true
}

/// Is the whole pre-tool-call block narration, and therefore droppable?
///
/// The tool-boundary rule cannot, on its own, tell narration from a reply body
/// that happens to come just before a tool call — the likely body of that
/// shape is a draft in someone else's language followed by the send call. What
/// separates them is shape: a draft has a paragraph break, markdown, or
/// length. Where the two cannot be told apart, the block is emitted.
pub fn is_narration_block(block: &str) -> bool {
    let t = js::trim(block);
    if t.is_empty() || utf16_len(t) > NARRATION_BURST_MAX_CHARS {
        return false;
    }
    // A paragraph break means composed prose, never narration.
    if paragraph_break_re().is_match(t) {
        return false;
    }
    t.split('\n').all(looks_like_narration_line)
}

fn text_chunk(text: &str) -> Vec<HarnessChunk> {
    if text.is_empty() {
        Vec::new()
    } else {
        vec![HarnessChunk::Text(text.to_string())]
    }
}

/// `NarrationStreamGate`: the pure, synchronous state machine. A test can drive
/// it chunk by chunk; the idle race lives in [`gate_narration_stream`].
pub struct NarrationStreamGate {
    /// `None` = the pass-through gate (user message could not be scored).
    expected: Option<&'static str>,
    /// Counter store. `None` = the ambient `counters_file_path()` at bump time.
    counters_path: Option<PathBuf>,
    /// Text of the current line whose language is not yet known.
    pending: String,
    /// The current line already scored as acceptable: stream the rest freely.
    line_clear: bool,
    /// Wrong-language text awaiting a verdict from the next boundary.
    hold: String,
    /// Lines actually dropped, so they can be cut from `done.finalText` too.
    dropped: Vec<String>,
    /// EVERY byte of text since the last tool boundary, including the parts
    /// already emitted — the shape test has to see the whole block.
    since_boundary: String,
}

impl NarrationStreamGate {
    fn expected_code(&self) -> &'static str {
        self.expected.expect("enabled gate")
    }

    fn bump(&self, key: &str, by: f64) {
        match &self.counters_path {
            Some(path) => bump_counters_at(path, &[(key, by)]),
            None => bump_counters(&[(key, by)]),
        }
    }

    fn bump_batch(&self, pairs: &[(String, f64)]) {
        let refs: Vec<(&str, f64)> = pairs.iter().map(|(k, v)| (k.as_str(), *v)).collect();
        match &self.counters_path {
            Some(path) => bump_counters_at(path, &refs),
            None => bump_counters(&refs),
        }
    }

    /// The language of `text` when it is confidently NOT the expected one.
    fn mismatch_of(&self, text: &str) -> Option<&'static str> {
        let actual = detect_language(text, None)?;
        if actual.code != self.expected_code() {
            Some(actual.code)
        } else {
            None
        }
    }

    /// A tool call followed the held text. Drop it ONLY if the whole
    /// pre-boundary block is shaped like narration AND is confidently in the
    /// wrong language AND the tool that follows is not one that SENDS text.
    fn resolve_at_tool_boundary(&mut self, tool_name: Option<&str>) -> String {
        let mut block = std::mem::take(&mut self.hold);
        block.push_str(&self.pending);
        self.pending.clear();
        self.line_clear = false;
        let was_narration = is_narration_block(&self.since_boundary);
        self.since_boundary.clear();
        let expected = self.expected_code();
        if !was_narration {
            // Shape rejection (#585): held text the shape test declined to
            // call narration, so it was emitted.
            if !js::trim(&block).is_empty() {
                self.bump(&format!("narration.shape-rejection.{expected}"), 1.0);
            }
            return block;
        }
        if tool_transmits_content(tool_name) {
            // The next thing this turn does is SEND. Whatever is held is the
            // principal's only view of what went out; never eat it.
            if !js::trim(&block).is_empty() {
                self.bump(&format!("narration.sending-keep.{expected}"), 1.0);
                let mut fields: Vec<(&str, Value)> = vec![
                    ("expected", json!(expected)),
                    ("chars", json!(utf16_len(&block))),
                ];
                if let Some(name) = tool_name {
                    fields.insert(1, ("tool", json!(name)));
                }
                log::debug(
                    "narration: kept a held block in front of a sending tool",
                    &fields,
                );
            }
            return block;
        }
        let mut kept: Vec<&str> = Vec::new();
        let mut drops: Vec<(String, f64)> = Vec::new();
        for line in block.split('\n') {
            let actual = if !js::trim(line).is_empty() {
                self.mismatch_of(line)
            } else {
                None
            };
            if let Some(actual) = actual {
                self.dropped.push(line.to_string());
                let key = format!("narration.drop.{expected}.{actual}");
                match drops.iter_mut().find(|(k, _)| *k == key) {
                    Some((_, n)) => *n += 1.0,
                    None => drops.push((key, 1.0)),
                }
                log::info(
                    "narration: dropped a line in the wrong language",
                    &[
                        ("expected", json!(expected)),
                        ("actual", json!(actual)),
                        ("chars", json!(utf16_len(line))),
                    ],
                );
                continue;
            }
            kept.push(line);
        }
        // One batched bump for the whole boundary, whatever the line count.
        if !drops.is_empty() {
            self.bump_batch(&drops);
        }
        let out = kept.join("\n");
        if js::trim(&out).is_empty() {
            String::new()
        } else {
            out
        }
    }

    /// No tool call followed: the held text was the reply body. Emit verbatim.
    fn release(&mut self) -> String {
        let mut out = std::mem::take(&mut self.hold);
        out.push_str(&self.pending);
        self.since_boundary.clear();
        self.pending.clear();
        self.line_clear = false;
        out
    }

    fn on_text(&mut self, text: &str) -> Vec<HarnessChunk> {
        // Already holding: everything after a held line must stay behind it or
        // the reply would arrive out of order.
        self.since_boundary.push_str(text);
        if !self.hold.is_empty() {
            self.hold.push_str(text);
            return if utf16_len(&self.hold) >= HOLD_RELEASE_CAP {
                let out = self.release();
                text_chunk(&out)
            } else {
                Vec::new()
            };
        }

        self.pending.push_str(text);
        let mut out = String::new();

        // Complete lines first — a newline is the only point at which the
        // classification of one line is final.
        while let Some(nl) = self.pending.find('\n') {
            let line: String = self.pending[..=nl].to_string();
            self.pending = self.pending[nl + 1..].to_string();
            if !self.line_clear && self.mismatch_of(&line).is_some() {
                // Start holding HERE, and carry the rest of the buffer with it.
                self.hold = format!("{}{}", line, self.pending);
                self.pending.clear();
                return text_chunk(&out);
            }
            out.push_str(&line);
            self.line_clear = false;
        }

        // Trailing partial line.
        if self.line_clear {
            out.push_str(&self.pending);
            self.pending.clear();
            return text_chunk(&out);
        }
        let guess = detect_language(&self.pending, None);
        if let Some(g) = &guess {
            if g.code != self.expected_code() {
                self.hold = std::mem::take(&mut self.pending);
                return text_chunk(&out);
            }
        }
        if guess.is_some() || utf16_len(&self.pending) >= CLASSIFY_CAP {
            // Either it scored as acceptable, or it is long enough that it
            // never will — both mean this line streams freely from here on.
            self.line_clear = true;
            out.push_str(&self.pending);
            self.pending.clear();
        }
        text_chunk(&out)
    }

    /// Cut dropped lines out of the authoritative final text so the leak cannot
    /// come back through history or through a channel that re-sends
    /// `finalText`. Exact-substring removal only.
    fn redact(&self, final_text: &str) -> String {
        let mut out = final_text.to_string();
        for line in &self.dropped {
            match out.find(line.as_str()) {
                Some(at) => {
                    out.replace_range(at..at + line.len(), "");
                }
                None => log::debug("narration: dropped line not found in finalText", &[]),
            }
        }
        let collapsed = three_newlines_re().replace_all(&out, "\n\n");
        js::trim(&collapsed).to_string()
    }

    /// Emit everything buffered, unchanged. Called when the upstream stream
    /// has gone quiet: no tool call followed, so nothing here is narration.
    pub fn release_hold(&mut self) -> Vec<HarnessChunk> {
        if self.expected.is_none() {
            return Vec::new();
        }
        let out = self.release();
        // Idle release (#585): held text flushed because the upstream went
        // quiet, not because a boundary resolved it.
        if !js::trim(&out).is_empty() {
            let expected = self.expected_code();
            self.bump(&format!("narration.idle-release.{expected}"), 1.0);
        }
        text_chunk(&out)
    }

    /// Feed one upstream chunk; returns the chunks to emit downstream, in
    /// order. May be empty (text is being held) or contain more than one entry
    /// (a released hold followed by the boundary that resolved it).
    pub fn push(&mut self, chunk: HarnessChunk) -> Vec<HarnessChunk> {
        if self.expected.is_none() {
            return vec![chunk];
        }
        match chunk {
            HarnessChunk::Text(text) => self.on_text(&text),
            HarnessChunk::Progress { note, tool } => {
                // Only a progress chunk that CARRIES a tool is a tool call. The
                // runner also emits `progress` for any non-JSON line a harness
                // writes to stdout, with no `tool`; those are liveness.
                if tool.is_none() {
                    return vec![HarnessChunk::Progress { note, tool }];
                }
                let resolved = {
                    let name = tool.as_ref().and_then(|t| t.name.as_deref());
                    self.resolve_at_tool_boundary(name)
                };
                let mut out = text_chunk(&resolved);
                out.push(HarnessChunk::Progress { note, tool });
                out
            }
            HarnessChunk::Done {
                final_text,
                final_segment,
                meta,
            } => {
                let flushed = self.release();
                let final_text = if self.dropped.is_empty() {
                    final_text
                } else {
                    self.redact(&final_text)
                };
                let mut out = text_chunk(&flushed);
                out.push(HarnessChunk::Done {
                    final_text,
                    final_segment,
                    meta,
                });
                out
            }
            HarnessChunk::Error(err) => {
                let flushed = self.release();
                let mut out = text_chunk(&flushed);
                out.push(HarnessChunk::Error(err));
                out
            }
            // heartbeat / replay carry no text and end no line: they are
            // liveness, and a hold survives them.
            other => vec![other],
        }
    }
}

/// Pass everything through unchanged — used when there is nothing to gate.
fn new_gate(user_message: &str, counters_path: Option<PathBuf>) -> NarrationStreamGate {
    let expected = expected_language_of(user_message).map(|g| g.code);
    NarrationStreamGate {
        expected,
        counters_path,
        pending: String::new(),
        line_clear: false,
        hold: String::new(),
        dropped: Vec::new(),
        since_boundary: String::new(),
    }
}

/// Build a gate for a turn whose user message is `user_message`.
///
/// Returns a pass-through when the user's message cannot be scored confidently
/// (too short, too mixed, no prose) — the gate exists to remove a KNOWN wrong
/// output, never to police an uncertain one.
pub fn create_narration_stream_gate(user_message: &str) -> NarrationStreamGate {
    new_gate(user_message, None)
}

/// Same, with an explicit counter store (tests, and callers that captured the
/// state home before the turn started).
pub fn create_narration_stream_gate_at(
    user_message: &str,
    counters_path: PathBuf,
) -> NarrationStreamGate {
    new_gate(user_message, Some(counters_path))
}

struct GatedNarrationStream {
    rx: Receiver<HarnessChunk>,
    gate: NarrationStreamGate,
    idle_ms: u64,
    queue: VecDeque<HarnessChunk>,
    done: bool,
    /// The idle timer fired for the pull now outstanding: await the next chunk
    /// without re-arming it, as the TypeScript loop does.
    awaiting_after_idle: bool,
}

impl Iterator for GatedNarrationStream {
    type Item = HarnessChunk;

    fn next(&mut self) -> Option<HarnessChunk> {
        loop {
            if let Some(chunk) = self.queue.pop_front() {
                return Some(chunk);
            }
            if self.done {
                return None;
            }
            if self.awaiting_after_idle {
                match self.rx.recv() {
                    Ok(chunk) => {
                        self.awaiting_after_idle = false;
                        let out = self.gate.push(chunk);
                        self.queue.extend(out);
                    }
                    Err(_) => {
                        self.done = true;
                        return None;
                    }
                }
                continue;
            }
            match self.rx.recv_timeout(Duration::from_millis(self.idle_ms)) {
                Ok(chunk) => {
                    let out = self.gate.push(chunk);
                    self.queue.extend(out);
                }
                Err(RecvTimeoutError::Timeout) => {
                    // Nothing arrived in time: show the user what we are
                    // sitting on, then keep awaiting the outstanding pull.
                    self.awaiting_after_idle = true;
                    let out = self.gate.release_hold();
                    self.queue.extend(out);
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.done = true;
                    return None;
                }
            }
        }
    }
}

/// Wrap a harness chunk stream in the gate.
///
/// The source is pumped on a background thread and the consumer races
/// `recv_timeout(idle_ms)` against it. Dropping the returned iterator closes
/// the channel and returns at once: a stalled pump thread is abandoned rather
/// than awaited, so an abort/stop never hangs on a silent harness.
pub fn gate_narration_stream_with_gate(
    source: ChunkStream,
    gate: NarrationStreamGate,
    idle_ms: u64,
) -> ChunkStream {
    let (tx, rx) = mpsc::channel::<HarnessChunk>();
    std::thread::spawn(move || {
        for chunk in source {
            if tx.send(chunk).is_err() {
                break;
            }
        }
    });
    Box::new(GatedNarrationStream {
        rx,
        gate,
        idle_ms,
        queue: VecDeque::new(),
        done: false,
        awaiting_after_idle: false,
    })
}

/// Wrap a harness chunk stream in the gate for a turn whose user message is
/// `user_message`.
pub fn gate_narration_stream(source: ChunkStream, user_message: &str, idle_ms: u64) -> ChunkStream {
    let gate = create_narration_stream_gate(user_message);
    gate_narration_stream_with_gate(source, gate, idle_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persisted_counters::{counters_file_path_for, read_counters_at};
    use crate::turn::harness::ToolCallDetail;
    use crate::turn::tool_note::ToolLocation;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::Instant;

    const EN: &str = "Can you check the energy contract note for me?";

    fn text(t: &str) -> HarnessChunk {
        HarnessChunk::Text(t.to_string())
    }

    /// A tool-call boundary. Real harnesses always attach `tool`; a progress
    /// chunk WITHOUT one is raw stdout liveness.
    fn progress(name: &str) -> HarnessChunk {
        HarnessChunk::Progress {
            note: format!("tool: {name}"),
            tool: Some(ToolCallDetail {
                title: format!("tool: {name}"),
                name: Some(name.to_string()),
                kind: "other".into(),
                locations: Vec::<ToolLocation>::new(),
                ..Default::default()
            }),
        }
    }

    /// A progress chunk with NO tool: raw stdout liveness.
    fn liveness(note: &str) -> HarnessChunk {
        HarnessChunk::Progress {
            note: note.to_string(),
            tool: None,
        }
    }

    fn done(final_text: &str) -> HarnessChunk {
        HarnessChunk::Done {
            final_text: final_text.to_string(),
            final_segment: None,
            meta: serde_json::Map::new(),
        }
    }

    fn error(msg: &str) -> HarnessChunk {
        HarnessChunk::Error(crate::turn::harness::HarnessError {
            error: msg.to_string(),
            recoverable: false,
            ..Default::default()
        })
    }

    fn counters_path(dir: &tempfile::TempDir) -> PathBuf {
        counters_file_path_for(dir.path())
    }

    /// Feed a chunk script through the gate and collect what it emits. The
    /// counters land in a fresh temp store so no test touches the host's.
    fn run_at(counters: &Path, user_message: &str, chunks: Vec<HarnessChunk>) -> Vec<HarnessChunk> {
        let mut gate = create_narration_stream_gate_at(user_message, counters.to_path_buf());
        let mut out = Vec::new();
        for c in chunks {
            out.extend(gate.push(c));
        }
        out
    }

    fn run(user_message: &str, chunks: Vec<HarnessChunk>) -> Vec<HarnessChunk> {
        let dir = tempfile::tempdir().unwrap();
        run_at(&counters_path(&dir), user_message, chunks)
    }

    /// All emitted text, concatenated — what the surface actually renders.
    fn rendered(out: &[HarnessChunk]) -> String {
        out.iter()
            .filter_map(|c| match c {
                HarnessChunk::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect()
    }

    fn final_of(out: &[HarnessChunk]) -> String {
        out.iter()
            .find_map(|c| match c {
                HarnessChunk::Done { final_text, .. } => Some(final_text.clone()),
                _ => None,
            })
            .unwrap_or_default()
    }

    fn pairs(items: &[(&str, f64)]) -> Vec<(String, f64)> {
        let mut v: Vec<(String, f64)> = items.iter().map(|(k, n)| (k.to_string(), *n)).collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    fn sorted(mut v: Vec<(String, f64)>) -> Vec<(String, f64)> {
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    fn kinds(out: &[HarnessChunk]) -> Vec<&'static str> {
        out.iter()
            .map(|c| match c {
                HarnessChunk::Text(_) => "text",
                HarnessChunk::Heartbeat => "heartbeat",
                HarnessChunk::Progress { .. } => "progress",
                HarnessChunk::Replay(_) => "replay",
                HarnessChunk::Done { .. } => "done",
                HarnessChunk::Error(_) => "error",
            })
            .collect()
    }

    // ── the leak it exists to stop ───────────────────────────────────────

    #[test]
    fn drops_a_wrong_language_narration_line_before_a_tool_call() {
        let out = run(
            EN,
            vec![
                text("Miro la nota del contrato de energía."),
                progress("Bash"),
                text("The note says the Tibber supply starts on 20-09."),
                done("Miro la nota del contrato de energía.\n\nThe note says the Tibber supply starts on 20-09."),
            ],
        );
        assert_eq!(
            rendered(&out),
            "The note says the Tibber supply starts on 20-09."
        );
        assert_eq!(
            final_of(&out),
            "The note says the Tibber supply starts on 20-09."
        );
    }

    #[test]
    fn the_drop_also_leaves_final_text_so_history_and_a_resend_stay_clean() {
        let out = run(
            EN,
            vec![
                text("Buscando la nota del contrato de energía ahora."),
                progress("Bash"),
                done(
                    "Buscando la nota del contrato de energía ahora.\nThe totals are in the file.",
                ),
            ],
        );
        assert!(!final_of(&out).contains("Buscando"));
    }

    #[test]
    fn narration_in_the_users_own_language_is_passed_straight_through() {
        let out = run(
            EN,
            vec![
                text("Checking the energy note now."),
                progress("Bash"),
                text("Found it."),
                done("Checking the energy note now.\nFound it."),
            ],
        );
        assert_eq!(rendered(&out), "Checking the energy note now.Found it.");
    }

    #[test]
    fn drops_only_the_offending_line_of_a_multi_line_narration_burst() {
        let out = run(
            EN,
            vec![
                text("Checking the energy note now\n"),
                text("Buscando la nota del contrato de energía\n"),
                text("Pulling the totals out of that file"),
                progress("Bash"),
                done("x"),
            ],
        );
        let r = rendered(&out);
        assert!(r.contains("Checking the energy note now"));
        assert!(r.contains("Pulling the totals out of that file"));
        assert!(!r.contains("Buscando"));
    }

    // ── the body is never gated ──────────────────────────────────────────

    #[test]
    fn wrong_language_text_with_no_tool_call_after_it_is_released_verbatim() {
        let body = "The supplier wrote: «Su contrato de energía comienza el 20 de septiembre».";
        let out = run(EN, vec![text(body), done(body)]);
        assert_eq!(rendered(&out), body);
        assert_eq!(final_of(&out), body);
    }

    #[test]
    fn a_held_line_is_released_in_order_when_the_turn_ends_without_a_tool_call() {
        let out = run(
            EN,
            vec![
                text("Su contrato empieza el 20 de septiembre.\n"),
                text("That is the date on the signed order."),
                done("x"),
            ],
        );
        assert_eq!(
            rendered(&out),
            "Su contrato empieza el 20 de septiembre.\nThat is the date on the signed order."
        );
    }

    #[test]
    fn an_error_also_releases_the_hold_rather_than_swallowing_it() {
        let out = run(
            EN,
            vec![
                text("Su contrato empieza el 20 de septiembre."),
                error("harness died"),
            ],
        );
        assert_eq!(rendered(&out), "Su contrato empieza el 20 de septiembre.");
        assert_eq!(kinds(&out).last(), Some(&"error"));
    }

    #[test]
    fn a_long_wrong_language_body_is_released_without_waiting_for_a_boundary() {
        let para =
            "Su contrato de energía comienza el veinte de septiembre y la tarifa es dinámica. ";
        let out = run(EN, (0..40).map(|_| text(para)).collect());
        // No done/progress yet, but the hold cap has released it.
        assert!(!rendered(&out).is_empty());
    }

    // ── streaming is not stalled ─────────────────────────────────────────

    #[test]
    fn once_a_line_scores_as_acceptable_the_rest_streams_token_by_token() {
        let mut gate = {
            let dir = tempfile::tempdir().unwrap();
            create_narration_stream_gate_at(EN, counters_path(&dir))
        };
        let emit = |gate: &mut NarrationStreamGate, t: &str| -> String {
            gate.push(text(t))
                .iter()
                .filter_map(|c| match c {
                    HarnessChunk::Text(x) => Some(x.clone()),
                    _ => None,
                })
                .collect()
        };
        emit(&mut gate, "The energy note says that ");
        assert_eq!(emit(&mut gate, "the"), "the");
        assert_eq!(emit(&mut gate, " supply"), " supply");
    }

    #[test]
    fn text_is_flushed_before_the_progress_chunk_the_channels_classify_on() {
        let out = run(
            EN,
            vec![text("Checking the note"), progress("Bash"), done("x")],
        );
        let k = kinds(&out);
        let t = k.iter().position(|x| *x == "text").unwrap();
        let p = k.iter().position(|x| *x == "progress").unwrap();
        assert!(t < p);
    }

    #[test]
    fn a_heartbeat_does_not_resolve_or_leak_a_hold() {
        let dir = tempfile::tempdir().unwrap();
        let mut gate = create_narration_stream_gate_at(EN, counters_path(&dir));
        gate.push(text("Buscando la nota del contrato de energía"));
        let hb = gate.push(HarnessChunk::Heartbeat);
        assert_eq!(kinds(&hb), vec!["heartbeat"]);
        let after = gate.push(progress("Bash"));
        assert_eq!(rendered(&after), "");
    }

    // ── refuses to guess ─────────────────────────────────────────────────

    #[test]
    fn an_unscoreable_user_message_disables_the_gate_entirely() {
        let out = run(
            "ok",
            vec![
                text("Miro en el código de compactación."),
                progress("Bash"),
                done("x"),
            ],
        );
        assert_eq!(rendered(&out), "Miro en el código de compactación.");
    }

    #[test]
    fn a_short_interstitial_that_scores_nowhere_is_kept() {
        let out = run(EN, vec![text("Checking…"), progress("Bash"), done("x")]);
        assert_eq!(rendered(&out), "Checking…");
    }

    #[test]
    fn a_turn_with_no_narration_at_all_is_untouched() {
        let body = "The note says the supply starts on 20-09.";
        let out = run(EN, vec![text(body), done(body)]);
        assert_eq!(kinds(&out), vec!["text", "done"]);
        assert_eq!(rendered(&out), body);
    }

    // ── a draft is not narration (#580) ──────────────────────────────────

    #[test]
    fn a_multi_line_foreign_draft_before_a_send_is_passed_through() {
        let draft = "Beste Jeffrey,\n\nHartelijk dank voor de jaarstukken voor beide vennootschappen.\n\nMet vriendelijke groet,\nAndrew";
        let mut chunks: Vec<HarnessChunk> = draft.chars().map(|c| text(&c.to_string())).collect();
        chunks.push(progress("gog gmail send"));
        chunks.push(done(draft));
        let out = run("I will not approve yet, here is my reply.", chunks);
        assert_eq!(rendered(&out), draft);
    }

    #[test]
    fn a_formatted_foreign_line_before_a_tool_call_is_passed_through() {
        let line =
            "**Parking du Phare des Baleines** — Route du Phare des Baleines, Saint-Clément.";
        let out = run(
            "Give me the nearest car park for Plage de la Conche.",
            vec![text(line), progress("Bash"), done(line)],
        );
        assert_eq!(rendered(&out), line);
    }

    #[test]
    fn a_quoted_foreign_translation_before_a_tool_call_is_passed_through() {
        let line = "\"La machine est en panne et elle a pris mes deux euros.\"";
        let out = run(
            "How do you say the machine broke and took my two euros in French?",
            vec![text(line), progress("Bash"), done(line)],
        );
        assert_eq!(rendered(&out), line);
    }

    #[test]
    fn a_long_foreign_block_before_a_tool_call_is_passed_through() {
        let long = "Su contrato de energía comienza el veinte de septiembre. ".repeat(10);
        let out = run(EN, vec![text(&long), progress("Bash"), done(&long)]);
        assert_eq!(rendered(&out), long);
    }

    // ── the tool is the second signal (Kai + Lena, #587 review) ──────────

    const DRAFT_ASK: &str = "Send Jeffrey a short Dutch reply thanking him for the update.";
    const DRAFT: &str = "Hartelijk dank voor de update. Ik kom morgen langs.";

    #[test]
    fn a_short_one_line_foreign_draft_survives_a_sending_tool() {
        let out = run(
            DRAFT_ASK,
            vec![text(DRAFT), progress("send_message"), done(DRAFT)],
        );
        assert_eq!(rendered(&out), DRAFT);
        // And it must still be in finalText: a redacted finalText is a blind send.
        assert_eq!(final_of(&out), DRAFT);
    }

    #[test]
    fn a_multi_line_draft_with_no_paragraph_break_survives_too() {
        let letter = "Dank je wel voor het toesturen van de jaarstukken.\nIk kijk er dit weekend naar en laat het je maandag weten.";
        let out = run(
            DRAFT_ASK,
            vec![text(letter), progress("gmail_send_email"), done(letter)],
        );
        assert_eq!(rendered(&out), letter);
        assert_eq!(final_of(&out), letter);
    }

    #[test]
    fn the_sending_tool_carve_out_matches_wrappers_not_just_bare_names() {
        for name in ["mcp__gmail__send_email", "Slack-Post-Message", "notify"] {
            let out = run(DRAFT_ASK, vec![text(DRAFT), progress(name), done(DRAFT)]);
            assert_eq!(rendered(&out), DRAFT, "tool {name}");
        }
    }

    #[test]
    fn a_tracker_comment_publishes_too() {
        for name in [
            "add_issue_comment",
            "add_pull_request_review_comment",
            "discussion_comment_write",
            "mcp__github__create_issue",
        ] {
            let out = run(DRAFT_ASK, vec![text(DRAFT), progress(name), done(DRAFT)]);
            assert_eq!(rendered(&out), DRAFT, "tool {name}");
            assert_eq!(final_of(&out), DRAFT, "tool {name}");
        }
    }

    #[test]
    fn reading_a_comment_is_not_publishing_one() {
        for name in [
            "get_issue_comment",
            "list_discussion_comments",
            "write_file",
        ] {
            let out = run(
                EN,
                vec![
                    text("Miro la nota del contrato de energía."),
                    progress(name),
                    done("Miro la nota del contrato de energía."),
                ],
            );
            assert_eq!(rendered(&out), "", "tool {name}");
        }
    }

    #[test]
    fn a_non_sending_tool_still_gates_the_same_leak() {
        let out = run(
            EN,
            vec![
                text("Miro la nota del contrato de energía."),
                progress("Read"),
                done("Miro la nota del contrato de energía."),
            ],
        );
        assert_eq!(rendered(&out), "");
    }

    #[test]
    fn a_read_search_tool_is_not_a_send_so_the_leak_in_front_of_it_is_gated() {
        for name in [
            "gmail_read_email",
            "mcp__gmail__search_emails",
            "slack_list_messages",
            "postgres_query",
        ] {
            let leak = "Miro la nota del contrato de energía.";
            let out = run(EN, vec![text(leak), progress(name), done(leak)]);
            assert_eq!(rendered(&out), "", "tool {name}");
        }
    }

    #[test]
    fn raw_stdout_liveness_is_not_a_tool_call_and_cannot_drop_anything() {
        let out = run(
            DRAFT_ASK,
            vec![text(DRAFT), liveness("npm WARN deprecated"), done(DRAFT)],
        );
        assert_eq!(rendered(&out), DRAFT);
        assert_eq!(final_of(&out), DRAFT);
    }

    // ── gateNarrationStream: a quiet stream is never held open ───────────

    /// A source that yields `first`, then stalls until `release` is signalled,
    /// then yields `done("x")` and ends.
    struct StalledSource {
        pulls: Arc<AtomicUsize>,
        release: Arc<(Mutex<bool>, Condvar)>,
        first: Option<HarnessChunk>,
        done_yielded: bool,
    }

    impl Iterator for StalledSource {
        type Item = HarnessChunk;

        fn next(&mut self) -> Option<HarnessChunk> {
            let n = self.pulls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return self.first.take();
            }
            if self.done_yielded {
                return None;
            }
            let (lock, cv) = &*self.release;
            let mut go = lock.lock().unwrap();
            while !*go {
                go = cv.wait(go).unwrap();
            }
            self.done_yielded = true;
            Some(done("x"))
        }
    }

    type Stalled = (ChunkStream, Arc<AtomicUsize>, Arc<(Mutex<bool>, Condvar)>);

    fn stalling(first: HarnessChunk) -> Stalled {
        let pulls = Arc::new(AtomicUsize::new(0));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let source = StalledSource {
            pulls: Arc::clone(&pulls),
            release: Arc::clone(&release),
            first: Some(first),
            done_yielded: false,
        };
        (Box::new(source), pulls, release)
    }

    fn unblock(release: &Arc<(Mutex<bool>, Condvar)>) {
        let (lock, cv) = &**release;
        let mut go = lock.lock().unwrap();
        *go = true;
        cv.notify_all();
    }

    #[test]
    fn text_that_has_not_scored_is_shown_once_the_stream_goes_quiet() {
        let (source, _pulls, release) = stalling(text("working on it"));
        let dir = tempfile::tempdir().unwrap();
        let gate = create_narration_stream_gate_at("yes, apply it to all 7", counters_path(&dir));
        let mut it = gate_narration_stream_with_gate(source, gate, 20);
        let mut seen = String::new();
        let first = it.next().unwrap();
        if let HarnessChunk::Text(t) = first {
            seen.push_str(&t);
        }
        unblock(&release);
        for c in it {
            if let HarnessChunk::Text(t) = c {
                seen.push_str(&t);
            }
        }
        assert_eq!(seen, "working on it");
    }

    #[test]
    fn wrong_language_text_released_on_idle_is_released_unchanged() {
        let (source, _pulls, release) = stalling(text("Buscando la nota del contrato de energía."));
        let dir = tempfile::tempdir().unwrap();
        let gate = create_narration_stream_gate_at(EN, counters_path(&dir));
        let mut it = gate_narration_stream_with_gate(source, gate, 20);
        let first = it.next().unwrap();
        match first {
            HarnessChunk::Text(t) => {
                assert_eq!(t, "Buscando la nota del contrato de energía.")
            }
            other => panic!("expected text, got {other:?}"),
        }
        unblock(&release);
        for _ in it {}
    }

    #[test]
    fn a_tool_call_that_arrives_promptly_still_gates_idle_timer_or_not() {
        let source: ChunkStream = Box::new(
            vec![
                text("Buscando la nota del contrato de energía."),
                progress("Bash"),
                done("Buscando la nota del contrato de energía."),
            ]
            .into_iter(),
        );
        let dir = tempfile::tempdir().unwrap();
        let gate = create_narration_stream_gate_at(EN, counters_path(&dir));
        let mut out = String::new();
        for c in gate_narration_stream_with_gate(source, gate, 5_000) {
            if let HarnessChunk::Text(t) = c {
                out.push_str(&t);
            }
        }
        assert_eq!(out, "");
    }

    #[test]
    fn teardown_after_an_idle_release_does_not_wait_on_the_stalled_source() {
        // Kai + Lena, #587: an async generator serialises its queue, so
        // `it.return()` sat behind the outstanding `next()`. In Rust the pump
        // thread is abandoned and dropping the iterator returns at once.
        let (source, pulls, release) = stalling(text("Buscando la nota del contrato de energía."));
        let dir = tempfile::tempdir().unwrap();
        let gate = create_narration_stream_gate_at(EN, counters_path(&dir));
        let mut it = gate_narration_stream_with_gate(source, gate, 20);
        let first = it.next();
        assert!(first.is_some());

        let started = Instant::now();
        drop(it);
        // This is the assertion: drop must RETURN, and promptly.
        assert!(started.elapsed().as_millis() < 500);
        assert_eq!(pulls.load(Ordering::SeqCst), 2);
        unblock(&release);
    }

    // ── the #585 counters ────────────────────────────────────────────────

    #[test]
    fn a_drop_is_counted_per_expected_actual_pair() {
        let dir = tempfile::tempdir().unwrap();
        let c = counters_path(&dir);
        run_at(
            &c,
            EN,
            vec![
                text("Miro la nota del contrato de energía."),
                progress("Bash"),
            ],
        );
        assert_eq!(
            read_counters_at(&c),
            pairs(&[("narration.drop.en.es", 1.0)])
        );
    }

    #[test]
    fn multiple_drops_in_one_boundary_are_one_batched_bump() {
        let dir = tempfile::tempdir().unwrap();
        let c = counters_path(&dir);
        run_at(
            &c,
            EN,
            vec![
                text("Miro la nota del contrato.\nBuscando la nota ahora."),
                progress("Bash"),
            ],
        );
        assert_eq!(
            read_counters_at(&c),
            pairs(&[("narration.drop.en.es", 2.0)])
        );
    }

    #[test]
    fn a_sending_tool_keep_is_counted_not_just_logged() {
        let dir = tempfile::tempdir().unwrap();
        let c = counters_path(&dir);
        run_at(
            &c,
            DRAFT_ASK,
            vec![
                text("Hartelijk dank voor de update. Ik kom morgen langs."),
                progress("send_message"),
            ],
        );
        assert_eq!(
            read_counters_at(&c),
            pairs(&[("narration.sending-keep.en", 1.0)])
        );
    }

    #[test]
    fn a_shape_rejection_long_foreign_block_non_send_tool_is_counted() {
        let dir = tempfile::tempdir().unwrap();
        let c = counters_path(&dir);
        let long = "Su contrato de energía comienza el veinte de septiembre. ".repeat(10);
        run_at(&c, EN, vec![text(&long), progress("Bash")]);
        assert_eq!(
            read_counters_at(&c),
            pairs(&[("narration.shape-rejection.en", 1.0)])
        );
    }

    #[test]
    fn a_clean_turn_bumps_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let c = counters_path(&dir);
        run_at(
            &c,
            EN,
            vec![
                text("The supply starts on 20-09, checking now."),
                progress("Bash"),
            ],
        );
        assert_eq!(read_counters_at(&c), Vec::<(String, f64)>::new());
    }

    #[test]
    fn an_idle_release_of_held_wrong_language_text_is_counted() {
        let dir = tempfile::tempdir().unwrap();
        let c = counters_path(&dir);
        let (source, _pulls, release) = stalling(text("Buscando la nota del contrato de energía."));
        let gate = create_narration_stream_gate_at(EN, c.clone());
        let mut it = gate_narration_stream_with_gate(source, gate, 20);
        let first = it.next();
        assert!(first.is_some());
        unblock(&release);
        for _ in it {}
        assert_eq!(
            sorted(read_counters_at(&c)),
            pairs(&[("narration.idle-release.en", 1.0)])
        );
    }
}
