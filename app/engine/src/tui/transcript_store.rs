//! The visible conversation, owned by the SESSION rather than any screen
//! (`src/tui/transcriptStore.ts` plus the chat data model of
//! `src/tui/chatSession.ts`), R8.
//!
//! `ChatScreen` used to keep the transcript in screen-local React state. But
//! `App` renders screens as an exclusive switch, so every navigation away from
//! chat (`^l`, `^s`, doctor, ...) unmounted the screen and destroyed the state;
//! coming back re-seeded from `session.history`, a snapshot built once at
//! session open and never appended to, so the current conversation vanished
//! from the screen (never from the store) on every round trip.
//!
//! The session already outlives the screen switch, so it holds the transcript
//! as a subscribable store. In the Rust TUI the same split holds: the session
//! owns a [`TranscriptStore`], the chat screen reads [`TranscriptStore::snapshot`]
//! and subscribes for redraws, and the REPL reads the transcript without any
//! screen at all.
//!
//! The subscribe/snapshot contract is the framework-free half of the TS
//! store, kept:
//!   - `subscribe` returns its own handle and never fails; in Rust the listener
//!     id is the handle and [`TranscriptStore::unsubscribe`] is the returned
//!     `unsubscribe()` function;
//!   - `snapshot` returns the same messages until the next mutation, so a
//!     caller can compare by identity and never re-renders in a loop. In Rust
//!     the slice address is stable between mutations and every [`ChatMessage`]
//!     is shared by handle, so a caller holding a message keeps addressing the
//!     same one.
//!
//! Patching is by IDENTITY, the same way the screen always patched: a caller
//! holds the message it appended and calls `patch(slot, f)`; the store finds
//! that exact message in the transcript, replaces it with `f(slot)`, hands the
//! new message back so the caller's `slot` variable can follow the streaming
//! turn, and notifies once.

use std::rc::Rc;

/// Conversation key for the terminal: one per persona, stable across restarts,
/// namespaced so it can never collide with `cli:ask` (stateless) or a channel
/// key (`tuiConversationKey`).
pub fn tui_conversation_key(persona: &str) -> String {
    format!("cli:tui:{persona}")
}

/// Who spoke a message (`ChatMessage.role`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatRole {
    User,
    Assistant,
}

impl ChatRole {
    /// The value the TS type carries.
    pub fn as_str(self) -> &'static str {
        match self {
            ChatRole::User => "user",
            ChatRole::Assistant => "assistant",
        }
    }

    /// `undefined`/anything else is not a message the chat screen can render.
    pub fn parse(value: &str) -> Option<ChatRole> {
        match value {
            "user" => Some(ChatRole::User),
            "assistant" => Some(ChatRole::Assistant),
            _ => None,
        }
    }
}

/// A tool call the assistant made while producing a reply (`ChatToolCall`).
#[derive(Debug, Clone, PartialEq)]
pub struct ChatToolCall {
    pub title: String,
    pub started_at: f64,
    /// Filled in when the call ends (next step, reply text, or end of turn).
    pub duration_ms: Option<f64>,
}

/// One entry of an assistant message's ordered timeline (`ChatMessagePart`).
///
/// Narration text runs and tool calls, in the order they actually happened.
/// The flat `tools` + `text` model loses that order at the data-model level, so
/// the streaming path records `parts` instead and the transcript walks them in
/// order.
#[derive(Debug, Clone, PartialEq)]
pub enum ChatMessagePart {
    Text {
        text: String,
    },
    Tool {
        title: String,
        started_at: f64,
        duration_ms: Option<f64>,
    },
}

/// One message of the conversation (`ChatMessage`).
///
/// The TS type has optional `tools`, `parts`, `error` and `notice`; the Rust
/// side keeps the list fields as plain vectors (absent and empty read the same
/// to every renderer) and `error` as an option. A history message replayed
/// from the memory store carries only `role`, `text` and `at`, and renders via
/// the legacy tools-then-text path.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub text: String,
    pub at: f64,
    /// Assistant only: the tool calls made while producing this reply.
    pub tools: Vec<ChatToolCall>,
    /// Assistant only: the ordered narration/tool timeline.
    pub parts: Vec<ChatMessagePart>,
    /// Assistant only: set when the turn failed, so the UI can say so.
    pub error: Option<String>,
    /// A system line, not a reply (#768: a hold notice relayed into this
    /// session). Shown without a speaker header and never written to memory.
    pub notice: bool,
}

