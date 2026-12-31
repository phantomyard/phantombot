//! Sending, receiving and showing messages. So far: a text in a direct chat.
use nostr::{Event, PublicKey};
use phantomyard_chat_protocol::crypto::{create_rumor, envelope, unwrap_nip17, Rumor};
use phantomyard_chat_protocol::envelope::{parse_envelope, Envelope};
use phantomyard_chat_protocol::group_control::rumor_instant;
use phantomyard_chat_protocol::numbers::message_position;

use crate::relays;
use crate::store::{Answer, Row, Statement, StoreError, Value};
use crate::{Change, Core, Outside};

/// How far an own message got. It only moves forward.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum State {
    Failed = -1,
    Sending = 0,
    Sent = 1,
    Delivered = 2,
    Read = 3,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    /// The id both sides agree on.
    pub id: String,
    pub chat: String,
    pub sender: String,
    pub written_at: i64,
    pub text: String,
    /// `None` for a message from someone else.
    pub state: Option<State>,
}

/// Where a message stands in its chat: by time, and by id within one millisecond.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Place {
    pub written_at: i64,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Chat {
    pub id: String,
    pub last: Option<Message>,
}

pub(crate) enum After {
    Sent {
        id: String,
        packets: Vec<relays::Packet>,
    },
    /// Was this envelope handled before?
    LookedUp(Box<Event>),
    Received(Message),
    Confirmed {
        number: u64,
        packet: relays::Packet,
    },
    History {
        chat: String,
    },
}

const PAGE: i64 = 50;

pub(crate) fn chats() -> Statement {
    Statement::new(
        "SELECT chat.id, last.id, last.chat, last.sender, last.written_at, last.text, last.state
         FROM chat LEFT JOIN message AS last ON last.id = (
             SELECT id FROM message WHERE message.chat = chat.id
             ORDER BY written_at DESC, id DESC LIMIT 1)
         ORDER BY last.written_at DESC, chat.id",
        [],
    )
}

pub(crate) fn chat_list(rows: &[Row]) -> Change {
    let chat = |row: &Row| {
        let id = row.text(0).ok()?.to_owned();
        let last = Message::read(&row.0[1..]).ok();
        Some(Chat { id, last })
    };
    Change::Chats(rows.iter().filter_map(chat).collect())
}

impl Message {
    fn read(columns: &[Value]) -> Result<Self, StoreError> {
        let row = Row(columns.to_vec());
        let state = match row.integer(5).ok() {
            None => None,
            Some(-1) => Some(State::Failed),
            Some(0) => Some(State::Sending),
            Some(1) => Some(State::Sent),
            Some(2) => Some(State::Delivered),
            Some(_) => Some(State::Read),
        };
        Ok(Self {
            id: row.text(0)?.into(),
            chat: row.text(1)?.into(),
            sender: row.text(2)?.into(),
            written_at: row.integer(3)?,
            text: row.text(4)?.into(),
            state,
        })
    }

    /// Saves it unless it is there already or was deleted, in one step with that
    /// check. Two statements; the first returns a row only when it was new.
    fn save(&self, position: i64) -> [Statement; 2] {
        let state = self.state.map_or(Value::Null, |s| Value::Integer(s as i64));
        let insert = Statement::new(
            "INSERT INTO message (id, chat, sender, written_at, text, state, position)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7
             WHERE NOT EXISTS (SELECT 1 FROM deleted WHERE what = 'message' AND id = ?1)
               AND NOT EXISTS (SELECT 1 FROM deleted WHERE what = 'chat' AND id = ?2 AND at >= ?4)
             ON CONFLICT DO NOTHING RETURNING 1",
            [
                (&*self.id).into(),
                (&*self.chat).into(),
                (&*self.sender).into(),
                self.written_at.into(),
                (&*self.text).into(),
                state,
                position.into(),
            ],
        );
        let list = Statement::new(
            "INSERT INTO chat (id) SELECT chat FROM message WHERE id = ?1 ON CONFLICT DO NOTHING",
            [(&*self.id).into()],
        );
        [insert, list]
    }
}

/// A place in a direct chat, for a read position.
fn position(rumor: &Rumor) -> i64 {
    let label = rumor
        .tags
        .iter()
        .find(|tag| tag.len() > 1 && tag[0] == "ms");
    let ms = label.and_then(|tag| tag[1].parse().ok());
    message_position(rumor.created_at, ms, &rumor.id)
}

/// The text to show, if this is a text in a direct chat at all. What other parts
/// will handle is left alone and not marked as handled.
fn direct_text(rumor: &Rumor) -> Option<String> {
    let other = ["group", "control", "receipt-type", "phantomchat-edit"];
    let named = |tag: &Vec<String>| tag.first().is_some_and(|name| other.contains(&&**name));
    if rumor.kind != 14 || rumor.tags.iter().any(named) {
        return None;
    }
    match parse_envelope(&rumor.content) {
        Envelope::Plain(text) | Envelope::Text { content: text, .. } => Some(text),
        _ => None,
    }
}

