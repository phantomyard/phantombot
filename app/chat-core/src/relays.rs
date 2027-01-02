//! The conversation with every relay, and what still has to reach one. When there
//! is a connection is in `connect.rs`, what is fetched over it in `catch_up.rs`.
use std::collections::{BTreeMap, BTreeSet};

use nostr::{Event, EventId, Filter, Keys, Kind, PublicKey, RelayUrl, Timestamp};
use phantomyard_chat_protocol::crypto::{envelope, Rumor};
use phantomyard_chat_protocol::group_control::rumor_instant;
use phantomyard_chat_protocol::relay::{Conversation, Heard, Incoming, Progress, Publication};
use phantomyard_chat_protocol::relay_health::RelayHealthTracker;
use serde_json::{json, Value as Json};

use crate::catch_up::Look;
use crate::connect::{host, Hidden, Link, Network, POLL};
use crate::messages::tag;
use crate::store::{Row, Statement, StoreError, Value};
use crate::{Change, Outside};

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
/// If the other device does not confirm, a message goes out again 8, 20 and 45
/// seconds after the first relay had it (MSG-022).
const REPEAT_AFTER_MS: u64 = 8_000;
const THEN_AFTER_MS: &[u64] = &[12_000, 25_000];
/// How long a relay gets to store what it took before we ask for it.
const CHECK_AFTER: u64 = 2_000;
const HOUR: u64 = 3_600_000;
/// In seconds, as the dates of envelopes are.
pub(crate) const DAY: u64 = 24 * 3_600;

/// The names of our subscriptions. Only the first two stay open.
const INBOX: &str = "inbox";
const PEOPLE: &str = "people";
pub(crate) const LOOK: &str = "look";
pub(crate) const OLDER: [&str; 2] = ["older 1", "older 2"];
const CHECK: &str = "check";

/// The wait after so many earlier attempts.
pub(crate) fn wait_ms(attempts: u32) -> u64 {
    AGAIN_MS << attempts.min(6)
}

/// An event for one reader that no relay has confirmed yet.
#[derive(Clone)]
pub(crate) struct Packet {
    pub(crate) event: Rumor,
    pub(crate) reader: PublicKey,
    /// The message it is, changes or confirms. Empty if it goes out whatever becomes of
    /// any message: a change to a group, or a delete.
    pub(crate) about: String,
    /// Older messages for a new member: which. It is in the store as that, and `event`
    /// says nothing until it goes out ([`crate::Core::read_older`]).
    older: Option<Vec<String>>,
    /// Closed already, so that not even this device can read it: `event` is then the envelope. It was
    /// signed for some days, because who was offline asks only for what has a date of these days:
    /// each date in seconds, with its id and signature.
    sealed: Vec<(u64, String, String)>,
    /// The notes (`older.number`) that this attempt is about.
    pub(crate) notes: Vec<i64>,
    course: Course,
    /// With a connection, and with the whole wait after it.
    attempts: u32,
    next_at: u64,
}

#[derive(Clone, Copy, PartialEq)]
enum Course {
    /// Goes out until a relay has it, and is stored until then.
    Stored,
    /// Goes out once more, and again after each of these waits, whatever a relay says.
    Repeat(&'static [u64]),
    /// Goes out once, by [`Relays::send_once`].
    Secret,
}

impl Packet {
    pub(crate) fn new(event: Rumor, reader: PublicKey, about: &str) -> Self {
        Self {
            event,
            reader,
            about: about.into(),
            older: None,
            sealed: Vec::new(),
            notes: Vec::new(),
            course: Course::Stored,
            attempts: 0,
            next_at: 0,
        }
    }

    pub(crate) fn older(self, ids: Vec<String>) -> Self {
        let older = Some(ids);
        Self { older, ..self }
    }

    /// An envelope that goes out as it is, in the one of these that has the date of then.
    pub(crate) fn sealed(events: &[Event], reader: PublicKey) -> Option<Self> {
        let first = serde_json::to_value(events.first()?).ok()?;
        let signed = events.iter().map(|event| {
            let at = event.created_at.as_secs();
            (at, event.id.to_hex(), event.sig.to_string())
        });
        Some(Self {
            sealed: signed.collect(),
            ..Self::new(serde_json::from_value(first).ok()?, reader, "")
        })
    }

    /// The closed envelope with the last date that is not after this, in milliseconds. None if that
    /// is over: see [`crate::deletes::forget_outside`].
    fn closed(&self, now: u64) -> Option<Event> {
        let now = now / 1000;
        let last = self.sealed.iter().rfind(|(at, ..)| *at <= now);
        let (at, id, sig) = last.or(self.sealed.first())?;
        let mut event = json!(self.event);
        (event["created_at"], event["id"], event["sig"]) = (json!(at), json!(id), json!(sig));
        let is_old = at + DAY < now;
        serde_json::from_value(event).ok().filter(|_| !is_old)
    }

