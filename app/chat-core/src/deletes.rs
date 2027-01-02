//! How things go away for good. A record of the delete is written in the same step as
//! the data goes, and first: so nothing is wiped without one (DEL-004).
use nostr::PublicKey;
use phantomyard_chat_protocol::envelope::{parse_envelope, Envelope, MAX_DELETE_IDS};
use serde_json::json;

use crate::groups::columns;
use crate::history::note_deletes;
use crate::messages::{optional, tag, views_in};
use crate::receiving::{chat_of, handled};
use crate::relays::{Packet, DAY};
use crate::room::ALWAYS;
use crate::store::{Answer, Row, Statement};
use crate::{requests, Change, Core, Outside, Then, Write};

pub(crate) enum After {
    /// The messages to delete were looked up.
    Found {
        ids: Vec<String>,
        for_everyone: bool,
    },
    Messages(Vec<Packet>),
    Chat(String),
}

/// What of a chat that goes stays out of sight: what is later, and with `?3` what we wrote
/// ourselves and about which something still has to go out.
macro_rules! stays {
    () => {
        "coalesce(given_at, written_at) > ?2
             OR ?3 AND sender = (SELECT pubkey FROM account) AND id IN (SELECT about FROM outgoing)"
    };
}

/// Deletes a chat with everything in it up to `until`. The triggers of `deleted` take each
/// message and what hangs on it. What was written, or sent on by an admin, later stays out of
/// sight: an invitation may still come for which it counts (DEL-061). `at` is what nothing older comes back from.
/// The first statement returns a row, unless this is `only_if_there` and it is not. Who is
/// taken out of a group `keeps_unsent` what they wrote: it goes out if they are added again.
pub(crate) fn wipe(
    chat: &str,
    at: u64,
    until: u64,
    (only_if_there, keeps_unsent): (bool, bool),
) -> Vec<Statement> {
    let id = || Vec::from([chat.into()]);
    let upto = || Vec::from([chat.into(), (until as i64).into()]);
    let upto_or_unsent = || [upto(), vec![i64::from(keeps_unsent).into()]].concat();
    vec![
        Statement::new(
            "INSERT OR REPLACE INTO deleted (what, id, at) SELECT 'chat', ?1, max(?2, coalesce(
                 (SELECT at FROM deleted WHERE what = 'chat' AND id = ?1), 0))
             WHERE NOT ?3 OR EXISTS (SELECT 1 FROM chat WHERE id = ?1)
                 OR EXISTS (SELECT 1 FROM message WHERE chat = ?1) RETURNING 1",
            [
                chat.into(),
                (at as i64).into(),
                i64::from(only_if_there).into(),
            ],
        ),
        Statement::new(
            // Who deleted something in a group that we had only by word may have been its admin.
            "DELETE FROM early WHERE chat = ?1
                 AND (what = 'tick' OR rank <= iif(what = 'delete', ?3, ?2))",
            [upto(), vec![(at as i64).into()]].concat(),
        ),
        Statement::new("DELETE FROM reaction WHERE chat = ?1 AND at <= ?2", upto()),
        Statement::new(
            concat!(
                "DELETE FROM outside WHERE chat = ?1 AND NOT (",
                stays!(),
                ")"
            ),
            upto_or_unsent(),
        ),
        Statement::new(
            concat!(
                "INSERT INTO outside (",
                columns!(),
                ", unread) SELECT ",
                columns!(),
                ", unread FROM message WHERE chat = ?1 AND (",
                stays!(),
                ") ON CONFLICT DO NOTHING"
            ),
            upto_or_unsent(),
        ),
        Statement::new(
            concat!("DELETE FROM message WHERE chat = ?1 AND (", stays!(), ")"),
            upto_or_unsent(),
        ),
        Statement::new(
            "INSERT OR IGNORE INTO deleted (what, id, chat, at, by)
             SELECT 'message', id, ?1, ?2, iif(length(?1) = 96, '', NULL)
             FROM message WHERE chat = ?1",
            [chat.into(), (at as i64).into()],
        ),
        // For a group the record of the chat is enough, and that may turn out to be false.
        Statement::new("DELETE FROM deleted WHERE chat = ?1 AND by = ''", id()),
        Statement::new("DELETE FROM chat WHERE id = ?1", id()),
        Statement::new("DELETE FROM read_position WHERE chat = ?1", id()),
        // The trigger of `handled` takes them out of `unread`. What waits for a group is opened
        // again: a later invitation may be among it (DEL-061).
        Statement::new(
            "INSERT OR IGNORE INTO handled (event)
             SELECT id FROM unread WHERE chat = ?1 AND length(?1) != 96",
            id(),
        ),
    ]
}

