//! A chat turn's reply as it goes out: progressive bubbles, narration, the
//! typing indicator, then the rest of the answer as text or as a voice note.
//!
//! TypeScript keeps two copies of this machine, in `processChatMessage`
//! (`src/channels/core/engine.ts`) and in PhantomChat's `handle`
//! (`src/channels/phantomchat/server.ts`). This is the one both native
//! listeners run; where the two differ, [`LiveChannel`] or
//! [`LiveReplyOptions`] says which behaviour applies.
//!
//! Order for one turn:
//! 1. [`super::voice_turn::ReplyModality::begin`] decides text or voice.
//! 2. [`LiveReply::start`], then [`LiveReply::on_chunk`] for every chunk.
//! 3. [`LiveReply::end_turn`]. An aborted or silent turn stops here.
//! 4. `ReplyModality::settle`, then [`LiveReply::deliver`].

use std::cell::RefCell;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::Value;

use super::activity::{should_flush_activity, ActivityFeed};
use super::indicator::{emit_opening_indicator, IndicatorKeepalive, StatusSender, Timer, Timers};
use super::openui::strip_open_ui_cards;
use super::stream_segmenter::{has_text_substance, split_into_segments, StreamSegmenter};
use super::streaming::{
    resolve_outgoing_suffix, resolve_spoken_reply, split_spoken_handoff, voice_note_segments,
    NarrationController, StreamingSettings,
};
use crate::audio::SynthesizedAudio;
use crate::engine_scope::inherit_scope;
use crate::js;
use crate::log;
use crate::memory::store::random_uuid;
use crate::reply_mode::{requested_mode, ReplyMode};
use crate::turn::harness::HarnessChunk;
use crate::turn::orchestrator::is_silence_token;
use crate::turn::tool_note::ToolCallDetail;

/// `typingThrottleMs`: at most one indicator tick per this long.
pub const TYPING_THROTTLE_MS: u64 = 2_000;

/// A burst of quick tool calls lands in the activity bubble as one update.
const ACTIVITY_SPACING_MS: u64 = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatStatus {
    Typing,
    Recording,
    /// The turn is over. Sent once; a channel whose dots only expire ignores it.
    Stopped,
}

/// One conversation of one channel, addressed and ready to send to. A send
/// blocks until it is done, and is where a shut-down turn is silenced.
pub trait LiveChannel: Send + Sync {
    /// The log prefix, `telegram` or `phantomchat`.
    fn name(&self) -> &'static str;
    fn send_text(&self, text: &str) -> Result<(), String>;
    fn send_voice(&self, audio: &SynthesizedAudio) -> Result<(), String>;
    /// Best effort, from a thread of its own.
    fn send_status(&self, status: ChatStatus);

    /// Every reader's app draws OpenUI cards. Otherwise a card the model wrote
    /// anyway goes out as its summary.
    fn cards_allowed(&self) -> bool {
        false
    }
    /// The answer may turn out to be a handoff, which must arrive in one piece,
    /// so its text waits for the tool call or the end of the turn (#817).
    fn hold_final(&self) -> bool {
        false
    }
    /// `text` wakes a teammate and is short enough to send as one bubble.
    fn is_whole_handoff(&self, _text: &str) -> bool {
        false
    }
    /// The names a voice reply must @mention in text: a mention inside audio
    /// wakes nobody.
    fn handoff_names(&self) -> Vec<String> {
        Vec::new()
    }
    /// `sendActivity`: publishes the activity bubble's state, an
    /// [`ActivityPayload`](super::activity::ActivityPayload) as JSON. Only
    /// called with [`LiveReplyOptions::activity`]. Best effort, from a thread
    /// of its own.
    fn send_activity(&self, _payload: &str) {}
}

#[derive(Debug, Clone, Copy)]
pub struct LiveReplyOptions {
    pub streaming: StreamingSettings,
    /// The `/chattiness` gate (`resolve_narration_enabled`).
    pub narration: bool,
    /// The reply will be spoken, so no text streams.
    pub voice: bool,
    /// Another phantom woke this turn: the answer goes out only at the end, and
    /// a bare SILENT is never narrated.
    pub woken_by_phantom: bool,
    /// Tick for the whole turn (PhantomChat). Off, the dots expire when a
    /// harness goes quiet outside a tool call, which tells the reader it may be
    /// stuck (Telegram).
    pub steady_indicator: bool,
    /// The activity gate (`has_activity_cap`), for a text reply no phantom
    /// woke: tool steps and the text before them go to the activity bubble
    /// instead of narration, and the answer lands whole at the end. Needs
    /// `steady_indicator`, whose tick also keeps the bubble alive.
    pub activity: bool,
    /// What an empty reply says when nothing else was shown: `(no reply)` in a
    /// Telegram DM. In a group silence is normal.
    pub empty_reply: Option<&'static str>,
}

/// The reply once the turn is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinalReply<'a> {
    Completed(&'a str),
    /// The turn failed and this was written to say so. It replaces whatever
    /// streamed.
    Recovered(&'a str),
}

/// What [`LiveReply::deliver`] sent after the live bubbles.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Delivered {
    pub text: String,
    pub voice_notes: usize,
}

