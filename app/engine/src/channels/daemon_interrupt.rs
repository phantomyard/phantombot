//! Active turns and pending-backlog epochs per conversation
//! (`src/channels/core/engine.ts` `activeTurns` + `ConversationBacklog`,
//! `#301`). A new message for a conversation that is already running a turn
//! interrupts it: the pending backlog behind the running turn is dropped and
//! its abort signal is fired with reason `interrupt`. With nothing running,
//! messages arriving together are queued and all answered.
//!
//! `/stop` uses the same registry: the shared slash handler flushes the backlog
//! with reason `stop` and aborts the active turn through its handle. Keys are the channel-neutral conversation ids
//! (`telegram:42`, `phantomchat:…`) so the queue, the interrupt path and the
//! slash-command handler all address the same slot.

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
};

use serde_json::json;

use crate::{log, turn::harness::AbortSignal};

use super::backlog::{ConversationBacklog, FlushReason};
use super::commands::ActiveTurnHandle;

struct ActiveEntry {
    token: u64,
    signal: AbortSignal,
    started_at: f64,
    /// See [`ActiveTurns::set_interruptible`].
    interruptible: bool,
    progress: Option<String>,
}

#[derive(Default)]
struct Inner {
    backlog: ConversationBacklog,
    active: HashMap<String, ActiveEntry>,
}

impl Inner {
    /// The turn a new message interrupts and `/stop` aborts.
    fn interruptible(&self, conversation: &str) -> Option<&ActiveEntry> {
        self.active
            .get(conversation)
            .filter(|entry| entry.interruptible)
    }
}

#[derive(Default)]
pub struct ActiveTurns {
    inner: Mutex<Inner>,
    next_token: AtomicU64,
}