/// What was written outside a group is kept for 30 days after the next start (DEL-065).
/// The same goes for what waits for somebody who went or is not known yet, or for who is admin,
/// and for their ticks. And no new member waits for a message that is nowhere any more.
pub(crate) fn forget_outside(now: u64) -> [Statement; 11] {
    let month_ago = now.saturating_sub(30 * 24 * 3_600_000);
    let at = |sql, time: u64| Statement::new(sql, [(time as i64).into()]);
    [
        at(
            "UPDATE outside SET kept_since = ?1 WHERE kept_since IS NULL",
            now,
        ),
        at(
            "UPDATE early SET kept_since = ?1 WHERE kept_since IS NULL
                AND what = 'tick' AND sender NOT IN (SELECT id FROM known)",
            now,
        ),
        at(
            "UPDATE outgoing SET kept_since = ?1 WHERE kept_since IS NULL
                AND number IN (SELECT number FROM outgoing_stuck)",
            now,
        ),
        at(
            "UPDATE older SET kept_since = ?1 WHERE kept_since IS NULL
                AND NOT EXISTS (SELECT 1 FROM older_due AS due WHERE due.chat = older.chat
                    AND due.reader = older.reader AND due.message = older.message)",
            now,
        ),
        // So a hand-over gives no more than the deletes of a month.
        at(
            "UPDATE deleted SET told = NULL WHERE told IS NOT NULL AND at < ?1",
            month_ago,
        ),
        at("DELETE FROM outside WHERE kept_since < ?1", month_ago),
        at("DELETE FROM early WHERE kept_since < ?1", month_ago),
        at("DELETE FROM outgoing WHERE kept_since < ?1", month_ago),
        at("DELETE FROM older WHERE kept_since < ?1", month_ago),
        // What was closed when we left a group, once its last date is a day ago.
        at(
            "DELETE FROM outgoing WHERE event ->> '$.sealed[#-1][0]' < ?1",
            (now / 1000).saturating_sub(DAY),
        ),
        Statement::new(
            "DELETE FROM older WHERE NOT EXISTS (
                 SELECT 1 FROM message WHERE id = older.message AND chat = older.chat)
                 AND NOT EXISTS (
                 SELECT 1 FROM outside WHERE id = older.message AND chat = older.chat)
                 AND NOT EXISTS (SELECT 1 FROM deleted
                 WHERE what = 'message' AND id = older.message AND chat = older.chat)",
            [],
        ),
    ]
}

/// Puts the list right at a start (DEL-009, GRP-082): a chat with messages and a group
/// are in it, and a group that is not there is not. In one step with reading them, so
/// that a failed read takes nothing away.
pub(crate) fn repair() -> [Statement; 2] {
    [
        // One look in the index for each chat, however many messages there are.
        Statement::new(
            "INSERT INTO chat (id)
             WITH RECURSIVE found (id) AS (
                 SELECT min(chat) FROM message UNION ALL
                 SELECT (SELECT min(chat) FROM message WHERE chat > found.id) FROM found
                 WHERE found.id IS NOT NULL)
             SELECT id FROM found WHERE id IS NOT NULL
             UNION SELECT id FROM group_chat WHERE json_extract(entry, '$.deleted') IS NOT 1
             ON CONFLICT DO NOTHING",
            [],
        ),
        Statement::new(
            "DELETE FROM chat WHERE length(id) != 64
                 AND NOT EXISTS (SELECT 1 FROM live WHERE live.id = chat.id)
                 AND NOT EXISTS (SELECT 1 FROM message WHERE message.chat = chat.id)",
            [],
        ),
    ]
}

