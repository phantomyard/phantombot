//! Shared ingress for subscription and catch-up events.
use super::crypto::{is_v2, unwrap_nip17, Rumor, V2Context};
use nostr::{Event, EventId, Keys, Kind, PublicKey};
use std::{
    collections::{HashSet, VecDeque},
    hash::Hash,
};

const HISTORY_LIMIT: usize = 5000;

struct Recent<T> {
    ids: HashSet<T>,
    order: VecDeque<T>,
}

impl<T: Clone + Eq + Hash> Recent<T> {
    fn new() -> Self {
        Self {
            ids: HashSet::new(),
            order: VecDeque::new(),
        }
    }

    fn remember(&mut self, id: T) {
        if self.ids.insert(id.clone()) {
            self.order.push_back(id);
            if self.order.len() > HISTORY_LIMIT {
                self.ids.remove(&self.order.pop_front().unwrap());
            }
        }
    }
}

pub enum Inbound {
    Message {
        rumor: Rumor,
        live: bool,
    },
    Reaction {
        event: Box<Event>,
        live: bool,
    },
    /// Our own live group message, back from the relays, whichever process sent
    /// it. Never a turn or context: it only spends the group's handoff budget.
    OwnGroupMessage {
        rumor: Rumor,
    },
}

pub struct Ingress {
    recipient: Keys,
    v2: V2Context,
    wraps: Recent<EventId>,
    rumors: Recent<String>,
    own: Recent<String>,
    reactions: Recent<EventId>,
}

impl Ingress {
    pub fn new(recipient: Keys) -> Self {
        Self {
            v2: V2Context::new(recipient.clone()),
            recipient,
            wraps: Recent::new(),
            rumors: Recent::new(),
            own: Recent::new(),
            reactions: Recent::new(),
        }
    }

    pub(super) fn recipient_key(&self) -> PublicKey {
        self.recipient.public_key()
    }

    /// Read with the keys `v2` holds now and gains later.
    pub(super) fn share_keys(&mut self, v2: V2Context) {
        self.v2 = v2;
    }

    pub fn warm_peer(&mut self, peer: &PublicKey) -> super::crypto::Result<()> {
        self.v2.warm(peer)
    }

    /// Keep a single owner across arrivals. Record delivery only after the
    /// downstream sink succeeds, so a failed or cancelled pull can replay it.
    pub async fn ingest<F, E>(&mut self, event: Event, live: bool, sink: F) -> Result<(), E>
    where
        F: AsyncFnOnce(Inbound) -> Result<(), E>,
    {
        let id = event.id;
        match event.kind {
            Kind::Reaction | Kind::EventDeletion => {
                if !self.reactions.ids.contains(&id) && event.verify().is_ok() {
                    sink(Inbound::Reaction {
                        event: Box::new(event),
                        live,
                    })
                    .await?;
                    self.reactions.remember(id);
                }
            }
            Kind::GiftWrap => {
                if self.wraps.ids.contains(&id) {
                    return Ok(());
                }
                let rumor = if is_v2(&event) {
                    self.v2.unwrap(&event)
                } else {
                    unwrap_nip17(&event, &self.recipient)
                };
                if let Ok(rumor) = rumor {
                    let from_self = rumor.pubkey == self.recipient.public_key().to_hex();
                    let is_group = rumor.tags.iter().any(|tag| {
                        tag.first().is_some_and(|key| key == "group")
                            && tag.get(1).is_some_and(|value| !value.is_empty())
                    });
                    if from_self && (live || !is_group) {
                        // A live group echo can still be needed by historical catch-up.
                        if !is_group {
                            self.wraps.remember(id);
                        } else if !self.own.ids.contains(&rumor.id) {
                            let rumor_id = rumor.id.clone();
                            sink(Inbound::OwnGroupMessage { rumor }).await?;
                            self.own.remember(rumor_id);
                        }
                        return Ok(());
                    }
                    if !self.rumors.ids.contains(&rumor.id) {
                        let rumor_id = rumor.id.clone();
                        sink(Inbound::Message { rumor, live }).await?;
                        self.rumors.remember(rumor_id);
                    }
                    self.wraps.remember(id);
                }
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channels::phantomchat::crypto::{wrap_group, wrap_nip17};

    #[test]
    fn failed_delivery_can_retry_and_fresh_wrap_deduplicates() {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let sender = Keys::generate();
                let receiver = Keys::generate();
                let pk = receiver.public_key();
                let mut ingress = Ingress::new(receiver);
                let mut delivered = Vec::new();
                let (wraps, rumor) = wrap_nip17(&sender, &pk, "hello", vec![], 123_000).unwrap();
                let (retry, _) = wrap_nip17(&sender, &pk, "hello", vec![], 123_000).unwrap();
                assert_ne!(wraps[0].id, retry[0].id);
                assert!(ingress
                    .ingest(wraps[0].clone(), true, |_| async { Err(()) })
                    .await
                    .is_err());
                for event in [wraps[0].clone(), wraps[0].clone(), retry[0].clone()] {
                    ingress
                        .ingest(event, true, |message| {
                            delivered.push(message);
                            async { Ok::<_, ()>(()) }
                        })
                        .await
                        .unwrap();
                }
                let [Inbound::Message {
                    rumor: received,
                    live: true,
                }] = &delivered[..]
                else {
                    panic!("expected exactly one live message");
                };
                assert_eq!(received.id, rumor.id);
            });
    }

    #[test]
    fn historical_group_self_copy_survives_live_self_suppression() {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let keys = Keys::generate();
                let group = wrap_group(&keys, &[keys.public_key()], "history", "group-id", 123_000)
                    .unwrap();
                let mut ingress = Ingress::new(keys);
                // Every relay returns the copy; it is reported once.
                let mut own = 0;
                for _ in 0..2 {
                    ingress
                        .ingest(group.wraps[0].clone(), true, |message| {
                            assert!(matches!(message, Inbound::OwnGroupMessage { .. }));
                            own += 1;
                            async { Ok::<_, ()>(()) }
                        })
                        .await
                        .unwrap();
                }
                assert_eq!(own, 1);
                let mut seen = false;
                ingress
                    .ingest(group.wraps[0].clone(), false, |message| {
                        seen = matches!(message, Inbound::Message { live: false, .. });
                        async { Ok::<_, ()>(()) }
                    })
                    .await
                    .unwrap();
                assert!(seen);
            });
    }

    #[test]
    fn history_evicts_the_oldest_distinct_id() {
        let mut recent = Recent::new();
        for id in 0..HISTORY_LIMIT {
            recent.remember(id);
        }
        recent.remember(0);
        recent.remember(HISTORY_LIMIT);
        assert_eq!(recent.ids.len(), HISTORY_LIMIT);
        assert!(!recent.ids.contains(&0));
        assert!(recent.ids.contains(&1));
    }
}
