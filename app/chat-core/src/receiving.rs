//! What comes in: opened, checked and stored.
use nostr::{Event, JsonUtil, PublicKey};
use phantomyard_chat_protocol::crypto::{is_v2, unwrap_nip17, Error, Rumor};
use phantomyard_chat_protocol::envelope::{parse_envelope, Envelope};
use phantomyard_chat_protocol::group_control::rumor_instant;

use crate::history::note_deletes;
use crate::messages::{self, position, tag, views, written_at, Message, State};
use crate::relays::{Packet, AT_ONCE};
use crate::requests;
use crate::sending::{early, edit};
use crate::store::{Answer, Row, Statement, Value};
use crate::{reactions, Core, Held, Outside, Then, Write};

const AHEAD_MS: u64 = 3 * 24 * 3_600_000;
/// How many bytes `unread` has at most, and how many of them are for envelopes that
/// anybody could have sent. Both are explained in `../README.md`.
const UNREAD: i64 = 64_000_000;
const SPARE: i64 = 8_000_000;
/// How many changes to groups may wait from one sender (DEL-064).
const CONTROLS: i64 = 100;

pub(crate) enum After {
    /// Was this envelope seen before?
    LookedUp(Box<Event>),
}

/// A tick that names its message by the id in its text envelope.
pub(crate) struct Tick {
    from: String,
    state: State,
}

/// The chat it is in: the group, or else the other person.
pub(crate) fn chat_of(rumor: &Rumor, me: &str) -> String {
    let other = || match tag(rumor, "p") {
        Some(reader) if rumor.pubkey == me => reader,
        _ => &rumor.pubkey,
    };
    tag(rumor, "group").unwrap_or_else(other).into()
}

pub(crate) fn handled(envelope: &str) -> Statement {
    Statement::new(
        "INSERT INTO handled (event) VALUES (?1) ON CONFLICT DO NOTHING",
        [envelope.into()],
    )
}

impl Core {
    /// Relays send everything again at every connection, and several send the same,
    /// so first look whether this one is known. Opening it is the expensive part, and
    /// for one in `unread` that is up to [`Core::read_again`].
    pub(crate) fn envelope(&mut self, event: Box<Event>, out: &mut Outside) {
        if !self.in_hand.insert(event.id.to_hex()) {
            return;
        }
        let known = Statement::new(
            "SELECT 1 FROM handled WHERE event = ?1 UNION ALL SELECT 1 FROM unread WHERE id = ?1",
            [(&*event.id.to_hex()).into()],
        );
        self.submit(vec![known], After::LookedUp(event).into(), out);
    }

    fn open_envelope(&mut self, event: Box<Event>, out: &mut Outside) {
        let opened = if is_v2(&event) {
            self.v2.unwrap(&event)
        } else {
            unwrap_nip17(&event, &self.keys)
        };
        match opened {
            // This clock may be the wrong one (MSG-045).
            Ok(rumor) if rumor_instant(&rumor) > out.clock.now_ms() + AHEAD_MS => {
                self.unread(&event, true, (None, None), out);
            }
            Ok(rumor) if self.is_open(&chat_of(&rumor, &self.me())) => {
                self.take_in(event, rumor, out);
            }
            Ok(rumor) => self.later.push_back((event, rumor)),
            // It may be from someone who is a contact later.
            Err(Error::NoMatchingKey) => self.unread(&event, true, (None, None), out),
            Err(_) => self.ignore(event.id.to_hex(), out),
        }
    }

    /// It is never looked at again.
    pub(crate) fn ignore(&mut self, envelope: String, out: &mut Outside) {
        let batch = vec![handled(&envelope)];
        self.keep(Write::new(envelope, batch), out);
    }

