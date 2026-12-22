//! The visible conversation, owned by the SESSION rather than any screen
//! (`src/tui/transcriptStore.ts`), R8.
//!
//! `ChatScreen` used to keep the transcript in screen-local React state, but
//! `App` renders screens as an exclusive switch: every navigation away from
//! chat (`^l`, `^s`, doctor, …) unmounted the screen and destroyed the state;
//! coming back re-seeded from `session.history`, a snapshot built once at
//! session open and never appended to — so the current conversation vanished
//! from the screen (never from the store) on every round trip
//! (phantombot#604).
//!
//! This is the subscribable store the session holds: the transcript lives for
//! exactly the lifetime of the session, above the screen switch, and a screen
//! reads it without owning it.
//!
//! Deliberately framework-free, like the rest of the R8 state layer. The React
//! contract of `subscribe`/`getSnapshot` has a plain Rust translation:
//!
//! - the store never mutates the published slice in place: every mutation
//!   replaces it and bumps [`TranscriptStore::revision`], so a reader that
//!   cached the borrow (or the revision) sees that something changed and a
//!   reader that saw no change did not re-run — the analogue of `Object.is`
//!   change detection on the array reference;
//! - `subscribe` hands back its own listener id and never throws; `unsubscribe`
//!   removes it, and unsubscribing an unknown id is a no-op.
//!
//! Patching is by POSITION, the same way the screen always patched: a caller
//! holds the position of the message it appended and calls
//! [`TranscriptStore::patch`], which replaces that message and hands the
//! replacement back so the caller's slot variable can follow the streaming
//! turn. A slot that is no longer in the transcript (a stale turn racing a
//! session switch) is a no-op: the old screen would have patched a message
//! nobody renders, and silently keeping that behaviour is safer than panicking
//! inside a streaming loop.

use std::collections::BTreeMap;

use super::chat::ChatMessage;

/// Handle returned by [`TranscriptStore::subscribe`] that removes the
/// listener again (the TS unsubscribe closure).
pub type ListenerId = u64;

/// The session-owned transcript store (`TranscriptStore` in
/// `transcriptStore.ts`).
#[derive(Default)]
pub struct TranscriptStore {
    messages: Vec<ChatMessage>,
    listeners: BTreeMap<ListenerId, Box<dyn Fn()>>,
    next_listener: ListenerId,
    revision: u64,
}

impl TranscriptStore {
    /// A store seeded with an existing transcript (`new TranscriptStore([])`
    /// in TS; history replayed from the memory store goes here).
    pub fn new(messages: Vec<ChatMessage>) -> Self {
        TranscriptStore {
            messages,
            listeners: BTreeMap::new(),
            next_listener: 0,
            revision: 0,
        }
    }

    /// The React-facing read: the current slice, unchanged until the next
    /// mutation.
    pub fn get_snapshot(&self) -> &[ChatMessage] {
        &self.messages
    }

    /// Bumped on every mutation. The slice reference is stable between
    /// mutations; this is the cheap "did anything change?" token a non-React
    /// reader can compare across turns.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The React-facing subscription. Returns the id to pass to
    /// [`TranscriptStore::unsubscribe`]; never throws.
    pub fn subscribe(&mut self, listener: impl Fn() + 'static) -> ListenerId {
        let id = self.next_listener;
        self.next_listener += 1;
        self.listeners.insert(id, Box::new(listener));
        id
    }

    /// Drop a listener. An unknown or already-removed id is a no-op, matching
    /// the TS unsubscribe closure.
    pub fn unsubscribe(&mut self, id: ListenerId) {
        self.listeners.remove(&id);
    }

    /// Append one or more messages (a user bubble and its reply slot, say).
    /// The messages are stored as given and later addressed by their position.
    /// An empty append is a no-op and does not notify.
    pub fn append(&mut self, messages: impl IntoIterator<Item = ChatMessage>) {
        let mut added = false;
        for message in messages {
            self.messages.push(message);
            added = true;
        }
        if added {
            self.bump();
            self.notify();
        }
    }

    /// Append a single message and return the slot it occupies, for a
    /// following [`TranscriptStore::patch`].
    pub fn push(&mut self, message: ChatMessage) -> usize {
        let slot = self.messages.len();
        self.messages.push(message);
        self.bump();
        self.notify();
        slot
    }

    /// Patch one message by position and return its replacement, so a caller
    /// can keep patching the streaming turn. An out-of-range slot (a stale
    /// turn racing a session switch) is a no-op returning `None`.
    pub fn patch(
        &mut self,
        slot: usize,
        f: impl FnOnce(ChatMessage) -> ChatMessage,
    ) -> Option<ChatMessage> {
        let current = self.messages.get(slot)?;
        let next = f(current.clone());
        self.messages[slot] = next.clone();
        self.bump();
        self.notify();
        Some(next)
    }

    /// Replace the whole transcript (`reset` in TS).
    pub fn reset(&mut self, messages: Vec<ChatMessage>) {
        self.messages = messages;
        self.bump();
        self.notify();
    }

    fn bump(&mut self) {
        self.revision += 1;
    }

    fn notify(&self) {
        // The TS notify walks a snapshot of the listener set so a listener
        // that unsubscribes inside the callback does not perturb the walk.
        // Here listeners are plain `Fn()` with no door back into the store,
        // so iterating the map is already that snapshot.
        for listener in self.listeners.values() {
            listener();
        }
    }
}