/// Deletes these messages of a chat: for `who` may delete all of them, if `rank` is 1,
/// or their own, and in a group, where it is the time of the delete, all if they were
/// admin then. Keeps what does not count yet. The first statement returns the ids that
/// were there. `told` is who got it in a group, if it says so.
pub(crate) fn delete(
    ids: &[String],
    chat: &str,
    (who, told): (&str, Option<&[String]>),
    rank: i64,
    at: u64,
) -> Vec<Statement> {
    let ids = json!(ids).to_string();
    let told = told.map(|told| json!(told).to_string());
    let values = || {
        let told = optional(told.as_deref());
        Vec::from([(&*ids).into(), chat.into(), who.into(), rank.into(), told])
    };
    vec![
        Statement::new(
            "INSERT INTO deleted (what, id, chat, at, by, writer, maker, made, told)
             SELECT 'message', id, ?2, ?6, iif(?4 = 1 OR sender = ?3, NULL, ?3), sender, ?3,
                 iif(?4 = 1, ?6, ?4), ?5 FROM
                 (SELECT id, chat, sender FROM message UNION ALL SELECT id, chat, sender FROM outside)
             WHERE id IN (SELECT value FROM json_each(?1)) AND chat = ?2
                 AND (?4 = 1 OR sender = ?3 OR EXISTS (SELECT 1 FROM reign
                     WHERE chat = ?2 AND who = ?3 AND ?4 >= since AND ?4 < until))
             ON CONFLICT DO NOTHING RETURNING id",
            [values(), vec![(at as i64).into()]].concat(),
        ),
        // We had deleted it, only for us. Now it is for everyone.
        Statement::new(
            "UPDATE deleted SET at = ?6, maker = ?3, made = ?4, told = ?5
             WHERE what = 'message' AND id IN (SELECT value FROM json_each(?1)) AND chat = ?2
                 AND told IS NULL AND ?5 IS NOT NULL AND (writer = ?3 OR EXISTS (SELECT 1 FROM reign
                     WHERE chat = ?2 AND who = ?3 AND ?4 >= since AND ?4 < until))",
            [values(), vec![(at as i64).into()]].concat(),
        ),
        Statement::new(
            "INSERT INTO early (message, what, sender, chat, rank, text)
             SELECT value, 'delete', ?3, ?2, ?4, ?5 FROM json_each(?1)
             WHERE NOT EXISTS (SELECT 1 FROM deleted
                 WHERE what = 'message' AND id = value AND chat = ?2 AND by IS NULL)
             ON CONFLICT DO UPDATE SET rank = max(rank, excluded.rank)",
            values(),
        ),
    ]
}

impl Core {
    /// Takes the chat off the screen, and what is on its way for it out of memory.
    pub(crate) fn chat_gone(&mut self, chat: &str, by_admin: bool) {
        self.open.take_if(|open| open == chat);
        let me = self.me();
        self.relays.withdraw(|_, p| {
            let goes = p.is_about_a_message() || tag(&p.event, requests::TAG).is_some();
            goes && chat_of(&p.event, &me) == chat
        });
        self.changes.push(Change::Gone {
            chat: chat.into(),
            by_admin,
        });
    }

    /// Deletes the history. A contact stays one (DEL-029).
    pub(crate) fn delete_chat(&mut self, chat: String, out: &mut Outside) {
        if let Some(room) = self.rooms.get(&chat).filter(|room| room.is_live()) {
            if !room.is_old() {
                return self.failed("leave this group, or delete it");
            }
            return self.delete_old_group(&chat, out);
        }
        let batch = wipe(&chat, self.next_time(out), ALWAYS, (true, false));
        self.changing.insert(chat.clone());
        self.submit(batch, After::Chat(chat).into(), out);
    }

    pub(crate) fn delete_messages(
        &mut self,
        ids: Vec<String>,
        for_everyone: bool,
        out: &mut Outside,
    ) {
        let find = Statement::new(
            "SELECT id, chat, sender, text, written_at FROM message
             WHERE id IN (SELECT value FROM json_each(?1))",
            [(&*json!(ids).to_string()).into()],
        );
        self.submit(vec![find], After::Found { ids, for_everyone }.into(), out);
    }