impl ChatMessage {
    /// A plain message: `{ role, text, at }` with no timeline yet.
    pub fn new(role: ChatRole, text: impl Into<String>, at: f64) -> Self {
        ChatMessage {
            role,
            text: text.into(),
            at,
            tools: Vec::new(),
            parts: Vec::new(),
            error: None,
            notice: false,
        }
    }
}

type Listener = Box<dyn Fn()>;

/// The subscribable transcript store (`TranscriptStore`).
pub struct TranscriptStore {
    /// Never mutated in place: every mutation builds a new vector and notifies,
    /// so `snapshot` can hand out the messages without copying and stay stable
    /// between notifications.
    messages: Vec<Rc<ChatMessage>>,
    next_listener_id: u64,
    listeners: Vec<(u64, Listener)>,
}

impl Default for TranscriptStore {
    fn default() -> Self {
        TranscriptStore::new(Vec::new())
    }
}

impl TranscriptStore {
    pub fn new(messages: Vec<Rc<ChatMessage>>) -> Self {
        TranscriptStore {
            messages,
            next_listener_id: 1,
            listeners: Vec::new(),
        }
    }

    /// The React-facing read: stable identity until the next mutation.
    pub fn snapshot(&self) -> &[Rc<ChatMessage>] {
        &self.messages
    }

    /// The React-facing subscription. Returns its own handle; passing the
    /// handle to [`TranscriptStore::unsubscribe`] is the returned unsubscribe.
    ///
    /// A listener runs after the new state is in place and must not call back
    /// into the store (the TS/React listener only schedules a redraw).
    pub fn subscribe(&mut self, listener: impl Fn() + 'static) -> u64 {
        let id = self.next_listener_id;
        self.next_listener_id += 1;
        self.listeners.push((id, Box::new(listener)));
        id
    }

    /// Remove the listener `id` was created for. `false` when it was already
    /// gone (the TS unsubscribe is idempotent too).
    pub fn unsubscribe(&mut self, id: u64) -> bool {
        let before = self.listeners.len();
        self.listeners.retain(|(listener_id, _)| *listener_id != id);
        self.listeners.len() != before
    }

    /// Append one or more messages (a user bubble and its reply slot, say).
    /// Handles are stored as given and later addressed by that same handle. An
    /// empty append is a no-op and notifies nobody.
    pub fn append(&mut self, messages: Vec<Rc<ChatMessage>>) {
        if messages.is_empty() {
            return;
        }
        let mut next: Vec<Rc<ChatMessage>> =
            Vec::with_capacity(self.messages.len() + messages.len());
        next.extend(self.messages.iter().cloned());
        next.extend(messages);
        self.messages = next;
        self.notify();
    }

    /// Patch one message by identity and return its replacement, so a caller
    /// can keep patching the streaming turn: `slot = store.patch(slot, f)`.
    ///
    /// A slot that is no longer in the transcript (a stale turn racing a
    /// session switch) is a no-op: the old screen would have patched a message
    /// nobody renders, and silently keeping that behaviour is safer than
    /// throwing into a streaming loop.
    pub fn patch(
        &mut self,
        slot: &Rc<ChatMessage>,
        update: impl FnOnce(&ChatMessage) -> ChatMessage,
    ) -> Rc<ChatMessage> {
        let Some(index) = self.messages.iter().position(|m| Rc::ptr_eq(m, slot)) else {
            return Rc::clone(slot);
        };
        let next = Rc::new(update(slot));
        let mut out: Vec<Rc<ChatMessage>> = self.messages.clone();
        out[index] = Rc::clone(&next);
        self.messages = out;
        self.notify();
        next
    }

    /// Replace the whole transcript (not currently used by the screen).
    pub fn reset(&mut self, messages: Vec<Rc<ChatMessage>>) {
        self.messages = messages;
        self.notify();
    }

