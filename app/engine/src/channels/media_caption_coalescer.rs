//! Media → caption coalescer (receive side), ported from
//! `src/channels/phantomchat/mediaCaptionCoalescer.ts`.
//!
//! A phantomchat client that stages an attachment and then publishes the typed
//! text as a second event delivers TWO inbound messages: a media-only message
//! and the sentence that explains it. The server runs a turn per inbound
//! message, so the phantom answers the attachment FIRST — with no idea what was
//! asked — and only then reads the question.
//!
//! WHAT IT DOES. Hold a BARE attachment (media, no caption, not a voice note)
//! for a short window. If an ordinary message from the same sender in the same
//! conversation lands inside that window, dispatch ONE message carrying both:
//! the attachment's media plus the new text. On expiry the attachment is
//! dispatched alone — exactly the un-coalesced behaviour, just up to `windowMs`
//! later.
//!
//! WHAT IT DELIBERATELY DOES NOT DO.
//!   - Voice notes are never held: their transcript is the message.
//!   - A caption that never arrives is not invented.
//!   - Only the FIRST attachment of a burst is captioned; the extra files run
//!     their own (uncaptioned) turns, QUEUED behind the captioned one.
//!   - A caption from a DIFFERENT sender is never merged — the held attachment
//!     is flushed alone and the arrival keeps its own interrupt rights.
//!   - A message that carries an ATTACHMENT OF ITS OWN never captures a held
//!     one: an attachment always ends the hold.
//!
//! ONE USER ACTION CAN PRODUCE SEVERAL MESSAGES. Only the FIRST of an arrival
//! may interrupt a turn that is already running: interrupting also flushes
//! whatever is queued behind that turn, so a follower that interrupted would
//! discard the message the burst just delivered. A follower is therefore only
//! ever a message from the SAME arrival as its head.
//!
//! TIMERS. The TypeScript class arms a `setTimeout` per held conversation. The
//! port has no ambient timer: the owner drives expiry by calling
//! [`MediaCaptionCoalescer::release_due`] with the current clock, which is the
//! same schedule expressed deterministically (and testable without sleeping).

use crate::js;

/// How long a bare attachment waits for its caption. Well under a typing pause,
/// well over the gap between two publish round-trips of the same send.
pub const DEFAULT_MEDIA_CAPTION_WINDOW_MS: u64 = 2_000;

/// Per-dispatch instructions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MediaCaptionDispatchOptions {
    /// Set `false` for every message after the first of one arrival, so it
    /// QUEUES behind the turn the burst started instead of superseding it.
    /// Omitted (`None`) on the first, where the channel's normal interrupt
    /// rules apply.
    pub interrupt: bool,
}

/// Shared instance for every message after the first of one arrival.
const AS_FOLLOWER: MediaCaptionDispatchOptions = MediaCaptionDispatchOptions { interrupt: false };

/// The media fields the coalescer moves around (`ChannelMessage.media` in
/// `src/channels/core/types.ts`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CoalescerMedia {
    pub kind: String,
    pub url: String,
    pub sha256: String,
    pub key_hex: String,
    pub iv_hex: String,
    pub mime_type: String,
    pub duration_s: Option<f64>,
    pub size: Option<u64>,
    pub servers: Vec<String>,
}

/// A wake-but-silent reaction (`ChannelMessage.reaction`). Only its presence
/// matters to the coalescer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CoalescerReaction {
    pub target_message_id: Option<String>,
    pub emoji: String,
}

/// The inbound-message view this module operates on — the `ChannelMessage`
/// fields the coalescer touches. Swap for the shared `ChannelMessage` type when
/// it lands in `channels/`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CoalescerMessage {
    pub conversation_id: String,
    pub sender_id: String,
    pub text: String,
    pub media: Option<CoalescerMedia>,
    pub reaction: Option<CoalescerReaction>,
    pub message_id: Option<String>,
    pub rumor_id: Option<String>,
    pub absorbed_rumor_ids: Vec<String>,
}