/// `synthesize` bound to the persona's config.
pub type Speak<'a> = &'a dyn Fn(&str) -> Result<SynthesizedAudio, String>;

#[derive(Clone, Copy, PartialEq)]
enum Bubble {
    Narration,
    Final,
}

/// The turn's activity bubble: its state, and the queue to the thread that
/// publishes it.
struct Activity {
    feed: ActivityFeed,
    last_sent: Option<u64>,
    queue: Sender<String>,
}

impl Activity {
    fn new(channel: Arc<dyn LiveChannel>, now: u64) -> Self {
        let (queue, payloads) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(inherit_scope(move || {
            for payload in payloads {
                channel.send_activity(&payload);
            }
        }));
        Self {
            feed: ActivityFeed::new(random_uuid(), now),
            last_sent: None,
            queue,
        }
    }

    /// `flushActivity`: at most one event per [`ACTIVITY_SPACING_MS`], except
    /// the closing one.
    fn flush(&mut self, done: bool, now: u64) {
        let since = self.last_sent.map_or(u64::MAX, |at| now.saturating_sub(at));
        let (empty, dirty) = (self.feed.is_empty(now), self.feed.is_dirty(now));
        let due = done || since >= ACTIVITY_SPACING_MS;
        if !due || !should_flush_activity(done, empty, dirty, since) {
            return;
        }
        self.last_sent = Some(now);
        if let Ok(payload) = serde_json::to_string(&self.feed.snapshot(done, now)) {
            let _ = self.queue.send(payload);
        }
    }
}

/// Bubbles published so far. Its lock is held across a send, so bubbles land in
/// the order they were decided even though narration also comes from a timer.
#[derive(Default)]
struct Sent {
    narration: usize,
    finals: usize,
    /// The turn ended: narration still buffered is dropped, never sent after
    /// the answer.
    ended: bool,
}

struct Outbox {
    channel: Arc<dyn LiveChannel>,
    options: LiveReplyOptions,
    narration: NarrationController,
    status: StatusSender,
    sent: Mutex<Sent>,
    timers: Arc<dyn Timers>,
    /// `None` without the activity bubble, and once the turn has ended.
    activity: Mutex<Option<Activity>>,
}

impl Outbox {
    fn sent(&self) -> MutexGuard<'_, Sent> {
        self.sent.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `sendTextSegment` / `sendBubble`. A failed bubble is logged, so one lost
    /// line never ends the turn.
    fn send(&self, sent: &mut Sent, text: &str, kind: Bubble) {
        let text = if self.channel.cards_allowed() {
            text.to_string()
        } else {
            strip_open_ui_cards(text)
        };
        let silence =
            kind == Bubble::Narration && self.options.woken_by_phantom && is_silence_token(&text);
        if js::trim(&text).is_empty() || silence {
            return;
        }
        // "⚡" after a published answer is a leftover sign-off, and as the
        // newest message it would become the notification. Only a FINAL bubble
        // licenses dropping it: after narration alone, "👍" is the answer.
        if !has_text_substance(&text) && sent.finals > 0 {
            return;
        }
        match self.channel.send_text(&text) {
            Ok(()) if kind == Bubble::Narration => sent.narration += 1,
            Ok(()) => sent.finals += 1,
            Err(error) => self.warn("bubble send failed", error),
        }
        self.status.refresh();
    }

    fn flush_narration(&self) {
        let mut sent = self.sent();
        if sent.ended {
            return;
        }
        if let Some(text) = self.narration.take_due(false) {
            self.send(&mut sent, &text, Bubble::Narration);
        }
    }

    fn activity(&self, act: impl FnOnce(&mut Activity, u64)) {
        let mut activity = self.activity.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(activity) = &mut *activity {
            act(activity, self.timers.now_ms());
        }
    }

    /// Collapses the activity bubble to its summary.
    fn close_activity(&self) {
        self.activity(|a, now| a.flush(true, now));
        *self.activity.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn warn(&self, what: &str, error: String) {
        log::warn(
            &format!("{}: {what}", self.channel.name()),
            &[("error", Value::String(error))],
        );
    }

    fn pause(&self) {
        std::thread::sleep(Duration::from_millis(
            self.options.streaming.bubble_delay_ms,
        ));
    }
}

/// The text seen so far, split at the last tool call. Before it everything is
/// sent or narrated; after it is the candidate answer.
struct Stream {
    streamed: String,
    tool_boundaries: Vec<usize>,
    /// `streamed.len()` at the last tool call.
    candidate_start: usize,
    /// How much of the candidate is already in a bubble.
    candidate_sent: usize,
    segmenter: StreamSegmenter,
    /// The hold decision for this candidate, once made (#830).
    hold: Option<bool>,
    requested_mode: Option<Option<ReplyMode>>,
}

impl Stream {
    fn new(streaming: &StreamingSettings) -> Self {
        Self {
            streamed: String::new(),
            tool_boundaries: Vec::new(),
            candidate_start: 0,
            candidate_sent: 0,
            segmenter: StreamSegmenter::new(streaming.segmenter_options()),
            hold: None,
            requested_mode: None,
        }
    }

