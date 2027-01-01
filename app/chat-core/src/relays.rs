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

use crate::messages::tag;
use crate::store::{Row, Statement, StoreError, Value};
use crate::Outside;

/// How many envelopes are made in one go, so that a person who types does not
/// notice. One took a millisecond on the server this was measured on; a phone may
/// need more.
pub(crate) const AT_ONCE: usize = 10;
/// The wait after a first attempt that no relay confirmed, or a first write that
/// failed. It doubles each time,
/// up to 64 times as long.
const AGAIN_MS: u64 = 10_000;
/// How many envelopes of one packet are remembered for a late yes. At the longest
/// wait that is more than an hour.
const REMEMBERED: usize = 8;
/// A message that no relay takes has failed (MSG-020) when it is older than this
/// and was tried so many times since a connection was there, each time with the
/// whole wait after it: 53 minutes together. Being offline is no attempt.
const HOPELESS_MS: u64 = 24 * 3_600_000;
const HOPELESS_ATTEMPTS: u32 = 10;

/// The wait after so many earlier attempts.
pub(crate) fn wait_ms(attempts: u32) -> u64 {
    AGAIN_MS << attempts.min(6)
}

/// An event for one reader that no relay has confirmed yet.
#[derive(Clone)]
pub(crate) struct Packet {
    pub(crate) event: Rumor,
    pub(crate) reader: PublicKey,
    /// For what goes out so many times and no more, whatever a relay says: the waits
    /// after each attempt but the last. It is never saved.
    waits: Option<&'static [u64]>,
    attempts: u32,
    next_at: u64,
}

impl Packet {
    pub(crate) fn new(event: Rumor, reader: PublicKey) -> Self {
        Self {
            event,
            reader,
            waits: None,
            attempts: 0,
            next_at: 0,
        }
    }

    /// Whether it tells the other person that something was read.
    pub(crate) fn tells_read(&self) -> bool {
        tag(&self.event, "receipt-type") == Some("read")
    }

    /// Goes out at `next_at` and after each of the `waits`, and then no more.
    pub(crate) fn limited(&self, next_at: u64, waits: &'static [u64]) -> Self {
        Self {
            waits: Some(waits),
            attempts: 0,
            next_at,
            ..self.clone()
        }
    }

    pub(crate) fn is_limited(&self) -> bool {
        self.waits.is_some()
    }

    /// `about` is the message it is or belongs to, `edited` the time of an edit.
    /// Comes after those in the batch. Saves nothing, and returns no row, if they
    /// were refused.
    pub(crate) fn save(&self, about: &str, edited: Option<u64>) -> Statement {
        let event = serde_json::to_string(&self.event).expect("an event is always JSON");
        Statement::new(
            "INSERT INTO outgoing (id, reader, event, about)
             SELECT ?1, ?2, ?3, ?4 WHERE EXISTS (
                 SELECT 1 FROM message WHERE id = ?4 AND (?5 IS NULL OR edited_at = ?5))
             ON CONFLICT DO NOTHING RETURNING 1",
            [
                (&*self.event.id).into(),
                (&*self.reader.to_hex()).into(),
                (&*event).into(),
                about.into(),
                edited.map_or(Value::Null, |at| (at as i64).into()),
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

    /// Whether to stop trying.
    fn is_over(&self, now: u64) -> bool {
        let written = self.event.created_at.saturating_mul(1000);
        let hopeless = self.attempts >= HOPELESS_ATTEMPTS && now > written + HOPELESS_MS;
        self.next_at <= now
            && if self.is_limited() {
                self.attempts > 0
            } else {
                hopeless
            }
    }
}

/// All that waits, except what has failed: that waits for "try again".
pub(crate) fn outgoing() -> Statement {
    Statement::new(
        "SELECT reader, event FROM outgoing WHERE NOT EXISTS (
             SELECT 1 FROM message WHERE message.id = outgoing.id AND state = -1)
         ORDER BY number",
        [],
    )
}

/// Read receipts that still wait do not go out with the switch of REL-075 off. In a
/// text or another tag these quotes would have a backslash.
pub(crate) fn without_receipts() -> Statement {
    Statement::new(
        r#"DELETE FROM outgoing WHERE event LIKE '%["receipt-type","read"]%'
             AND (SELECT shows_activity FROM account) = 0"#,
        [],
    )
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
    /// As it was after the last attempt. It is needed here to withdraw it when
    /// another relay has confirmed it. Its next attempt ends the wait for an answer.
    packet: Packet,
    /// The last attempt: only that one is repeated after a sign-in.
    publication: Publication,
    /// The envelopes of the last attempts, oldest first. A yes to any of them
    /// counts, because a relay may be slower than the wait.
    envelopes: Vec<String>,
}

#[derive(Default)]
pub(crate) struct News {
    pub(crate) event: Option<Box<Event>>,
    /// What this relay has now. It is never sent again.
    pub(crate) confirmed: Vec<Packet>,
}

pub(crate) struct Relays {
    relays: BTreeMap<String, Relay>,
    /// Oldest first.
    packets: BTreeMap<u64, Packet>,
    numbers: u64,
    /// How many times the last connection went away.
    losses: u64,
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
            losses: 0,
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
            let next_at = packet.next_at.max(now);
            let packet = Packet { next_at, ..packet };
            self.packets.insert(self.numbers, packet);
        }
    }

