//! The conversation with every relay, and what still has to reach one. So far:
//! one subscription for the envelopes addressed to this account, and the same
//! waiting time for every relay that does not confirm.
use std::collections::BTreeMap;

use nostr::{Event, Filter, Keys, Kind, PublicKey, Timestamp};
use phantomyard_chat_protocol::crypto::{envelope, Rumor};
use phantomyard_chat_protocol::relay::{
    Connection, Conversation, Heard, Incoming, Progress, Publication,
};
use serde_json::Value as Json;

use crate::store::{Row, Statement, StoreError};
use crate::Outside;

/// How many envelopes are made in one go, so that a person who types does not
/// notice. One took a millisecond on the server this was measured on; a phone may
/// need more.
const AT_ONCE: usize = 10;
/// The wait after a first attempt that no relay confirmed. It doubles each time,
/// up to 64 times as long.
const AGAIN_MS: u64 = 10_000;
/// How many envelopes of one packet are remembered for a late yes. At the longest
/// wait that is more than an hour.
const REMEMBERED: usize = 8;

/// An event for one reader that no relay has confirmed yet.
#[derive(Clone)]
pub(crate) struct Packet {
    pub(crate) event: Rumor,
    pub(crate) reader: PublicKey,
    attempts: u32,
    next_at: u64,
}

impl Packet {
    pub(crate) fn new(event: Rumor, reader: PublicKey) -> Self {
        Self {
            event,
            reader,
            attempts: 0,
            next_at: 0,
        }
    }

    /// Comes after the message in the batch, and saves nothing if that was refused.
    pub(crate) fn save(&self) -> Statement {
        let event = serde_json::to_string(&self.event).expect("an event is always JSON");
        Statement::new(
            "INSERT INTO outgoing (id, reader, event)
             SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM message WHERE id = ?1)",
            [
                (&*self.event.id).into(),
                (&*self.reader.to_hex()).into(),
                (&*event).into(),
            ],
        )
    }

    pub(crate) fn remove(&self) -> Statement {
        Statement::new(
            "DELETE FROM outgoing WHERE id = ?1 AND reader = ?2",
            [(&*self.event.id).into(), (&*self.reader.to_hex()).into()],
        )
    }

    fn read(row: &Row) -> Result<Self, StoreError> {
        let damaged = |_| StoreError("a waiting event cannot be read".into());
        let event = serde_json::from_str(row.text(1)?).map_err(damaged)?;
        let reader = PublicKey::from_hex(row.text(0)?);
        let reader = reader.map_err(|_| StoreError("a waiting event has no reader".into()))?;
        Ok(Self::new(event, reader))
    }
}

pub(crate) fn outgoing() -> Statement {
    Statement::new("SELECT reader, event FROM outgoing ORDER BY number", [])
}

struct Relay {
    conversation: Conversation,
    connection: Option<Connection>,
    /// What this relay was given and has not taken, by the packet's number. When
    /// another relay has confirmed the packet, this one may still ask for a
    /// sign-in, until the next attempt would have been due.
    unanswered: BTreeMap<u64, Unanswered>,
}

struct Unanswered {
    /// The last attempt: only that one is repeated after a sign-in.
    publication: Publication,
    until: u64,
    /// The envelopes of the last attempts, oldest first. A yes to any of them
    /// counts, because a relay may be slower than the wait.
    envelopes: Vec<String>,
}

#[derive(Default)]
pub(crate) struct News {
    pub(crate) event: Option<Box<Event>>,
    /// What this relay has now, by number.
    pub(crate) confirmed: Vec<(u64, Packet)>,
}

pub(crate) struct Relays {
    relays: BTreeMap<String, Relay>,
    /// Oldest first.
    packets: BTreeMap<u64, Packet>,
    numbers: u64,
}

impl Relays {
    pub(crate) fn new(keys: &Keys, urls: &[&str]) -> Option<Self> {
        let inbox = Filter::new().kind(Kind::GiftWrap).pubkey(keys.public_key());
        let relay = |url: &&str| {
            let mut conversation = Conversation::new(url, keys.clone()).ok()?;
            let request = conversation.request("inbox", vec![inbox.clone()]).ok()?;
            conversation.subscribed(request).ok()?;
            let relay = Relay {
                conversation,
                connection: None,
                unanswered: BTreeMap::new(),
            };
            Some((url.to_string(), relay))
        };
        Some(Self {
            relays: urls.iter().map(relay).collect::<Option<_>>()?,
            packets: BTreeMap::new(),
            numbers: 0,
        })
    }

    /// Takes over what was still waiting at the last stop.
    pub(crate) fn read(&mut self, rows: &[Row]) {
        // One damaged row does not hold up the others.
        let packets = rows.iter().filter_map(|row| Packet::read(row).ok());
        self.add(packets.collect(), 0);
    }