    fn candidate(&self) -> &str {
        &self.streamed[self.candidate_start..]
    }

    fn unsent(&self) -> &str {
        &self.candidate()[self.candidate_sent..]
    }
}

/// See the module documentation. Lives on the turn's worker thread.
pub struct LiveReply {
    out: Arc<Outbox>,
    stream: RefCell<Stream>,
    keepalive: IndicatorKeepalive,
    opening: RefCell<Option<Timer>>,
    /// The answer in the form [`LiveReply::rewrite`] gave it.
    rewritten: RefCell<Option<String>>,
}

impl LiveReply {
    /// Shows the indicator and keeps it alive until the first chunk.
    pub fn start(
        channel: Arc<dyn LiveChannel>,
        options: LiveReplyOptions,
        timers: Arc<dyn Timers>,
    ) -> Self {
        let status = {
            let channel = channel.clone();
            let working = if options.voice {
                ChatStatus::Recording
            } else {
                ChatStatus::Typing
            };
            StatusSender::new(Duration::from_millis(TYPING_THROTTLE_MS), move |on| {
                channel.send_status(if on { working } else { ChatStatus::Stopped })
            })
        };
        let activity = options
            .activity
            .then(|| Activity::new(channel.clone(), timers.now_ms()));
        let out = Arc::new(Outbox {
            narration: NarrationController::new(&options.streaming, options.narration),
            channel,
            options,
            status,
            sent: Mutex::default(),
            timers: timers.clone(),
            activity: Mutex::new(activity),
        });
        let opening = {
            let out = out.clone();
            emit_opening_indicator(&*timers, move || out.status.pulse())
        };
        let keepalive = {
            let out = out.clone();
            let period = options.streaming.narration_flush_ms.min(1_000);
            IndicatorKeepalive::new(timers, Duration::from_millis(period), move || {
                out.status.refresh();
                out.flush_narration();
                out.activity(|a, now| a.flush(false, now));
            })
        };
        keepalive.start();
        Self {
            out,
            stream: RefCell::new(Stream::new(&options.streaming)),
            keepalive,
            opening: RefCell::new(Some(opening)),
            rewritten: RefCell::default(),
        }
    }

    pub fn on_chunk(&self, chunk: &HarnessChunk) {
        let mut stream = self.stream.borrow_mut();
        match chunk {
            HarnessChunk::Text(text) => {
                self.harness_spoke();
                // The model is replying, so any tool it called has finished.
                self.out.activity(|a, now| a.feed.tool_done(now));
                stream.streamed.push_str(text);
                let options = &self.out.options;
                if !options.voice && !options.woken_by_phantom && !self.holding(&mut stream) {
                    self.stream_text(&mut stream, text);
                }
            }
            HarnessChunk::Heartbeat => {
                self.harness_spoke();
                self.out.flush_narration();
            }
            HarnessChunk::Progress { tool, .. } => {
                // A progress line without a tool is only a sign of life. Read as
                // a boundary it would split the answer (#688).
                if let Some(tool) = tool {
                    self.tool_call(&mut stream, tool);
                }
                self.keepalive.start();
            }
            HarnessChunk::Replay(_) => {
                self.out.activity(|a, now| a.feed.tool_done(now));
                self.out.status.refresh();
            }
            HarnessChunk::Done { meta, .. } => {
                stream.requested_mode = requested_mode(meta.get("replyMode"));
                self.pause_keepalive();
            }
            HarnessChunk::Error(_) => self.pause_keepalive(),
        }
    }

    fn harness_spoke(&self) {
        self.pause_keepalive();
        self.out.status.refresh();
    }

    fn pause_keepalive(&self) {
        if !self.out.options.steady_indicator {
            self.keepalive.stop();
        }
    }

    /// `holdForSegment`: decided once per candidate, because the roster behind
    /// `hold_final` can change at any moment and a flip after a bubble went out
    /// would repeat or lose text. The one safe late change is turning the hold
    /// on while nothing has been sent (#830).
    fn holding(&self, stream: &mut Stream) -> bool {
        let hold_final = || self.out.options.activity || self.out.channel.hold_final();
        let hold = *stream.hold.get_or_insert_with(hold_final);
        if !hold && stream.candidate_sent == 0 && hold_final() {
            stream.hold = Some(true);
            // It may hold an unsent partial line, which is fed again later.
            stream.segmenter = StreamSegmenter::new(self.out.options.streaming.segmenter_options());
        }
        stream.hold == Some(true)
    }

    /// Sends the bubbles `text` completes; the rest stays in the splitter.
    fn stream_text(&self, stream: &mut Stream, text: &str) {
        for segment in stream.segmenter.push(text) {
            self.out.send(&mut self.out.sent(), &segment, Bubble::Final);
            self.out.pause();
        }
        stream.candidate_sent = stream.candidate().len() - stream.segmenter.held_len();
    }

