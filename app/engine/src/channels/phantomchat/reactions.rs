//! Reactions from PhantomChat as the shared reaction turn takes them. Reading
//! the events themselves is in the shared crate.
use nostr::Event;
use phantomyard_chat_protocol::reactions::read_reaction;
pub(crate) use phantomyard_chat_protocol::reactions::ReactionTracker;

use crate::channels::reactions::{ChannelReaction, ReactionAction};

/// Parse one reaction event into zero or more channel reactions. In a direct
/// chat the conversation is the person who reacted.
pub(crate) fn parse_reaction_event(
    event: &Event,
    tracker: &mut ReactionTracker,
) -> Vec<ChannelReaction> {
    let reactions = read_reaction(event, tracker).into_iter();
    let channel = reactions.map(|reaction| ChannelReaction {
        conversation_id: reaction.reactor.clone(),
        sender_id: reaction.reactor,
        from_username: None,
        target_message_id: reaction.target,
        emoji: reaction.emoji,
        action: if reaction.removed {
            ReactionAction::Removed
        } else {
            ReactionAction::Added
        },
    });
    channel.collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    fn signed(kind: Kind, content: &str, tags: Vec<Tag>) -> Event {
        EventBuilder::new(kind, content)
            .tags(tags)
            .sign_with_keys(&Keys::generate())
            .unwrap()
    }

    #[test]
    fn kind7_maps_plus_minus_and_custom_emoji_to_the_last_e_tag() {
        let mut tracker = ReactionTracker::new();
        for (content, expected) in [("+", "👍"), ("", "👍"), ("-", "👎"), (" 🔥 ", "🔥")]
        {
            let event = signed(
                Kind::Reaction,
                content,
                vec![
                    Tag::parse(["e", "older-target"]).unwrap(),
                    Tag::parse(["e", "reacted-message"]).unwrap(),
                ],
            );
            let parsed = parse_reaction_event(&event, &mut tracker);
            assert_eq!(parsed.len(), 1);
            assert_eq!(parsed[0].emoji, expected);
            assert_eq!(parsed[0].target_message_id, "reacted-message");
            assert_eq!(parsed[0].action, ReactionAction::Added);
            assert_eq!(parsed[0].conversation_id, event.pubkey.to_hex());
        }
    }

    #[test]
    fn kind7_without_a_target_yields_nothing() {
        let mut tracker = ReactionTracker::new();
        let event = signed(Kind::Reaction, "+", Vec::new());
        assert!(parse_reaction_event(&event, &mut tracker).is_empty());
    }

    #[test]
    fn kind5_reuses_the_prior_reaction_conversation_and_emoji() {
        let mut tracker = ReactionTracker::new();
        let reactor = Keys::generate();
        let added = EventBuilder::new(Kind::Reaction, "-")
            .tags([Tag::parse(["e", "reacted-message"]).unwrap()])
            .sign_with_keys(&reactor)
            .unwrap();
        assert_eq!(parse_reaction_event(&added, &mut tracker).len(), 1);

        let removed = added.id.to_hex();
        let deletion = signed(
            Kind::EventDeletion,
            "",
            vec![
                Tag::parse(["e", removed.as_str()]).unwrap(),
                Tag::parse(["e", "never-seen"]).unwrap(),
            ],
        );
        let parsed = parse_reaction_event(&deletion, &mut tracker);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].emoji, "👎");
        assert_eq!(parsed[0].conversation_id, reactor.public_key().to_hex());
        assert_eq!(parsed[0].sender_id, reactor.public_key().to_hex());
        assert_eq!(parsed[0].target_message_id, added.id.to_hex());
        assert_eq!(parsed[0].action, ReactionAction::Removed);
    }

    #[test]
    fn unexpected_event_kinds_yield_nothing() {
        let mut tracker = ReactionTracker::new();
        let event = signed(Kind::TextNote, "+", Vec::new());
        assert!(parse_reaction_event(&event, &mut tracker).is_empty());
    }
}