/// A bare attachment: media with no caption of its own. Voice notes are
/// excluded — their transcript is the message.
pub fn is_bare_attachment(msg: &CoalescerMessage) -> bool {
    msg.reaction.is_none()
        && msg.media.as_ref().is_some_and(|m| m.kind != "voice")
        && js::trim(&msg.text).is_empty()
}

/// Called for every message that must be dispatched now, in order.
pub type DispatchFn =
    Box<dyn FnMut(CoalescerMessage, Option<Vec<String>>, Option<MediaCaptionDispatchOptions>)>;

/// Whether `msg` can carry a held attachment as its caption. Defaults to "any
/// message with text of its own and no media". An override can only ever
/// NARROW: the class independently refuses to merge into a message that has
/// media of its own, so a caller whose predicate forgets that clause cannot
/// make the merge drop a file.
pub type CanCarryCaptionFn = Box<dyn Fn(&CoalescerMessage) -> bool>;

struct Held {
    conversation_id: String,
    /// Sender of the first held attachment; captions only merge within it.
    sender_id: String,
    messages: Vec<CoalescerMessage>,
    /// Absolute deadline (ms) measured from the FIRST held attachment.
    deadline_ms: u64,
}

/// Construction options for [`MediaCaptionCoalescer`].
pub struct MediaCaptionCoalescerOptions {
    /// Override the hold window (milliseconds). Defaults to
    /// [`DEFAULT_MEDIA_CAPTION_WINDOW_MS`].
    pub window_ms: u64,
    pub dispatch: DispatchFn,
    pub can_carry_caption: CanCarryCaptionFn,
}

impl MediaCaptionCoalescerOptions {
    /// `dispatch` + the default caption predicate ("no media, non-empty text").
    pub fn new(dispatch: DispatchFn) -> Self {
        Self {
            window_ms: DEFAULT_MEDIA_CAPTION_WINDOW_MS,
            dispatch,
            can_carry_caption: Box::new(|msg| {
                msg.media.is_none() && !js::trim(&msg.text).is_empty()
            }),
        }
    }
}

pub struct MediaCaptionCoalescer {
    window_ms: u64,
    dispatch_now: DispatchFn,
    can_carry_caption: CanCarryCaptionFn,
    /// Held conversations in insertion order (JS `Map` order): `flushAll` and
    /// `discardAll` walk them oldest-first.
    held: Vec<Held>,
}

impl MediaCaptionCoalescer {
    pub fn new(opts: MediaCaptionCoalescerOptions) -> Self {
        Self {
            window_ms: opts.window_ms,
            dispatch_now: opts.dispatch,
            can_carry_caption: opts.can_carry_caption,
            held: Vec::new(),
        }
    }

    /// Number of conversations currently holding a bare attachment (tests).
    pub fn held_conversations(&self) -> usize {
        self.held.len()
    }