    /// A tool is about to run, so the unsent text before it was narration.
    fn tool_call(&self, stream: &mut Stream, tool: &ToolCallDetail) {
        let channel = &self.out.channel;
        let options = &self.out.options;
        let streams = !options.voice && !options.woken_by_phantom;
        if streams && !options.activity && self.holding(stream) {
            // The held text is complete now: a handoff goes out whole, anything
            // else as it would have streamed.
            if channel.is_whole_handoff(stream.candidate()) {
                self.out.send(
                    &mut self.out.sent(),
                    js::trim(stream.candidate()),
                    Bubble::Final,
                );
                stream.candidate_sent = stream.candidate().len();
            } else if !js::trim(stream.candidate()).is_empty() {
                let held = stream.candidate().to_string();
                self.stream_text(stream, &held);
            }
        }
        let unsent = stream.unsent();
        // A voice turn's text is dropped here: the reply speaks the answer only.
        let narrates = !options.voice || options.woken_by_phantom;
        let silence = options.woken_by_phantom && is_silence_token(unsent);
        if narrates && !silence && !js::trim(unsent).is_empty() {
            if options.activity {
                self.out.activity(|a, _| a.feed.note(unsent));
            } else {
                self.out.narration.append(unsent);
            }
        }
        self.out.activity(|a, now| {
            a.feed.tool(tool, now);
            a.flush(false, now);
        });
        let here = stream.streamed.len();
        if stream.tool_boundaries.last() != Some(&here) {
            stream.tool_boundaries.push(here);
        }
        stream.candidate_start = here;
        stream.candidate_sent = 0;
        stream.segmenter = StreamSegmenter::new(options.streaming.segmenter_options());
        stream.hold = None;
        self.out.flush_narration();
    }

    /// The harness is done. Collapses the activity bubble, stops the indicator
    /// and drops unsent narration.
    pub fn end_turn(&self) {
        self.keepalive.stop();
        self.opening.borrow_mut().take();
        self.out.close_activity();
        self.out.status.close();
        self.out.sent().ended = true;
    }

    /// `meta.replyMode` of the finished turn, for `ReplyModality::settle`.
    pub fn requested_mode(&self) -> Option<Option<ReplyMode>> {
        self.stream.borrow().requested_mode
    }

    /// Text has reached the reader, so this reply can no longer become a voice
    /// note.
    pub fn text_sent(&self) -> bool {
        let sent = self.out.sent();
        sent.narration > 0 || sent.finals > 0
    }

    /// Lets `change` put the answer in another form before it is delivered as
    /// text. Skipped once part of it is out, for the reader would get that part
    /// twice, and for a handoff, which its reader needs word for word.
    pub fn rewrite(&self, full: &str, change: impl FnOnce(&str) -> Option<String>) {
        let stream = self.stream.borrow();
        if full.is_empty() || stream.candidate_sent > 0 {
            return;
        }
        let text = resolve_outgoing_suffix(full, &stream.streamed, stream.candidate_start);
        if !self.out.channel.is_whole_handoff(text) {
            *self.rewritten.borrow_mut() = change(text);
        }
    }

    /// Sends what the reader has not had yet, spoken when `speak` is given.
    pub fn deliver(&self, reply: FinalReply<'_>, speak: Option<Speak<'_>>) -> Delivered {
        let stream = self.stream.borrow();
        let (FinalReply::Completed(full) | FinalReply::Recovered(full)) = reply;
        let recovered = matches!(reply, FinalReply::Recovered(_));
        if let Some(speak) = speak.filter(|_| !full.is_empty()) {
            let answer = if recovered {
                full
            } else {
                resolve_spoken_reply(full, &stream.streamed, &stream.tool_boundaries)
            };
            return self.deliver_voice(&strip_open_ui_cards(answer), recovered, speak);
        }
        let rewritten = self.rewritten.borrow();
        let text = if recovered {
            full
        } else if let Some(text) = rewritten.as_deref() {
            text
        } else if full.is_empty() {
            let placeholder = self.out.options.empty_reply.unwrap_or("");
            if self.text_sent() {
                ""
            } else {
                placeholder
            }
        } else {
            let consumed = stream.candidate_start + stream.candidate_sent;
            resolve_outgoing_suffix(full, &stream.streamed, consumed)
        };
        self.send_text_reply(text);
        Delivered {
            text: text.to_string(),
            voice_notes: 0,
        }
    }

    fn deliver_voice(&self, answer: &str, recovered: bool, speak: Speak<'_>) -> Delivered {
        let names = if recovered {
            Vec::new()
        } else {
            self.out.channel.handoff_names()
        };
        let (spoken, handoff) = split_spoken_handoff(answer, &names);
        let mut delivered = Delivered::default();
        for segment in voice_note_segments(&spoken) {
            let sent = speak(&segment).and_then(|audio| self.out.channel.send_voice(&audio));
            if let Err(error) = sent {
                self.out
                    .warn("voice reply failed; falling back to text", error);
                self.send_text_reply(&spoken);
                delivered.text = spoken.clone();
                break;
            }
            delivered.voice_notes += 1;
        }
        if !handoff.is_empty() {
            self.send_text_reply(&handoff);
            if !delivered.text.is_empty() {
                delivered.text.push_str("\n\n");
            }
            delivered.text.push_str(&handoff);
        }
        delivered
    }

