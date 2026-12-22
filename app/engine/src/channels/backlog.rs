//! Per-conversation backlog epochs — the shared mechanism behind unified
//! interrupt and `/stop` semantics on every channel (`src/channels/core/backlog.ts`).
//!
//! Every channel serializes a conversation's work onto a promise chain
//! (`next = prev.then(() => run(msg))`). A `.then()` callback is committed the
//! instant it is attached, so an interrupt can only abort the turn running
//! RIGHT NOW — anything queued behind it would still fire. The mechanism
//! therefore makes superseded tasks no-ops instead of un-attaching them: each
//! conversation carries a monotonically increasing EPOCH, a task captures the
//! epoch when enqueued and re-checks it when it starts. An interrupt (or
//! `/stop`) bumps the epoch, so every task queued before that moment finds its
//! epoch stale and returns without doing anything; tasks enqueued after carry
//! the new epoch and run normally.
//!
//! COUNTING WHAT WAS DROPPED: `/stop` reports how many queued messages it threw
//! away, so `enqueue` increments a pending counter and `claim` decrements it —
//! the counter is the backlog depth (the running task already claimed itself
//! out). A flush zeroes the counter and bumps the epoch together, so all
//! pending tasks share one epoch; a stale `claim` is rejected without touching
//! the counter, so superseded tasks unwinding late cannot corrupt the depth of
//! the backlog that replaced them.
//!
//! Keys are channel-neutral conversation ids — whatever that channel already
//! uses for its active-turns map — so `/stop`'s flush and the interrupt path
//! always address the same queue.

use std::collections::HashMap;

use serde_json::json;

use crate::log;

/// Why a flush happened — logged, and used by callers for their own logging.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlushReason {
    Interrupt,
    Stop,
}

impl FlushReason {
    pub fn as_str(self) -> &'static str {
        match self {
            FlushReason::Interrupt => "interrupt",
            FlushReason::Stop => "stop",
        }
    }
}

#[derive(Default)]
struct BacklogSlot {
    /// Current generation. Tasks holding an older value must not run.
    epoch: u64,
    /// Tasks enqueued under `epoch` that have not started running yet.
    pending: u64,
}

#[derive(Default)]
pub struct ConversationBacklog {
    slots: HashMap<String, BacklogSlot>,
}

impl ConversationBacklog {
    pub fn new() -> Self {
        Self::default()
    }

    fn slot(&mut self, key: &str) -> &mut BacklogSlot {
        self.slots.entry(key.to_string()).or_default()
    }

    /// Register a task about to be chained onto `key`'s serial queue and return
    /// the epoch it must present to [`claim`](Self::claim). Call this
    /// SYNCHRONOUSLY at the enqueue site, before attaching the `.then()`.
    pub fn enqueue(&mut self, key: &str) -> u64 {
        let s = self.slot(key);
        s.pending += 1;
        s.epoch
    }

    /// Call at the very top of a queued task's body. Returns false if the task
    /// has been superseded by a flush since it was enqueued — the caller must
    /// then return immediately without doing any work.
    pub fn claim(&mut self, key: &str, epoch: u64) -> bool {
        let s = self.slot(key);
        // Stale: a flush already counted this task as dropped and zeroed the
        // counter. Decrementing here would eat one slot from the NEW backlog.
        if epoch != s.epoch {
            return false;
        }
        if s.pending > 0 {
            s.pending -= 1;
        }
        true
    }

    /// How many tasks are queued for `key` but have not started running.
    pub fn pending(&self, key: &str) -> u64 {
        self.slots.get(key).map(|s| s.pending).unwrap_or(0)
    }

    /// Discard `key`'s entire pending backlog and return how many tasks were
    /// dropped. The currently-RUNNING task is not counted (it already claimed
    /// itself out of the backlog) and is not affected — callers abort it
    /// separately via its abort handle.
    pub fn flush(&mut self, key: &str, reason: FlushReason) -> u64 {
        let s = self.slot(key);
        let dropped = s.pending;
        s.epoch += 1;
        s.pending = 0;
        if dropped > 0 {
            // Info level, never user-visible: an interrupt is silent by design,
            // and `/stop` reports the count itself in its reply.
            log::info(
                "backlog: dropped superseded queued messages",
                &[
                    ("conversation", json!(key)),
                    ("reason", json!(reason.as_str())),
                    ("dropped", json!(dropped)),
                ],
            );
        }
        dropped
    }

    /// Forget a conversation with no work left, so long-lived servers don't
    /// accumulate a slot per peer forever. No-op while anything is still
    /// pending — dropping the slot then would reset the epoch to 0 and let
    /// stale tasks spuriously re-validate.
    pub fn release(&mut self, key: &str) {
        if let Some(s) = self.slots.get(key) {
            if s.pending == 0 {
                self.slots.remove(key);
            }
        }
    }
}