    /// Route one inbound message. May dispatch zero, one or several messages.
    /// `now_ms` is the current clock (ms) used to arm a new hold's deadline.
    pub fn accept(&mut self, msg: CoalescerMessage, now_ms: u64) {
        // A reaction is a wake-but-silent side channel, not a message in the
        // conversation's turn sequence: it neither carries a caption nor ends
        // an attachment's hold.
        if msg.reaction.is_some() {
            (self.dispatch_now)(msg, None, None);
            return;
        }

        let key = msg.conversation_id.clone();

        if is_bare_attachment(&msg) {
            if let Some(pos) = self.index_of(&key) {
                if self.held[pos].sender_id == msg.sender_id {
                    // Same sender: extend the burst — the deadline keeps
                    // running from the first arrival.
                    self.held[pos].messages.push(msg);
                    return;
                }
                // Different sender: two people sending independently, so flush
                // what we hold and start a fresh hold for this one.
                self.release(&key);
            }
            self.held.push(Held {
                conversation_id: key,
                sender_id: msg.sender_id.clone(),
                messages: vec![msg],
                deadline_ms: now_ms.saturating_add(self.window_ms),
            });
            return;
        }

        let Some(pending) = self.take(&key) else {
            (self.dispatch_now)(msg, None, None);
            return;
        };

        let mut messages = pending.messages.into_iter();
        let first = messages.next();
        let rest: Vec<CoalescerMessage> = messages.collect();

        // `msg.media.is_none()` is checked here, not only inside the default
        // predicate: `can_carry_caption` is a caller-supplied override, and the
        // merge below overwrites `msg.media` with the held one. A message that
        // brought its own attachment must therefore always flush the hold.
        let can_caption = first.as_ref().is_some_and(|f| f.media.is_some())
            && msg.media.is_none()
            && pending.sender_id == msg.sender_id
            && (self.can_carry_caption)(&msg);

        if !can_caption {
            // Nothing to merge: flush the held attachments in arrival order,
            // then the message itself. The held attachments are one delayed
            // burst, so only their head interrupts.
            if let Some(first) = first {
                let mut all = std::iter::once(first).chain(rest);
                if let Some(head) = all.next() {
                    (self.dispatch_now)(head, None, None);
                    for held in all {
                        (self.dispatch_now)(held, None, Some(AS_FOLLOWER));
                    }
                }
            }
            // The SENDER decides what `msg` is. Same sender: still one arrival,
            // so it queues behind the burst it ended. Different sender: a
            // separate user action, so it keeps its own interrupt evaluation.
            let follower = if pending.sender_id == msg.sender_id {
                Some(AS_FOLLOWER)
            } else {
                None
            };
            (self.dispatch_now)(msg, None, follower);
            return;
        }

        let first = first.expect("can_caption requires a held message");
        // ONE turn: the attachment carries the typed text as its caption. The
        // absorbed attachment's id rides along so the server can still
        // acknowledge it.
        let also_receipt = match &first.message_id {
            Some(id) if Some(id) != msg.message_id.as_ref() => Some(vec![id.clone()]),
            _ => None,
        };
        // Its rumor id rides along too: the app names a deleted message by
        // rumor id, and the merge would otherwise keep only the caption's.
        let mut absorbed_rumor_ids = first.absorbed_rumor_ids.clone();
        if first.rumor_id.is_some() && first.rumor_id != msg.rumor_id {
            absorbed_rumor_ids.push(first.rumor_id.clone().expect("checked is_some"));
        }
        let mut merged = msg;
        merged.media = first.media;
        if !absorbed_rumor_ids.is_empty() {
            merged.absorbed_rumor_ids = absorbed_rumor_ids;
        }
        (self.dispatch_now)(merged, also_receipt, None);
        // Extra files from the same burst keep their own (uncaptioned) turns,
        // QUEUED behind the captioned one — they must not interrupt.
        for extra in rest {
            (self.dispatch_now)(extra, None, Some(AS_FOLLOWER));
        }
    }

    /// When the next hold expires, for the owner's timer.
    pub fn next_deadline_ms(&self) -> Option<u64> {
        self.held.iter().map(|held| held.deadline_ms).min()
    }

    /// Dispatch every hold whose window has expired at `now_ms`, oldest first.
    /// The owner calls this from its timer tick (the port of the `setTimeout`).
    pub fn release_due(&mut self, now_ms: u64) {
        let due: Vec<String> = self
            .held
            .iter()
            .filter(|h| h.deadline_ms <= now_ms)
            .map(|h| h.conversation_id.clone())
            .collect();
        for key in due {
            self.release(&key);
        }
    }

    /// Dispatch everything still held, oldest first. Call on shutdown.
    pub fn flush_all(&mut self) {
        let keys: Vec<String> = self
            .held
            .iter()
            .map(|h| h.conversation_id.clone())
            .collect();
        for key in keys {
            self.release(&key);
        }
    }

    /// Drop everything still held, oldest first, without dispatching.
    pub fn discard_all(&mut self) {
        let keys: Vec<String> = self
            .held
            .iter()
            .map(|h| h.conversation_id.clone())
            .collect();
        for key in keys {
            let _ = self.take(&key);
        }
    }

