//! Aborted-turn persistence (src/channels/core/interrupted.ts, R5/R6).
//!
//! `runTurn` only writes history on success, so a `/stop` (or an interrupting
//! new message) used to drop the user's message on the floor: the next turn
//! had no referent for "actually, use blue". One helper now serves every
//! interactive surface (Telegram, PhantomChat, the TUI and the ACP editor
//! bridge, [`crate::acp_turn_bridge`]) so they cannot drift again.
//!
//! [`persist_interrupted_turn`] writes a synthetic user+assistant pair for an
//! aborted turn: the assistant side carries whatever was already streamed plus
//! [`INTERRUPTED_MARKER`], so the next turn knows both what was asked and how
//! far the reply got.

use serde_json::Value;

use crate::log;
use crate::memory::api::{AppendTurn, FactSource, Role, TurnOrigin, TurnStore};

/// `src/channels/core/interrupted.ts` INTERRUPTED_MARKER.
pub use crate::turn::orchestrator::INTERRUPTED_MARKER;

/// `AbortSignal.reason` folded down to a short string: callers pass plain
/// strings ("stop", "reset", "interrupt"); the DOM default for a parameterless
/// abort() is a DOMException, folded down to "aborted" / its message so logs
/// stay readable and the "reset" skip still matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AbortReason {
    /// A plain string reason ("stop", "reset", "interrupt", …).
    Named(String),
    /// An Error whose `message` is the reason.
    Message(String),
    /// The DOM default (parameterless `abort()`).
    Other,
}

/// `abortReasonString`.
pub fn abort_reason_string(reason: &AbortReason) -> String {
    match reason {
        AbortReason::Named(s) => s.clone(),
        AbortReason::Message(s) => s.clone(),
        AbortReason::Other => "aborted".to_string(),
    }
}

/// `InterruptedTurnInput`.
pub struct InterruptedTurnInput<'a> {
    /// The persona's memory store (`appendTurnPair`).
    pub memory: &'a dyn TurnStore,
    pub persona: &'a str,
    pub conversation: &'a str,
    /// Abort reason ("stop" | "reset" | "interrupt" | …).
    pub reason: &'a str,
    /// The user message exactly as `runTurn` received it.
    pub user_message: &'a str,
    /// Text the harness had already streamed before the abort, if any.
    pub partial_reply: Option<&'a str>,
    /// Whether the sender was the authenticated principal.
    pub trusted: bool,
    /// Log label, e.g. "telegram" / "phantomchat" / "tui" / "acp".
    pub channel: &'a str,
}

/// Write a synthetic user+assistant pair for an aborted turn. The assistant
/// side carries whatever was already streamed plus the interrupted marker, so
/// the next turn knows both what was asked and how far the reply got.
///
/// Skipped when:
///   - `reason == "reset"`: `/reset` just cleared the context window; a turn
///     written now lands above the reset watermark and reappears immediately.
///   - the user message is empty (voice aborted before STT finished).
///
/// Never fails: persistence is best-effort on an already-failed turn. Returns
/// true when a pair was written.
pub fn persist_interrupted_turn(input: &InterruptedTurnInput) -> bool {
    if input.reason == "reset" {
        return false;
    }
    if crate::js::trim(input.user_message).is_empty() {
        return false;
    }
    let partial = crate::js::trim(input.partial_reply.unwrap_or(""));
    let assistant_text = if partial.is_empty() {
        INTERRUPTED_MARKER.to_string()
    } else {
        format!("{partial}\n\n{INTERRUPTED_MARKER}")
    };
    let user = AppendTurn {
        persona: input.persona.to_string(),
        conversation: input.conversation.to_string(),
        role: Role::User,
        text: input.user_message.to_string(),
        source: Some(if input.trusted {
            FactSource::Principal
        } else {
            FactSource::Other
        }),
        origin: Some(TurnOrigin::Channel),
        embeddable: None,
    };
    let assistant = AppendTurn {
        persona: input.persona.to_string(),
        conversation: input.conversation.to_string(),
        role: Role::Assistant,
        text: assistant_text,
        source: Some(FactSource::Unverified),
        origin: Some(TurnOrigin::Channel),
        embeddable: None,
    };
    match input.memory.append_turn_pair(&user, &assistant) {
        Ok(()) => true,
        Err(e) => {
            log::warn(
                &format!("{}: failed to persist interrupted-pair", input.channel),
                &[
                    (
                        "conversation",
                        Value::String(input.conversation.to_string()),
                    ),
                    ("error", Value::String(e.to_string())),
                ],
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::store::{open as open_memory, SqliteMemoryStore};

    fn store() -> (tempfile::TempDir, SqliteMemoryStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = open_memory(&dir.path().join("memory.sqlite")).unwrap();
        (dir, store)
    }

    fn texts(store: &SqliteMemoryStore, conversation: &str) -> Vec<(Role, String)> {
        store.recent_turns("omar", conversation, 10).unwrap()
    }

    #[test]
    fn writes_the_user_message_plus_partial_and_marker() {
        let (_d, store) = store();
        let wrote = persist_interrupted_turn(&InterruptedTurnInput {
            memory: &store,
            persona: "omar",
            conversation: "acp:abc",
            reason: "stop",
            user_message: "yes, apply it to all 7",
            partial_reply: Some("working on it"),
            trusted: true,
            channel: "acp",
        });
        assert!(wrote);
        let turns = texts(&store, "acp:abc");
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].0, Role::User);
        assert_eq!(turns[0].1, "yes, apply it to all 7");
        assert_eq!(turns[1].0, Role::Assistant);
        assert_eq!(turns[1].1, format!("working on it\n\n{INTERRUPTED_MARKER}"));
    }

    #[test]
    fn marker_only_when_nothing_streamed_or_only_whitespace() {
        let (_d, store) = store();
        assert!(persist_interrupted_turn(&InterruptedTurnInput {
            memory: &store,
            persona: "omar",
            conversation: "acp:empty",
            reason: "stop",
            user_message: "hi",
            partial_reply: Some("   \n "),
            trusted: true,
            channel: "acp",
        }));
        let turns = texts(&store, "acp:empty");
        assert_eq!(turns[1].1, INTERRUPTED_MARKER);
    }

    #[test]
    fn reset_reason_writes_nothing() {
        let (_d, store) = store();
        let wrote = persist_interrupted_turn(&InterruptedTurnInput {
            memory: &store,
            persona: "omar",
            conversation: "acp:reset",
            reason: "reset",
            user_message: "hi",
            partial_reply: None,
            trusted: true,
            channel: "acp",
        });
        assert!(!wrote);
        assert!(texts(&store, "acp:reset").is_empty());
    }

    #[test]
    fn empty_or_whitespace_user_message_writes_nothing() {
        let (_d, store) = store();
        for msg in ["", "  \n\t "] {
            let wrote = persist_interrupted_turn(&InterruptedTurnInput {
                memory: &store,
                persona: "omar",
                conversation: "acp:blank",
                reason: "stop",
                user_message: msg,
                partial_reply: None,
                trusted: false,
                channel: "acp",
            });
            assert!(!wrote);
        }
        assert!(texts(&store, "acp:blank").is_empty());
    }

    #[test]
    fn abort_reason_string_folds_every_shape() {
        assert_eq!(
            abort_reason_string(&AbortReason::Named("stop".into())),
            "stop"
        );
        assert_eq!(
            abort_reason_string(&AbortReason::Message("boom".into())),
            "boom"
        );
        assert_eq!(abort_reason_string(&AbortReason::Other), "aborted");
    }
}
