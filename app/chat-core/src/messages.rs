//! What a message is, how it is stored and how it gets on screen. Sending,
//! receiving, unread, reactions and search have a file each beside this one.
use nostr::PublicKey;
use phantomyard_chat_protocol::crypto::{create_rumor, Rumor};
use phantomyard_chat_protocol::group_control::rumor_instant;
use phantomyard_chat_protocol::numbers::message_position;
use serde_json::{json, Value as Json};

use crate::records::{Entry, Group};
use crate::relays::Packet;
use crate::room::{is_old, UNNAMED};
use crate::store::{Answer, Row, Statement, StoreError, Value};
use crate::{history, receiving, sending, unread, Change, Core, Outside};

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
    pub edited_at: Option<i64>,
    /// The message it answers, by its id.
    pub reply_to: Option<String>,
    /// That message, once it is on this device.
    pub quote: Option<Quote>,
    /// Oldest first.
    pub reactions: Vec<Reaction>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Quote {
    pub sender: String,
    /// With the id, the [`Place`] to go to.
    pub written_at: i64,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct Reaction {
    pub emoji: String,
    pub sender: String,
}

/// Where a message stands in its chat: by time, and by id within one millisecond.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Place {
    pub written_at: i64,
    pub id: String,
}

/// A row in the chat list.
#[derive(Debug, Clone, PartialEq)]
pub struct Chat {
    pub id: String,
    pub last: Option<Message>,
    pub unread: i64,
    /// What gives it its place, below what is pinned: when the last message was written,
    /// or the chat was made.
    pub at: i64,
    pub is_pinned: bool,
    /// Marked as unread by the person.
    pub is_marked: bool,
    /// Muted until this time, if that is still to come.
    pub muted_until: i64,
    /// `None` for a direct chat.
    pub group: Option<GroupInfo>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GroupInfo {
    /// `None` for a task without a name.
    pub name: Option<String>,
    pub is_task: bool,
    pub admin: String,
    /// All of them, by their keys.
    pub members: Vec<String>,
    pub is_archived: bool,
    /// Made by an older app, and so only to read (GRP-084).
    pub is_old: bool,
}

/// Which part of a chat's history. A place need not be that of a message.
#[derive(Debug, Clone, PartialEq)]
pub enum Page {
    Before(Place),
    After(Place),
    /// Both sides of the first message from `from` on. When there is none before
    /// `until`, of the nearest one. For a day: its first moment and the next day's.
    Around {
        from: Place,
        until: i64,
    },
}

pub(crate) enum After {
    Sending(sending::After),
    Receiving(receiving::After),
    Unread(unread::After),
    History {
        chat: String,
        around: Option<(Place, i64)>,
    },
    /// Which search it was: only the last one counts.
    Search(u64),
}

const PAGE: i64 = 50;

/// The columns [`Message::read`] reads, of `m` and the message `q` it answers.
macro_rules! columns {
    () => {
        "m.id, m.chat, m.sender, m.written_at, m.text,
         min(m.state, (SELECT iif(shows_activity, 3, 2) FROM account)),
         m.edited_at, m.reply_to, q.sender, q.written_at, q.text,
         (SELECT json_group_array(json_object('emoji', emoji, 'sender', sender)) FROM (
             SELECT emoji, sender, max(at) AS at, removed FROM reaction
             WHERE message = m.id AND chat = m.chat AND NOT EXISTS (
                 SELECT 1 FROM away WHERE away.chat = reaction.chat AND who = sender
                     AND at >= since AND at < until)
             GROUP BY emoji, sender HAVING removed = 0 ORDER BY at, sender))"
    };
}
macro_rules! messages {
    () => {
        concat!(
            "SELECT ",
            $crate::messages::columns!(),
            " FROM message AS m
             LEFT JOIN message AS q ON q.id = m.reply_to AND q.chat = m.chat "
        )
    };
}
macro_rules! chats {
    () => {
        concat!(
            "SELECT chat.id,
                 (SELECT count(*) FROM message WHERE chat = chat.id AND unread = 1),
                 coalesce(m.written_at, json_extract(g.entry, '$.data.createdAt'),
                     (SELECT json_extract(entry, '$.data.addedAt') FROM contact
                      WHERE id = chat.id), 0) AS at,
                 coalesce(json_extract(g.entry, '$.data.pinnedAt'), pinned_at, 0) > 0 AS pinned,
                 coalesce(json_extract(g.entry, '$.data.unreadMarkAt'), unread_mark_at, 0),
                 coalesce(muted_until, 0), g.entry, ",
            $crate::messages::columns!(),
            " FROM chat LEFT JOIN group_chat AS g ON g.id = chat.id
             LEFT JOIN message AS m ON m.id = (
                 SELECT id FROM message WHERE message.chat = chat.id
                 ORDER BY written_at DESC, id DESC LIMIT 1)
             LEFT JOIN message AS q ON q.id = m.reply_to AND q.chat = m.chat "
        )
    };
}
pub(crate) use {columns, messages};

pub(crate) fn chats() -> Statement {
    Statement::new(
        concat!(chats!(), "ORDER BY pinned DESC, at DESC, chat.id"),
        [],
    )
}

/// The row of one chat.
pub(crate) fn row(chat: &str) -> Statement {
    Statement::new(concat!(chats!(), "WHERE chat.id = ?1"), [chat.into()])
}

pub(crate) fn chat_list(rows: &[Row]) -> Change {
    Change::Chats(rows.iter().filter_map(|row| Chat::read(row).ok()).collect())
}

/// What the screen needs after a write, always the last three statements of the
/// batch: these messages with every answer to them, and the row of the chat that
/// `of` is in. The third is for new members: whatever the write did, it may be that
/// something can go to them now.
pub(crate) fn views(ids: &[&str], of: &str) -> [Statement; 3] {
    let messages = Statement::new(
        concat!(
            messages!(),
            "WHERE m.id IN (SELECT value FROM json_each(?1))
                OR m.reply_to IN (SELECT value FROM json_each(?1))"
        ),
        [(&*json!(ids).to_string()).into()],
    );
    let chat = Statement::new(
        concat!(
            chats!(),
            "WHERE chat.id = (SELECT chat FROM message WHERE id = ?1)"
        ),
        [of.into()],
    );
    [messages, chat, history::waiting()]
}

/// The same after something that is about the chat as a whole.
pub(crate) fn views_in(ids: &[String], chat: &str) -> [Statement; 3] {
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let [messages, _, older] = views(&ids, "");
    [messages, row(chat), older]
}

/// The text in small letters, if SQLite's LIKE needs help with it.
pub(crate) fn folded(text: &str) -> Value {
    let small = text.to_lowercase();
    if small == text.to_ascii_lowercase() {
        Value::Null
    } else {
        Value::Text(small)
    }
}

pub(crate) fn optional(text: Option<&str>) -> Value {
    text.map_or(Value::Null, Value::from)
}

impl Chat {
    pub(crate) fn read(row: &Row) -> Result<Self, StoreError> {
        let entry = row.text(6).ok();
        let entry = entry.and_then(|entry| serde_json::from_str::<Entry<Group>>(entry).ok());
        Ok(Self {
            id: row.text(0)?.into(),
            unread: row.integer(1)?,
            at: row.integer(2)?,
            is_pinned: row.integer(3)? != 0,
            is_marked: row.integer(4)? != 0,
            muted_until: row.integer(5)?,
            group: entry.and_then(|entry| entry.data).map(GroupInfo::new),
            last: Message::read(&row.0[7..]).ok(),
        })
    }
}

impl GroupInfo {
    fn new(group: Group) -> Self {
        let is_task = group.is_task();
        let archived_at = group.unknown.get("archivedAt").and_then(Json::as_i64);
        Self {
            name: Some(group.name).filter(|name| !is_task || name != UNNAMED),
            is_task,
            admin: group.admin_pubkey,
            members: group.members,
            is_archived: archived_at > Some(0),
            is_old: is_old(&group.group_id),
        }
    }
}

impl Message {
    pub(crate) fn new(rumor: &Rumor, chat: &str, text: String, state: Option<State>) -> Self {
        let answers = |tag: &&Vec<String>| {
            tag.len() > 1 && tag[0] == "e" && matches!(tag.get(3).map_or("", |m| m), "" | "reply")
        };
        Self {
            id: rumor.id.clone(),
            chat: chat.into(),
            sender: rumor.pubkey.clone(),
            written_at: written_at(rumor),
            text,
            state,
            edited_at: None,
            reply_to: match tag(rumor, "group") {
                None => rumor.tags.iter().find(answers).map(|tag| tag[1].clone()),
                Some(_) => {
                    let content: Json = serde_json::from_str(&rumor.content).unwrap_or_default();
                    content["replyToRumorId"].as_str().map(str::to_owned)
                }
            },
            quote: None,
            reactions: Vec::new(),
        }
    }