    fn index_of(&self, key: &str) -> Option<usize> {
        self.held.iter().position(|h| h.conversation_id == key)
    }

    /// Remove a held entry without dispatching it.
    fn take(&mut self, key: &str) -> Option<Held> {
        let pos = self.index_of(key)?;
        Some(self.held.remove(pos))
    }

    /// Dispatch every message held for `key`, in arrival order, then forget it.
    fn release(&mut self, key: &str) {
        let Some(pending) = self.take(key) else {
            return;
        };
        // One arrival again: the burst interrupts once, its tail queues.
        for (index, held) in pending.messages.into_iter().enumerate() {
            let opts = if index == 0 { None } else { Some(AS_FOLLOWER) };
            (self.dispatch_now)(held, None, opts);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    const SENDER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OTHER_SENDER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const DM: &str = "dm-conversation";

    #[derive(Clone, Debug)]
    struct Out {
        msg: CoalescerMessage,
        also: Option<Vec<String>>,
        interrupt: Option<bool>,
    }

    fn media(kind: &str, sha: &str) -> CoalescerMedia {
        CoalescerMedia {
            kind: kind.into(),
            url: "https://blossom.example/abc".into(),
            sha256: sha.into(),
            key_hex: "00".repeat(32),
            iv_hex: "11".repeat(12),
            mime_type: "image/png".into(),
            ..Default::default()
        }
    }

    fn msg(over: impl FnOnce(&mut CoalescerMessage)) -> CoalescerMessage {
        let mut m = CoalescerMessage {
            conversation_id: DM.into(),
            sender_id: SENDER.into(),
            text: String::new(),
            ..Default::default()
        };
        over(&mut m);
        m
    }

    fn attachment(over: impl FnOnce(&mut CoalescerMessage)) -> CoalescerMessage {
        msg(|m| {
            m.media = Some(media("image", "abc123"));
            over(m);
        })
    }

    fn text(body: &str, over: impl FnOnce(&mut CoalescerMessage)) -> CoalescerMessage {
        msg(|m| {
            m.text = body.into();
            over(m);
        })
    }

    type OutLog = Rc<RefCell<Vec<Out>>>;

    fn make(window_ms: u64) -> (MediaCaptionCoalescer, OutLog) {
        let out: OutLog = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&out);
        let c = MediaCaptionCoalescer::new(MediaCaptionCoalescerOptions {
            window_ms,
            dispatch: Box::new(move |m, also, opts| {
                sink.borrow_mut().push(Out {
                    msg: m,
                    also,
                    interrupt: opts.map(|o| o.interrupt),
                })
            }),
            can_carry_caption: Box::new(|m| m.media.is_none() && !js::trim(&m.text).is_empty()),
        });
        (c, out)
    }

    fn make_with(
        predicate: impl Fn(&CoalescerMessage) -> bool + 'static,
        window_ms: u64,
    ) -> (MediaCaptionCoalescer, OutLog) {
        let out: OutLog = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&out);
        let c = MediaCaptionCoalescer::new(MediaCaptionCoalescerOptions {
            window_ms,
            dispatch: Box::new(move |m, also, opts| {
                sink.borrow_mut().push(Out {
                    msg: m,
                    also,
                    interrupt: opts.map(|o| o.interrupt),
                })
            }),
            can_carry_caption: Box::new(predicate),
        });
        (c, out)
    }

    fn interrupts(o: &Out) -> bool {
        o.interrupt != Some(false)
    }

    #[test]
    fn default_window_is_the_documented_2s() {
        assert_eq!(DEFAULT_MEDIA_CAPTION_WINDOW_MS, 2_000);
    }

    #[test]
    fn is_bare_attachment_rules() {
        assert!(is_bare_attachment(&attachment(|_| {})));
        assert!(!is_bare_attachment(&attachment(
            |m| m.text = "look at this".into()
        )));
        assert!(!is_bare_attachment(&msg(
            |m| m.media = Some(media("voice", "v"))
        )));
        assert!(!is_bare_attachment(&attachment(|m| {
            m.reaction = Some(CoalescerReaction {
                target_message_id: Some("m1".into()),
                emoji: "👍".into(),
            })
        })));
        assert!(!is_bare_attachment(&text("hello", |_| {})));
        // JS whitespace is trimmed, not just ASCII space.
        assert!(is_bare_attachment(&attachment(
            |m| m.text = " \u{a0}\t".into()
        )));
    }