    /// Keeps an envelope that cannot be read yet, but perhaps with another contact or
    /// a later version of the app. Also the chat it waits for, and who wants to change
    /// that group.
    pub(crate) fn unread(
        &mut self,
        event: &Event,
        spare: bool,
        (chat, control_by): (Option<&str>, Option<&str>),
        out: &mut Outside,
    ) {
        let id = event.id.to_hex();
        let text = |text: Option<&str>| text.map_or(Value::Null, Value::from);
        let save = Statement::new(
            "INSERT INTO unread (id, spare, event, chat, control_by) SELECT ?1, ?2, ?3, ?4, ?5
             WHERE (SELECT count(*) FROM unread WHERE control_by = ?5) < ?6
                 OR EXISTS (SELECT 1 FROM unread WHERE id = ?1)
             ON CONFLICT DO UPDATE SET spare = min(spare, excluded.spare),
                 chat = coalesce(excluded.chat, chat),
                 control_by = coalesce(excluded.control_by, control_by)",
            [
                (&*id).into(),
                i64::from(spare).into(),
                (&*event.as_json()).into(),
                text(chat),
                text(control_by),
                CONTROLS.into(),
            ],
        );
        // Makes room for a tenth, so that this is not needed every time.
        let make_room = Statement::new(
            "DELETE FROM unread WHERE number IN (SELECT number FROM (
                 SELECT number, spare,
                     sum(bytes) OVER (ORDER BY spare, number DESC) AS so_far,
                     sum(bytes) OVER (PARTITION BY spare ORDER BY number DESC) AS alike
                 FROM unread INDEXED BY unread_size
                 WHERE (SELECT sum(bytes) > ?1 OR sum(bytes * spare) > ?2
                     FROM unread INDEXED BY unread_size))
             WHERE so_far > ?1 / 10 * 9 OR (spare AND alike > ?2 / 10 * 9))",
            [UNREAD.into(), SPARE.into()],
        );
        self.keep(Write::new(id, vec![save, make_room]), out);
    }

    /// Opens what waits for this chat again, or all of it: something has changed that
    /// may make it readable.
    pub(crate) fn read_waiting(&mut self, chat: Option<String>) {
        self.again.insert(chat, 0);
    }

    /// Opens the next few of those, when nothing else is in hand: then all that came
    /// in before is stored.
    pub(crate) fn read_again(&mut self, out: &mut Outside) {
        if !self.in_hand.is_empty() {
            return;
        }
        let Some((chat, after)) = self.again.pop_first() else {
            return;
        };
        let (mut name, most) = ("unread".to_owned(), AT_ONCE as i64);
        let next = match &chat {
            None => Statement::new(
                "SELECT number, event FROM unread WHERE number > ?1 ORDER BY number LIMIT ?2",
                [after.into(), most.into()],
            ),
            Some(chat) => {
                name = format!("unread {chat}");
                Statement::new(
                    "SELECT number, event FROM unread WHERE chat = ?3 AND number > ?1
                     ORDER BY number LIMIT ?2",
                    [after.into(), most.into(), (&**chat).into()],
                )
            }
        };
        let mut write = Write::new(name, vec![next]);
        write.then = Then::Open(chat);
        self.keep(write, out);
    }

    pub(crate) fn open_again(&mut self, chat: Option<String>, rows: &[Row], out: &mut Outside) {
        for row in rows {
            let Ok(number) = row.integer(0) else {
                continue;
            };
            let event = row.text(1).ok().and_then(|e| Event::from_json(e).ok());
            // A relay sends it at this moment, and hears that it is known.
            if event
                .as_ref()
                .is_some_and(|e| self.in_hand.contains(&e.id.to_hex()))
            {
                self.again.entry(chat).or_insert(number - 1);
                return;
            }
            if let Some(event) = event {
                self.in_hand.insert(event.id.to_hex());
                self.open_envelope(event.into(), out);
            }
        }
        if let Some(number) = rows.last().and_then(|row| row.integer(0).ok()) {
            self.again.entry(chat).or_insert(number);
        }
    }

    /// Stores what is in an envelope. This is the one place that decides whether anything
    /// of it may be: who wrote it, and where (MSG-046, DEL-020). For groups it goes on in
    /// [`Core::take_in_group`].
    pub(crate) fn take_in(&mut self, event: Box<Event>, rumor: Rumor, out: &mut Outside) {
        let me = self.me();
        let (chat, own) = (chat_of(&rumor, &me), rumor.pubkey == me);
        let is_request = tag(&rumor, requests::TAG).is_some();
        let about = is_request.then(|| requests::group(&rumor)).flatten();
        // What becomes of them is being saved now.
        let about = [Some(chat.clone()), Some(rumor.pubkey.clone()), about];
        let mut about = about.into_iter().flatten();
        if let Some(busy) = about.find(|id| self.changing.contains(id)) {
            return self.held.push((busy, Held::Envelope(event, rumor)));
        }
        let envelope = event.id.to_hex();
        if rumor.kind == 14 && tag(&rumor, "group").is_some() {
            return self.take_in_group(&event, &rumor, chat, out);
        }
        let receipt = tag(&rumor, "receipt-type");
        let is_known = self.people.is_contact(&chat)
            || receipt.is_some() && self.rooms.values().any(|room| room.state.has(&chat));
        if self.people.is_blocked(&chat) && !own && !is_known {
            return self.ignore(envelope, out);
        }
        // Another device of this account may know them already.
        let later = rumor.kind != 14 || tag(&rumor, "control").is_some() && !is_request;
        if !is_known || later {
            return self.unread(&event, !own && !is_known, (Some(&chat), None), out);
        }
        if is_request {
            self.ignore(envelope, out);
            return self.request(&rumor, out);
        }
        let at = written_at(&rumor);
        let content = parse_envelope(&rumor.content);
        if let Some(kind) = receipt {
            let state = match kind {
                "delivery" => State::Delivered,
                "read" => State::Read,
                _ => return self.ignore(envelope, out),
            };
            let message = tag(&rumor, "e").unwrap_or_default();
            let tick = Tick { from: chat, state };
            return self.tick(envelope, message, tick, out);
        }
        match (tag(&rumor, "phantomchat-edit"), content) {
            (Some(id), Envelope::Plain(text) | Envelope::Text { content: text, .. }) => {
                let batch = edit(id, &chat, &rumor.pubkey, &text, at).to_vec();
                self.done(envelope, Some(batch), id, Vec::new(), out);
            }
            (None, Envelope::Plain(text) | Envelope::Text { content: text, .. }) => {
                self.take_in_text(envelope, &rumor, chat, text, out);
            }
            (_, Envelope::Delete { message_ids }) => {
                self.take_in_delete(envelope, message_ids, (&chat, &rumor.pubkey, 1), None, out);
            }
            _ => match reactions::read(&rumor.content) {
                Some((id, emoji, on)) => {
                    let save = reactions::save(&id, &chat, &rumor.pubkey, &emoji, on, at);
                    self.done(envelope, Some(vec![save]), &id, Vec::new(), out);
                }
                None => self.unread(&event, false, (Some(&chat), None), out),
            },
        }
    }

    pub(crate) fn take_in_text(
        &mut self,
        envelope: String,
        rumor: &Rumor,
        chat: String,
        text: String,
        out: &mut Outside,
    ) {
        let own = rumor.pubkey == self.me();
        // An answer to it stands below it, also when this clock is a bit behind.
        if rumor_instant(rumor) <= out.clock.now_ms() + 1_000 {
            self.last_written = self.last_written.max(rumor_instant(rumor));
        }
        // Another device of this account sent it, and a relay has it.
        let message = Message::new(rumor, &chat, text, own.then_some(State::Sent));
        // Also for one that was here already: the sender may have missed the first.
        let receipt = self.reader(&rumor.pubkey);
        let receipt = receipt.map(|to| self.receipt(&to, &message.id, "delivery", out));
        // Of these a trigger takes who is or was in the group: this may come right behind the news.
        let named = rumor
            .tags
            .iter()
            .filter(|tag| own && tag.len() > 1 && tag[0] == "p");
        let readers = named.map(|tag| tag[1].clone());
        let readers: Vec<String> = readers.filter(|who| *who != rumor.pubkey).collect();
        let mut batch = message.save(position(rumor), message.written_at, &readers, None);
        batch.splice(
            1..1,
            self.note_behind(rumor, &message.chat, &message.id, out),
        );
        let now = self.next_time(out);
        if let Some(room) = self.rooms.get(&message.chat) {
            // Its writer deleted it, and we heard that first. Others may have it and not know that.
            batch.push(Statement::new(
                "INSERT INTO deleted (what, id, chat, at, writer, maker, made, told)
                 SELECT 'message', message, chat, ?3, sender, sender, rank, text FROM early
                 WHERE message = ?1 AND what = 'delete' AND chat = ?2 AND sender = ?4
                 ON CONFLICT DO NOTHING",
                [
                    (&*message.id).into(),
                    (&*message.chat).into(),
                    (now as i64).into(),
                    (&*message.sender).into(),
                ],
            ));
            batch.push(note_deletes(room, now, self.began, false));
        }
        // It may take the place of one that was out of sight, for which something waits.
        let waits = "SELECT reader, event, about, 0 FROM outgoing WHERE about = ?1
             AND EXISTS (SELECT 1 FROM message WHERE id = ?1 AND state IS NULL)";
        batch.insert(1, Statement::new(waits, [(&*message.id).into()]));
        let packets = receipt.into_iter().collect();
        let write = Write {
            then: Then::Back,
            ..self.noted(envelope, batch, &message.id, packets)
        };
        self.keep(write, out);
    }

    pub(crate) fn receipt(
        &mut self,
        to: &PublicKey,
        id: &str,
        kind: &str,
        out: &Outside,
    ) -> Packet {
        let now = self.next_time(out);
        let tags: [&[&str]; 2] = [&["e", id], &["receipt-type", kind]];
        Packet::new(self.rumor(&[*to], String::new(), &tags, now), *to, id)
    }

    fn tick(&mut self, envelope: String, message: &str, tick: Tick, out: &mut Outside) {
        // The id this app puts in a text envelope: the time of writing.
        if let Ok(written_at) = message.parse::<i64>() {
            let find = Statement::new(
                "SELECT id FROM message WHERE chat = ?1 AND written_at = ?2 AND state IS NOT NULL
                 UNION ALL SELECT message FROM unconfirmed WHERE reader = ?1
                     AND (SELECT written_at FROM message WHERE id = unconfirmed.message) = ?2",
                [(&*tick.from).into(), written_at.into()],
            );
            let mut write = Write::new(envelope, vec![find]);
            write.then = Then::Tick(tick);
            return self.keep(write, out);
        }
        let rank = Value::from(tick.state as i64);
        let from = Value::from(&*tick.from);
        // In a group they are the last one, or not yet (GRP-009).
        let update = Statement::new(
            "UPDATE message SET state = iif(chat = ?2, ?3, 2)
             WHERE id = ?1 AND state < iif(chat = ?2, ?3, 2) AND (chat = ?2 OR
                 EXISTS (SELECT 1 FROM unconfirmed WHERE message = ?1 AND reader = ?2)
                 AND NOT EXISTS (SELECT 1 FROM awaits WHERE message = ?1 AND reader != ?2))
             RETURNING 1",
            [message.into(), from.clone(), rank.clone()],
        );
        let has = Statement::new(
            "UPDATE unconfirmed SET has = 1 WHERE message = ?1 AND reader = ?2",
            [message.into(), from.clone()],
        );
        let all_have = Statement::new(
            "DELETE FROM unconfirmed WHERE message = ?1
                 AND EXISTS (SELECT 1 FROM message WHERE id = ?1 AND state > 1)",
            [message.into()],
        );
        let kept = early(
            "tick",
            &tick.from,
            [message.into(), from, rank, Value::Null, Value::Null],
        );
        let batch = vec![update, has, all_have, kept];
        self.done(envelope, Some(batch), message, Vec::new(), out);
    }

    /// Keeps `batch`, which is about the message `id`, together with the note that
    /// the envelope needs no second look.
    pub(crate) fn done(
        &mut self,
        envelope: String,
        batch: Option<Vec<Statement>>,
        id: &str,
        packets: Vec<Packet>,
        out: &mut Outside,
    ) {
        let write = self.noted(envelope, batch.unwrap_or_default(), id, packets);
        self.keep(write, out);
    }

    fn noted(
        &self,
        envelope: String,
        mut batch: Vec<Statement>,
        id: &str,
        packets: Vec<Packet>,
    ) -> Write {
        batch.push(handled(&envelope));
        batch.extend(packets.iter().map(|packet| packet.save(None)));
        batch.extend(views(&[id], id));
        let mut write = Write::new(envelope, batch);
        write.packets = packets;
        write
    }

    pub(crate) fn tick_found(
        &mut self,
        envelope: String,
        tick: Tick,
        rows: &[Row],
        out: &mut Outside,
    ) {
        match rows.first().and_then(|row| row.text(0).ok()) {
            Some(id) => self.tick(envelope, id, tick, out),
            None => self.done(envelope, None, "", Vec::new(), out),
        }
    }

    pub(crate) fn receiving_stored(&mut self, after: After, answer: Answer, out: &mut Outside) {
        let After::LookedUp(event) = after;
        if answer.is_ok_and(|rows| !rows[0].is_empty()) {
            self.in_hand.remove(&event.id.to_hex());
        } else {
            // Also when the look failed: better a second look than a lost message.
            self.open_envelope(event, out);
        }
    }
}

impl From<After> for crate::After {
    fn from(after: After) -> Self {
        messages::After::Receiving(after).into()
    }
}