    pub(crate) fn is_older(&self) -> bool {
        self.older.is_some()
    }

    pub(crate) fn repeat(self, now: u64) -> Self {
        Self {
            course: Course::Repeat(THEN_AFTER_MS),
            attempts: 0,
            next_at: now + REPEAT_AFTER_MS,
            ..self
        }
    }

    /// Whether it tells the other person that something was read.
    pub(crate) fn tells_read(&self) -> bool {
        tag(&self.event, "receipt-type") == Some("read")
    }

    pub(crate) fn is_about_a_message(&self) -> bool {
        !self.about.is_empty() || self.is_older()
    }

    pub(crate) fn secret(self, now: u64) -> Self {
        Self {
            course: Course::Secret,
            next_at: now,
            ..self
        }
    }

    /// Not a receipt or a repeat: those send themselves. And not older messages that no relay
    /// takes: it does not stay connected for those.
    pub(crate) fn is_from_person(&self) -> bool {
        let itself = matches!(self.course, Course::Repeat(_)) || self.is_rare();
        !itself && tag(&self.event, "receipt-type").is_none()
    }

    /// Older messages for a new member never fail. After so many attempts they have one
    /// every hour and one with each connection, while the app is visible.
    fn is_rare(&self) -> bool {
        self.is_older() && self.attempts >= HOPELESS_ATTEMPTS
    }

    /// Whether to stay connected in the background for it. A receipt gets one
    /// attempt with its wait for each look.
    pub(crate) fn holds(&self) -> bool {
        self.is_from_person() || (self.is_stored() && self.attempts < 2)
    }

    pub(crate) fn is_stored(&self) -> bool {
        self.course == Course::Stored
    }

    /// Comes in the batch after what it is about, for an edit the one of the time
    /// `edited`. Saves nothing, and returns no row, if that was refused.
    pub(crate) fn save(&self, edited: Option<u64>) -> Statement {
        if let Some(ids) = &self.older {
            return Statement::new(
                "INSERT OR REPLACE INTO older (chat, reader, message, at)
                 SELECT chat, ?2, id, ?4 FROM message
                 WHERE chat = ?1 AND id IN (SELECT value FROM json_each(?3)) RETURNING 1",
                [
                    tag(&self.event, "group").unwrap_or_default().into(),
                    (&*self.reader.to_hex()).into(),
                    (&*json!(ids).to_string()).into(),
                    (rumor_instant(&self.event) as i64).into(),
                ],
            );
        }
        let mut event = json!(self.event);
        if !self.sealed.is_empty() {
            event["sealed"] = json!(self.sealed);
        }
        let event = event.to_string();
        Statement::new(
            "INSERT INTO outgoing (id, reader, event, about)
             SELECT ?1, ?2, ?3, ?4 WHERE ?4 = '' OR EXISTS (
                 SELECT 1 FROM message WHERE id = ?4 AND (?5 IS NULL OR edited_at = ?5))
             ON CONFLICT DO NOTHING RETURNING 1",
            [
                (&*self.event.id).into(),
                (&*self.reader.to_hex()).into(),
                (&*event).into(),
                (&*self.about).into(),
                edited.map_or(Value::Null, |at| (at as i64).into()),
            ],
        )
    }

    pub(crate) fn remove(&self) -> Statement {
        if self.is_older() {
            // If a note has a later date now, we were not the admin at the first one, as we know since:
            // they did not take it.
            return Statement::new(
                "DELETE FROM older WHERE number IN (SELECT value FROM json_each(?1)) AND at <= ?2",
                [
                    (&*json!(self.notes).to_string()).into(),
                    (rumor_instant(&self.event) as i64).into(),
                ],
            );
        }
        Statement::new(
            "DELETE FROM outgoing WHERE id = ?1 AND reader = ?2",
            [(&*self.event.id).into(), (&*self.reader.to_hex()).into()],
        )
    }

    /// A relay took it. In a direct chat it stays until the other device confirms it, or the
    /// last repeat (MSG-022).
    pub(crate) fn taken(&self) -> Statement {
        if !self.is_stored() {
            return self.remove();
        }
        Statement::new(
            "DELETE FROM outgoing WHERE id = ?1 AND reader = ?2 AND NOT EXISTS (
                 SELECT 1 FROM message WHERE id = ?1 AND chat = ?2 AND state = 1)",
            [(&*self.event.id).into(), (&*self.reader.to_hex()).into()],
        )
    }

