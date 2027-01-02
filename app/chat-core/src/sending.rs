//! What a person does with messages: send, try again, change and react.
use nostr::PublicKey;
use phantomyard_chat_protocol::crypto::{envelope, Rumor};
use phantomyard_chat_protocol::envelope::{parse_envelope, Envelope};
use phantomyard_chat_protocol::text::{is_space, trim};
use serde_json::json;

use crate::messages::{self, folded, position, tag, views, Message, State};
use crate::people::Role;
use crate::relays::Packet;
use crate::store::{Answer, Statement, Value};
use crate::{groups, reactions, Change, Core, Held, Outside, Then, Write};

/// In characters. A longer text goes out as several messages (MSG-006).
const LONGEST: usize = 4096;

pub(crate) enum After {
    Sent {
        chat: String,
        /// What was in the box, to know a second press by.
        text: String,
        ids: Vec<String>,
        packets: Vec<Packet>,
        /// Goes out once, and is only kept in here. With the connection there was.
        secret: Option<(Box<Packet>, u64)>,
    },
    Retry,
    /// The message to do something with was looked up.
    Found(String, Act),
    Done(Vec<Packet>),
}

pub(crate) enum Act {
    Edit(String),
    React { emoji: String, on: bool },
    Retry,
}

/// The name and value in `/secret NAME value`, as a phantom reads it.
fn secret(text: &str) -> Option<(&str, &str)> {
    fn word(text: &str) -> (&str, &str) {
        let text = trim(text);
        text.split_at(text.find(is_space).unwrap_or(text.len()))
    }
    let (command, rest) = word(text);
    let command = command.split('@').next()?;
    let (name, value) = word(rest);
    command
        .eq_ignore_ascii_case("/secret")
        .then_some((name, trim(value)))
}

/// Changes a text if `sender` wrote it in this chat, within 48 hours, and it was not changed
/// later than this. Without the message, the edit is kept for it.
pub(crate) fn edit(id: &str, chat: &str, sender: &str, text: &str, at: i64) -> [Statement; 4] {
    let values = [
        id.into(),
        sender.into(),
        at.into(),
        text.into(),
        folded(text),
    ];
    let in_chat = [values.clone().into(), vec![chat.into()]].concat();
    let change = Statement::new(
        "UPDATE message SET text = ?4, folded = ?5, edited_at = ?3
         WHERE id = ?1 AND chat = ?6 AND sender = ?2 AND ?3 <= written_at + 172800000
           AND (edited_at IS NULL OR (edited_at, text) < (?3, ?4))
         RETURNING 1",
        in_chat,
    );
    let [hidden, waiting] = no_old_words(chat);
    [change, early("edit", chat, values), hidden, waiting]
}

/// Nothing keeps the words from before an edit, wherever it is kept. What came from the writer
/// takes only what the writer said.
pub(crate) fn no_old_words(chat: &str) -> [Statement; 2] {
    let new = |sql| Statement::new(sql, [chat.into()]);
    [
        new(
            "UPDATE outside SET text = new.text, folded = new.folded, edited_at = new.at
             FROM (SELECT old.rowid AS number, e.text, e.folded, max(e.at) AS at
                 FROM outside AS old JOIN edited AS e USING (id, chat, sender)
                 WHERE chat = ?1 AND (given_by IS NULL) <= is_own AND e.at > coalesce(edited_at, 0)
                     AND NOT (is_own AND e.at > written_at + 172800000)
                 GROUP BY old.rowid) AS new
             WHERE outside.rowid = number",
        ),
        new(
            "UPDATE early SET text = new.text, folded = new.folded, rank = new.at
             FROM (SELECT id, sender, text, folded, max(at) AS at FROM edited
                 WHERE chat = ?1 AND NOT is_own GROUP BY id, sender) AS new
             WHERE message = id AND chat = ?1 AND what = 'edit' AND early.sender = new.sender
                 AND rank < at",
        ),
    ]
}