    /// `sendFinalSegments` / `sendTextReply`.
    fn send_text_reply(&self, text: &str) {
        if self.out.channel.is_whole_handoff(text) {
            self.out
                .send(&mut self.out.sent(), js::trim(text), Bubble::Final);
            return;
        }
        let options = self.out.options.streaming.segmenter_options();
        for (i, segment) in split_into_segments(text, options).iter().enumerate() {
            if i > 0 {
                self.out.pause();
            }
            self.out.send(&mut self.out.sent(), segment, Bubble::Final);
        }
    }
}

/// A turn that unwinds must not leave the dots running.
impl Drop for LiveReply {
    fn drop(&mut self) {
        self.end_turn();
    }
}

#[cfg(test)]
mod tests {
    use super::super::indicator::tests::FakeTimers;
    use super::*;
    use crate::turn::harness::HarnessError;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{channel, Receiver};

    #[derive(Default)]
    struct Fake {
        texts: Mutex<Vec<String>>,
        voices: Mutex<Vec<Vec<u8>>>,
        activity: Mutex<Option<Sender<Value>>>,
        status: Mutex<Option<Sender<ChatStatus>>>,
        cards: bool,
        hold: AtomicBool,
        fail_text: AtomicBool,
        fail_voice: bool,
    }

    impl LiveChannel for Fake {
        fn name(&self) -> &'static str {
            "test"
        }
        fn send_text(&self, text: &str) -> Result<(), String> {
            if self.fail_text.load(Ordering::SeqCst) {
                return Err("down".into());
            }
            self.texts.lock().unwrap().push(text.into());
            Ok(())
        }
        fn send_voice(&self, audio: &SynthesizedAudio) -> Result<(), String> {
            if self.fail_voice {
                return Err("down".into());
            }
            self.voices.lock().unwrap().push(audio.data.clone());
            Ok(())
        }
        fn send_status(&self, status: ChatStatus) {
            if let Some(tx) = &*self.status.lock().unwrap() {
                let _ = tx.send(status);
            }
        }
        fn cards_allowed(&self) -> bool {
            self.cards
        }
        fn hold_final(&self) -> bool {
            self.hold.load(Ordering::SeqCst)
        }
        fn is_whole_handoff(&self, text: &str) -> bool {
            self.hold.load(Ordering::SeqCst) && text.contains("@kai")
        }
        fn handoff_names(&self) -> Vec<String> {
            vec!["kai".into()]
        }
        fn send_activity(&self, payload: &str) {
            if let Some(tx) = &*self.activity.lock().unwrap() {
                let _ = tx.send(serde_json::from_str(payload).unwrap());
            }
        }
    }

    impl Fake {
        fn sent(&self) -> Vec<String> {
            std::mem::take(&mut *self.texts.lock().unwrap())
        }
    }

    /// One sentence per bubble, no pauses, narration due at once.
    fn options() -> LiveReplyOptions {
        LiveReplyOptions {
            streaming: StreamingSettings {
                narration_flush_ms: 0,
                bubble_max_sentences: 1,
                bubble_max_chars: 700,
                bubble_delay_ms: 0,
            },
            narration: true,
            voice: false,
            woken_by_phantom: false,
            steady_indicator: false,
            activity: false,
            empty_reply: Some("(no reply)"),
        }
    }

    fn start(fake: Fake, options: LiveReplyOptions) -> (Arc<Fake>, LiveReply, FakeTimers) {
        let fake = Arc::new(fake);
        let timers = FakeTimers::default();
        let live = LiveReply::start(fake.clone(), options, Arc::new(timers.clone()));
        (fake, live, timers)
    }

    fn text(live: &LiveReply, text: &str) {
        live.on_chunk(&HarnessChunk::Text(text.into()));
    }

    fn progress(live: &LiveReply, tool: bool) {
        live.on_chunk(&HarnessChunk::Progress {
            note: "bash".into(),
            tool: tool.then(ToolCallDetail::default),
        });
    }

    fn finish(live: &LiveReply, full: &str) -> Delivered {
        live.end_turn();
        live.deliver(FinalReply::Completed(full), None)
    }

    #[test]
    fn sentences_stream_and_only_the_rest_follows() {
        let (fake, live, _) = start(Fake::default(), options());
        text(&live, "Héllo there. ");
        text(&live, "How a");
        text(&live, "re you? ");
        assert_eq!(fake.sent(), ["Héllo there. ", "How are you? "]);
        text(&live, "Fine");
        let done = finish(&live, "Héllo there. How are you? Fine");
        assert_eq!(fake.sent(), ["Fine"]);
        assert_eq!(done.text, "Fine");
    }