    fn read(row: &Row, now: u64) -> Result<Self, StoreError> {
        let damaged = |_| StoreError("a waiting event cannot be read".into());
        let event: Json = serde_json::from_str(row.text(1)?).map_err(damaged)?;
        let sealed = serde_json::from_value(event["sealed"].clone()).unwrap_or_default();
        let event = serde_json::from_value(event).map_err(damaged)?;
        let reader = PublicKey::from_hex(row.text(0)?);
        let reader = reader.map_err(|_| StoreError("a waiting event has no reader".into()))?;
        let packet = Self {
            sealed,
            ..Self::new(event, reader, row.text(2)?)
        };
        Ok(match row.integer(3)? {
            0 => packet,
            _ => packet.repeat(now),
        })
    }

    /// Whether to stop trying. `date` is what the clock says: only that compares with
    /// the date of the message.
    fn is_over(&self, now: u64, date: u64) -> bool {
        let written = self.event.created_at.saturating_mul(1000);
        let hopeless = self.attempts >= HOPELESS_ATTEMPTS && date > written + HOPELESS_MS;
        self.next_at <= now
            && if self.is_stored() {
                hopeless && !self.is_older()
            } else {
                self.attempts > 0
            }
    }
}

/// All that waits, and whether a relay took it already, except what has failed: that waits for "try again". And except what is
/// about a message that is out of sight, or is for who is not in the group. With `back`, only
/// what is about the messages of this group that are in `message` again, and not yet out of
/// `outside`, or is for these people, who are in it again.
pub(crate) fn outgoing(back: Option<(&str, &[String])>) -> Statement {
    Statement::new(
        "SELECT reader, event, about, EXISTS (SELECT 1 FROM message AS m
                 WHERE m.id = outgoing.id AND chat = reader AND state = 1)
             FROM outgoing WHERE NOT EXISTS (
             SELECT 1 FROM message WHERE message.id = outgoing.id AND state = -1)
             AND (about = '' OR EXISTS (SELECT 1 FROM message AS m WHERE m.id = about
                 AND (length(m.chat) = 64
                     OR EXISTS (SELECT 1 FROM member WHERE chat = m.chat AND id = reader))))
             AND (?1 IS NULL OR about IN (SELECT id FROM outside WHERE chat = ?1)
                 OR reader IN (SELECT value FROM json_each(?2))
                     AND about IN (SELECT id FROM message WHERE chat = ?1))
         ORDER BY number",
        [
            back.map_or(Value::Null, |(group, _)| group.into()),
            back.map_or(Value::Null, |(_, who)| (&*json!(who).to_string()).into()),
        ],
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

pub(crate) struct Relay {
    pub(crate) conversation: Conversation,
    pub(crate) link: Link,
    /// Since when the link is what it is.
    pub(crate) since: u64,
    /// Failed attempts in a row.
    pub(crate) failures: u32,
    pub(crate) heard_at: u64,

    /// When we last asked what is new, or got a part of the answer.
    pub(crate) asked_at: u64,
    pub(crate) answered: bool,
    /// Questions in a row without an answer.
    misses: u32,
    /// How long the last answer on this connection took.
    pub(crate) answer_ms: Option<u64>,

    /// Everything that reached the relay before this moment is in, except for what is
    /// in `full` and what was given up. Seconds.
    pub(crate) reached: Option<u64>,
    /// What the store has of that.
    pub(crate) saved: u64,
    /// The seconds with more envelopes than the relay gives at once. And the first of
    /// those that there was no room for any more.
    pub(crate) full: BTreeSet<u64>,
    pub(crate) given_up: Option<u64>,
    pub(crate) look: Option<Look>,
    /// The name of the last question for a look.
    pub(crate) question: &'static str,
    /// Has a look ended on this connection?
    pub(crate) looked: bool,
    /// When the last look for blurred dates began, and whether the live feed was
    /// away since. That counts from when it is back: what comes later, it brings.
    pub(crate) wide_at: Option<u64>,
    pub(crate) gap: bool,

    /// When to ask for the live feed that the relay ended, and how often it did.
    feed_at: Option<u64>,
    feed_ends: u32,

    /// Our own copies that it took, and the ones we are asking for now.
    taken: Vec<EventId>,
    checking: BTreeSet<EventId>,
    pub(crate) check_at: Option<u64>,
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

impl Relay {
    fn new(url: &str, keys: &Keys, inbox: &Filter) -> Option<Self> {
        let mut conversation = Conversation::new(url, keys.clone()).ok()?;
        let feed = conversation.request(INBOX, vec![live(inbox)]).ok()?;
        conversation.subscribed(feed).ok()?;
        Some(Self {
            conversation,
            link: Link::Closed,
            since: 0,
            failures: 0,
            heard_at: 0,
            asked_at: 0,
            answered: false,
            misses: 0,
            answer_ms: None,
            reached: None,
            full: BTreeSet::new(),
            given_up: None,
            saved: 0,
            look: None,
            question: LOOK,
            looked: false,
            wide_at: None,
            gap: false,
            feed_at: None,
            feed_ends: 0,
            taken: Vec::new(),
            checking: BTreeSet::new(),
            check_at: None,
            unanswered: BTreeMap::new(),
        })
    }

    pub(crate) fn is_open(&self) -> bool {
        matches!(self.link, Link::Open(_))
    }

    pub(crate) fn request(&mut self, url: &str, id: &str, filter: Filter, out: &mut Outside) {
        // It cannot fail: the names are ours, and there are six.
        if let Ok(request) = self.conversation.request(id, vec![filter]) {
            out.sockets.send(url, request.frame().to_string());
            let _ = self.conversation.subscribed(request);
        }
    }

    /// Asks for what these people say about themselves, now and at every connection.
    fn follow(&mut self, url: &str, people: &[PublicKey], out: &mut Outside) {
        let filter = Filter::new().kind(Kind::Metadata).authors(people.to_vec());
        if people.is_empty() {
            self.conversation.unsubscribe(PEOPLE);
        } else if self.is_open() {
            self.request(url, PEOPLE, filter, out);
        } else if let Ok(request) = self.conversation.request(PEOPLE, vec![filter]) {
            let _ = self.conversation.subscribed(request);
        }
    }

    /// Forgets what belonged to a connection that is gone.
    pub(crate) fn unplug(&mut self, now: u64) {
        self.link = Link::Closed;
        self.since = now;
        self.looked = false;
        self.answer_ms = None;
        self.feed_at = None;
        self.taken.clear();
        self.checking.clear();
        self.check_at = None;
        self.unanswered.clear();
        for id in [self.question, CHECK] {
            self.conversation.unsubscribe(id);
        }
        self.question = LOOK;
    }
}

/// With a limit the relay does not repeat the past, and only that: what comes in
/// from now on has no limit. Not 0, which some relays may read as "all".
fn live(inbox: &Filter) -> Filter {
    inbox.clone().limit(1)
}

#[derive(Default)]
pub(crate) struct News {
    pub(crate) event: Option<Box<Event>>,
    /// What this relay has now. It is never sent again.
    pub(crate) confirmed: Vec<Packet>,
}

pub(crate) struct Relays {
    keys: Keys,
    pub(crate) inbox: Filter,
    /// Whose profiles to ask for.
    people: Vec<PublicKey>,
    /// The list that came with the app.
    shipped: String,
    pub(crate) relays: BTreeMap<String, Relay>,
    health: RelayHealthTracker,
    /// Oldest first.
    pub(crate) packets: BTreeMap<u64, Packet>,
    numbers: u64,
    /// Older messages for a new member that are due. The text has to be read first.
    pub(crate) to_read: Vec<(u64, Packet)>,
    /// How many times the last connection went away, and whether there was one when
    /// we last counted.
    losses: u64,
    was_connected: bool,

    pub(crate) online: bool,
    pub(crate) hidden: Option<Hidden>,
    /// The next connection starts no sooner.
    pub(crate) next_open: u64,
    /// So many relays failed together that it must be our own network.
    pub(crate) outage: bool,
    /// Has a relay given all it had since the app was opened?
    pub(crate) synced: bool,
    /// Since when no relay works, and what the screen says about it.
    pub(crate) broken_since: Option<u64>,
    pub(crate) shown: Network,
    /// For the log, until there is a connection and a message.
    pub(crate) woke_at: [Option<u64>; 2],

    /// For the screen and the log.
    pub(crate) changes: Vec<Change>,
    /// To be written, each under its name.
    pub(crate) saves: Vec<(String, Vec<Statement>)>,
}

/// The secure relay addresses among these, each once.
fn addresses<'a>(urls: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut good = Vec::new();
    for url in urls.filter_map(|url| RelayUrl::parse(url).ok()) {
        let url = url.as_str_without_trailing_slash().to_owned();
        if url.starts_with("wss://") && !good.contains(&url) {
            good.push(url);
        }
    }
    good
}

/// Reads a list in the form in which it is published.
fn published(text: &str) -> Option<Vec<String>> {
    let list: Json = serde_json::from_str(text).ok()?;
    let urls = addresses(list["relays"].as_array()?.iter().filter_map(Json::as_str));
    (!urls.is_empty()).then_some(urls)
}

fn list(urls: &[String]) -> String {
    json!({ "relays": urls }).to_string()
}

impl Relays {
    pub(crate) fn new(keys: &Keys, urls: &[&str]) -> Option<Self> {
        let urls = addresses(urls.iter().copied());
        let mut health = RelayHealthTracker::new(Vec::new());
        health.quarantine_ms = (HOUR, 6 * HOUR);
        let mut relays = Self {
            keys: keys.clone(),
            inbox: Filter::new().kind(Kind::GiftWrap).pubkey(keys.public_key()),
            people: Vec::new(),
            shipped: list(&urls),
            relays: BTreeMap::new(),
            health,
            packets: BTreeMap::new(),
            numbers: 0,
            to_read: Vec::new(),
            losses: 0,
            was_connected: false,
            online: true,
            hidden: None,
            next_open: 0,
            outage: false,
            synced: false,
            broken_since: None,
            shown: Network::Fine,
            woke_at: [None; 2],
            changes: Vec::new(),
            saves: Vec::new(),
        };
        relays.replace(urls);
        (!relays.relays.is_empty()).then_some(relays)
    }

    /// What [`Self::read`] needs from the store.
    pub(crate) fn stored(&self) -> [Statement; 3] {
        [
            outgoing(None),
            // A list from before an update does not win from the one in the update.
            Statement::new(
                "SELECT relays FROM relay_list WHERE shipped = ?1",
                [(&*self.shipped).into()],
            ),
            Relay::places(),
        ]
    }

    /// Takes over what an earlier run left.
    pub(crate) fn read(&mut self, rows: &[Vec<Row>], now: u64) {
        self.read_packets(&rows[0], now);
        if let Some(urls) = rows[1].first().and_then(|row| published(row.text(0).ok()?)) {
            self.replace(urls);
        }
        for row in &rows[2] {
            let relay = row.text(0).ok().and_then(|url| self.relays.get_mut(url));
            if let Some(relay) = relay {
                relay.read_place(row);
            }
        }
    }

    /// Takes over packets that the store kept, except those that are here.
    pub(crate) fn read_packets(&mut self, rows: &[Row], now: u64) {
        // One damaged row does not hold up the others.
        let packets = rows.iter().filter_map(|row| Packet::read(row, now).ok());
        let is_new = |new: &Packet| {
            let mut here = self.packets.values();
            !here.any(|p| p.event.id == new.event.id && p.reader == new.reader)
        };
        let packets = packets.filter(is_new).collect();
        self.add(packets, now);
    }

    /// Takes the list as it is published. Without any good address it changes nothing.
    pub(crate) fn new_list(&mut self, text: &str, out: &mut Outside) {
        let Some(urls) = published(text) else {
            return self.log("the published list of relays cannot be used".into());
        };
        if urls.len() == self.relays.len() && urls.iter().all(|u| self.relays.contains_key(u)) {
            return;
        }
        self.log(format!("a new list of {} relays", urls.len()));
        let new = list(&urls);
        let save = vec![
            Statement::new("DELETE FROM relay_list", []),
            Statement::new(
                "INSERT INTO relay_list (shipped, relays) VALUES (?1, ?2)",
                [(&*self.shipped).into(), (&*new).into()],
            ),
        ];
        self.saves.push((new, save));
        for (url, relay) in &self.relays {
            if relay.link != Link::Closed && !urls.contains(url) {
                out.sockets.close(url);
            }
        }
        self.replace(urls);
        for (url, relay) in &mut self.relays {
            relay.follow(url, &self.people, out);
        }
    }

    pub(crate) fn follow(&mut self, people: Vec<PublicKey>, out: &mut Outside) {
        if self.people != people {
            self.people = people;
            for (url, relay) in &mut self.relays {
                relay.follow(url, &self.people, out);
            }
        }
    }

    fn replace(&mut self, urls: Vec<String>) {
        self.relays.retain(|url, _| urls.contains(url));
        for url in &urls {
            if !self.relays.contains_key(url) {
                let relay = Relay::new(url, &self.keys, &self.inbox);
                self.relays.extend(relay.map(|relay| (url.clone(), relay)));
            }
        }
        self.health.set_relays(urls);
    }

    pub(crate) fn log(&mut self, line: String) {
        self.changes.push(Change::Log(line));
    }

    pub(crate) fn add(&mut self, packets: Vec<Packet>, now: u64) {
        for packet in packets {
            let same = |p: &Packet| {
                let group = |p: &Packet| tag(&p.event, "group").map(str::to_owned);
                p.is_older() && p.reader == packet.reader && group(p) == group(&packet)
            };
            // One for each new member: it takes all there is for them. This comes with every
            // write, so it must change nothing, not even the connection.
            if packet.is_older() && self.packets.values().any(same) {
                continue;
            }
            if packet.is_from_person() {
                self.open_to_send(now);
            }
            self.numbers += 1;
            let next_at = packet.next_at.max(now);
            let packet = Packet { next_at, ..packet };
            self.packets.insert(self.numbers, packet);
        }
    }

    fn is_connected(&self) -> bool {
        self.relays.values().any(Relay::is_open)
    }

    /// Notices that the last connection has gone, whatever ended it. It has to look
    /// after every input: one may end a connection, and the next may bring another.
    pub(crate) fn count_losses(&mut self) {
        let connected = self.is_connected();
        if std::mem::replace(&mut self.was_connected, connected) && !connected {
            self.losses += 1;
            // Being offline is no attempt.
            let counts = |p: &&mut Packet| p.is_stored() && !p.is_rare();
            for packet in self.packets.values_mut().filter(counts) {
                packet.attempts = 0;
            }
        }
    }

    /// For [`Self::send_once`], if there is a connection at all.
    pub(crate) fn connection(&self) -> Option<u64> {
        self.is_connected().then_some(self.losses)
    }

    /// Sends a secret in this moment, so that it never waits in here. Gives it back
    /// when it is too late: since it was made, all connections went away or the time
    /// for an answer has passed.
    pub(crate) fn send_once(
        &mut self,
        packet: Packet,
        connection: u64,
        now: u64,
        out: &mut Outside,
    ) -> Option<Packet> {
        if now >= packet.next_at + AGAIN_MS || self.connection() != Some(connection) {
            return Some(packet);
        }
        self.add(vec![packet], now);
        self.attempt(self.numbers, now, out);
        None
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
        self.withdraw(|_, p| !p.is_stored() && p.event.id == id);
    }

    /// No packet waits any longer for its next attempt. A repeat does: it waits for
    /// the other device, not for a relay.
    fn all_due(&mut self, now: u64) {
        // A look in the background, every two minutes, is not for the rare ones.
        let looks = self.hidden.is_some();
        let waits = |p: &&mut Packet| p.is_stored() && !(looks && p.is_rare());
        for packet in self.packets.values_mut().filter(waits) {
            packet.next_at = now;
            // This cuts the last wait short, so that attempt does not count.
            packet.attempts = packet.attempts.min(HOPELESS_ATTEMPTS).saturating_sub(1);
        }
    }

    pub(crate) fn clock_went_back(&mut self, ms: u64, now: u64) {
        self.all_due(now);
        // What comes in from now on has a date that seemed to be over.
        for relay in self.relays.values_mut() {
            relay.move_place_back(ms.div_ceil(1000));
        }
    }

    pub(crate) fn connected(&mut self, url: &str, now: u64, out: &mut Outside) {
        let Some(relay) = self.relays.get_mut(url) else {
            return;
        };
        relay.link = Link::Open(relay.conversation.reset());
        relay.since = now;
        relay.feed_ends = 0;
        // Until it has answered once, one miss is enough.
        relay.misses = 1;
        for frame in relay.conversation.replay() {
            out.sockets.send(url, frame.to_string());
        }
        relay.look_after_a_gap(url, &self.inbox, now, out);
        self.all_due(now);
    }

    pub(crate) fn next_wake(&self) -> Option<u64> {
        let open = || self.relays.values().filter(|relay| relay.is_open());
        let connected = self.is_connected();
        let ends = |p: &&Packet| connected || p.attempts > 0 && !p.is_older();
        let packets = self.packets.values().filter(ends);
        let unanswered = open().flat_map(|relay| relay.unanswered.values());
        let questions = open().flat_map(|relay| {
            let times = [Some(relay.asked_at + POLL), relay.feed_at, relay.check_at];
            times.into_iter().flatten()
        });
        packets
            .map(|packet| packet.next_at)
            .chain(unanswered.map(|last| last.packet.next_at))
            .chain(questions)
            .chain(self.next_connection())
            .min()
    }

    /// Returns the packets that no relay took and that are not tried again.
    pub(crate) fn wake(&mut self, now: u64, out: &mut Outside) -> Vec<Packet> {
        self.connect(now, out);
        let mut silent = Vec::new();
        for (url, relay) in self.relays.iter_mut().filter(|(_, r)| r.is_open()) {
            if relay.asked_at + POLL <= now {
                if !relay.answered {
                    relay.misses += 1;
                }
                if relay.misses >= 2 {
                    silent.push(url.clone());
                    continue;
                }
                relay.ask_again(url, &self.inbox, now, out);
            }
            if relay.feed_at.is_some_and(|at| at <= now) {
                relay.feed_at = None;
                relay.gap = true;
                relay.request(url, INBOX, live(&self.inbox), out);
            }
            if relay.check_at.is_some_and(|at| at <= now) {
                relay.check_at = None;
                // It has had its time to answer.
                for _ in std::mem::take(&mut relay.checking) {
                    let before = self.health.is_quarantined(url, now);
                    self.health.record(url, false, now, 1.0);
                    if !before && self.health.is_quarantined(url, now) {
                        let line = "does not keep our messages, and gets none for now";
                        let line = format!("{}: {line}", host(url));
                        self.changes.push(Change::Log(line));
                    }
                }
                if !relay.taken.is_empty() {
                    relay.checking = relay.taken.drain(..).collect();
                    relay.check_at = Some(now + POLL);
                    let filter = self.inbox.clone().ids(relay.checking.iter().copied());
                    relay.request(url, CHECK, filter, out);
                }
            }
        }
        for url in silent {
            out.sockets.close(&url);
            self.lost(&url, "it does not answer", now);
        }
        self.publish(now, out)
    }

    /// Gives every packet that is due to the connected relays, in a new envelope:
    /// a relay does not pass on one that it has already delivered.
    fn publish(&mut self, now: u64, out: &mut Outside) -> Vec<Packet> {
        let date = out.clock.now_ms();
        let over = self.packets.iter().filter(|(_, p)| p.is_over(now, date));
        let over: Vec<u64> = over.map(|(number, _)| *number).collect();
        let over = self.withdraw(|number, _| over.contains(&number));
        let packets = &self.packets;
        for relay in self.relays.values_mut() {
            let wanted = |number: &u64, last: &mut Unanswered| {
                packets.contains_key(number) || last.packet.next_at > now
            };
            relay.unanswered.retain(wanted);
        }
        if !self.is_connected() {
            return over;
        }
        let due = self.packets.iter().filter(|(_, p)| p.next_at <= now);
        for number in due.map(|(n, _)| *n).take(AT_ONCE).collect::<Vec<_>>() {
            self.attempt(number, now, out);
        }
        over
    }

    fn attempt(&mut self, number: u64, now: u64, out: &mut Outside) {
        let Some(packet) = self.packets.get_mut(&number) else {
            return;
        };
        if let Course::Repeat([wait, rest @ ..]) = packet.course {
            packet.next_at = now + wait;
            packet.course = Course::Repeat(rest);
        } else {
            let wait = if packet.is_rare() {
                HOUR
            } else {
                wait_ms(packet.attempts)
            };
            packet.next_at = now + wait;
            packet.attempts += 1;
        }
        let packet = packet.clone();
        if packet.is_older() {
            // Until it is read, a late yes to the last attempt still counts.
            for relay in self.relays.values_mut() {
                if let Some(last) = relay.unanswered.get_mut(&number) {
                    last.packet.next_at = packet.next_at;
                }
            }
            self.to_read.push((number, packet));
        } else {
            self.give(number, &packet, now, out);
        }
    }

    /// The attempt goes on, now that it is known what these older messages say.
    pub(crate) fn give_older(
        &mut self,
        number: u64,
        event: Rumor,
        notes: Vec<i64>,
        now: u64,
        out: &mut Outside,
    ) {
        // Not if it was withdrawn since.
        if let Some(packet) = self.packets.get(&number).cloned() {
            let packet = Packet {
                event,
                notes,
                ..packet
            };
            self.give(number, &packet, now, out);
        }
    }

    fn give(&mut self, number: u64, packet: &Packet, now: u64, out: &mut Outside) {
        let (keys, date) = (&self.keys, out.clock.now_ms());
        let made = if packet.sealed.is_empty() {
            envelope(&mut out.random, &packet.event, keys, &packet.reader, date).ok()
        } else {
            packet.closed(date)
        };
        // It fails for a text that is too long, and `send` keeps those out.
        let Some(event) = made else {
            return;
        };
        // Relays that throw messages away get none, if three others do.
        let good = self.health.publish_targets(now);
        let open = self.relays.iter_mut().filter(|(_, relay)| relay.is_open());
        let mut targets: Vec<_> = open.collect();
        if targets.iter().filter(|(url, _)| good.contains(url)).count() >= 3 {
            targets.retain(|(url, _)| good.contains(url));
        }
        for (url, relay) in targets {
            if let Ok(publication) = relay.conversation.publish(&event) {
                out.sockets.send(url, publication.frame().to_string());
                let before = relay.unanswered.remove(&number);
                let mut envelopes = before.map_or(Vec::new(), |last| last.envelopes);
                if packet.is_older() {
                    // Another attempt may say something else.
                    envelopes.clear();
                }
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

    pub(crate) fn heard(&mut self, url: &str, text: &str, now: u64, out: &mut Outside) -> News {
        let mut news = News::default();
        let Some(relay) = self.relays.get_mut(url) else {
            return news;
        };
        let Link::Open(connection) = relay.link else {
            return news;
        };
        relay.heard_at = now;
        let date = Timestamp::from(out.clock.now_ms() / 1000);
        let Ok((heard, frames)) = relay.conversation.receive(connection, text, date) else {
            // Nothing will come of this connection.
            out.sockets.close(url);
            self.lost(url, "it refuses our sign-in", now);
            return news;
        };
        let mut send = |frame: &Json| out.sockets.send(url, frame.to_string());
        frames.iter().for_each(&mut send);
        let (mut arrived, mut again) = (Vec::new(), Vec::new());
        relay.unanswered.retain(|number, last| {
            let progress = last.publication.heard(&heard, &relay.conversation);
            // Too late is for the next attempt, if there is one: the wake-up is due.
            if progress == Progress::SendAgain && now < last.packet.next_at {
                if !last.packet.is_older() {
                    send(last.publication.frame());
                } else if matches!(heard, Heard::SignedIn) {
                    // The text may be gone since.
                    again.push(*number);
                }
            }
            let yes = match &heard {
                Heard::Answer {
                    event_id,
                    accepted: true,
                    ..
                } if last.envelopes.contains(event_id) => event_id,
                _ => return true,
            };
            // Of older messages it says which, and there may be more.
            let what = Some(&last.packet).filter(|packet| packet.is_older());
            arrived.push((*number, what.cloned()));
            // A relay may keep the other person's copy from us, so our own says
            // whether it really has what it took.
            let own = last.packet.reader == self.keys.public_key();
            if let (true, Ok(id)) = (own, EventId::from_hex(yes)) {
                relay.taken.push(id);
                relay.check_at.get_or_insert(now + CHECK_AFTER);
            }
            false
        });
        // A repeat goes on, unless this was the last.
        let goes_on = |packet: &Packet| !packet.is_stored() && packet.attempts == 0;
        arrived.retain(|(n, _)| self.packets.get(n).is_some_and(|p| !goes_on(p)));
        for number in again {
            if let Some(packet) = self.packets.get_mut(&number) {
                packet.next_at = now;
            }
        }
        let arrived = arrived.into_iter().filter_map(|(n, what)| {
            let packet = self.packets.remove(&n)?;
            Some(what.unwrap_or(packet))
        });
        news.confirmed.extend(arrived);
        let (subscription, event, refused) = match heard {
            Heard::Incoming(Incoming::Event {
                subscription,
                event,
            }) => (subscription, Some(event), false),
            Heard::Incoming(Incoming::Eose(subscription)) => (subscription, None, false),
            Heard::Incoming(Incoming::Closed(subscription)) => (subscription, None, true),
            Heard::SignedIn => {
                // The feed was asked for again already.
                relay.gap |= relay.feed_at.take().is_some();
                return news;
            }
            _ => return news,
        };
        match (&*subscription, &event) {
            (name, _) if name == relay.question => {
                relay.misses = 0;
                let first = !std::mem::replace(&mut relay.answered, true);
                if first && !refused {
                    let answer_ms = relay.answer_ms.replace(now - relay.asked_at);
                    if answer_ms.is_none() {
                        self.works(url, now);
                    }
                }
                if let Some(relay) = self.relays.get_mut(url).filter(|_| !refused) {
                    relay.seen(event.as_deref(), now);
                }
            }
            (CHECK, Some(event)) => {
                if relay.checking.remove(&event.id) {
                    self.health.record(url, true, now, 1.0);
                }
                return news;
            }
            (CHECK, None) => {
                if refused {
                    relay.checking.clear();
                }
                send(&relay.conversation.unsubscribe(CHECK));
                relay.check_at = Some(now);
            }
            (PEOPLE, _) => {
                news.event = event;
                return news;
            }
            (_, None) if refused => {
                // After 5, 10, 20 seconds and so on, at the longest 5 minutes.
                relay.feed_at = Some(now + (5_000 << relay.feed_ends.min(6)).min(300_000));
                relay.feed_ends += 1;
            }
            _ => {}
        }
        if let Some(woke_at) = self.woke_at[1].take_if(|_| event.is_some()) {
            let ms = now - woke_at;
            self.log(format!("first message {ms} ms after waking up"));
        }
        news.event = event;
        news
    }
}
