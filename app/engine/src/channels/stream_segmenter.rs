//! Markdown-aware streaming splitter for chat-sized bubbles
//! (`src/channels/streamSegmenter.ts`).
//!
//! It accepts arbitrary text chunks, buffers incomplete lines so markdown
//! block markers are seen whole, and only cuts at safe boundaries. Code fences
//! are held together unless they exceed Telegram's practical source cap; in
//! that forced case the fence is closed and reopened across bubbles. An OpenUI
//! card fence is held whole up to `OPENUI_FENCE_MAX_CHARS` — a card cut in two
//! renders as two broken halves, and past the cap the app shows source rather
//! than a half-drawn card.
//!
//! `hasTextSubstance` exists so a trailing sign-off bubble ("⚡") never ships
//! alone: on PhantomChat the newest message becomes the push notification, so
//! an emoji-only bubble reads as the whole answer. `coalesceTrailingFragment`
//! folds such a fragment back into the bubble before it for the whole-text
//! (`splitIntoSegments`) path; streaming callers suppress the orphan instead.
//!
//! SENTENCE BOUNDARIES: the TypeScript module uses `Intl.Segmenter` when the
//! host has it (every Bun/Node host does) and falls back to
//! `/[.!?…]["')\]]?\s+/g` otherwise. The live engine therefore always cuts
//! sentences with ICU, so this port uses `icu_segmenter`'s compiled-data
//! sentence segmenter (the same icu 2 family as `icu_properties` /
//! `icu_normalizer`). All expectations pinned below were verified through the
//! live TS path under node 24 (default ICU).

use std::sync::OnceLock;

use regex::Regex;

pub const DEFAULT_HARD_MAX_CHARS: usize = 3500;

/// An OpenUI card fence is held whole up to this much larger cap. Kept well
/// under a relay's event size limit.
pub const OPENUI_FENCE_MAX_CHARS: usize = 16_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamSegmenterOptions {
    pub max_sentences: usize,
    pub max_chars: usize,
    pub hard_max_chars: Option<usize>,
}