    pub(crate) fn add(&mut self, packets: Vec<Packet>, now: u64) {
        for packet in packets {
            self.numbers += 1;
            let next_at = now;
            let packet = Packet { next_at, ..packet };
            self.packets.insert(self.numbers, packet);
        }
    }

    /// Takes back a confirmed packet that could not be removed from the store. Its
    /// next attempt settles it, and comes when it would have come anyway: a store
    /// that keeps failing is not asked more often than that.
    pub(crate) fn take_back(&mut self, number: u64, packet: Packet) {
        self.packets.insert(number, packet);
    }

    pub(crate) fn connected(&mut self, url: &str, out: &mut Outside) {
        let Some(relay) = self.relays.get_mut(url) else {
            return;
        };
        relay.connection = Some(relay.conversation.reset());
        relay.unanswered.clear();
        for frame in relay.conversation.replay() {
            out.sockets.send(url, frame.to_string());
        }
        let now = out.clock.now_ms();
        for packet in self.packets.values_mut() {
            packet.next_at = now;
        }
    }

    pub(crate) fn disconnected(&mut self, url: &str) {
        if let Some(relay) = self.relays.get_mut(url) {
            relay.connection = None;
            relay.unanswered.clear();
        }
    }

    pub(crate) fn next_wake(&self) -> Option<u64> {
        let connected = self.relays.values().any(|r| r.connection.is_some());
        let packets = self.packets.values().filter(|_| connected);
        let unanswered = self.relays.values().flat_map(|r| r.unanswered.values());
        let attempts = packets.map(|packet| packet.next_at);
        attempts.chain(unanswered.map(|last| last.until)).min()
    }

    /// Gives every packet that is due to all connected relays, in a new envelope:
    /// a relay does not pass on one that it has already delivered.
    pub(crate) fn wake(&mut self, keys: &Keys, out: &mut Outside) {
        let now = out.clock.now_ms();
        for relay in self.relays.values_mut() {
            let packets = &self.packets;
            let wanted = |number: &u64, last: &mut Unanswered| {
                packets.contains_key(number) || last.until > now
            };
            relay.unanswered.retain(wanted);
        }
        let due = self.packets.iter_mut().filter(|(_, p)| p.next_at <= now);
        for (number, packet) in due.take(AT_ONCE) {
            packet.next_at = now + (AGAIN_MS << packet.attempts.min(6));
            packet.attempts += 1;
            let made = envelope(&mut out.random, &packet.event, keys, &packet.reader, now);
            // `send` made one before the message was saved, so this one works too.
            let Ok(event) = made else {
                continue;
            };
            for (url, relay) in &mut self.relays {
                if relay.connection.is_none() {
                    continue;
                }
                if let Ok(publication) = relay.conversation.publish(&event) {
                    out.sockets.send(url, publication.frame().to_string());
                    let before = relay.unanswered.remove(number);
                    let mut envelopes = before.map_or(Vec::new(), |last| last.envelopes);
                    if envelopes.len() == REMEMBERED {
                        envelopes.remove(0);
                    }
                    envelopes.push(event.id.to_hex());
                    let last = Unanswered {
                        publication,
                        until: packet.next_at,
                        envelopes,
                    };
                    relay.unanswered.insert(*number, last);
                }
            }
        }
    }

    pub(crate) fn heard(&mut self, url: &str, text: &str, out: &mut Outside) -> News {
        let mut news = News::default();
        let Some(relay) = self.relays.get_mut(url) else {
            return news;
        };
        let Some(connection) = relay.connection else {
            return news;
        };
        let now = Timestamp::from(out.clock.now_ms() / 1000);
        let Ok((heard, frames)) = relay.conversation.receive(connection, text, now) else {
            // It refused our sign-in. Nothing will come of this connection.
            relay.connection = None;
            relay.unanswered.clear();
            return news;
        };
        let mut send = |frame: &Json| out.sockets.send(url, frame.to_string());
        frames.iter().for_each(&mut send);
        let mut arrived = Vec::new();
        relay.unanswered.retain(|number, last| {
            let progress = last.publication.heard(&heard, &relay.conversation);
            if progress == Progress::SendAgain {
                send(last.publication.frame());
            }
            let yes = matches!(&heard, Heard::Answer { event_id, accepted: true, .. }
                if last.envelopes.contains(event_id));
            if yes {
                arrived.push(*number);
            }
            !yes
        });
        for number in arrived {
            let packet = self.packets.remove(&number);
            news.confirmed.extend(packet.map(|packet| (number, packet)));
        }
        if let Heard::Incoming(Incoming::Event { event, .. }) = heard {
            news.event = Some(event);
        }
        news
    }
}