    #[test]
    fn text_inside_the_window_merges_into_one_message() {
        let (mut c, out) = make(30);
        c.accept(attachment(|_| {}), 0);
        assert!(out.borrow().is_empty());
        assert_eq!(c.held_conversations(), 1);

        c.accept(text("what is this?", |_| {}), 5);

        let out = out.borrow();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].msg.text, "what is this?");
        assert_eq!(out[0].msg.media.as_ref().unwrap().sha256, "abc123");
        assert_eq!(c.held_conversations(), 0);
    }

    #[test]
    fn no_text_in_the_window_dispatches_the_attachment_alone() {
        let (mut c, out) = make(20);
        c.accept(attachment(|_| {}), 100);
        assert!(out.borrow().is_empty());

        c.release_due(119);
        assert!(out.borrow().is_empty());
        c.release_due(120);

        let out = out.borrow();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].msg.media.as_ref().unwrap().sha256, "abc123");
        assert_eq!(out[0].msg.text, "");
        assert_eq!(c.held_conversations(), 0);
    }

    #[test]
    fn text_from_a_different_sender_does_not_merge() {
        let (mut c, out) = make(30);
        c.accept(attachment(|_| {}), 0);
        c.accept(text("unrelated", |m| m.sender_id = OTHER_SENDER.into()), 1);

        let out = out.borrow();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].msg.media.as_ref().unwrap().sha256, "abc123");
        assert_eq!(out[0].msg.text, "");
        assert_eq!(out[1].msg.text, "unrelated");
        assert!(out[1].msg.media.is_none());
    }

    #[test]
    fn voice_note_is_dispatched_immediately() {
        let (mut c, out) = make(30);
        c.accept(msg(|m| m.media = Some(media("voice", "v"))), 0);
        assert_eq!(out.borrow().len(), 1);
        assert_eq!(c.held_conversations(), 0);
    }

    #[test]
    fn an_attachment_with_a_caption_is_not_held() {
        let (mut c, out) = make(30);
        c.accept(attachment(|m| m.text = "already captioned".into()), 0);
        let out = out.borrow();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].msg.text, "already captioned");
    }

    #[test]
    fn burst_first_file_takes_the_caption_rest_keep_their_own_turns() {
        let (mut c, out) = make(30);
        c.accept(attachment(|m| m.media = Some(media("image", "first"))), 0);
        c.accept(attachment(|m| m.media = Some(media("image", "second"))), 1);
        assert!(out.borrow().is_empty());

        c.accept(text("compare these", |_| {}), 2);

        let out = out.borrow();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].msg.text, "compare these");
        assert_eq!(out[0].msg.media.as_ref().unwrap().sha256, "first");
        assert_eq!(out[1].msg.text, "");
        assert_eq!(out[1].msg.media.as_ref().unwrap().sha256, "second");
        assert!(interrupts(&out[0]));
        assert_eq!(out[1].interrupt, Some(false));
    }

    #[test]
    fn burst_from_a_different_sender_flushes_first_hold_and_starts_a_new_one() {
        let (mut c, out) = make(30);
        c.accept(attachment(|m| m.media = Some(media("image", "mine"))), 0);
        c.accept(
            attachment(|m| {
                m.sender_id = OTHER_SENDER.into();
                m.media = Some(media("image", "theirs"));
            }),
            1,
        );
        {
            let out = out.borrow();
            assert_eq!(out.len(), 1);
            assert_eq!(out[0].msg.media.as_ref().unwrap().sha256, "mine");
        }
        assert_eq!(c.held_conversations(), 1);

        c.accept(text("mine, really", |_| {}), 2);
        assert_eq!(c.held_conversations(), 0);
        let out = out.borrow();
        assert_eq!(out.len(), 3);
        assert_eq!(out[1].msg.media.as_ref().unwrap().sha256, "theirs");
        assert_eq!(out[2].msg.text, "mine, really");
    }

    #[test]
    fn two_conversations_never_merge_into_each_other() {
        let (mut c, out) = make(30);
        c.accept(attachment(|m| m.conversation_id = "group:1".into()), 0);
        c.accept(text("dm question", |_| {}), 1);

        let out = out.borrow();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].msg.text, "dm question");
        assert!(out[0].msg.media.is_none());
        assert_eq!(c.held_conversations(), 1);
    }

    #[test]
    fn flush_all_dispatches_whatever_is_still_held_oldest_first() {
        let (mut c, out) = make(10_000);
        c.accept(attachment(|m| m.conversation_id = "group:1".into()), 0);
        c.accept(attachment(|_| {}), 1);
        assert!(out.borrow().is_empty());

        c.flush_all();

        let out = out.borrow();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].msg.conversation_id, "group:1");
        assert_eq!(out[1].msg.conversation_id, DM);
        assert_eq!(c.held_conversations(), 0);
    }

    #[test]
    fn flush_all_is_a_noop_on_empty() {
        let (mut c, out) = make(30);
        c.flush_all();
        assert!(out.borrow().is_empty());
    }

    #[test]
    fn discard_all_drops_without_dispatching() {
        let (mut c, out) = make(10_000);
        c.accept(attachment(|_| {}), 0);
        c.accept(attachment(|m| m.conversation_id = "group:1".into()), 1);
        c.discard_all();
        assert!(out.borrow().is_empty());
        assert_eq!(c.held_conversations(), 0);
    }

    #[test]
    fn reaction_passes_straight_through_and_does_not_end_a_hold() {
        let (mut c, out) = make(30);
        c.accept(attachment(|_| {}), 0);
        c.accept(
            msg(|m| {
                m.reaction = Some(CoalescerReaction {
                    target_message_id: Some("m1".into()),
                    emoji: "👍".into(),
                })
            }),
            1,
        );

        let out = out.borrow();
        assert_eq!(out.len(), 1);
        assert!(out[0].msg.reaction.is_some());
        assert_eq!(c.held_conversations(), 1);
    }

    #[test]
    fn can_carry_caption_false_flushes_and_passes_text_through() {
        let (mut c, out) = make_with(|m| !m.text.trim_start().starts_with('/'), 30);
        c.accept(attachment(|_| {}), 0);
        c.accept(text("/stop", |_| {}), 1);

        let out = out.borrow();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].msg.media.as_ref().unwrap().sha256, "abc123");
        assert_eq!(out[0].msg.text, "");
        assert_eq!(out[1].msg.text, "/stop");
        assert_eq!(out[1].interrupt, Some(false));
    }

    #[test]
    fn plain_text_with_nothing_held_is_dispatched_immediately() {
        let (mut c, out) = make(30);
        c.accept(text("just talking", |_| {}), 0);
        assert_eq!(out.borrow().len(), 1);
    }

    #[test]
    fn permissive_predicate_never_lets_a_message_absorb_an_attachment() {
        let (mut c, out) = make_with(|_| true, 30);
        c.accept(attachment(|m| m.message_id = Some("img-1".into())), 0);
        c.accept(
            msg(|m| {
                m.message_id = Some("voice-1".into());
                m.media = Some(media("voice", "voice-bytes"));
            }),
            1,
        );

        let out = out.borrow();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].msg.media.as_ref().unwrap().sha256, "abc123");
        assert_eq!(out[0].msg.text, "");
        assert_eq!(out[1].msg.media.as_ref().unwrap().kind, "voice");
        assert_eq!(out[1].msg.media.as_ref().unwrap().sha256, "voice-bytes");
        assert_eq!(out[1].msg.message_id.as_deref(), Some("voice-1"));
    }

    #[test]
    fn second_attachment_with_its_own_caption_keeps_its_own_media() {
        let (mut c, out) = make_with(|_| true, 30);
        c.accept(attachment(|m| m.message_id = Some("img-1".into())), 0);
        c.accept(
            attachment(|m| {
                m.message_id = Some("img-2".into());
                m.text = "see this".into();
                m.media = Some(media("image", "second-bytes"));
            }),
            1,
        );

        let out = out.borrow();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].msg.media.as_ref().unwrap().sha256, "abc123");
        assert_eq!(out[1].msg.text, "see this");
        assert_eq!(out[1].msg.media.as_ref().unwrap().sha256, "second-bytes");
    }

    #[test]
    fn merge_reports_the_absorbed_attachment_id_for_receipts() {
        let (mut c, out) = make(30);
        c.accept(attachment(|m| m.message_id = Some("img-1".into())), 0);
        c.accept(
            text("what is this?", |m| m.message_id = Some("txt-1".into())),
            1,
        );

        let out = out.borrow();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].msg.message_id.as_deref(), Some("txt-1"));
        assert_eq!(out[0].also, Some(vec!["img-1".to_string()]));
    }

    #[test]
    fn merge_carries_the_absorbed_rumor_id_for_delete_for_everyone() {
        let (mut c, out) = make(30);
        c.accept(
            attachment(|m| {
                m.message_id = Some("img-app".into());
                m.rumor_id = Some("img-rumor".into());
            }),
            0,
        );
        c.accept(
            text("what is this?", |m| {
                m.message_id = Some("txt-app".into());
                m.rumor_id = Some("txt-rumor".into());
            }),
            1,
        );

        let out = out.borrow();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].msg.rumor_id.as_deref(), Some("txt-rumor"));
        assert_eq!(out[0].msg.absorbed_rumor_ids, vec!["img-rumor".to_string()]);
        assert_eq!(out[0].also, Some(vec!["img-app".to_string()]));
    }

    #[test]
    fn window_is_measured_from_the_first_attachment() {
        let (mut c, out) = make(40);
        c.accept(attachment(|_| {}), 0);
        c.accept(attachment(|_| {}), 25); // same sender: extends, deadline stays 40
        c.release_due(39);
        assert!(out.borrow().is_empty());
        c.release_due(40);

        let out = out.borrow();
        assert_eq!(out.len(), 2);
        assert_eq!(c.held_conversations(), 0);
        // The burst head interrupts, its tail queues.
        assert!(interrupts(&out[0]));
        assert_eq!(out[1].interrupt, Some(false));
    }

    #[test]
    fn expired_burst_does_not_demote_a_later_message() {
        let (mut c, out) = make(20);
        c.accept(attachment(|_| {}), 0);
        c.release_due(60);
        assert_eq!(out.borrow().len(), 1);
        assert!(interrupts(&out.borrow()[0]));

        c.accept(text("later", |_| {}), 61);
        assert!(interrupts(&out.borrow()[1]));
    }

    #[test]
    fn different_sender_ends_the_hold_and_keeps_its_interrupt_rights() {
        let (mut c, out) = make(30);
        c.accept(attachment(|m| m.sender_id = OTHER_SENDER.into()), 0);
        c.accept(text("stop — do Z instead", |_| {}), 1);

        let out = out.borrow();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].msg.media.as_ref().unwrap().sha256, "abc123");
        assert_eq!(out[1].msg.text, "stop — do Z instead");
        assert!(interrupts(&out[1]));
    }

    #[test]
    fn same_sender_message_that_cannot_take_the_caption_queues_behind_the_burst() {
        let (mut c, out) = make(30);
        c.accept(attachment(|_| {}), 0);
        c.accept(
            msg(|m| {
                m.text = "lena, drop that and look at this".into();
                m.media = Some(media("voice", "v"));
            }),
            1,
        );

        let out = out.borrow();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].msg.media.as_ref().unwrap().sha256, "abc123");
        assert_eq!(out[1].msg.text, "lena, drop that and look at this");
        assert_eq!(out[1].interrupt, Some(false));
    }
}