    pub(crate) fn read(columns: &[Value]) -> Result<Self, StoreError> {
        let row = Row(columns.to_vec());
        let state = match row.integer(5).ok() {
            None => None,
            Some(-1) => Some(State::Failed),
            Some(0) => Some(State::Sending),
            Some(1) => Some(State::Sent),
            Some(2) => Some(State::Delivered),
            Some(_) => Some(State::Read),
        };
        let quote = |row: &Row| {
            Some(Quote {
                sender: row.text(8).ok()?.into(),
                written_at: row.integer(9).ok()?,
                text: row.text(10).ok()?.into(),
            })
        };
        Ok(Self {
            id: row.text(0)?.into(),
            chat: row.text(1)?.into(),
            sender: row.text(2)?.into(),
            written_at: row.integer(3)?,
            text: row.text(4)?.into(),
            state,
            edited_at: row.integer(6).ok(),
            reply_to: row.text(7).ok().map(str::to_owned),
            quote: quote(&row),
            reactions: serde_json::from_str(row.text(11)?).unwrap_or_default(),
        })
    }

    /// Saves it unless it is there already or was deleted, in one step with that
    /// check. The first statement returns a row only when it was new; the others
    /// put the chat in the list and use what came before the message. `sent_at` is
    /// the time a delete of the chat is compared with: for a part of a long text
    /// that of the first part, so that all parts are saved or none. `readers` have to
    /// confirm an own message in a group. `given` is who sent on an older message, and
    /// when; such a one counts as read, and so does the writer's own copy after it, unless
    /// it says something else.
    pub(crate) fn save(
        &self,
        position: i64,
        sent_at: i64,
        readers: &[String],
        given: Option<(&str, i64)>,
    ) -> Vec<Statement> {
        let state = self.state.map_or(Value::Null, |s| Value::Integer(s as i64));
        let id = || Vec::from([(&*self.id).into()]);
        let insert = Statement::new(
            "INSERT INTO message
                 (id, chat, sender, written_at, text, state, position, folded, reply_to, unread,
                  given_by, given_at, edited_at)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?6 IS NULL AND ?11 IS NULL AND
                 ?7 > coalesce((SELECT elsewhere FROM read_position WHERE chat = ?2), 0)
                 AND NOT EXISTS (SELECT 1 FROM message WHERE id = ?1 AND chat = ?2 AND sender = ?3
                     AND (text = ?5 OR edited_at IS NOT NULL)), ?11, coalesce(?12,
                 (SELECT given_at FROM message WHERE id = ?1 AND chat = ?2),
                 (SELECT max(given_at) FROM outside WHERE id = ?1 AND chat = ?2)), ?13
             WHERE NOT EXISTS (SELECT 1 FROM deleted
                   WHERE what = 'message' AND id = ?1 AND chat = ?2)
               AND NOT EXISTS (SELECT 1 FROM deleted WHERE what = 'chat' AND id = ?2 AND at >= ?10)
               AND NOT EXISTS (SELECT 1 FROM early WHERE message = ?1 AND what = 'delete'
                   AND chat = ?2 AND (rank = 1 OR sender = ?3))
               AND NOT EXISTS (SELECT 1 FROM deleted_by_admin WHERE message = ?1 AND chat = ?2)
             ON CONFLICT DO NOTHING RETURNING 1",
            [
                (&*self.id).into(),
                (&*self.chat).into(),
                (&*self.sender).into(),
                self.written_at.into(),
                (&*self.text).into(),
                state,
                position.into(),
                folded(&self.text),
                optional(self.reply_to.as_deref()),
                sent_at.into(),
                optional(given.map(|(by, _)| by)),
                given.map_or(Value::Null, |(_, at)| at.into()),
                self.edited_at.map_or(Value::Null, Value::Integer),
            ],
        );
        let list = Statement::new(
            "INSERT INTO chat (id) SELECT chat FROM message WHERE id = ?1 ON CONFLICT DO NOTHING",
            id(),
        );
        let tick = Statement::new(
            "UPDATE message SET state = max(state, early.rank) FROM early
             WHERE message.id = ?1 AND early.message = ?1 AND what = 'tick'
               AND early.sender = message.chat",
            id(),
        );
        let used = Statement::new(
            "DELETE FROM early
             WHERE message = ?1 AND what != 'delete'
                 AND EXISTS (SELECT 1 FROM message WHERE id = ?1 AND given_by IS NULL)",
            id(),
        );
        let mut batch = vec![insert, list, tick];
        if !readers.is_empty() {
            batch.extend(awaited(&self.id, &json!(readers).to_string()));
        }
        batch.push(used);
        batch
    }
}

/// Notes who has not confirmed an own message in a group. It can come twice, and after
/// some of the ticks.
fn awaited(id: &str, readers: &str) -> [Statement; 2] {
    [
        Statement::new(
            "INSERT INTO unconfirmed (message, reader, has)
             SELECT ?1, value, EXISTS (SELECT 1 FROM early
                 WHERE message = ?1 AND what = 'tick' AND sender = value)
             FROM json_each(?2) WHERE EXISTS (SELECT 1 FROM message WHERE id = ?1 AND state < 2)
             ON CONFLICT DO NOTHING",
            [id.into(), readers.into()],
        ),
        Statement::new(
            "UPDATE message SET state = 2 WHERE id = ?1 AND state < 2
                 AND EXISTS (SELECT 1 FROM unconfirmed WHERE message = ?1 AND has = 1)
                 AND NOT EXISTS (SELECT 1 FROM awaits WHERE message = ?1)",
            [id.into()],
        ),
    ]
}

pub(crate) fn written_at(rumor: &Rumor) -> i64 {
    i64::try_from(rumor_instant(rumor)).unwrap_or(i64::MAX)
}

/// A place in a chat, for a read position.
pub(crate) fn position(rumor: &Rumor) -> i64 {
    let ms = tag(rumor, "ms").filter(|_| tag(rumor, "group").is_none());
    let ms = ms.and_then(|ms| ms.parse().ok());
    message_position(rumor.created_at, ms, &rumor.id)
}

/// The values of all tags with this name.
fn tags<'a>(rumor: &'a Rumor, name: &'a str) -> impl Iterator<Item = &'a str> {
    let all = rumor.tags.iter();
    let all = all.filter(move |tag| tag.len() > 1 && tag[0] == name);
    all.map(|tag| &*tag[1])
}

/// Who got this message in a group, if it says so. Today's app writes a change of a group once
/// for each reader, and names only that one. This app says that it names them all.
pub(crate) fn named(rumor: &Rumor) -> Option<Vec<String>> {
    let says_so = tag(rumor, "control").is_none() || tag(rumor, "named") == Some("all");
    let all: Vec<String> = tags(rumor, "p").map(str::to_owned).collect();
    Some(all).filter(|all| says_so && !all.is_empty())
}

/// The value of the first tag with this name.
pub(crate) fn tag<'a>(rumor: &'a Rumor, name: &str) -> Option<&'a str> {
    let tag = rumor
        .tags
        .iter()
        .find(|tag| tag.len() > 1 && tag[0] == name);
    tag.map(|tag| &*tag[1])
}