impl StreamSegmenterOptions {
    pub fn new(max_sentences: usize, max_chars: usize) -> Self {
        Self {
            max_sentences,
            max_chars,
            hard_max_chars: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fence {
    Backtick,
    Tilde,
}

impl Fence {
    fn as_str(self) -> &'static str {
        match self {
            Fence::Backtick => "```",
            Fence::Tilde => "~~~",
        }
    }
}

#[derive(Default)]
struct BlockState {
    in_fence: bool,
    fence_marker: Option<Fence>,
    fence_is_card: bool,
    in_table: bool,
    in_list: bool,
}

pub struct StreamSegmenter {
    max_sentences: usize,
    max_chars: usize,
    hard_max_chars: usize,
    state: BlockState,
    current: String,
    line_buffer: String,
    sentence_count: usize,
    force_reopen_fence: Option<Fence>,
    /// Bytes of `current` that are a reopened fence line, not input.
    reopened: usize,
}

impl StreamSegmenter {
    pub fn new(options: StreamSegmenterOptions) -> Self {
        Self {
            max_sentences: options.max_sentences.max(1),
            max_chars: options.max_chars.max(1),
            hard_max_chars: options.hard_max_chars.unwrap_or(DEFAULT_HARD_MAX_CHARS),
            state: BlockState::default(),
            current: String::new(),
            line_buffer: String::new(),
            sentence_count: 0,
            force_reopen_fence: None,
            reopened: 0,
        }
    }

    /// Input bytes still held back. A caller works out what has been sent from
    /// this and not from the segments' lengths: a force-split code fence adds
    /// lines the input never had, and counting those as sent text cut that
    /// many characters off the end of the answer.
    pub fn held_len(&self) -> usize {
        self.current.len() - self.reopened + self.line_buffer.len()
    }

    pub fn push(&mut self, text: &str) -> Vec<String> {
        if text.is_empty() {
            return Vec::new();
        }
        let mut segments = Vec::new();
        self.line_buffer.push_str(text);

        while let Some(nl) = self.line_buffer.find('\n') {
            let line: String = self.line_buffer[..=nl].to_string();
            self.line_buffer = self.line_buffer[nl + 1..].to_string();
            self.consume_line(&line, &mut segments);
        }

        self.flush_prose_from_line_buffer(&mut segments);
        segments
    }

    pub fn finish(&mut self) -> Vec<String> {
        let mut segments = Vec::new();
        if !self.line_buffer.is_empty() {
            let line = std::mem::take(&mut self.line_buffer);
            self.consume_line(&line, &mut segments);
        }
        self.flush_current(&mut segments, true);
        segments
    }

    fn consume_line(&mut self, line: &str, segments: &mut Vec<String>) {
        if let Some(fence) = fence_marker(line) {
            self.append(line);
            if self.state.in_fence && self.state.fence_marker == Some(fence) {
                self.state.in_fence = false;
                self.state.fence_marker = None;
                self.state.fence_is_card = false;
                self.flush_current(segments, false);
            } else if !self.state.in_fence {
                self.state.in_fence = true;
                self.state.fence_marker = Some(fence);
                self.state.fence_is_card = is_card_fence_line(line);
            }
            self.enforce_hard_cap(segments);
            return;
        }

        if self.state.in_fence {
            self.append(line);
            self.enforce_hard_cap(segments);
            return;
        }

        let table = is_table_line(line);
        let list = is_list_line(line);
        let heading = is_heading_line(line);

        if self.state.in_table && !table {
            self.state.in_table = false;
            self.flush_current(segments, false);
        }
        if self.state.in_list && !list {
            self.state.in_list = false;
            self.flush_current(segments, false);
        }

        self.state.in_table = table;
        self.state.in_list = list;

        if table || list || heading {
            self.append(line);
            self.flush_current(segments, false);
            return;
        }

        self.consume_prose(line, segments);
    }

    fn flush_prose_from_line_buffer(&mut self, segments: &mut Vec<String>) {
        if self.line_buffer.is_empty()
            || self.state.in_fence
            || self.state.in_table
            || self.state.in_list
        {
            return;
        }
        let text = self.line_buffer.clone();
        if !sentence_looks_complete(&text)
            && utf16_len(&self.current) + utf16_len(&text) < self.max_chars
        {
            return;
        }
        self.line_buffer.clear();
        self.consume_prose(&text, segments);
    }

    fn append(&mut self, text: &str) {
        if let Some(marker) = self.force_reopen_fence.take() {
            self.current.push_str(marker.as_str());
            self.current.push('\n');
            self.reopened = self.current.len();
        }
        self.current.push_str(text);
    }

    fn consume_prose(&mut self, text: &str, segments: &mut Vec<String>) {
        for sentence in split_sentences(text) {
            self.append(&sentence);
            if sentence_looks_complete(&sentence) {
                self.sentence_count += 1;
            }
            self.flush_current(segments, false);
        }
    }

    fn flush_current(&mut self, segments: &mut Vec<String>, force: bool) {
        if js_trim(&self.current).is_empty() {
            if force {
                self.current.clear();
                self.reopened = 0;
            }
            return;
        }
        let safe_boundary = !self.state.in_fence && !self.state.in_table && !self.state.in_list;
        let should_flush = force
            || (safe_boundary
                && (self.sentence_count >= self.max_sentences
                    || utf16_len(&self.current) >= self.max_chars));
        if !should_flush {
            return;
        }
        segments.push(std::mem::take(&mut self.current));
        self.reopened = 0;
        self.sentence_count = 0;
    }

    fn enforce_hard_cap(&mut self, segments: &mut Vec<String>) {
        let cap = if self.state.in_fence && self.state.fence_is_card {
            self.hard_max_chars.max(OPENUI_FENCE_MAX_CHARS)
        } else {
            self.hard_max_chars
        };
        if utf16_len(&self.current) < cap {
            return;
        }
        if self.state.in_fence {
            if let Some(marker) = self.state.fence_marker {
                let mut closed = std::mem::take(&mut self.current);
                self.reopened = 0;
                closed.push('\n');
                closed.push_str(marker.as_str());
                closed.push('\n');
                segments.push(closed);
                self.force_reopen_fence = Some(marker);
                self.sentence_count = 0;
                return;
            }
        }
        self.flush_current(segments, true);
    }
}

/// Does this text carry any actual content — a letter or a digit?
pub fn has_text_substance(text: &str) -> bool {
    text.chars().any(|c| c.is_alphabetic() || c.is_numeric())
}

/// Fold a trailing substance-free fragment back into the bubble before it.
pub fn coalesce_trailing_fragment(mut segments: Vec<String>) -> Vec<String> {
    if segments.len() < 2 {
        return segments;
    }
    let last = segments[segments.len() - 1].clone();
    if has_text_substance(&last) {
        return segments;
    }
    segments.pop();
    if let Some(prev) = segments.last_mut() {
        prev.push_str(&last);
    }
    segments
}

pub fn split_into_segments(text: &str, options: StreamSegmenterOptions) -> Vec<String> {
    let mut s = StreamSegmenter::new(options);
    let mut out = s.push(text);
    out.extend(s.finish());
    coalesce_trailing_fragment(out)
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// JavaScript's `String.prototype.trim` whitespace set (WhiteSpace +
/// LineTerminator, including U+FEFF). Rust's `char::is_whitespace` differs: it
/// includes U+0085 and excludes U+FEFF.
fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\u{9}'..='\u{d}'
            | ' '
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_space)
}

fn js_trim_start(s: &str) -> &str {
    s.trim_start_matches(is_js_space)
}

fn js_trim_end(s: &str) -> &str {
    s.trim_end_matches(is_js_space)
}

fn fence_marker(line: &str) -> Option<Fence> {
    let trimmed = js_trim_start(line);
    if trimmed.starts_with("```") {
        Some(Fence::Backtick)
    } else if trimmed.starts_with("~~~") {
        Some(Fence::Tilde)
    } else {
        None
    }
}

fn is_card_fence_line(line: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*(```|~~~)\s*openui\s*$").expect("static regex"))
        .is_match(line)
}

fn is_table_line(line: &str) -> bool {
    let trimmed = js_trim(line);
    trimmed.starts_with('|') && trimmed.ends_with('|') && trimmed.contains('|')
}

fn is_list_line(line: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*(?:[-*+]\s+|\d+\.\s+)").expect("static regex"))
        .is_match(line)
}

fn is_heading_line(line: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s{0,3}#{1,6}\s+").expect("static regex"))
        .is_match(line)
}

fn split_sentences(text: &str) -> Vec<String> {
    // `Intl.Segmenter(undefined, { granularity: "sentence" })` runs ICU's
    // sentence rules; the invariant compiled-data segmenter is the same rule
    // table with no locale tailoring.
    let seg = icu_segmenter::SentenceSegmenter::new(
        icu_segmenter::options::SentenceBreakInvariantOptions::default(),
    );
    let mut out = Vec::new();
    let mut start = 0;
    for idx in seg.segment_str(text) {
        if idx > start {
            out.push(text[start..idx].to_string());
            start = idx;
        }
    }
    if start < text.len() {
        out.push(text[start..].to_string());
    }
    out
}

fn sentence_looks_complete(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new("[.!?…][\"')\\]]?\\s*$").expect("static regex"));
    re.is_match(js_trim_end(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Production sizing (src/config.ts DEFAULT_TELEGRAM_STREAMING).
    const PROD: StreamSegmenterOptions = StreamSegmenterOptions {
        max_sentences: 4,
        max_chars: 700,
        hard_max_chars: None,
    };

    #[test]
    fn cuts_prose_after_the_configured_sentence_count() {
        assert_eq!(
            split_into_segments("One. Two. Three.", StreamSegmenterOptions::new(2, 100)),
            vec!["One. Two. ", "Three."]
        );
    }

    #[test]
    fn cuts_prose_at_the_char_ceiling_only_on_a_sentence_boundary() {
        assert_eq!(
            split_into_segments(
                "A long first sentence. Short second.",
                StreamSegmenterOptions::new(10, 12)
            ),
            vec!["A long first sentence. ", "Short second."]
        );
    }

    #[test]
    fn does_not_split_an_ordinary_code_fence() {
        let text = "Before.\n```ts\nconst x = 1;\n```\nAfter.";
        assert_eq!(
            split_into_segments(text, StreamSegmenterOptions::new(1, 20)),
            vec!["Before.\n", "```ts\nconst x = 1;\n```\n", "After."]
        );
    }

    #[test]
    fn keeps_table_rows_together_until_the_table_ends() {
        let text = "| A | B |\n| - | - |\n| 1 | 2 |\nDone.";
        assert_eq!(
            split_into_segments(text, StreamSegmenterOptions::new(1, 10)),
            vec!["| A | B |\n| - | - |\n| 1 | 2 |\n", "Done."]
        );
    }

    #[test]
    fn closes_and_reopens_oversized_fences_at_the_hard_cap() {
        let mut s = StreamSegmenter::new(StreamSegmenterOptions {
            max_sentences: 10,
            max_chars: 100,
            hard_max_chars: Some(30),
        });
        let first = s.push("```txt\n012345678901234567890123456789\n");
        let mut rest = s.push("tail\n```\n");
        rest.extend(s.finish());

        assert_eq!(
            first,
            vec!["```txt\n012345678901234567890123456789\n\n```\n"]
        );
        let joined = rest.join("");
        assert!(joined.contains("```"));
        assert!(joined.contains("tail"));
        assert_eq!(rest, vec!["```\ntail\n```\n"]);
    }

    #[test]
    fn held_text_does_not_count_the_reopened_fence_line() {
        let mut s = StreamSegmenter::new(StreamSegmenterOptions::new(1, 700));
        let text = format!("```\n{}", "line of code\n".repeat(400));
        let sent = s.push(&text).concat();
        let held = &text[text.len() - s.held_len()..];
        assert!(held.starts_with("line of code\n"));
        let lines = |t: &str| t.matches("line of code\n").count();
        assert_eq!(lines(&sent) + lines(held), 400);
    }

    #[test]
    fn buffers_incomplete_lines_before_classifying_markdown() {
        let mut s = StreamSegmenter::new(StreamSegmenterOptions::new(1, 10));
        assert!(s.push("```").is_empty());
        assert_eq!(
            s.push("ts\nconst x = 1;\n```\n"),
            vec!["```ts\nconst x = 1;\n```\n"]
        );
    }

    #[test]
    fn holds_a_list_together_and_cuts_after_it() {
        assert_eq!(
            split_into_segments(
                "- one\n- two\nAfter. Next.",
                StreamSegmenterOptions::new(1, 10)
            ),
            vec!["- one\n- two\n", "After. ", "Next."]
        );
    }

    #[test]
    fn flushes_after_a_heading() {
        assert_eq!(
            split_into_segments(
                "# Head\nBody one. Body two.",
                StreamSegmenterOptions::new(1, 10)
            ),
            vec!["# Head\nBody one. ", "Body two."]
        );
    }

    #[test]
    fn buffers_prose_without_terminal_punctuation_until_the_char_ceiling() {
        assert_eq!(
            split_into_segments(
                "Line one\nwithout stop\n```openui\nroot = Card(\"x\", [], \"y\")\n```\nAfter.",
                StreamSegmenterOptions::new(1, 15)
            ),
            vec![
                "Line one\nwithout stop\n",
                "```openui\nroot = Card(\"x\", [], \"y\")\n```\n",
                "After."
            ]
        );
    }

    #[test]
    fn holds_an_openui_card_whole_past_the_hard_cap() {
        // 40 card lines: far past hard_max_chars=30 / max_chars=50, but the
        // card cap (16000) keeps the fence in one bubble.
        let mut card = String::from("```openui\n");
        for i in 0..40 {
            card.push_str(&format!(
                "r{i} = Text(\"card line number {i} with some words\")\n"
            ));
        }
        card.push_str("```\n");
        let text = format!("Before.\n{card}After.");
        let segments = split_into_segments(&text, StreamSegmenterOptions::new(1, 50));
        assert_eq!(segments.len(), 3);
        assert_eq!(segments[0], "Before.\n");
        assert_eq!(segments[1], card);
        assert_eq!(segments[2], "After.");
    }

    #[test]
    fn an_oversized_openui_card_is_force_split_at_the_card_cap() {
        // Past OPENUI_FENCE_MAX_CHARS the card is closed and reopened like any
        // other oversize fence, so the app shows source rather than half a card.
        let big = "x".repeat(OPENUI_FENCE_MAX_CHARS + 10);
        let text = format!("```openui\n{big}\n```\n");
        let mut s = StreamSegmenter::new(PROD);
        let mut rest = s.push(&text);
        rest.extend(s.finish());
        assert_eq!(rest.len(), 2);
        assert_eq!(utf16_len(&rest[0]), 16_026);
        assert!(rest[0].starts_with("```openui\n"));
        assert!(rest[0].ends_with("\n\n```\n"));
        assert_eq!(rest[1], "```\n```\n");
    }

    #[test]
    fn letters_and_digits_count_as_substance() {
        assert!(has_text_substance("Done."));
        assert!(has_text_substance("286"));
        assert!(has_text_substance("ok 👍"));
        assert!(has_text_substance("готово"));
        assert!(has_text_substance("完了"));
    }

    #[test]
    fn emoji_and_punctuation_alone_do_not_count_as_substance() {
        assert!(!has_text_substance("⚡"));
        assert!(!has_text_substance("👍"));
        assert!(!has_text_substance("🎉🔧"));
        assert!(!has_text_substance(" — "));
        assert!(!has_text_substance("!!!"));
    }

    #[test]
    fn folds_an_orphaned_sign_off_back_into_the_previous_bubble() {
        assert_eq!(
            coalesce_trailing_fragment(vec!["All merged. ".to_string(), "⚡".to_string()]),
            vec!["All merged. ⚡"]
        );
    }

    #[test]
    fn leaves_a_trailing_bubble_that_says_something_alone() {
        assert_eq!(
            coalesce_trailing_fragment(vec!["First. ".to_string(), "Second.".to_string()]),
            vec!["First. ", "Second."]
        );
    }

    #[test]
    fn never_swallows_a_reply_that_is_only_a_sign_off() {
        assert_eq!(
            coalesce_trailing_fragment(vec!["👍".to_string()]),
            vec!["👍"]
        );
        assert!(coalesce_trailing_fragment(Vec::new()).is_empty());
    }

    #[test]
    fn the_sign_off_never_ships_as_its_own_bubble() {
        let reply = "The gate was wrong on Windows and the fix has landed. \
                     I checked the box rather than assuming it. \
                     The extension now shows up in the editor list. \
                     Everything is reconciled and #76 is merged. ⚡";
        let segments = split_into_segments(reply, PROD);
        assert!(!segments.is_empty());
        for segment in &segments {
            assert!(has_text_substance(segment));
        }
        assert!(segments.last().unwrap().trim_end().ends_with('⚡'));
        assert_eq!(segments.concat(), reply);
    }

    #[test]
    fn a_reply_that_is_only_a_sign_off_still_sends() {
        assert_eq!(split_into_segments("⚡", PROD), vec!["⚡"]);
    }

    #[test]
    fn empty_push_and_finish_yield_no_segments() {
        let mut s = StreamSegmenter::new(PROD);
        assert!(s.push("").is_empty());
        assert!(s.finish().is_empty());
    }

    #[test]
    fn tilde_fences_reopen_with_their_own_marker() {
        let mut s = StreamSegmenter::new(StreamSegmenterOptions {
            max_sentences: 10,
            max_chars: 100,
            hard_max_chars: Some(12),
        });
        let first = s.push("~~~txt\n0123456789abcd\n");
        let mut rest = s.push("tail\n~~~\n");
        rest.extend(s.finish());
        assert_eq!(first, vec!["~~~txt\n0123456789abcd\n\n~~~\n"]);
        assert_eq!(rest.join(""), "~~~\ntail\n~~~\n");
    }

    #[test]
    fn sentence_split_matches_node_intl_segmenter() {
        // Expected strings recorded from node 24's
        // `new Intl.Segmenter(undefined, { granularity: "sentence" })`.
        let cases: &[(&str, &[&str])] = &[
            (
                "See e.g. the log. See e.g. the log. Version 1.2.3 is out! Upgrade? ",
                &[
                    "See e.g. the log. ",
                    "See e.g. the log. ",
                    "Version 1.2.3 is out! ",
                    "Upgrade? ",
                ],
            ),
            (
                "Line one\nLine two. Sure, here is what I found. Done.",
                &[
                    "Line one\n",
                    "Line two. ",
                    "Sure, here is what I found. ",
                    "Done.",
                ],
            ),
            (
                "…then stop. ⚡ …then stop. ⚡ ",
                &["…then stop. ⚡ …then stop. ", "⚡ "],
            ),
            (
                "Hallo Welt. Das ist gut. Alles klar? Ja!",
                &["Hallo Welt. ", "Das ist gut. ", "Alles klar? ", "Ja!"],
            ),
            (
                "He said \"Hi.\" Then left. Really?! Yes.",
                &["He said \"Hi.\" ", "Then left. ", "Really?! ", "Yes."],
            ),
        ];
        for (text, expected) in cases {
            assert_eq!(split_sentences(text), *expected, "input {text:?}");
        }
    }

    #[test]
    fn multi_line_push_is_consumed_line_by_line() {
        let mut s = StreamSegmenter::new(StreamSegmenterOptions::new(2, 100));
        assert_eq!(s.push("One. Two.\n"), vec!["One. Two.\n"]);
        let mut rest = s.push("Three.");
        rest.extend(s.finish());
        assert_eq!(rest, vec!["Three."]);
    }
}
