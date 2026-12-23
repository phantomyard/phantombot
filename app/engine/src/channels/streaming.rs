//! Helpers both chat channels stream replies with
//! (`src/channels/core/streaming.ts`): bubble sizing, what is still unsent,
//! what a voice reply speaks, and the narration buffer. The turn's state
//! machine over them is [`super::live_reply`].
//!
//! Offsets are byte offsets into the streamed text, where TypeScript counts
//! UTF-16 units; the two only ever index the same string.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::routing::match_at_mentions;
use super::stream_segmenter::{split_into_segments, StreamSegmenterOptions};
use crate::audio::utf16_prefix;
use crate::js;

/// `TelegramStreamingSettings`, `DEFAULT_TELEGRAM_STREAMING`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamingSettings {
    pub narration_flush_ms: u64,
    pub bubble_max_sentences: usize,
    pub bubble_max_chars: usize,
    pub bubble_delay_ms: u64,
}

impl Default for StreamingSettings {
    fn default() -> Self {
        Self {
            narration_flush_ms: 4500,
            bubble_max_sentences: 4,
            bubble_max_chars: 700,
            bubble_delay_ms: 800,
        }
    }
}

impl StreamingSettings {
    /// `config.telegramStreaming ?? DEFAULT_TELEGRAM_STREAMING`. The config
    /// loader has already clamped the values.
    pub fn from_config(streaming: Option<&Value>) -> Self {
        let d = Self::default();
        let at = |key: &str, default: u64| {
            streaming
                .and_then(|s| s.get(key))
                .and_then(Value::as_f64)
                .map_or(default, |n| n as u64)
        };
        Self {
            narration_flush_ms: at("narrationFlushMs", d.narration_flush_ms),
            bubble_max_sentences: at("bubbleMaxSentences", d.bubble_max_sentences as u64) as usize,
            bubble_max_chars: at("bubbleMaxChars", d.bubble_max_chars as u64) as usize,
            bubble_delay_ms: at("bubbleDelayMs", d.bubble_delay_ms),
        }
    }

    /// `segmenterOptionsFor`.
    pub fn segmenter_options(&self) -> StreamSegmenterOptions {
        StreamSegmenterOptions::new(self.bubble_max_sentences, self.bubble_max_chars)
    }
}

/// `resolveOutgoingSuffix`: the part of the authoritative reply the reader has
/// not seen. When the harness reworded what streamed, that is all of it: some
/// duplication beats silently cutting the answer.
pub fn resolve_outgoing_suffix<'a>(full: &'a str, streamed: &str, consumed: usize) -> &'a str {
    streamed
        .get(..consumed)
        .and_then(|sent| full.strip_prefix(sent))
        .unwrap_or(full)
}

/// `resolveSpokenReply`: what a voice reply speaks. Voice turns stream no
/// text, so every "checking your calendar…" is still in the reply; speak the
/// text after the last tool, or, when the model answered and THEN ran a tool,
/// the last stretch between tools that said something.
///
/// `tool_boundaries` are `streamed.len()` at each tool call, in order.
pub fn resolve_spoken_reply<'a>(
    full: &'a str,
    streamed: &'a str,
    tool_boundaries: &[usize],
) -> &'a str {
    let Some(&last) = tool_boundaries.last().filter(|&&last| last > 0) else {
        return full;
    };
    let Some(after) = streamed
        .get(..last)
        .and_then(|before| full.strip_prefix(before))
    else {
        return full;
    };
    if !js::trim(after).is_empty() {
        return after;
    }
    let starts = std::iter::once(0).chain(tool_boundaries.iter().copied());
    let stretches: Vec<_> = starts.zip(tool_boundaries.iter().copied()).collect();
    stretches
        .into_iter()
        .rev()
        .filter_map(|(start, end)| streamed.get(start..end))
        .find(|stretch| !js::trim(stretch).is_empty())
        .unwrap_or(full)
}

/// `createNarrationController`: coalesces the text written before each tool
/// call, and lets it out as at most one bubble per `narration_flush_ms`.
pub struct NarrationController {
    enabled: bool,
    every: Duration,
    pending: Mutex<(String, Instant)>,
}

impl NarrationController {
    /// `enabled` is the `/chattiness` gate. Off drops narration only; the
    /// answer is not affected.
    pub fn new(streaming: &StreamingSettings, enabled: bool) -> Self {
        Self {
            enabled,
            every: Duration::from_millis(streaming.narration_flush_ms),
            pending: Mutex::new((String::new(), Instant::now())),
        }
    }

    pub fn append(&self, text: &str) {
        self.lock().0.push_str(text);
    }

