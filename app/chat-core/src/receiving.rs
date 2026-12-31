//! What comes in: opened, checked and stored.
use nostr::{Event, PublicKey};
use phantomyard_chat_protocol::crypto::{is_v2, unwrap_nip17, Error, Rumor};
use phantomyard_chat_protocol::envelope::{parse_envelope, Envelope};
use phantomyard_chat_protocol::group_control::rumor_instant;

use crate::messages::{self, tag, views, written_at, Message, State};
use crate::relays::Packet;
use crate::sending::{early, edit};
use crate::store::{Answer, Row, Statement, Value};
use crate::{reactions, Core, Outside, Write};

const AHEAD_MS: u64 = 3 * 24 * 3_600_000;

pub(crate) enum After {
    /// Was this envelope handled before?
    LookedUp(Box<Event>),
    /// Which message a tick is for that names it by the id in its text envelope.
    Tick { envelope: String, tick: Tick },
}

pub(crate) struct Tick {
    from: String,
    state: State,
}

/// Everyone who is a contact now, and what they are.
pub(crate) fn people() -> Statement {
    Statement::new(
        "SELECT id, coalesce(kind, '') FROM contact
         WHERE json_extract(entry, '$.deleted') IS NOT 1",
        [],
    )
}

fn handled(envelope: &str) -> Statement {
    Statement::new(
        "INSERT INTO handled (event) VALUES (?1) ON CONFLICT DO NOTHING",
        [envelope.into()],
    )
}

impl Core {
    /// Takes over the contacts, at the start and after every change to them: today's
    /// app writes to us in envelopes that only open with the sender's public key.
    pub(crate) fn read_people(&mut self, rows: &[Row]) {
        let person = |row: &Row| Some((row.text(0).ok()?.into(), row.text(1).ok()?.into()));
        self.people = rows.iter().filter_map(person).collect();
        self.v2.clear();
        let others = self.people.keys().filter_map(|id| self.reader(id));
        for key in others.chain([self.keys.public_key()]) {
            // It fails for something that is no key, and nobody can write with that.
            let _ = self.v2.warm(&key);
        }
    }

    /// Relays send everything again at every connection, and several send the same,
    /// so first look whether this one is known. Opening it is the expensive part.
    pub(crate) fn envelope(&mut self, event: Box<Event>, out: &mut Outside) {
        if !self.in_hand.insert(event.id.to_hex()) {
            return;
        }
        let known = Statement::new(
            "SELECT 1 FROM handled WHERE event = ?1",
            [(&*event.id.to_hex()).into()],
        );
        self.submit(vec![known], After::LookedUp(event).into(), out);
    }

    fn open_envelope(&mut self, event: &Event, out: &mut Outside) {
        let envelope = event.id.to_hex();
        let opened = if is_v2(event) {
            self.v2.unwrap(event)
        } else {
            unwrap_nip17(event, &self.keys)
        };
        match opened {
            Ok(rumor) if self.is_admitted(&rumor, out) => {
                if self.is_open(&self.chat_of(&rumor)) {
                    self.take_in(envelope, rumor, out);
                } else {
                    self.later.push_back((envelope, rumor));
                }
            }
            // It may be from someone who is a contact later.
            Err(Error::NoMatchingKey) => self.unread(envelope, out),
            Ok(_) | Err(_) => {
                let batch = vec![handled(&envelope)];
                self.keep(Write::new(envelope, batch), out);
            }
        }
    }

    /// Remembers an envelope that cannot be read yet, to ask for it again.
    fn unread(&mut self, envelope: String, out: &mut Outside) {
        let save = Statement::new(
            "INSERT INTO unread (event) VALUES (?1) ON CONFLICT DO NOTHING",
            [(&*envelope).into()],
        );
        self.keep(Write::new(envelope, vec![save]), out);
    }

    /// The one place that decides whether anything of this may be stored or shown.
    /// Part 4 adds here who may write (MSG-046, DEL-020).
    fn is_admitted(&self, rumor: &Rumor, out: &Outside) -> bool {
        rumor_instant(rumor) <= out.clock.now_ms() + AHEAD_MS
    }

    /// The id of the direct chat it is in: that of the other person.
    fn chat_of(&self, rumor: &Rumor) -> String {
        if rumor.pubkey == self.me() {
            tag(rumor, "p").unwrap_or_default().into()
        } else {
            rumor.pubkey.clone()
        }
    }