/// Keeps a tick or an edit until its message comes from the writer. `values`: message, sender,
/// rank, text and folded text.
pub(crate) fn early(what: &'static str, chat: &str, values: [Value; 5]) -> Statement {
    let last = [what.into(), chat.into()];
    let values: Vec<Value> = values.into_iter().chain(last).collect();
    Statement::new(
        "INSERT INTO early (message, what, sender, rank, text, folded, chat)
         SELECT ?1, ?6, ?2, ?3, ?4, ?5, ?7
         WHERE NOT EXISTS (SELECT 1 FROM message WHERE id = ?1 AND given_by IS NULL)
           AND NOT EXISTS (SELECT 1 FROM deleted
               WHERE what = 'message' AND id = ?1 AND (chat = ?7 OR ?6 = 'tick' AND EXISTS (
                   SELECT 1 FROM member WHERE chat = deleted.chat AND id = ?2)))
           AND NOT EXISTS (SELECT 1 FROM deleted
               WHERE what = 'chat' AND id = ?7 AND ?6 = 'edit' AND at >= ?3)
         ON CONFLICT DO UPDATE SET rank = excluded.rank, text = excluded.text,
             folded = excluded.folded
         WHERE (excluded.rank, excluded.text) > (rank, text)",
        values,
    )
}

impl Core {
    pub(crate) fn failed(&mut self, reason: &str) {
        self.changes.push(Change::Failed(reason.into()));
    }

    pub(crate) fn send(
        &mut self,
        chat: String,
        text: String,
        reply_to: Option<String>,
        out: &mut Outside,
    ) {
        let Some(readers) = self.readers(&chat) else {
            return self.failed("this chat cannot be written to");
        };
        let in_group = self.rooms.contains_key(&chat);
        if let Some((name, value)) = secret(&text) {
            match self.people.person(&chat).role {
                _ if in_group => {
                    return self.failed("not sent: give a secret to a phantom in your own chat");
                }
                Some(Role::Human) => {}
                Some(_) if value.is_empty() => {
                    return self.failed("write it as: /secret NAME value");
                }
                Some(_) => return self.send_secret(readers[0], name, value, out),
                // Sent as a text it would be kept, sent as a secret a person would
                // never see it.
                _ => return self.failed("not sent: it is not known if this contact is a phantom"),
            }
        }
        if self.is_saving(&chat, &text) {
            return;
        }
        let (mut batch, mut packets, mut ids) = (Vec::new(), Vec::new(), Vec::new());
        let awaited = readers.iter().filter(|_| in_group);
        let awaited: Vec<String> = awaited.map(PublicKey::to_hex).collect();
        let mut sent_at = None;
        let mut rest = &*text;
        while !rest.is_empty() {
            let end = rest.char_indices().nth(LONGEST).map_or(rest.len(), |c| c.0);
            let (part, after) = rest.split_at(end);
            rest = after;
            let now = self.next_time(out);
            let answered = reply_to.as_deref().filter(|_| ids.is_empty());
            let content = match parse_envelope(part) {
                _ if in_group => groups::text(part, answered, now).to_string(),
                Envelope::Plain(text) => text,
                // It looks like one of our own envelopes, so it goes in one. A
                // phantom confirms by the id in there and not at all without one.
                _ => json!({"type": "text", "content": part, "id": now.to_string()}).to_string(),
            };
            let answers = ["e", answered.unwrap_or_default(), "", "reply"];
            let tags: &[&[&str]] = match answered {
                _ if in_group => &[&["group", &chat]],
                Some(_) => &[&answers],
                None => &[],
            };
            let rumor = self.rumor(&readers, content, tags, now);
            let message = Message::new(&rumor, &chat, part.into(), Some(State::Sending));
            let sent_at = *sent_at.get_or_insert(message.written_at);
            batch.extend(message.save(position(&rumor), sent_at, &awaited, None));
            self.changes.push(Change::Message(message));
            ids.push(rumor.id.clone());
            let id = rumor.id.clone();
            packets.extend(self.packets(rumor, &readers, &id));
        }
        if ids.is_empty() {
            return;
        }
        batch.extend(packets.iter().map(|packet| packet.save(None)));
        let all: Vec<&str> = ids.iter().map(String::as_str).collect();
        batch.extend(views(&all, all[0]));
        let after = After::Sent {
            chat: chat.clone(),
            text: text.clone(),
            ids,
            packets,
            secret: None,
        };
        self.submit(batch, after.into(), out);
        self.name_task(&chat, &text, out);
    }

    /// For these people and for the own other devices.
    pub(crate) fn packets(&self, rumor: Rumor, to: &[PublicKey], about: &str) -> Vec<Packet> {
        let readers = to.iter().copied().chain([self.keys.public_key()]);
        readers
            .map(|reader| Packet::new(rumor.clone(), reader, about))
            .collect()
    }

    /// Whether the store has not answered to the same text in the same chat: then
    /// this is a second press.
    fn is_saving(&self, to: &str, what: &str) -> bool {
        self.waiting.values().any(|after| match after {
            crate::After::Message(messages::After::Sending(After::Sent { chat, text, .. })) => {
                chat == to && text == what
            }
            _ => false,
        })
    }