    /// The number of messages currently in the transcript.
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    fn notify(&mut self) {
        // The TS store iterates a copy of the listener set so a listener that
        // unsubscribes during the pass cannot cut the pass short. In Rust a
        // listener cannot touch the store while it runs (the store is borrowed),
        // so iterating in place has the same effect.
        for (_, listener) in &self.listeners {
            listener();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn msg(role: ChatRole, text: &str, at: f64) -> Rc<ChatMessage> {
        Rc::new(ChatMessage::new(role, text, at))
    }

    /// A listener that records one entry per notification.
    fn counter() -> (Rc<RefCell<Vec<u32>>>, impl Fn() + 'static) {
        let log = Rc::new(RefCell::new(Vec::new()));
        let held = Rc::clone(&log);
        (log, move || held.borrow_mut().push(1))
    }

    #[test]
    fn the_tui_conversation_key_is_namespaced_per_persona() {
        assert_eq!(tui_conversation_key("lena"), "cli:tui:lena");
        assert_eq!(tui_conversation_key(""), "cli:tui:");
    }

    #[test]
    fn role_round_trips_and_rejects_anything_else() {
        for role in [ChatRole::User, ChatRole::Assistant] {
            assert_eq!(ChatRole::parse(role.as_str()), Some(role));
        }
        assert_eq!(ChatRole::parse("system"), None);
        assert_eq!(ChatRole::parse("User"), None);
    }

    #[test]
    fn snapshot_is_the_same_messages_until_the_next_mutation() {
        let first = msg(ChatRole::User, "hello", 1.0);
        let mut store = TranscriptStore::new(vec![first.clone()]);
        let before = store.snapshot().as_ptr();
        assert_eq!(store.snapshot().as_ptr(), before);
        assert!(Rc::ptr_eq(&store.snapshot()[0], &first));
        store.append(vec![msg(ChatRole::Assistant, "hi", 2.0)]);
        assert_ne!(store.snapshot().as_ptr(), before);
        assert_eq!(store.len(), 2);
        // Appending never rewraps an earlier message: a held handle stays
        // addressable.
        assert!(Rc::ptr_eq(&store.snapshot()[0], &first));
    }

    #[test]
    fn an_empty_append_is_a_no_op_and_notifies_nobody() {
        let (log, listener) = counter();
        let mut store = TranscriptStore::default();
        store.subscribe(listener);
        let before = store.snapshot().as_ptr();
        store.append(Vec::new());
        assert_eq!(store.snapshot().as_ptr(), before);
        assert!(log.borrow().is_empty());
        assert!(store.is_empty());
    }

    #[test]
    fn append_notifies_once_per_call_not_once_per_message() {
        let (log, listener) = counter();
        let mut store = TranscriptStore::new(Vec::new());
        store.subscribe(listener);
        store.append(vec![
            msg(ChatRole::User, "one", 1.0),
            msg(ChatRole::Assistant, "", 1.1),
        ]);
        assert_eq!(*log.borrow(), vec![1]);
        assert_eq!(store.len(), 2);
    }

    #[test]
    fn listeners_run_in_subscription_order_and_stop_after_unsubscribe() {
        let order = Rc::new(RefCell::new(Vec::new()));
        let mut store = TranscriptStore::new(Vec::new());
        let a = {
            let order = Rc::clone(&order);
            store.subscribe(move || order.borrow_mut().push("a"))
        };
        let b = {
            let order = Rc::clone(&order);
            store.subscribe(move || order.borrow_mut().push("b"))
        };
        store.append(vec![msg(ChatRole::User, "x", 0.0)]);
        assert_eq!(*order.borrow(), vec!["a", "b"]);
        assert!(store.unsubscribe(a));
        assert!(!store.unsubscribe(a));
        assert!(!store.unsubscribe(9999));
        store.append(vec![msg(ChatRole::User, "y", 0.0)]);
        assert_eq!(*order.borrow(), vec!["a", "b", "b"]);
        assert!(store.unsubscribe(b));
        store.append(vec![msg(ChatRole::User, "z", 0.0)]);
        assert_eq!(*order.borrow(), vec!["a", "b", "b"]);
    }

    #[test]
    fn patch_replaces_the_message_at_its_index_and_returns_the_replacement() {
        let first = msg(ChatRole::User, "question", 1.0);
        let slot = msg(ChatRole::Assistant, "", 1.5);
        let mut store = TranscriptStore::new(vec![first.clone(), slot.clone()]);
        let (log, listener) = counter();
        store.subscribe(listener);
        let next = store.patch(&slot, |m| ChatMessage {
            text: "the answer".to_string(),
            parts: vec![ChatMessagePart::Text {
                text: "the answer".to_string(),
            }],
            ..m.clone()
        });
        assert_eq!(next.text, "the answer");
        assert_eq!(store.len(), 2);
        assert!(Rc::ptr_eq(&store.snapshot()[0], &first));
        assert!(Rc::ptr_eq(&store.snapshot()[1], &next));
        assert!(!Rc::ptr_eq(&store.snapshot()[1], &slot));
        assert_eq!(*log.borrow(), vec![1]);

        // The returned handle is now the one the store holds, so following up
        // with it patches the same slot again.
        let again = store.patch(&next, |m| ChatMessage {
            error: Some("turn failed".to_string()),
            ..m.clone()
        });
        assert_eq!(again.error.as_deref(), Some("turn failed"));
        assert!(Rc::ptr_eq(&store.snapshot()[1], &again));
        assert_eq!(*log.borrow(), vec![1, 1]);
    }

    #[test]
    fn patching_a_slot_that_is_not_in_the_transcript_is_a_no_op() {
        let live = msg(ChatRole::Assistant, "live", 1.0);
        // Same content, different handle: identity is the handle.
        let stranger = msg(ChatRole::Assistant, "live", 1.0);
        let mut store = TranscriptStore::new(vec![live.clone()]);
        let (log, listener) = counter();
        store.subscribe(listener);
        let returned = store.patch(&stranger, |_| panic!("must not be called"));
        assert!(Rc::ptr_eq(&returned, &stranger));
        assert!(Rc::ptr_eq(&store.snapshot()[0], &live));
        assert!(log.borrow().is_empty());
    }

    #[test]
    fn a_stale_slot_from_before_a_reset_is_a_no_op() {
        let old = msg(ChatRole::Assistant, "old session", 1.0);
        let mut store = TranscriptStore::new(vec![old.clone()]);
        let (log, listener) = counter();
        store.subscribe(listener);
        store.reset(vec![msg(ChatRole::User, "new session", 5.0)]);
        assert_eq!(*log.borrow(), vec![1]);
        let returned = store.patch(&old, |_| panic!("must not be called"));
        assert!(Rc::ptr_eq(&returned, &old));
        assert_eq!(*log.borrow(), vec![1]);
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn reset_replaces_the_whole_transcript_and_always_notifies() {
        let (log, listener) = counter();
        let mut store = TranscriptStore::new(vec![msg(ChatRole::User, "a", 0.0)]);
        store.subscribe(listener);
        store.reset(Vec::new());
        assert!(store.is_empty());
        store.reset(Vec::new());
        assert_eq!(*log.borrow(), vec![1, 1]);
    }

    #[test]
    fn a_message_carries_the_optional_timeline_and_error_fields() {
        let message = ChatMessage {
            role: ChatRole::Assistant,
            text: "done".to_string(),
            at: 10.0,
            tools: vec![ChatToolCall {
                title: "Checking deploy logs".to_string(),
                started_at: 10.1,
                duration_ms: Some(250.0),
            }],
            parts: vec![
                ChatMessagePart::Text {
                    text: "Looking...".to_string(),
                },
                ChatMessagePart::Tool {
                    title: "Checking deploy logs".to_string(),
                    started_at: 10.1,
                    duration_ms: None,
                },
            ],
            error: Some("exit 1".to_string()),
            notice: false,
        };
        let store = TranscriptStore::new(vec![Rc::new(message.clone())]);
        assert_eq!(store.snapshot()[0].as_ref(), &message);
        let plain = ChatMessage::new(ChatRole::User, "hi", 0.0);
        assert!(plain.tools.is_empty() && plain.parts.is_empty());
        assert_eq!(plain.error, None);
        assert!(!plain.notice);
    }
}