impl Core {
    pub(crate) fn send(&mut self, chat: String, text: String, out: &mut Outside) {
        let me = self.keys.public_key();
        let reader = PublicKey::from_hex(&chat).ok().filter(|key| *key != me);
        // Two messages of one millisecond would stand in the order of their ids.
        let now = out.clock.now_ms().max(self.last_written + 1);
        let tags = vec![vec!["p".into(), chat.clone()]];
        let rumor = create_rumor(&self.keys, text, tags, now);
        let (Some(reader), Ok(rumor)) = (reader, rumor) else {
            let reason = "this chat cannot be written to";
            return self.changes.push(Change::Failed(reason.into()));
        };
        // Else it would wait for ever: no later attempt can do better. Its copy for
        // the own devices is just as long.
        if envelope(&mut out.random, &rumor, &self.keys, &reader, now).is_err() {
            let reason = "this message is too long to send";
            return self.changes.push(Change::Failed(reason.into()));
        }
        self.last_written = now;
        let message = Message {
            id: rumor.id.clone(),
            chat,
            sender: rumor.pubkey.clone(),
            written_at: now as i64,
            text: rumor.content.clone(),
            state: Some(State::Sending),
        };
        let mut batch = message.save(position(&rumor)).to_vec();
        self.changes.push(Change::Message(message));
        let packets = [reader, me].map(|reader| relays::Packet::new(rumor.clone(), reader));
        batch.extend(packets.iter().map(relays::Packet::save));
        let (id, packets) = (rumor.id, packets.into());
        self.submit(batch, After::Sent { id, packets }.into(), out);
    }

    pub(crate) fn history(&mut self, chat: String, before: Option<Place>, out: &mut Outside) {
        let before = before.unwrap_or(Place {
            written_at: i64::MAX,
            id: String::new(),
        });
        let page = Statement::new(
            "SELECT id, chat, sender, written_at, text, state FROM message
             WHERE chat = ?1 AND (written_at, id) < (?2, ?3)
             ORDER BY written_at DESC, id DESC LIMIT ?4",
            [
                (&*chat).into(),
                before.written_at.into(),
                (&*before.id).into(),
                PAGE.into(),
            ],
        );
        self.submit(vec![page], After::History { chat }.into(), out);
    }

    /// Relays send everything again at every connection, so first look whether
    /// this one is known. Opening it is the expensive part.
    pub(crate) fn envelope(&mut self, event: Box<Event>, out: &mut Outside) {
        let known = Statement::new(
            "SELECT 1 FROM handled WHERE event = ?1",
            [(&*event.id.to_hex()).into()],
        );
        self.submit(vec![known], After::LookedUp(event).into(), out);
    }

    fn open(&mut self, event: &Event, out: &mut Outside) {
        let Ok(rumor) = unwrap_nip17(event, &self.keys) else {
            return;
        };
        let Some(text) = direct_text(&rumor) else {
            return;
        };
        let own = rumor.pubkey == self.keys.public_key().to_hex();
        let reader = rumor.tags.iter().find(|tag| tag.len() > 1 && tag[0] == "p");
        let reader = reader.and_then(|tag| PublicKey::from_hex(&tag[1]).ok());
        let chat = match reader {
            Some(reader) if own => reader.to_hex(),
            None if own => return,
            _ => rumor.pubkey.clone(),
        };
        let message = Message {
            id: rumor.id.clone(),
            chat,
            sender: rumor.pubkey.clone(),
            written_at: i64::try_from(rumor_instant(&rumor)).unwrap_or(i64::MAX),
            text,
            // Another device of this account sent it, and a relay has it.
            state: own.then_some(State::Sent),
        };
        let mut batch = message.save(position(&rumor)).to_vec();
        batch.push(Statement::new(
            "INSERT INTO handled (event) VALUES (?1) ON CONFLICT DO NOTHING",
            [(&*event.id.to_hex()).into()],
        ));
        self.submit(batch, After::Received(message).into(), out);
    }

    /// A relay has the packet for this reader. The copy for the own devices sets no
    /// tick.
    pub(crate) fn confirmed(&mut self, number: u64, packet: relays::Packet, out: &mut Outside) {
        let mut batch = vec![packet.remove()];
        if packet.reader != self.keys.public_key() {
            batch.push(Statement::new(
                "UPDATE message SET state = ?2 WHERE id = ?1 AND state < ?2 RETURNING 1",
                [(&*packet.event.id).into(), (State::Sent as i64).into()],
            ));
        }
        self.submit(batch, After::Confirmed { number, packet }.into(), out);
    }

    pub(crate) fn message_stored(&mut self, after: After, answer: Answer, out: &mut Outside) {
        match (after, answer) {
            (After::Sent { packets, .. }, Ok(rows)) if !rows[0].is_empty() => {
                self.relays.add(packets, out.clock.now_ms());
            }
            // Not saved, or refused because the chat was deleted later than this.
            (After::Sent { id, .. }, _) => self.changes.push(Change::NotSent { id }),
            (After::LookedUp(_), Ok(rows)) if !rows[0].is_empty() => {}
            // Also when the look failed: better a second look than a lost message.
            (After::LookedUp(event), _) => self.open(&event, out),
            (After::Received(message), Ok(rows)) if !rows[0].is_empty() => {
                self.changes.push(Change::Message(message));
            }
            // No row: it was further already, or this was the copy for the own devices.
            (After::Confirmed { packet, .. }, Ok(rows)) => {
                if rows.get(1).is_some_and(|row| !row.is_empty()) {
                    let (id, state) = (packet.event.id, State::Sent);
                    self.changes.push(Change::State { id, state });
                }
            }
            (After::Confirmed { number, packet }, Err(_)) => {
                self.relays.take_back(number, packet);
            }
            // Known, or not saved: then it is not marked as handled either, and
            // comes in again with the next connection.
            (After::Received(_), _) => {}
            (After::History { chat }, Ok(rows)) => {
                // One damaged message does not hide the others.
                let read = |row: &Row| Message::read(&row.0).ok();
                let messages = rows[0].iter().rev().filter_map(read).collect();
                self.changes.push(Change::History { chat, messages });
            }
            (After::History { .. }, Err(error)) => self.changes.push(Change::Failed(error.0)),
        }
    }
}

impl From<After> for crate::After {
    fn from(after: After) -> Self {
        Self::Message(after)
    }
}
