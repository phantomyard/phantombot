//! NIP-25 / NIP-09 reaction wire parsing for PhantomChat
//! (`src/channels/phantomchat/channel.ts` handleReaction).
//!
//! A plaintext kind-7 reaction (or kind-5 delete naming a prior reaction) is
//! turned into the channel-agnostic [`ChannelReaction`] the shared reaction
//! turn consumes. The tracker correlates a later deletion with the emoji and
//! conversation its kind-7 established, because NIP-09 names only the event
//! id.

use std::collections::HashMap;

use nostr::{Event, Kind};

use crate::channels::reactions::{ChannelReaction, ReactionAction};

/// `event.id -> (conversation id, emoji)` for live kind-7 reactions we saw.
#[derive(Debug, Default)]
pub(crate) struct ReactionTracker {
    by_id: HashMap<String, (String, String)>,
}

impl ReactionTracker {
    pub fn new() -> Self {
        Self::default()
    }
}

fn e_targets(event: &Event) -> Vec<String> {
    event
        .tags
        .iter()
        .filter_map(|tag| {
            let t = tag.as_slice();
            let key = t.first()?;
            let value = t.get(1)?;
            (key == "e" && !value.is_empty()).then(|| value.clone())
        })
        .collect()
}

/// Parse one reaction event into zero or more channel reactions.
///
/// Kind 7 carries the emoji (`""`/`"+"` = 👍, `"-"` = 👎) and targets the LAST
/// `e` tag (NIP-25 ordering). Kind 5 names removed reaction event ids; those we
/// never saw are ignored, matching the TS channel.
pub(crate) fn parse_reaction_event(
    event: &Event,
    tracker: &mut ReactionTracker,
) -> Vec<ChannelReaction> {
    let targets = e_targets(event);
    match event.kind {
        Kind::Reaction => {
            let Some(target) = targets.last() else {
                return Vec::new();
            };
            let raw = crate::js::trim(&event.content);
            let emoji = if raw.is_empty() || raw == "+" {
                "👍".to_owned()
            } else if raw == "-" {
                "👎".to_owned()
            } else {
                raw.to_owned()
            };
            let reactor = event.pubkey.to_hex().to_lowercase();
            if reactor.is_empty() {
                return Vec::new();
            }
            tracker
                .by_id
                .insert(event.id.to_hex(), (reactor.clone(), emoji.clone()));
            vec![ChannelReaction {
                conversation_id: reactor.clone(),
                sender_id: reactor,
                from_username: None,
                target_message_id: target.clone(),
                emoji,
                action: ReactionAction::Added,
            }]
        }
        Kind::EventDeletion => {
            let mut out = Vec::new();
            for removed in targets {
                let Some((conversation, emoji)) = tracker.by_id.get(&removed) else {
                    continue;
                };
                out.push(ChannelReaction {
                    conversation_id: conversation.clone(),
                    sender_id: conversation.clone(),
                    from_username: None,
                    target_message_id: removed,
                    emoji: emoji.clone(),
                    action: ReactionAction::Removed,
                });
            }
            out
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Tag};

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