impl ActiveTurns {
    pub fn new() -> Self {
        Self::default()
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Register an incoming message with the conversation's serial queue and
    /// return the backlog epoch it must present to [`claim`](Self::claim).
    ///
    /// When a turn is currently active for this conversation it is
    /// interrupted first: the pending backlog is flushed silently and the
    /// active turn's signal is aborted with reason `interrupt`, so the
    /// superseded turn stays silent and the queue waits for it to unwind
    /// before starting the next message.
    pub fn begin_message(&self, conversation: &str) -> u64 {
        let mut inner = self.inner();
        if let Some((started_at, signal)) = inner
            .interruptible(conversation)
            .map(|active| (active.started_at, active.signal.clone()))
        {
            let dropped = inner.backlog.flush(conversation, FlushReason::Interrupt);
            let elapsed_s = (crate::js::now_ms() - started_at) / 1000.0;
            log::info(
                "telegram: new message — interrupting active turn",
                &[
                    ("chatId", json!(conversation)),
                    ("elapsedS", json!(format!("{elapsed_s:.1}"))),
                    ("droppedQueued", json!(dropped)),
                ],
            );
            signal.abort_with_reason("interrupt");
        }
        inner.backlog.enqueue(conversation)
    }

    /// Queue a message that must not interrupt: one for a teammate, a phantom's
    /// message, replayed history, or the rest of an arrival whose first message
    /// already did.
    pub fn queue_message(&self, conversation: &str) -> u64 {
        self.inner().backlog.enqueue(conversation)
    }

    /// Called when a queued message starts. False means an interrupt or
    /// `/stop` superseded it while it waited, so it must not run.
    pub fn claim(&self, conversation: &str, epoch: u64) -> bool {
        self.inner().backlog.claim(conversation, epoch)
    }

    /// Register the running turn for a conversation and return its token and
    /// abort signal. The signal is the per-turn half of the effective signal
    /// (`AbortSignal::any([shutdown, turn])`).
    pub fn start_turn(&self, conversation: &str) -> (u64, AbortSignal) {
        let token = self.next_token.fetch_add(1, Ordering::Relaxed) + 1;
        let signal = AbortSignal::new();
        let mut inner = self.inner();
        inner.active.insert(
            conversation.to_string(),
            ActiveEntry {
                token,
                signal: signal.clone(),
                started_at: crate::js::now_ms(),
                interruptible: true,
                progress: None,
            },
        );
        (token, signal)
    }

    /// Off while a voice note or file is still being fetched, so a message
    /// typed meanwhile does not discard it, and once the reply is on its way
    /// out, so that message does not cut it in half. TypeScript registers the
    /// turn only for the part in between; the queue waits either way.
    pub fn set_interruptible(&self, conversation: &str, interruptible: bool) {
        if let Some(entry) = self.inner().active.get_mut(conversation) {
            entry.interruptible = interruptible;
        }
    }

    /// The answer is written and only its form is still being worked on. From now
    /// on a new message or `/stop` ends that work through the returned signal, no
    /// longer the turn, so the answer itself still goes out.
    pub fn start_finishing(&self, conversation: &str) -> AbortSignal {
        let finishing = AbortSignal::new();
        if let Some(entry) = self.inner().active.get_mut(conversation) {
            entry.signal = finishing.clone();
        }
        finishing
    }

    /// What the running turn is doing, for `/status`.
    pub fn note_progress(&self, conversation: &str, note: &str) {
        if let Some(entry) = self.inner().active.get_mut(conversation) {
            entry.progress = Some(crate::audio::utf16_prefix(note, 500));
        }
    }

    /// Deregister a finished turn. Only removes the entry when our token is
    /// still the active one, so a finishing superseded turn cannot erase its
    /// replacement.
    pub fn finish_turn(&self, conversation: &str, token: u64) {
        let mut inner = self.inner();
        if inner
            .active
            .get(conversation)
            .is_some_and(|entry| entry.token == token)
        {
            inner.active.remove(conversation);
        }
    }

    /// Drop a conversation's pending backlog; the running turn (if any) is
    /// not aborted: `/stop` does that through [`active_handle`](Self::active_handle).
    pub fn flush(&self, conversation: &str, reason: FlushReason) -> u64 {
        self.inner().backlog.flush(conversation, reason)
    }

    /// Forget a conversation with no pending work left.
    pub fn release(&self, conversation: &str) {
        self.inner().backlog.release(conversation);
    }

    #[cfg(test)]
    pub fn active_signal(&self, conversation: &str) -> Option<AbortSignal> {
        self.inner()
            .interruptible(conversation)
            .map(|entry| entry.signal.clone())
    }

    /// The running turn as the shared dispatcher's `/stop` handle, carrying
    /// the start time the interrupt log reports.
    pub fn active_handle(&self, conversation: &str) -> Option<ActiveTurnHandle> {
        let inner = self.inner();
        let entry = inner.interruptible(conversation)?;
        let mut handle = ActiveTurnHandle::new(entry.signal.clone(), entry.started_at);
        handle.last_progress_note = entry.progress.clone();
        Some(handle)
    }

    #[cfg(test)]
    pub fn pending(&self, conversation: &str) -> u64 {
        self.inner().backlog.pending(conversation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_message_enqueues_without_interrupting() {
        let turns = ActiveTurns::new();
        let epoch = turns.begin_message("telegram:1");
        assert!(turns.claim("telegram:1", epoch));
        assert_eq!(turns.pending("telegram:1"), 0);
        assert!(turns.active_signal("telegram:1").is_none());
    }

    #[test]
    fn new_message_aborts_active_turn_and_drops_queued_backlog() {
        let turns = ActiveTurns::new();
        // Two messages arrive together: both are queued, one starts running.
        let first = turns.begin_message("telegram:1");
        let queued_epoch = turns.begin_message("telegram:1");
        assert!(turns.claim("telegram:1", first));
        let (token, running) = turns.start_turn("telegram:1");
        let (_, other) = turns.start_turn("telegram:9");
        assert_eq!(turns.pending("telegram:1"), 1);

        let arriving = turns.begin_message("telegram:1");
        assert_eq!(running.abort_reason().as_deref(), Some("interrupt"));
        assert!(!other.is_aborted());
        assert_eq!(turns.pending("telegram:1"), 1);
        assert!(!turns.claim("telegram:1", queued_epoch));
        assert!(turns.claim("telegram:1", arriving));

        turns.finish_turn("telegram:1", token);
        assert!(turns.active_signal("telegram:1").is_none());
    }

    #[test]
    fn a_new_message_ends_the_finishing_work_and_not_the_turn() {
        let turns = ActiveTurns::new();
        let (_, turn) = turns.start_turn("telegram:1");
        let finishing = turns.start_finishing("telegram:1");
        turns.begin_message("telegram:1");
        assert_eq!(finishing.abort_reason().as_deref(), Some("interrupt"));
        assert!(!turn.is_aborted());
    }

    #[test]
    fn stop_flushes_backlog_and_aborts_active_turn() {
        let turns = ActiveTurns::new();
        let first = turns.begin_message("phantomchat:abc");
        let pending_epoch = turns.begin_message("phantomchat:abc");
        assert!(turns.claim("phantomchat:abc", first));
        assert_eq!(turns.pending("phantomchat:abc"), 1);
        let (token, running) = turns.start_turn("phantomchat:abc");

        assert_eq!(turns.flush("phantomchat:abc", FlushReason::Stop), 1);
        let handle = turns.active_handle("phantomchat:abc").unwrap();
        handle.signal.abort_with_reason("stop");
        assert_eq!(running.abort_reason().as_deref(), Some("stop"));
        assert!(!turns.claim("phantomchat:abc", pending_epoch));
        turns.finish_turn("phantomchat:abc", token);
        assert_eq!(turns.pending("phantomchat:abc"), 0);
    }

    #[test]
    fn a_turn_is_interrupted_only_while_the_model_runs() {
        let turns = ActiveTurns::new();
        let (_, signal) = turns.start_turn("telegram:1");
        turns.set_interruptible("telegram:1", false);
        turns.begin_message("telegram:1");
        assert_eq!(turns.flush("telegram:1", FlushReason::Stop), 1);
        assert!(turns.active_handle("telegram:1").is_none());
        assert!(!signal.is_aborted());

        turns.set_interruptible("telegram:1", true);
        turns.note_progress("telegram:1", "bash: ls");
        let handle = turns.active_handle("telegram:1").unwrap();
        assert_eq!(handle.last_progress_note.as_deref(), Some("bash: ls"));
        turns.begin_message("telegram:1");
        assert_eq!(signal.abort_reason().as_deref(), Some("interrupt"));
    }

    #[test]
    fn finishing_a_superseded_turn_keeps_its_replacement() {
        let turns = ActiveTurns::new();
        let (old, old_signal) = turns.start_turn("telegram:2");
        let (new, new_signal) = turns.start_turn("telegram:2");
        turns.finish_turn("telegram:2", old);
        assert!(!old_signal.is_aborted());
        assert!(turns.active_signal("telegram:2").is_some());
        turns.begin_message("telegram:2");
        assert_eq!(new_signal.abort_reason().as_deref(), Some("interrupt"));
        turns.finish_turn("telegram:2", new);
        assert!(turns.active_signal("telegram:2").is_none());
    }
}