    fn send_secret(&mut self, reader: PublicKey, name: &str, value: &str, out: &mut Outside) {
        let (chat, text) = (reader.to_hex(), format!("/secret {name} ••••••"));
        if self.is_saving(&chat, &text) {
            return;
        }
        let Some(connection) = self.relays.connection() else {
            return self.failed("the secret was not sent: no connection. Send it again later");
        };
        let now = self.next_time(out);
        // The id of the message is stored. Without something random in it, a short
        // value could be found by trying.
        let mut id = [0; 16];
        out.random.fill_bytes(&mut id);
        let content = json!({
            "id": format!("{:032x}", u128::from_be_bytes(id)), "from": self.me(), "to": chat,
            "type": "vault-secret", "timestamp": now,
            "content": json!({"name": name, "value": value}).to_string(),
        });
        let rumor = self.rumor(&[reader], content.to_string(), &[], now);
        if envelope(&mut out.random, &rumor, &self.keys, &reader, now).is_err() {
            return self.failed("this secret is too long to send");
        }
        let message = Message::new(&rumor, &chat, text.clone(), Some(State::Sending));
        let mut batch = message.save(position(&rumor), message.written_at, &[], None);
        batch.extend(views(&[&rumor.id], &rumor.id));
        self.changes.push(Change::Message(message));
        let ids = vec![rumor.id.clone()];
        let packet = Packet::new(rumor, reader, &ids[0]).secret(self.now);
        let after = After::Sent {
            chat,
            text,
            ids,
            packets: Vec::new(),
            secret: Some((Box::new(packet), connection)),
        };
        self.submit(batch, after.into(), out);
    }