    fn found_to_delete(&mut self, rows: &[Row], for_everyone: bool, out: &mut Outside) {
        let text = |row: &Row, column| row.text(column).unwrap_or_default().to_owned();
        let Some(chat) = rows.first().map(|row| text(row, 1)) else {
            return self.failed("this message is not there any more");
        };
        let me = self.me();
        let mut ids: Vec<String> = rows.iter().map(|row| text(row, 0)).collect();
        let is_admin = self.rooms.get(&chat).is_none_or(|room| room.admin() == me);
        let may = is_admin || rows.iter().all(|row| text(row, 2) == me);
        let readers = self.readers(&chat);
        if rows.iter().any(|row| text(row, 1) != chat)
            || for_everyone && !(may && readers.is_some())
        {
            return self.failed("this cannot be deleted for everyone");
        }
        let now = self.next_time(out);
        let told = readers.as_ref().filter(|_| for_everyone);
        let told = told.map(|all| all.iter().map(PublicKey::to_hex).collect::<Vec<_>>());
        let mut batch = delete(&ids, &chat, (&me, told.as_deref()), 1, now);
        let mut packets = Vec::new();
        if let Some(readers) = readers.filter(|_| for_everyone) {
            // A phantom knows a text that went out in an envelope by the id in there.
            for row in rows.iter().filter(|row| text(row, 2) == me) {
                if parse_envelope(&text(row, 3)) != Envelope::Plain(text(row, 3)) {
                    ids.extend(row.integer(4).ok().map(|at| at.to_string()));
                }
            }
            for ids in ids.chunks(MAX_DELETE_IDS) {
                let rumor = if self.rooms.contains_key(&chat) {
                    let content = json!({"type": "group_delete_message", "eventIds": ids});
                    self.group_control(&chat, &readers, content, now)
                } else {
                    let content = json!({"type": "delete-notification", "eventIds": ids});
                    self.rumor(&readers, content.to_string(), &[], now)
                };
                packets.extend(self.packets(rumor, &readers, ""));
            }
        }
        batch.extend(packets.iter().map(|packet| packet.save(None)));
        batch.extend(views_in(&ids, &chat));
        self.submit(batch, After::Messages(packets).into(), out);
    }

    /// Takes in a delete by someone else, or from another device of this account.
    pub(crate) fn take_in_delete(
        &mut self,
        envelope: String,
        ids: Vec<String>,
        (chat, who, rank): (&str, &str, i64),
        named: Option<Vec<String>>,
        out: &mut Outside,
    ) {
        let now = self.next_time(out);
        let told = named.map(|named| [named, vec![who.into()]].concat());
        let mut batch = delete(&ids, chat, (who, told.as_deref()), rank, now);
        batch.push(handled(&envelope));
        // The admin may delete any message, and so deletes it for who was not told.
        if let Some(room) = self.rooms.get(chat) {
            batch.push(note_deletes(room, now, self.began, false));
        }
        batch.extend(views_in(&ids, chat));
        let mut write = Write::new(envelope, batch);
        write.then = Then::Deleted;
        self.keep(write, out);
    }

    /// Nothing of these goes out any more, and they leave the screen.
    pub(crate) fn messages_gone(&mut self, rows: &[Row]) {
        let ids = rows
            .iter()
            .filter_map(|row| Some(row.text(0).ok()?.to_owned()));
        let ids: Vec<String> = ids.collect();
        if !ids.is_empty() {
            self.relays
                .withdraw(|_, packet| ids.contains(&packet.about));
            self.changes.push(Change::Deleted { ids });
        }
    }

    pub(crate) fn delete_stored(&mut self, after: After, answer: Answer, out: &mut Outside) {
        match (after, answer) {
            (After::Found { for_everyone, ids }, Ok(rows)) => {
                let chat = rows[0].first().and_then(|row| row.text(1).ok());
                match chat.filter(|chat| self.changing.contains(*chat)) {
                    Some(chat) => {
                        let again = crate::Command::DeleteMessages { ids, for_everyone };
                        self.held.push((chat.into(), crate::Held::Command(again)));
                    }
                    None => self.found_to_delete(&rows[0], for_everyone, out),
                }
            }
            (After::Messages(packets), Ok(rows)) => {
                if rows[0].is_empty() {
                    return self.failed("this message is not there any more");
                }
                self.messages_gone(&rows[0]);
                self.show(&rows, packets, out);
            }
            (After::Chat(chat), answer) => {
                match answer {
                    Ok(rows) if rows[0].is_empty() => {
                        self.failed("this chat is not there any more")
                    }
                    Ok(_) => self.chat_gone(&chat, false),
                    Err(error) => self.failed(&error.0),
                }
                self.free(&chat, out);
            }
            (_, Err(error)) => self.failed(&error.0),
        }
    }
}

impl From<After> for crate::After {
    fn from(after: After) -> Self {
        Self::Delete(after)
    }
}