    #[test]
    fn a_reworded_reply_goes_out_whole() {
        let (fake, live, _) = start(Fake::default(), options());
        text(&live, "One. ");
        text(&live, "Two");
        assert_eq!(fake.sent(), ["One. "]);
        finish(&live, "Uno dos");
        assert_eq!(fake.sent(), ["Uno dos"]);
    }

    #[test]
    fn a_force_split_code_block_loses_no_text() {
        let (fake, live, _) = start(Fake::default(), options());
        let reply = format!("```\n{}```\nThe end is here", "line of code\n".repeat(600));
        text(&live, &reply);
        finish(&live, &reply);
        let sent = fake.sent();
        assert!(sent.len() > 2);
        assert_eq!(sent.last().unwrap(), "The end is here");
        assert_eq!(sent.concat().matches("line of code\n").count(), 600);
    }

    #[test]
    fn text_before_a_tool_is_narration_and_not_repeated() {
        let (fake, live, _) = start(Fake::default(), options());
        text(&live, "Checking the logs");
        progress(&live, false);
        assert!(fake.sent().is_empty(), "no tool, no boundary");
        progress(&live, true);
        assert_eq!(fake.sent(), ["Checking the logs"]);
        text(&live, "It was the proxy");
        finish(&live, "Checking the logsIt was the proxy");
        assert_eq!(fake.sent(), ["It was the proxy"]);
    }

    #[test]
    fn quiet_conversations_get_the_answer_only() {
        let quiet = LiveReplyOptions {
            narration: false,
            ..options()
        };
        let (fake, live, _) = start(Fake::default(), quiet);
        text(&live, "Checking");
        progress(&live, true);
        text(&live, "Done");
        finish(&live, "CheckingDone");
        assert_eq!(fake.sent(), ["Done"]);
    }

    #[test]
    fn narration_waits_for_the_clock_and_never_follows_the_answer() {
        let slow = LiveReplyOptions {
            streaming: StreamingSettings {
                narration_flush_ms: 60_000,
                ..options().streaming
            },
            ..options()
        };
        let (fake, live, _) = start(Fake::default(), slow);
        text(&live, "Checking");
        progress(&live, true);
        finish(&live, "CheckingDone");
        assert_eq!(fake.sent(), ["Done"]);
        live.out.flush_narration();
        assert!(fake.sent().is_empty());
    }

    #[test]
    fn a_sign_off_is_dropped_after_an_answer_but_not_after_narration() {
        let (fake, live, _) = start(Fake::default(), options());
        text(&live, "All done. ");
        text(&live, "⚡");
        finish(&live, "All done. ⚡");
        assert_eq!(fake.sent(), ["All done. "]);
        let (fake, live, _) = start(Fake::default(), options());
        text(&live, "Restarting");
        progress(&live, true);
        finish(&live, "Restarting👍");
        assert_eq!(fake.sent(), ["Restarting", "👍"]);
    }

    #[test]
    fn an_empty_reply_says_so_only_when_nothing_was_shown() {
        let (fake, live, _) = start(Fake::default(), options());
        finish(&live, "");
        assert_eq!(fake.sent(), ["(no reply)"]);
        let (fake, live, _) = start(Fake::default(), options());
        text(&live, "Looking");
        progress(&live, true);
        finish(&live, "");
        assert_eq!(fake.sent(), ["Looking"]);
        let group = LiveReplyOptions {
            empty_reply: None,
            ..options()
        };
        let (fake, live, _) = start(Fake::default(), group);
        finish(&live, "");
        assert!(fake.sent().is_empty());
    }

    #[test]
    fn a_recovery_reply_replaces_what_streamed() {
        let (fake, live, _) = start(Fake::default(), options());
        text(&live, "One. ");
        text(&live, "Tw");
        assert_eq!(fake.sent(), ["One. "]);
        live.on_chunk(&HarnessChunk::Error(HarnessError {
            error: "wedged".into(),
            ..HarnessError::default()
        }));
        live.end_turn();
        live.deliver(FinalReply::Recovered("Sorry, try again"), None);
        assert_eq!(fake.sent(), ["Sorry, try again"]);
    }

    #[test]
    fn a_lost_bubble_is_not_counted_as_shown() {
        let (fake, live, _) = start(Fake::default(), options());
        fake.fail_text.store(true, Ordering::SeqCst);
        text(&live, "One. ");
        assert!(!live.text_sent());
        fake.fail_text.store(false, Ordering::SeqCst);
        finish(&live, "One. ⚡");
        assert_eq!(fake.sent(), ["⚡"]);
    }

    const CARD: &str = "Two PRs.\n```openui\nroot = Card(\"PRs\", [])\n```\n";

    #[test]
    fn a_card_goes_only_where_it_can_be_drawn() {
        let cards = Fake {
            cards: true,
            ..Fake::default()
        };
        for (fake, drawn) in [(cards, true), (Fake::default(), false)] {
            let (fake, live, _) = start(fake, options());
            finish(&live, CARD);
            let sent = fake.sent().concat();
            assert!(sent.contains("Two PRs."));
            assert_eq!(sent.contains("```openui"), drawn);
        }
    }