    /// Sends a message again that has failed.
    fn retry(&mut self, id: String, out: &mut Outside) {
        let mut batch = vec![
            Statement::new(
                "UPDATE message SET state = iif(
                     EXISTS (SELECT 1 FROM outgoing WHERE id = ?1), 0, -1)
                 WHERE id = ?1 AND state = -1 RETURNING state",
                [(&*id).into()],
            ),
            Statement::new(
                "SELECT reader, event, about, 0 FROM outgoing WHERE id = ?1",
                [(&*id).into()],
            ),
        ];
        batch.extend(views(&[&id], &id));
        self.submit(batch, After::Retry.into(), out);
    }

    /// Changes an own text, puts a reaction on any message or takes it off, or tries
    /// again to send one. First looks which chat it is in.
    pub(crate) fn act(&mut self, id: String, act: Act, out: &mut Outside) {
        if let Act::Edit(text) = &act {
            // Splitting would need a second bubble, and a secret is never kept.
            let fits = (1..=LONGEST).contains(&text.chars().count());
            if !fits || secret(text).is_some() {
                return self.failed("the message cannot be changed to this");
            }
        }
        let find = Statement::new(
            "SELECT chat, written_at FROM message WHERE id = ?1",
            [(&*id).into()],
        );
        self.submit(vec![find], After::Found(id, act).into(), out);
    }

    fn found_to_act(&mut self, id: String, act: Act, answer: Answer, out: &mut Outside) {
        let found = answer.and_then(|rows| match rows[0].first() {
            Some(row) => Ok(Some((row.text(0)?.to_owned(), row.integer(1)?))),
            None => Ok(None),
        });
        let (chat, written_at) = match found {
            Ok(Some(found)) => found,
            Ok(None) => return self.failed("this message is not there any more"),
            Err(error) => return self.failed(&error.0),
        };
        if self.changing.contains(&chat) {
            return self.held.push((chat, Held::Act(id, act)));
        }
        let Some(readers) = self.readers(&chat) else {
            return self.failed("this chat cannot be written to");
        };
        let in_group = self.rooms.contains_key(&chat);
        let (me, now) = (self.me(), self.next_time(out));
        let changed: [&[&str]; 1] = [&["phantomchat-edit", &id]];
        let (mut batch, content, tags, edited) = match act {
            Act::Retry => return self.retry(id, out),
            Act::Edit(text) if in_group => {
                let content = json!({
                    "type": "group_edit_message", "targetEventId": id, "newText": text,
                    "editedAt": now / 1000,
                });
                let batch = edit(&id, &chat, &me, &text, now as i64).to_vec();
                (batch, content, &[][..], Some(now))
            }
            Act::Edit(text) => {
                let content = json!({
                    "id": id, "from": me, "to": chat, "type": "text", "content": text,
                    "timestamp": written_at / 1000 * 1000, "editedAt": now / 1000,
                });
                let batch = edit(&id, &chat, &me, &text, now as i64).to_vec();
                (batch, content, &changed[..], Some(now))
            }
            Act::React { emoji, on } => {
                let mut content = reactions::content(&id, &emoji, on);
                if in_group {
                    content["type"] = "group_reaction".into();
                    content["createdAt"] = (now / 1000).into();
                }
                let save = reactions::save(&id, &chat, &me, &emoji, on, now as i64);
                (vec![save], content, &[][..], None)
            }
        };
        let rumor = if in_group {
            self.group_control(&chat, &readers, content, now)
        } else {
            self.rumor(&readers, content.to_string(), tags, now)
        };
        let packets = self.packets(rumor, &readers, &id);
        batch.extend(packets.iter().map(|packet| packet.save(edited)));
        batch.extend(views(&[&id], &id));
        self.submit(batch, After::Done(packets).into(), out);
    }

    pub(crate) fn sending_stored(&mut self, after: After, answer: Answer, out: &mut Outside) {
        match (after, answer) {
            (
                After::Sent {
                    packets, secret, ..
                },
                Ok(rows),
            ) if !rows[0].is_empty() => {
                self.show(&rows, packets, out);
                if let Some((secret, connection)) = secret {
                    let left = self.relays.send_once(*secret, connection, self.now, out);
                    if let Some(secret) = left {
                        self.gave_up(&secret, out);
                    }
                }
            }
            // Not saved, or refused because the chat was deleted later than this.
            (After::Sent { ids, .. }, _) => {
                let gone = ids.into_iter().map(|id| Change::NotSent { id });
                self.changes.extend(gone);
            }
            (After::Retry, Ok(rows)) => {
                let state = rows[0].first().and_then(|row| row.integer(0).ok());
                if state == Some(State::Failed as i64) {
                    return self.failed("this is not kept, so write it again");
                }
                if self.show(&rows, Vec::new(), out) {
                    self.relays.read_packets(&rows[1], self.now);
                }
            }
            (After::Found(id, act), answer) => self.found_to_act(id, act, answer, out),
            (After::Done(packets), Ok(rows)) => {
                if !self.show(&rows, packets, out) {
                    self.failed("this message can no longer be changed");
                }
            }
            (After::Retry | After::Done(_), Err(error)) => self.failed(&error.0),
        }
    }

    /// A relay has the packet for this reader. The copy for the own devices sets no
    /// tick, unless there is nobody else.
    pub(crate) fn confirmed(&mut self, packet: Packet, out: &mut Outside) {
        let id = &packet.event.id;
        if packet.is_older() {
            return self.older_done(&packet, out);
        }
        let mut batch = vec![packet.taken()];
        if packet.reader != self.keys.public_key() || tag(&packet.event, "p").is_none() {
            let sent = [(&**id).into(), (State::Sent as i64).into()];
            // It may have gone out of sight since.
            batch.push(Statement::new(
                "UPDATE outside SET state = ?2 WHERE id = ?1 AND state < ?2",
                sent.clone(),
            ));
            let sent = Statement::new(
                "UPDATE message SET state = ?2 WHERE id = ?1 AND state < ?2 RETURNING 1",
                sent,
            );
            batch.insert(0, sent);
        }
        batch.extend(views(&[id], id));
        let mut write = Write::new(format!("{id} {}", packet.reader), batch);
        // In a group nobody knows who of them runs an app that confirms (GRP-009).
        if packet.is_stored() && tag(&packet.event, "group").is_none() {
            write.then = Then::Repeat(Box::new(packet));
        }
        self.keep(write, out);
    }

    /// No relay took it. Of a repeat that means nothing, but it was the last.
    pub(crate) fn gave_up(&mut self, packet: &Packet, out: &mut Outside) {
        let id = &packet.event.id;
        if packet.reader == self.keys.public_key() {
            return;
        }
        let failed = Statement::new(
            "UPDATE message SET state = -1 WHERE id = ?1 AND state = 0 RETURNING 1",
            [(&**id).into()],
        );
        let mut batch = vec![failed];
        batch.extend((!packet.is_stored()).then(|| packet.remove()));
        batch.extend(views(&[id], id));
        self.keep(Write::new(format!("{id} failed"), batch), out);
    }
}

impl From<After> for crate::After {
    fn from(after: After) -> Self {
        messages::After::Sending(after).into()
    }
}