    /// The bubble to publish now, if one is due. TypeScript's `flush` with the
    /// send left to the caller, which orders it against the answer's bubbles.
    pub fn take_due(&self, force: bool) -> Option<String> {
        let mut pending = self.lock();
        let due = force || pending.1.elapsed() >= self.every;
        if !self.enabled || !due || js::trim(&pending.0).is_empty() {
            return None;
        }
        pending.1 = Instant::now();
        Some(std::mem::take(&mut pending.0))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, (String, Instant)> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// `VOICE_NOTE_MAX_CHARS`: the longest text spoken as ONE note. A question gets
/// one answer back, not a run of clips; only a reply past the TTS providers'
/// request limit (4096 characters) is split.
pub const VOICE_NOTE_MAX_CHARS: usize = 4_000;
/// The splitter cuts at the first sentence end PAST its target, so aim under.
const VOICE_NOTE_SPLIT_CHARS: usize = 3_000;

/// `voiceNoteSegments`: the notes to synthesize for `spoken`.
pub fn voice_note_segments(spoken: &str) -> Vec<String> {
    let text = js::trim(spoken);
    if text.is_empty() {
        return Vec::new();
    }
    if utf16_len(text) <= VOICE_NOTE_MAX_CHARS {
        return vec![text.to_string()];
    }
    let options = StreamSegmenterOptions::new(usize::MAX, VOICE_NOTE_SPLIT_CHARS);
    split_into_segments(text, options)
        .iter()
        .flat_map(|part| hard_cut_voice_note(part))
        .collect()
}

/// `hardCutVoiceNote`: text with no sentence end comes back over the limit, so
/// cut at the last space before it, or at the limit when there is none.
fn hard_cut_voice_note(part: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = js::trim(part);
    while utf16_len(rest) > VOICE_NOTE_MAX_CHARS {
        let window = utf16_prefix(rest, VOICE_NOTE_MAX_CHARS + 1);
        let cut = match window.rfind(js::is_space) {
            Some(space) if space > 0 => space,
            _ => utf16_prefix(rest, VOICE_NOTE_MAX_CHARS).len(),
        };
        out.push(js::trim(&rest[..cut]).to_string());
        rest = js::trim(&rest[cut..]);
    }
    if !rest.is_empty() {
        out.push(rest.to_string());
    }
    out
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `splitSpokenHandoff`: `(spoken, handoff)`. A mention inside audio wakes
/// nobody, so the reply is text from the first paragraph that @mentions anyone
/// in `names` (everyone but the person being answered) to its end. Paragraphs
/// are never cut inside a code fence.
pub fn split_spoken_handoff(reply: &str, names: &[String]) -> (String, String) {
    let names: Vec<String> = names
        .iter()
        .filter(|n| !js::trim(n).is_empty())
        .cloned()
        .collect();
    let mut starts = vec![0];
    let mut fence: Option<&str> = None;
    let mut offset = 0;
    let mut blank = false;
    for line in reply.split('\n') {
        let text = js::trim(line);
        let marker = ["```", "~~~"].into_iter().find(|m| text.starts_with(m));
        if marker.is_some() && (fence.is_none() || fence == marker) {
            fence = if fence.is_none() { marker } else { None };
        }
        if fence.is_none() && text.is_empty() {
            blank = true;
        } else if blank {
            starts.push(offset);
            blank = false;
        }
        offset += line.len() + 1;
    }
    let ends = starts[1..].iter().copied().chain([reply.len()]);
    let handoff = starts
        .iter()
        .zip(ends)
        .find(|(&start, end)| !match_at_mentions(&reply[start..*end], &names).is_empty());
    match handoff {
        Some((&start, _)) => (
            js::trim(&reply[..start]).to_string(),
            js::trim(&reply[start..]).to_string(),
        ),
        None => (reply.to_string(), String::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn settings_come_from_the_config_block_or_the_defaults() {
        assert_eq!(
            StreamingSettings::from_config(None),
            StreamingSettings::default()
        );
        let s = StreamingSettings::from_config(Some(&json!({
            "narrationFlushMs": 500.0, "bubbleMaxSentences": 3.0,
            "bubbleMaxChars": 512.0, "bubbleDelayMs": 0.0
        })));
        assert_eq!((s.narration_flush_ms, s.bubble_delay_ms), (500, 0));
        let options = s.segmenter_options();
        assert_eq!((options.max_sentences, options.max_chars), (3, 512));
    }

    #[test]
    fn the_outgoing_suffix_is_what_the_reader_has_not_seen() {
        let streamed = "Hello thére. ";
        let full = "Hello thére. And the rest.";
        let sent = streamed.len();
        assert_eq!(
            resolve_outgoing_suffix(full, streamed, sent),
            "And the rest."
        );
        assert_eq!(resolve_outgoing_suffix(full, streamed, 0), full);
        let reworded = "Hello thére — reformatted.";
        assert_eq!(resolve_outgoing_suffix(reworded, "hello", 5), reworded);
        assert_eq!(resolve_outgoing_suffix("", "", 0), "");
    }

    #[test]
    fn a_voice_reply_speaks_the_answer_and_not_the_narration() {
        let speak = |parts: &[&str]| {
            let streamed = parts.concat();
            let mut boundaries = Vec::new();
            let mut at = 0;
            for part in &parts[..parts.len() - 1] {
                at += part.len();
                boundaries.push(at);
            }
            resolve_spoken_reply(&streamed, &streamed, &boundaries).to_string()
        };
        assert_eq!(speak(&["It is nine."]), "It is nine.");
        assert_eq!(
            speak(&[
                "Checking the logs. ",
                "Now the config. ",
                "It was the proxy."
            ]),
            "It was the proxy."
        );
        // Answered, then ran one more tool.
        assert_eq!(
            speak(&["Checking. ", "It was the proxy.", ""]),
            "It was the proxy."
        );
        assert_eq!(speak(&["", "Done."]), "Done.");
        assert_eq!(resolve_spoken_reply("  ", "  ", &[1, 2]), "  ");
        let reworded = "**It was the proxy.**";
        assert_eq!(
            resolve_spoken_reply(reworded, "Checking. It was the proxy.", &[10]),
            reworded
        );
    }

    fn narration(flush_ms: u64, enabled: bool) -> NarrationController {
        let streaming = StreamingSettings {
            narration_flush_ms: flush_ms,
            ..StreamingSettings::default()
        };
        NarrationController::new(&streaming, enabled)
    }

    #[test]
    fn narration_goes_out_once_as_a_single_bubble() {
        let n = narration(0, true);
        n.append("checking ");
        n.append("your calendar…");
        assert_eq!(
            n.take_due(false).as_deref(),
            Some("checking your calendar…")
        );
        assert_eq!(n.take_due(true), None);
        n.append("   \n  ");
        assert_eq!(n.take_due(true), None);
    }

    #[test]
    fn narration_waits_for_its_window_unless_forced() {
        let n = narration(60_000, true);
        n.append("too soon");
        assert_eq!(n.take_due(false), None);
        assert_eq!(n.take_due(true).as_deref(), Some("too soon"));
    }

    #[test]
    fn chattiness_off_drops_narration() {
        let n = narration(0, false);
        n.append("should never appear");
        assert_eq!(n.take_due(true), None);
    }

    #[test]
    fn a_voice_reply_is_one_note() {
        let answer = "I opened the PR. Kai and Omar are reviewing. Once both approve I merge it. \
             Then I move the pods. Then I email Diego. Legacy is not affected.";
        assert_eq!(voice_note_segments(answer), [answer]);
        assert!(voice_note_segments("  ").is_empty());
    }

    #[test]
    fn only_a_reply_past_the_request_limit_is_split() {
        let sentences = "This sentence is padding for a very long spoken answer. ".repeat(150);
        let words = "word ".repeat(1_000);
        let blob = "a".repeat(4_608);
        let wide = "🎙".repeat(2_500);
        for answer in [&sentences, &words, &blob, &wide] {
            let parts = voice_note_segments(answer);
            assert!(parts.len() > 1);
            assert!(parts.iter().all(|p| utf16_len(p) <= VOICE_NOTE_MAX_CHARS));
            let squash = |s: &str| s.split_whitespace().collect::<String>();
            assert_eq!(squash(&parts.concat()), squash(answer));
        }
    }

    fn split(reply: &str, names: &[&str]) -> (String, String) {
        let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        split_spoken_handoff(reply, &names)
    }

    #[test]
    fn a_handoff_is_text_from_its_first_mention_on() {
        let spoken = "I opened PR #398. Once both approve, I'll merge it.";
        let handoff = "@Kai @Omar please review PR #398 at 0ccf066.\n\n\
             Please check:\n1. Legacy plans no diff.\n2. The tolerations.";
        let reply = format!("{spoken}\n\n{handoff}");
        assert_eq!(
            split(&reply, &["kai", "omar"]),
            (spoken.into(), handoff.into())
        );
        assert_eq!(split(&reply, &["max"]), (reply.clone(), String::new()));
        assert_eq!(split(&reply, &[]), (reply.clone(), String::new()));
        assert_eq!(split(handoff, &["kai"]), (String::new(), handoff.into()));
        assert_eq!(
            split("Done.\n\nI asked @kai to look at it.", &["Kai"]),
            ("Done.".into(), "I asked @kai to look at it.".into())
        );
    }

    #[test]
    fn an_email_address_is_not_a_handoff_and_a_fence_is_one_paragraph() {
        let mail = "I emailed diego@kai.example about it.";
        assert_eq!(split(mail, &["kai"]), (mail.into(), String::new()));
        let code = "```\nline one\n\n@Kai inside code\n```";
        assert_eq!(
            split(&format!("Summary.\n\n{code}"), &["kai"]),
            ("Summary.".into(), code.into())
        );
    }
}