    #[test]
    fn a_handoff_is_held_and_sent_whole() {
        let fake = Fake::default();
        fake.hold.store(true, Ordering::SeqCst);
        let (fake, live, _) = start(fake, options());
        text(&live, "I read it. @kai please look. ");
        assert!(fake.sent().is_empty());
        progress(&live, true);
        assert_eq!(fake.sent(), ["I read it. @kai please look."]);
        text(&live, "One. Two. ");
        progress(&live, true);
        assert_eq!(fake.sent(), ["One. ", "Two. "]);
        let full = "I read it. @kai please look. One. Two. Over. To @kai";
        finish(&live, full);
        assert_eq!(fake.sent(), ["Over. To @kai"]);
    }

    #[test]
    fn a_hold_can_begin_only_before_anything_was_sent() {
        let (fake, live, _) = start(Fake::default(), options());
        text(&live, "I'll check the");
        fake.hold.store(true, Ordering::SeqCst);
        text(&live, " logs. ");
        assert!(fake.sent().is_empty());
        progress(&live, true);
        assert_eq!(fake.sent(), ["I'll check the logs. "]);
        fake.hold.store(false, Ordering::SeqCst);
        text(&live, "First. ");
        fake.hold.store(true, Ordering::SeqCst);
        text(&live, "Second. ");
        assert_eq!(fake.sent(), ["First. ", "Second. "]);
    }

    #[test]
    fn a_phantom_woken_turn_answers_at_the_end() {
        let woken = LiveReplyOptions {
            woken_by_phantom: true,
            ..options()
        };
        let (fake, live, _) = start(Fake::default(), woken);
        text(&live, "SILENT");
        progress(&live, true);
        assert!(fake.sent().is_empty());
        text(&live, "Looking. ");
        progress(&live, true);
        assert_eq!(fake.sent(), ["Looking. "]);
        text(&live, "Fixed. ");
        assert!(fake.sent().is_empty());
        finish(&live, "SILENTLooking. Fixed. ");
        assert_eq!(fake.sent(), ["Fixed. "]);
    }

    fn with_activity() -> (Arc<Fake>, LiveReply, FakeTimers, Receiver<Value>) {
        let (tx, rx) = channel();
        let fake = Fake::default();
        *fake.activity.lock().unwrap() = Some(tx);
        let bubble = LiveReplyOptions {
            activity: true,
            steady_indicator: true,
            ..options()
        };
        let (fake, live, timers) = start(fake, bubble);
        (fake, live, timers, rx)
    }

    fn tool(live: &LiveReply, description: &str) {
        live.on_chunk(&HarnessChunk::Progress {
            note: "bash".into(),
            tool: Some(ToolCallDetail {
                description: Some(description.into()),
                ..ToolCallDetail::default()
            }),
        });
    }

    fn state(seen: &Receiver<Value>) -> (Vec<String>, u64, bool) {
        let state = seen.recv_timeout(Duration::from_secs(10)).unwrap();
        let lines = state["lines"].as_array().unwrap().iter();
        (
            lines.map(|l| l["t"].as_str().unwrap().into()).collect(),
            state["steps"].as_u64().unwrap(),
            state["done"].as_bool().unwrap(),
        )
    }

    #[test]
    fn the_activity_bubble_shows_the_steps_and_ends_with_the_turn() {
        let (fake, live, timers, seen) = with_activity();
        text(&live, "Decided: use A. ");
        tool(&live, "run the tests");
        assert_eq!(state(&seen), (vec!["use A.".into()], 1, false));
        // Still running after three seconds, so the tick shows it.
        timers.advance(2_999);
        timers.fire();
        timers.advance(1);
        timers.fire();
        let lines = vec!["use A.".to_string(), "run the tests".into()];
        assert_eq!(state(&seen), (lines.clone(), 1, false));
        // Unchanged, it is only sent again to keep it alive.
        timers.advance(14_999);
        timers.fire();
        timers.advance(1);
        timers.fire();
        assert_eq!(state(&seen), (lines.clone(), 1, false));
        // Too quick to earn a line, but it counts.
        tool(&live, "read a file");
        text(&live, "Done. ");
        timers.advance(5_000);
        assert!(fake.sent().is_empty());
        live.end_turn();
        assert_eq!(state(&seen), (lines, 2, true));
        assert!(seen.try_recv().is_err());
        live.deliver(FinalReply::Completed("Decided: use A. Done. "), None);
        assert_eq!(fake.sent(), ["Done. "]);
    }

    #[test]
    fn reasoning_after_a_tool_ends_its_step() {
        let (_, live, timers, seen) = with_activity();
        tool(&live, "read a file");
        live.on_chunk(&HarnessChunk::Replay("thinking".into()));
        timers.advance(5_000);
        timers.fire();
        text(&live, "Note. ");
        tool(&live, "run the tests");
        assert_eq!(state(&seen), (vec!["Note.".into()], 2, false));
    }