impl Core {
    pub(crate) fn me(&self) -> String {
        self.keys.public_key().to_hex()
    }

    /// The other person, if this is a direct chat.
    pub(crate) fn reader(&self, chat: &str) -> Option<PublicKey> {
        let reader = PublicKey::from_hex(chat).ok();
        reader.filter(|key| *key != self.keys.public_key())
    }

    /// The time for something this device writes. Two messages of one millisecond
    /// would stand in the order of their ids.
    pub(crate) fn next_time(&mut self, out: &Outside) -> u64 {
        self.last_written = out.clock.now_ms().max(self.last_written + 1);
        self.last_written
    }

    /// Something from this account to these people, and only to them.
    pub(crate) fn rumor(
        &self,
        readers: &[PublicKey],
        content: String,
        tags: &[&[&str]],
        now: u64,
    ) -> Rumor {
        let to = readers.iter().map(|key| vec!["p".into(), key.to_hex()]);
        let tags = tags
            .iter()
            .map(|tag| tag.iter().map(|&part| part.to_owned()).collect());
        let tags = to.chain(tags);
        create_rumor(&self.keys, content, tags.collect(), now).expect("text is always JSON")
    }

    /// Shows what a batch changed and hands over what it saved to be sent. The
    /// batch ends with a [`Packet::save`] for each of `packets` and the [`views`];
    /// its first statement returned a row if it did anything.
    pub(crate) fn show(
        &mut self,
        rows: &[Vec<Row>],
        packets: Vec<Packet>,
        out: &mut Outside,
    ) -> bool {
        let [before @ .., messages, chat, older] = rows else {
            return false;
        };
        let saved = before[before.len() - packets.len()..].iter().zip(packets);
        let saved = saved.filter(|(row, _)| !row.is_empty());
        let saved = saved.map(|(_, packet)| packet);
        // The switch may have gone off while it was being saved.
        let (saved, gone) = saved.partition(|p| self.shows_activity || !p.tells_read());
        self.relays.add(saved, self.now);
        self.older_waits(older);
        self.forget(gone, out);
        if before.first().is_none_or(Vec::is_empty) {
            return false;
        }
        for message in messages.iter().filter_map(|r| Message::read(&r.0).ok()) {
            if message.state >= Some(State::Delivered) {
                self.relays.delivered(&message.id);
            }
            if self.is_open(&message.chat) {
                self.changes.push(Change::Message(message));
            }
        }
        if let Some(mut chat) = chat.first().and_then(|row| Chat::read(row).ok()) {
            // Read only now that it is on screen: the person may have left while
            // it was being saved (MSG-083).
            if chat.unread > 0 && self.is_open(&chat.id) {
                chat.unread = 0;
                self.look_for_unread(chat.id.clone(), false, out);
            }
            self.changes.push(Change::Chat(chat));
        }
        true
    }