    /// For [`Self::send_once`], if there is a connection at all.
    pub(crate) fn connection(&self) -> Option<u64> {
        self.is_connected().then_some(self.losses)
    }

    /// Sends a limited packet in this moment, so that it never waits in here. Gives
    /// it back when it is too late: since it was made, all connections went away or
    /// the time for an answer has passed.
    pub(crate) fn send_once(
        &mut self,
        packet: Packet,
        connection: u64,
        keys: &Keys,
        out: &mut Outside,
    ) -> Option<Packet> {
        let too_late = out.clock.now_ms() >= packet.next_at + AGAIN_MS;
        if too_late || self.connection() != Some(connection) {
            return Some(packet);
        }
        self.add(vec![packet], 0);
        self.attempt(self.numbers, keys, out);
        None
    }

    fn is_connected(&self) -> bool {
        self.relays.values().any(|r| r.connection.is_some())
    }

    /// From now on no relay gets these any more, also none that still asks for a
    /// sign-in. Every packet that must not go out again is taken out here, and only
    /// one that a relay has confirmed is not: another relay may still want it.
    pub(crate) fn withdraw(&mut self, gone: impl Fn(u64, &Packet) -> bool) -> Vec<Packet> {
        for relay in self.relays.values_mut() {
            let unanswered = &mut relay.unanswered;
            unanswered.retain(|number, last| !gone(*number, &last.packet));
        }
        let packets = self.packets.extract_if(.., |number, p| gone(*number, p));
        packets.map(|(_, packet)| packet).collect()
    }

    /// The other device has this message: no more repeats.
    pub(crate) fn delivered(&mut self, id: &str) {
        self.withdraw(|_, p| p.is_limited() && p.event.id == id);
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
        for packet in self.packets.values_mut().filter(|p| !p.is_limited()) {
            packet.next_at = now;
            // This cuts the last wait short, so that attempt does not count.
            packet.attempts = packet.attempts.min(HOPELESS_ATTEMPTS).saturating_sub(1);
        }
    }

    pub(crate) fn disconnected(&mut self, url: &str) {
        let before = self.is_connected();
        if let Some(relay) = self.relays.get_mut(url) {
            relay.connection = None;
            relay.unanswered.clear();
        }
        if before && !self.is_connected() {
            self.losses += 1;
            for packet in self.packets.values_mut().filter(|p| !p.is_limited()) {
                packet.attempts = 0;
            }
        }
    }

    pub(crate) fn next_wake(&self) -> Option<u64> {
        let connected = self.is_connected();
        let ends = |packet: &&Packet| connected || (packet.is_limited() && packet.attempts > 0);
        let packets = self.packets.values().filter(ends);
        let unanswered = self.relays.values().flat_map(|r| r.unanswered.values());
        let attempts = packets.map(|packet| packet.next_at);
        attempts
            .chain(unanswered.map(|last| last.packet.next_at))
            .min()
    }