    #[test]
    fn steps_in_a_burst_share_one_activity_event() {
        let (_, live, timers, seen) = with_activity();
        for step in ["One.", "Two.", "Three."] {
            text(&live, step);
            tool(&live, "read a file");
        }
        assert_eq!(state(&seen), (vec!["One.".into()], 1, false));
        timers.advance(1_000);
        timers.fire();
        let lines = vec!["One.".into(), "Two.".into(), "Three.".into()];
        assert_eq!(state(&seen), (lines, 3, false));
    }

    #[test]
    fn a_turn_without_steps_has_no_activity_bubble() {
        let (_, live, _, seen) = with_activity();
        finish(&live, "Hi");
        drop(live);
        assert!(seen.recv_timeout(Duration::from_millis(50)).is_err());
    }

    fn voice() -> LiveReplyOptions {
        LiveReplyOptions {
            voice: true,
            ..options()
        }
    }

    fn say(text: &str) -> Result<SynthesizedAudio, String> {
        Ok(SynthesizedAudio {
            data: text.as_bytes().to_vec(),
            mime: "audio/ogg".into(),
        })
    }

    #[test]
    fn a_voice_turn_streams_nothing_and_speaks_the_answer() {
        let (fake, live, _) = start(Fake::default(), voice());
        text(&live, "Checking. ");
        progress(&live, true);
        text(&live, "It was the proxy.\n\nAsk @kai about it.");
        live.end_turn();
        assert!(!live.text_sent());
        let full = "Checking. It was the proxy.\n\nAsk @kai about it.";
        let done = live.deliver(FinalReply::Completed(full), Some(&say));
        assert_eq!(*fake.voices.lock().unwrap(), [b"It was the proxy."]);
        assert_eq!(fake.sent(), ["Ask @kai about it."]);
        assert_eq!((done.voice_notes, &*done.text), (1, "Ask @kai about it."));
    }

    #[test]
    fn a_voice_reply_that_cannot_be_spoken_is_written() {
        let broken = Fake {
            fail_voice: true,
            ..Fake::default()
        };
        let no_tts = |_: &str| Err("quota".to_string());
        let cases: [(Fake, Speak<'_>); 2] = [(broken, &say), (Fake::default(), &no_tts)];
        for (fake, speak) in cases {
            let (fake, live, _) = start(fake, voice());
            live.end_turn();
            let done = live.deliver(FinalReply::Recovered("Try again"), Some(speak));
            assert_eq!(fake.sent(), ["Try again"]);
            assert_eq!(done.voice_notes, 0);
        }
    }

    fn with_status() -> (Fake, Receiver<ChatStatus>) {
        let (tx, rx) = channel();
        let fake = Fake::default();
        *fake.status.lock().unwrap() = Some(tx);
        (fake, rx)
    }

    #[test]
    fn the_indicator_lives_through_silence_and_stops_with_the_turn() {
        for (options, working) in [
            (options(), ChatStatus::Typing),
            (voice(), ChatStatus::Recording),
        ] {
            let (fake, seen) = with_status();
            let (_, live, timers) = start(fake, options);
            let next = || seen.recv_timeout(Duration::from_secs(10)).unwrap();
            assert_eq!(next(), working);
            assert!(live.keepalive.is_running());
            text(&live, "Hm");
            assert!(!live.keepalive.is_running());
            progress(&live, false);
            assert!(live.keepalive.is_running());
            live.end_turn();
            assert!(timers.delays().is_empty());
            assert_eq!(next(), ChatStatus::Stopped);
        }
    }

    #[test]
    fn a_steady_indicator_ignores_the_chunks() {
        let steady = LiveReplyOptions {
            steady_indicator: true,
            ..options()
        };
        let (_, live, _) = start(Fake::default(), steady);
        text(&live, "Hm");
        live.on_chunk(&HarnessChunk::Heartbeat);
        assert!(live.keepalive.is_running());
    }

    #[test]
    fn the_keepalive_publishes_narration_during_a_long_tool() {
        let slow = LiveReplyOptions {
            streaming: StreamingSettings {
                narration_flush_ms: 40,
                ..options().streaming
            },
            ..options()
        };
        let (fake, live, timers) = start(Fake::default(), slow);
        text(&live, "Checking");
        progress(&live, true);
        std::thread::sleep(Duration::from_millis(60));
        timers.fire();
        assert_eq!(fake.sent(), ["Checking"]);
    }

    #[test]
    fn the_turn_can_ask_for_another_reply_mode() {
        let (_, live, _) = start(Fake::default(), options());
        assert_eq!(live.requested_mode(), None);
        let mut meta = serde_json::Map::new();
        meta.insert("replyMode".into(), "voice".into());
        live.on_chunk(&HarnessChunk::Done {
            final_text: String::new(),
            final_segment: None,
            meta,
        });
        assert_eq!(live.requested_mode(), Some(Some(ReplyMode::Voice)));
    }
}