    pub(crate) fn show_row(&mut self, rows: Option<&Vec<Row>>) {
        let row = rows.and_then(|rows| Chat::read(rows.first()?).ok());
        self.changes.extend(row.map(Change::Chat));
    }

    /// The newest messages without a `page`.
    pub(crate) fn history(&mut self, chat: String, page: Option<Page>, out: &mut Outside) {
        let end = Place {
            written_at: i64::MAX,
            id: String::new(),
        };
        let (place, older, newer, around) = match page {
            None => (end, PAGE, 0, None),
            Some(Page::Before(place)) => (place, PAGE, 0, None),
            Some(Page::After(place)) => (place, 0, PAGE, None),
            Some(Page::Around { from, until }) => (from.clone(), PAGE, PAGE, Some((from, until))),
        };
        let except = if older == 0 { &*place.id } else { "" };
        let values = |last: Vec<Value>| {
            let place = [
                (&*chat).into(),
                place.written_at.into(),
                (&*place.id).into(),
            ];
            Vec::from_iter(place.into_iter().chain(last))
        };
        let batch = vec![
            Statement::new(
                concat!(
                    messages!(),
                    "WHERE m.chat = ?1 AND (m.written_at, m.id) < (?2, ?3)
                     ORDER BY m.written_at DESC, m.id DESC LIMIT ?4"
                ),
                values(vec![older.into()]),
            ),
            Statement::new(
                concat!(
                    messages!(),
                    "WHERE m.chat = ?1 AND (m.written_at, m.id) >= (?2, ?3) AND m.id != ?5
                     ORDER BY m.written_at, m.id LIMIT ?4"
                ),
                values(vec![newer.into(), except.into()]),
            ),
            Statement::new(
                "SELECT (SELECT written_at FROM message WHERE chat = ?1
                         ORDER BY written_at LIMIT 1),
                        (SELECT written_at FROM message WHERE chat = ?1
                         ORDER BY written_at DESC LIMIT 1)",
                [(&*chat).into()],
            ),
        ];
        self.submit(batch, After::History { chat, around }.into(), out);
    }

    pub(crate) fn message_stored(&mut self, after: After, answer: Answer, out: &mut Outside) {
        match (after, answer) {
            (After::Sending(after), answer) => self.sending_stored(after, answer, out),
            (After::Receiving(after), answer) => self.receiving_stored(after, answer, out),
            (After::Unread(after), answer) => self.unread_stored(after, answer, out),
            (After::Search(number), answer) => self.found(number, answer),
            (After::History { chat, around }, Ok(rows)) => {
                let rows_in_order = rows[0].iter().rev().chain(&rows[1]);
                // One damaged message does not hide the others.
                let read = |row: &Row| Message::read(&row.0).ok();
                let messages: Vec<_> = rows_in_order.filter_map(read).collect();
                let span = &rows[2][0];
                self.changes.push(Change::History {
                    at: around.and_then(|(from, until)| nearest(&messages, &from, until)),
                    span: span.integer(0).ok().zip(span.integer(1).ok()),
                    chat,
                    messages,
                });
            }
            (After::History { .. }, Err(error)) => self.changes.push(Change::Failed(error.0)),
        }
    }
}

fn nearest(messages: &[Message], from: &Place, until: i64) -> Option<String> {
    let first = messages.partition_point(|m| (m.written_at, &m.id) < (from.written_at, &from.id));
    let before = first.checked_sub(1).map(|last| &messages[last]);
    let found = match (before, messages.get(first)) {
        (Some(before), Some(after))
            if after.written_at >= until
                && from.written_at - before.written_at < after.written_at - until =>
        {
            before
        }
        (before, after) => after.or(before)?,
    };
    Some(found.id.clone())
}

impl From<After> for crate::After {
    fn from(after: After) -> Self {
        Self::Message(after)
    }
}