/// The note `/stop` writes into the conversation so the agent's NEXT turn knows
/// what happened to the last one.
///
/// `/stop` is break-glass: the user is not asking a question, they are pulling
/// the plug. Without this note the agent's next turn sees a truncated history
/// (a user message with no assistant reply, plus whatever partial work the
/// harness narrated) and its most natural reading is "I was interrupted
/// mid-task, I should pick that back up" — precisely the behaviour the user
/// just hit the panic button to prevent. Written as a `user` turn because that
/// is the role the history replay surfaces as instruction-bearing context.
pub fn stop_note_text(dropped_count: u64) -> String {
    let backlog = if dropped_count > 0 {
        let plural = if dropped_count == 1 { "" } else { "s" };
        format!(
            " {dropped_count} queued message{plural} that had not started yet were discarded as well."
        )
    } else {
        String::new()
    };
    format!(
        "[system] The user issued /stop. The turn that was running was aborted.{backlog} \
         Do not resume, retry, or continue that work, and do not report on it \
         unless asked. Await further instructions."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_enqueued_and_claimed_with_no_flush_in_between_runs() {
        let mut b = ConversationBacklog::new();
        let epoch = b.enqueue("c1");
        assert!(b.claim("c1", epoch));
    }

    #[test]
    fn a_flush_supersedes_every_task_queued_before_it() {
        let mut b = ConversationBacklog::new();
        let first = b.enqueue("c1");
        let second = b.enqueue("c1");
        assert_eq!(b.flush("c1", FlushReason::Interrupt), 2);
        assert!(!b.claim("c1", first));
        assert!(!b.claim("c1", second));
    }

    #[test]
    fn a_task_enqueued_after_the_flush_still_runs() {
        let mut b = ConversationBacklog::new();
        b.enqueue("c1");
        b.flush("c1", FlushReason::Interrupt);
        let after_flush = b.enqueue("c1");
        assert!(b.claim("c1", after_flush));
    }

    #[test]
    fn the_running_task_is_not_counted_as_dropped() {
        let mut b = ConversationBacklog::new();
        let running = b.enqueue("c1");
        assert!(b.claim("c1", running)); // started executing
        let queued = b.enqueue("c1");
        assert_eq!(b.pending("c1"), 1);
        assert_eq!(b.flush("c1", FlushReason::Stop), 1);
        assert!(!b.claim("c1", queued));
    }

    #[test]
    fn flushing_an_idle_conversation_drops_nothing() {
        let mut b = ConversationBacklog::new();
        assert_eq!(b.flush("c1", FlushReason::Stop), 0);
    }

    #[test]
    fn a_superseded_task_claiming_late_does_not_consume_the_new_backlogs_depth() {
        let mut b = ConversationBacklog::new();
        let stale = b.enqueue("c1");
        b.flush("c1", FlushReason::Interrupt);
        let fresh = b.enqueue("c1");
        // The stale `.then()` finally fires and is rejected...
        assert!(!b.claim("c1", stale));
        // ...without eating the freshly queued task's slot.
        assert_eq!(b.pending("c1"), 1);
        assert_eq!(b.flush("c1", FlushReason::Stop), 1);
        assert!(!b.claim("c1", fresh));
    }

    #[test]
    fn conversations_are_independent() {
        let mut b = ConversationBacklog::new();
        let a = b.enqueue("c1");
        let c = b.enqueue("c2");
        assert_eq!(b.flush("c1", FlushReason::Interrupt), 1);
        assert!(!b.claim("c1", a));
        assert!(b.claim("c2", c));
    }

    #[test]
    fn release_forgets_an_idle_conversation_but_never_a_busy_one() {
        let mut b = ConversationBacklog::new();
        let epoch = b.enqueue("c1");
        b.release("c1"); // still pending — must be a no-op
        assert!(b.claim("c1", epoch));
        b.release("c1");
        assert_eq!(b.pending("c1"), 0);
    }

    #[test]
    fn release_truly_deletes_the_slot_so_a_recreated_conversation_starts_at_epoch_0() {
        let mut b = ConversationBacklog::new();
        b.enqueue("c1");
        b.flush("c1", FlushReason::Stop); // epoch is now 1, pending zeroed but slot survives
        assert_eq!(b.enqueue("c1"), 1); // same slot → still epoch 1
        assert!(b.claim("c1", 1)); // drain it back to idle so release can fire
        b.release("c1"); // idle → slot deleted
        assert_eq!(b.enqueue("c1"), 0); // fresh slot → epoch reset to 0
    }

    #[test]
    fn release_after_a_full_drop_and_drain_cycle_leaves_no_residue() {
        let mut b = ConversationBacklog::new();
        b.enqueue("c1");
        b.enqueue("c1");
        assert_eq!(b.flush("c1", FlushReason::Interrupt), 2); // two queued dropped
        b.release("c1"); // idle after flush → slot gone
        assert_eq!(b.pending("c1"), 0);
        assert_eq!(b.enqueue("c1"), 0); // brand-new slot
    }

    #[test]
    fn stop_note_tells_the_agent_it_was_stopped_and_must_not_resume() {
        let note = stop_note_text(0);
        assert!(note.contains("/stop"));
        assert!(note.to_lowercase().contains("aborted"));
        assert!(note.contains("Do not resume"));
        assert!(note.contains("Await further instructions"));
        assert!(!note.contains("discarded"));
    }

    #[test]
    fn stop_note_mentions_the_dropped_backlog_pluralized() {
        assert!(stop_note_text(1).contains("1 queued message that had not started"));
        assert!(stop_note_text(3).contains("3 queued messages that had not started"));
    }

    #[test]
    fn stop_note_matches_the_typescript_bytes() {
        assert_eq!(
            stop_note_text(0),
            "[system] The user issued /stop. The turn that was running was aborted. \
             Do not resume, retry, or continue that work, and do not report on it \
             unless asked. Await further instructions."
        );
        assert_eq!(
            stop_note_text(2),
            "[system] The user issued /stop. The turn that was running was aborted. \
             2 queued messages that had not started yet were discarded as well. \
             Do not resume, retry, or continue that work, and do not report on it \
             unless asked. Await further instructions."
        );
    }
}