    /// Gives every packet that is due to all connected relays, in a new envelope:
    /// a relay does not pass on one that it has already delivered. Returns those
    /// that no relay took and that are not tried again.
    pub(crate) fn wake(&mut self, keys: &Keys, out: &mut Outside) -> Vec<Packet> {
        let now = out.clock.now_ms();
        for relay in self.relays.values_mut() {
            let packets = &self.packets;
            let wanted = |number: &u64, last: &mut Unanswered| {
                packets.contains_key(number) || last.packet.next_at > now
            };
            relay.unanswered.retain(wanted);
        }
        let over = self.packets.iter().filter(|(_, p)| p.is_over(now));
        let over: Vec<u64> = over.map(|(number, _)| *number).collect();
        let over = self.withdraw(|number, _| over.contains(&number));
        if !self.is_connected() {
            return over;
        }
        let due = self.packets.iter().filter(|(_, p)| p.next_at <= now);
        for number in due.map(|(n, _)| *n).take(AT_ONCE).collect::<Vec<_>>() {
            self.attempt(number, keys, out);
        }
        over
    }

    fn attempt(&mut self, number: u64, keys: &Keys, out: &mut Outside) {
        let now = out.clock.now_ms();
        let Some(packet) = self.packets.get_mut(&number) else {
            return;
        };
        if let Some([wait, rest @ ..]) = packet.waits {
            packet.next_at = now + wait;
            packet.waits = Some(rest);
        } else {
            packet.next_at = now + wait_ms(packet.attempts);
            packet.attempts += 1;
        }
        let made = envelope(&mut out.random, &packet.event, keys, &packet.reader, now);
        // It fails for a text that is too long, and `send` keeps those out.
        let Ok(event) = made else {
            return;
        };
        for (url, relay) in &mut self.relays {
            if relay.connection.is_none() {
                continue;
            }
            if let Ok(publication) = relay.conversation.publish(&event) {
                out.sockets.send(url, publication.frame().to_string());
                let before = relay.unanswered.remove(&number);
                let mut envelopes = before.map_or(Vec::new(), |last| last.envelopes);
                if envelopes.len() == REMEMBERED {
                    envelopes.remove(0);
                }
                envelopes.push(event.id.to_hex());
                let last = Unanswered {
                    packet: packet.clone(),
                    publication,
                    envelopes,
                };
                relay.unanswered.insert(number, last);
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
        let now = out.clock.now_ms();
        let second = Timestamp::from(now / 1000);
        let Ok((heard, frames)) = relay.conversation.receive(connection, text, second) else {
            // It refused our sign-in. Nothing will come of this connection.
            self.disconnected(url);
            return news;
        };
        let mut send = |frame: &Json| out.sockets.send(url, frame.to_string());
        frames.iter().for_each(&mut send);
        let mut arrived = Vec::new();
        relay.unanswered.retain(|number, last| {
            let progress = last.publication.heard(&heard, &relay.conversation);
            // Too late is for the next attempt, if there is one: the wake-up is due.
            if progress == Progress::SendAgain && now < last.packet.next_at {
                send(last.publication.frame());
            }
            let yes = matches!(&heard, Heard::Answer { event_id, accepted: true, .. }
                if last.envelopes.contains(event_id));
            if yes {
                arrived.push(*number);
            }
            !yes
        });
        // A repeat waits for the other device, not for a relay.
        let goes_on = |n: &u64| self.packets[n].is_limited() && self.packets[n].attempts == 0;
        arrived.retain(|n| self.packets.contains_key(n) && !goes_on(n));
        let arrived = arrived.iter().filter_map(|n| self.packets.remove(n));
        news.confirmed.extend(arrived);
        if let Heard::Incoming(Incoming::Event { event, .. }) = heard {
            news.event = Some(event);
        }
        news
    }
}