    /// Stores what is in an envelope. What a later part will handle is left alone
    /// and not marked as handled.
    pub(crate) fn take_in(&mut self, envelope: String, rumor: Rumor, out: &mut Outside) {
        let chat = self.chat_of(&rumor);
        let later = ["group", "control"]
            .iter()
            .any(|t| tag(&rumor, t).is_some());
        if rumor.kind != 14 || later || self.reader(&chat).is_none() {
            return self.unread(envelope, out);
        }
        let at = written_at(&rumor);
        let content = parse_envelope(&rumor.content);
        if let Some(kind) = tag(&rumor, "receipt-type") {
            let state = match kind {
                "delivery" => State::Delivered,
                "read" => State::Read,
                _ => return self.done(envelope, None, "", Vec::new(), out),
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
            _ => match reactions::read(&rumor.content) {
                Some((id, emoji, on)) => {
                    let save = reactions::save(&id, &chat, &rumor.pubkey, &emoji, on, at);
                    self.done(envelope, Some(vec![save]), &id, Vec::new(), out);
                }
                None => self.unread(envelope, out),
            },
        }
    }

    fn take_in_text(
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
        let receipt = self.reader(&message.chat).filter(|_| !own);
        let receipt = receipt.map(|to| self.receipt(&to, &message.id, "delivery", out));
        let batch = message.save(rumor, message.written_at).to_vec();
        let packets = receipt.into_iter().collect();
        self.done(envelope, Some(batch), &message.id, packets, out);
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
        Packet::new(self.rumor(to, String::new(), &tags, now), *to)
    }

    fn tick(&mut self, envelope: String, message: &str, tick: Tick, out: &mut Outside) {
        // The id this app puts in a text envelope: the time of writing.
        if let Ok(written_at) = message.parse::<i64>() {
            let find = Statement::new(
                "SELECT id FROM message WHERE chat = ?1 AND written_at = ?2 AND state IS NOT NULL",
                [(&*tick.from).into(), written_at.into()],
            );
            return self.submit(vec![find], After::Tick { envelope, tick }.into(), out);
        }
        let rank = Value::from(tick.state as i64);
        let from = Value::from(&*tick.from);
        let update = Statement::new(
            "UPDATE message SET state = ?3 WHERE id = ?1 AND chat = ?2 AND state < ?3 RETURNING 1",
            [message.into(), from.clone(), rank.clone()],
        );
        let kept = early(
            "tick",
            &tick.from,
            [message.into(), from, rank, Value::Null, Value::Null],
        );
        self.done(envelope, Some(vec![update, kept]), message, Vec::new(), out);
    }

    /// Keeps `batch`, which is about the message `id`, together with the note that
    /// the envelope needs no second look.
    fn done(
        &mut self,
        envelope: String,
        batch: Option<Vec<Statement>>,
        id: &str,
        packets: Vec<Packet>,
        out: &mut Outside,
    ) {
        let mut batch = batch.unwrap_or_default();
        batch.push(handled(&envelope));
        batch.extend(packets.iter().map(|packet| packet.save(id, None)));
        batch.extend(views(&[id], id));
        let mut write = Write::new(envelope, batch);
        write.packets = packets;
        self.keep(write, out);
    }

    pub(crate) fn receiving_stored(&mut self, after: After, answer: Answer, out: &mut Outside) {
        match (after, answer) {
            (After::LookedUp(event), Ok(rows)) if !rows[0].is_empty() => {
                self.in_hand.remove(&event.id.to_hex());
            }
            // Also when the look failed: better a second look than a lost message.
            (After::LookedUp(event), _) => self.open_envelope(&event, out),
            (After::Tick { envelope, tick }, Ok(rows)) => {
                let id = rows[0].first().and_then(|row| row.text(0).ok());
                match id {
                    Some(id) => self.tick(envelope, id, tick, out),
                    None => self.done(envelope, None, "", Vec::new(), out),
                }
            }
            (After::Tick { envelope, .. }, Err(_)) => {
                self.in_hand.remove(&envelope);
            }
        }
    }
}

impl From<After> for crate::After {
    fn from(after: After) -> Self {
        messages::After::Receiving(after).into()
    }
}