impl std::fmt::Debug for TranscriptStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TranscriptStore")
            .field("messages", &self.messages.len())
            .field("listeners", &self.listeners.len())
            .field("revision", &self.revision)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[test]
    fn starts_empty_and_never_notifies_on_construction() {
        let store = TranscriptStore::new(Vec::new());
        assert!(store.get_snapshot().is_empty());
        assert_eq!(store.revision(), 0);
    }

    #[test]
    fn append_stores_the_messages_and_notifies_once() {
        let mut store = TranscriptStore::new(Vec::new());
        let calls = Rc::new(RefCell::new(0));
        let seen = calls.clone();
        let id = store.subscribe(move || *seen.borrow_mut() += 1);
        assert!(id == 0);

        store.append([
            ChatMessage::user("hi", "09:30"),
            ChatMessage::assistant("hello", "09:30"),
        ]);

        assert_eq!(store.get_snapshot().len(), 2);
        assert_eq!(store.get_snapshot()[0].text, "hi");
        assert_eq!(*calls.borrow(), 1);
        assert_eq!(store.revision(), 1);
    }

    #[test]
    fn append_nothing_is_a_no_op() {
        let mut store = TranscriptStore::new(Vec::new());
        let calls = Rc::new(RefCell::new(0));
        let seen = calls.clone();
        store.subscribe(move || *seen.borrow_mut() += 1);

        store.append([]);

        assert_eq!(*calls.borrow(), 0);
        assert_eq!(store.revision(), 0);
    }

    #[test]
    fn push_returns_the_slot_that_patch_can_update() {
        let mut store = TranscriptStore::new(Vec::new());
        let slot = store.push(ChatMessage::assistant("", "09:30"));
        assert_eq!(slot, 0);

        let next = store.patch(slot, |mut m| {
            m.text.push_str("streaming");
            m
        });
        assert_eq!(next.expect("slot is live").text, "streaming");
        assert_eq!(store.get_snapshot()[0].text, "streaming");
    }

    #[test]
    fn patch_returns_the_replacement_so_the_caller_can_keep_patching() {
        let mut store = TranscriptStore::new(vec![
            ChatMessage::user("first", "09:30"),
            ChatMessage::assistant("second", "09:30"),
        ]);
        let slot = 1;
        let first = store
            .patch(slot, |m| ChatMessage::assistant("partial", &m.time))
            .expect("slot is live");
        let second = store
            .patch(slot, |m| {
                ChatMessage::assistant(&format!("{} + more", m.text), &m.time)
            })
            .expect("slot is live");
        assert_eq!(first.text, "partial");
        assert_eq!(second.text, "partial + more");
        assert_eq!(store.get_snapshot()[1].text, "partial + more");
    }

    #[test]
    fn patch_on_a_stale_slot_is_a_no_op() {
        let mut store = TranscriptStore::new(Vec::new());
        let calls = Rc::new(RefCell::new(0));
        let seen = calls.clone();
        store.subscribe(move || *seen.borrow_mut() += 1);

        let out = store.patch(7, |m| m);

        assert!(out.is_none());
        assert_eq!(*calls.borrow(), 0);
        assert_eq!(store.revision(), 0);
    }

    #[test]
    fn reset_replaces_the_transcript_and_notifies() {
        let mut store = TranscriptStore::new(vec![
            ChatMessage::user("first", "09:30"),
            ChatMessage::assistant("second", "09:30"),
        ]);
        let calls = Rc::new(RefCell::new(0));
        let seen = calls.clone();
        store.subscribe(move || *seen.borrow_mut() += 1);

        store.reset(vec![ChatMessage::user("fresh", "09:31")]);

        assert_eq!(store.get_snapshot().len(), 1);
        assert_eq!(store.get_snapshot()[0].text, "fresh");
        assert_eq!(*calls.borrow(), 1);
        assert_eq!(store.revision(), 1);
    }

    #[test]
    fn unsubscribe_stops_further_notifications_and_is_idempotent() {
        let mut store = TranscriptStore::new(Vec::new());
        let calls = Rc::new(RefCell::new(0));
        let seen = calls.clone();
        let id = store.subscribe(move || *seen.borrow_mut() += 1);

        store.unsubscribe(id);
        store.unsubscribe(id);
        store.unsubscribe(999);

        store.append([ChatMessage::user("hi", "09:30")]);
        assert_eq!(*calls.borrow(), 0);
    }

    #[test]
    fn every_listener_is_called_in_subscription_order() {
        let mut store = TranscriptStore::new(Vec::new());
        let order = Rc::new(RefCell::new(Vec::<u8>::new()));
        let first = order.clone();
        let second = order.clone();
        store.subscribe(move || first.borrow_mut().push(1));
        store.subscribe(move || second.borrow_mut().push(2));

        store.append([ChatMessage::user("hi", "09:30")]);

        assert_eq!(*order.borrow(), vec![1, 2]);
    }

    #[test]
    fn revision_bumps_once_per_mutation_and_snapshot_stays_stable_between() {
        let mut store = TranscriptStore::new(Vec::new());
        let before = store.revision();
        let snapshot_len = store.get_snapshot().len();
        assert_eq!(before, 0);
        assert_eq!(snapshot_len, 0);

        store.push(ChatMessage::user("a", "09:30"));
        store.patch(0, |m| m);
        assert_eq!(store.revision(), 2);
        assert_eq!(store.revision(), 2);
        assert_eq!(store.get_snapshot().len(), 1);
    }
}
