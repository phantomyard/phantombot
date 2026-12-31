//! Reactions as they go over the wire: a plain kind 7 event, or a kind 5 delete
//! that takes one back (NIP-25, NIP-09). A delete names only the event it
//! removes, so the tracker remembers who sent which emoji.
use std::collections::HashMap;

use nostr::{Event, Kind};

use super::text::trim;

/// Someone put an emoji on a message, or took it off again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reaction {
    /// Public key (hex) of who reacted.
    pub reactor: String,
    /// The message reacted to; for a removal, the reaction event taken back.
    pub target: String,
    pub emoji: String,
    pub removed: bool,
}

/// `event.id -> (who reacted, emoji)` for live kind-7 reactions we saw.
#[derive(Debug, Default)]
pub struct ReactionTracker {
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

/// Read one reaction event into zero or more reactions.
///
/// Kind 7 carries the emoji (`""`/`"+"` = 👍, `"-"` = 👎) and targets the LAST
/// `e` tag (NIP-25 ordering). Kind 5 names removed reaction event ids; those we
/// never saw are ignored, matching the TS channel.
pub fn read_reaction(event: &Event, tracker: &mut ReactionTracker) -> Vec<Reaction> {
    let targets = e_targets(event);
    match event.kind {
        Kind::Reaction => {
            let Some(target) = targets.last() else {
                return Vec::new();
            };
            let raw = trim(&event.content);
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
            vec![Reaction {
                reactor,
                target: target.clone(),
                emoji,
                removed: false,
            }]
        }
        Kind::EventDeletion => {
            let mut out = Vec::new();
            for removed in targets {
                let Some((reactor, emoji)) = tracker.by_id.get(&removed) else {
                    continue;
                };
                out.push(Reaction {
                    reactor: reactor.clone(),
                    target: removed,
                    emoji: emoji.clone(),
                    removed: true,
                });
            }
            out
        }
        _ => Vec::new(),
    }
}
