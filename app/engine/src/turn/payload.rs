//! `renderConversationPayload` (src/harnesses/payload.ts). Byte-identical to
//! TypeScript: the serialized prefix is what downstream prompt caches reuse.

use super::harness::{EpochTurn, HistoryRole, HistoryTurn};
use crate::js;

pub fn render_conversation_payload(
    history: &[HistoryTurn],
    epoch_turns: &[EpochTurn],
    turn_context: Option<&str>,
    user_message: &str,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    for turn in history {
        match turn.role {
            HistoryRole::User => parts.push(turn.text.clone()),
            HistoryRole::Assistant => parts.push(format!(
                "<previous_response>\n{}\n</previous_response>",
                turn.text
            )),
        }
    }
    for turn in epoch_turns {
        let ctx = js::trim(&turn.turn_context);
        if !ctx.is_empty() {
            parts.push(ctx.to_string());
        }
        parts.push(turn.user_message.clone());
        parts.push(format!(
            "<previous_response>\n{}\n</previous_response>",
            turn.assistant_message
        ));
    }
    if let Some(ctx) = turn_context.map(js::trim) {
        if !ctx.is_empty() {
            parts.push(ctx.to_string());
        }
    }
    parts.push(user_message.to_string());
    parts.join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(role: HistoryRole, text: &str) -> HistoryTurn {
        HistoryTurn {
            role,
            text: text.into(),
        }
    }

    #[test]
    fn empty_history_is_just_the_message() {
        assert_eq!(render_conversation_payload(&[], &[], None, "hi"), "hi");
    }

    #[test]
    fn order_is_history_epoch_context_message() {
        let h = [t(HistoryRole::User, "u1"), t(HistoryRole::Assistant, "a1")];
        let e = [EpochTurn {
            turn_context: "  c2 \n".into(),
            user_message: "u2".into(),
            assistant_message: "a2".into(),
        }];
        let out = render_conversation_payload(&h, &e, Some("\nctx\n"), "now");
        assert_eq!(
            out,
            "u1\n\n<previous_response>\na1\n</previous_response>\n\nc2\n\nu2\n\n\
             <previous_response>\na2\n</previous_response>\n\nctx\n\nnow"
        );
    }

    #[test]
    fn blank_context_is_dropped() {
        assert_eq!(
            render_conversation_payload(&[], &[], Some(" \n\t"), "m"),
            "m"
        );
    }
}
