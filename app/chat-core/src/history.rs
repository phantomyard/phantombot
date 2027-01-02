//! What a new member gets to see of the conversation (GRP-043, GRP-044).
use nostr::PublicKey;
use phantomyard_chat_protocol::crypto::{envelopes, Rumor};
use phantomyard_chat_protocol::envelope::MAX_DELETE_IDS;
use phantomyard_chat_protocol::group_control::rumor_instant;
use phantomyard_chat_protocol::numbers::message_position;
use serde_json::{json, Value as Json};

use crate::groups::{text, AHEAD_MS};
use crate::messages::{folded, named, tag, views, Message, State};
use crate::relays::{Packet, DAY};
use crate::room::{key, Room, ALWAYS};
use crate::sending::{early, no_old_words};
use crate::store::{Answer, Row, Statement};
use crate::{After, Core, Outside, Write};

/// Who was invited so long after a message gets it too, if it reaches us later. That is for a
/// device that is newer than the message.
pub(crate) const LATE_MS: u64 = 24 * 3_600_000;
/// For how many days after we left a group what we still had to give goes out.
const CLOSED_DAYS: u64 = 30;
const MOST: usize = 400;
const MOST_TEXT: usize = 32 * 1024;
/// In bytes, as it stands in the event. An envelope takes an event of 40,960. So everything
/// fits that an app lets somebody write in one message (MSG-006).
const PART: usize = 40_000;

/// Whether the message `n` is one for a new member who comes at `$at`: somebody has it, and its
/// writer was in the group at that time, or is one of the `$new` ones who come with them.
macro_rules! counts {
    ($at:literal, $new:literal) => {
        concat!(
            "(n.state IS NULL OR n.state >= 0) AND n.sender NOT IN (SELECT who FROM away
                 WHERE away.chat = n.chat AND since <= ",
            $at,
            " AND until > ",
            $at,
            " AND who NOT IN (",
            $new,
            "))"
        )
    };
}
pub(crate) use counts;

/// Whether the message `$m` was too old for somebody who came at `$since`, and also when we last
/// `$invited` them (see `Facts::invited`): more than a new member gets had been written after it.
/// In the order of [`last`], which also counts old messages of others who are added in the same
/// press. So this may give somebody a message more.
macro_rules! too_old {
    ($m:literal, $since:literal, $invited:literal) => {
        concat!(
            $crate::history::too_old!($m, $since),
            " AND ",
            $crate::history::too_old!($m, $invited)
        )
    };
    ($m:literal, $since:literal) => {
        concat!(
            "(SELECT count(*) > 400 OR total(size) > 32768 FROM (
                 SELECT length(CAST(text AS BLOB)) AS size FROM message AS n WHERE n.chat = ",
            $m,
            ".chat AND n.written_at >= ",
            $m,
            ".written_at AND (n.written_at > ",
            $m,
            ".written_at OR n.id >= ",
            $m,
            ".id) AND n.written_at < ",
            $since,
            " AND ",
            $crate::history::counts!($since, "''"),
            " ORDER BY n.written_at LIMIT 401))"
        )
    };
}
pub(crate) use too_old;

/// Which are the last messages for these `new` members, newest first, with their size.
pub(crate) fn last(room: &Room, new: &[String]) -> Statement {
    Statement::new(
        concat!(
            "SELECT id, length(CAST(text AS BLOB)) FROM message AS n WHERE chat = ?1 AND ",
            counts!("?4", "SELECT value FROM json_each(?2)"),
            " ORDER BY written_at DESC, id DESC LIMIT ?3"
        ),
        [
            (&*room.entry.id).into(),
            (&*json!(new).to_string()).into(),
            (MOST as i64).into(),
            // Who is out now has no end of it.
            (ALWAYS as i64 - 1).into(),
        ],
    )
}

/// The ids of as many of these as a new member gets.
pub(crate) fn newest(rows: &[Row]) -> Vec<String> {
    let mut total = 0;
    let fits = rows.iter().take_while(|row| {
        total += row.integer(1).unwrap_or(0) as usize;
        total <= MOST_TEXT
    });
    let ids = fits.filter_map(|row| Some(row.text(0).ok()?.to_owned()));
    ids.collect()
}

/// The name of the write that notes what is done for a new member.
fn done(chat: &str, reader: &str) -> String {
    format!("older {chat} {reader}")
}

/// Who has to get something now: the chat, the person, and the date for it.
pub(crate) fn waiting() -> Statement {
    Statement::new(
        "SELECT chat, reader, max(at) FROM (SELECT chat, reader, at FROM older_ready
             UNION ALL SELECT chat, reader, at FROM deletes_ready) GROUP BY chat, reader",
        [],
    )
}

/// What there is for them: messages, and deletes.
pub(crate) fn ready(chat: &str, reader: &PublicKey) -> [Statement; 2] {
    let values = || [chat.into(), (&*reader.to_hex()).into()];
    [
        Statement::new(
            "SELECT id, sender, text, written_at, reply_to, edited_at, at, number FROM older_ready
             WHERE chat = ?1 AND reader = ?2 ORDER BY written_at DESC, id DESC",
            values(),
        ),
        Statement::new(
            "SELECT id, at, number FROM deletes_ready WHERE chat = ?1 AND reader = ?2",
            values(),
        ),
    ]
}

/// As much as fits in an envelope of the messages in `rows` for `new`, and the numbers of their
/// notes. Each of them fits: see `older_ready`.
fn part(rows: &[Row], new: &PublicKey) -> (Json, Vec<i64>) {
    let (mut items, mut notes, mut size, mut total) = (Vec::new(), Vec::new(), 0, 0);
    for row in rows {
        let (Ok(id), Ok(sender), Ok(words), Ok(at)) =
            (row.text(0), row.text(1), row.text(2), row.integer(3))
        else {
            continue;
        };
        let mut payload = text(words, row.text(4).ok(), at as u64);
        if let Ok(at) = row.integer(5) {
            payload["editedAt"] = at.into();
        }
        let item = json!({
            "rumorId": id, "senderPubkey": sender, "createdAt": at / 1000,
            "payload": payload.to_string(),
        });
        // It is a text in a text there.
        size += json!(item.to_string()).to_string().len();
        total += words.len();
        if size > PART || total > MOST_TEXT {
            break;
        }
        items.push(item);
        notes.extend(row.integer(7));
    }
    let content = json!({
        "type": "group_history_backfill", "historyTargetPubkey": new.to_hex(),
        "historyItems": items,
    });
    (content, notes)
}

/// Notes which members were not told of a delete. Not those whom we invited when we knew it: we
/// did not give them the message. But another one who invited them may not have known it. If the
/// group `changed`, all deletes are looked at, and if not, what we hear of `now`.
pub(crate) fn note_deletes(room: &Room, now: u64, began: u64, changed: bool) -> Statement {
    Statement::new(
        "INSERT INTO older (chat, reader, message, at)
         SELECT ?1, one.value ->> 0, d.id, one.value ->> 3
         FROM deleted AS d JOIN json_each(?2) AS one
         WHERE chat = ?1 AND told IS NOT NULL AND (?4 OR at = ?3)
             AND made >= one.value ->> 1 AND at >= one.value ->> 2
             AND instr(told, one.value ->> 0) = 0
             AND (writer IS maker OR EXISTS (SELECT 1 FROM reign
                 WHERE chat = ?1 AND who = maker AND made >= since AND made < until))
         ON CONFLICT DO NOTHING",
        [
            (&*room.entry.id).into(),
            (&*json!(room.invited_by_whom(now, began)).to_string()).into(),
            (now as i64).into(),
            i64::from(changed).into(),
        ],
    )
}

impl Core {
    /// Notes which members may miss this message, or this change of one: who wrote it did not
    /// send it to them (GRP-043, GRP-048). The admin sends it on. Today's app does not say who
    /// else got a change, so that counts as sent to all. It comes right after the statement that saves it: if that did
    /// nothing, as with our own copy, this says nothing new.
    pub(crate) fn note_behind(
        &mut self,
        rumor: &Rumor,
        chat: &str,
        id: &str,
        out: &Outside,
    ) -> Option<Statement> {
        let (at, now) = (rumor_instant(rumor), self.next_time(out));
        let room = self.rooms.get(chat)?;
        let named = named(rumor)?;
        let mut rows = Vec::new();
        for (who, since, invited) in room.readers(at, self.began) {
            // Who was out after it, or lost the group, does not have it any more.
            let has = named.contains(&who) && at >= invited;
            if room.may_miss(&who) && !has && (who != rumor.pubkey || at < invited) {
                let date = room.date_for(&who, now);
                rows.push((who, date, since, invited));
            }
        }
        let strangers = named.into_iter().filter(|who| !room.state.has(who));
        rows.extend(strangers.map(|who| (who, 0, 0, 0)));
        if rows.is_empty() {
            return None;
        }
        Some(Statement::new(
            concat!(
                // If the last change still waits, or is on its way, the note is a new one.
                "INSERT OR REPLACE INTO older (chat, reader, message, at)
                 SELECT ?1, value ->> 0, ?2, value ->> 1
                 FROM json_each(?3)
                 WHERE EXISTS (SELECT 1 FROM live WHERE id = ?1) AND changes() > 0
                     AND NOT EXISTS (SELECT 1 FROM message AS m WHERE id = ?2 AND ",
                too_old!("m", "value ->> 2", "value ->> 3"),
                ")"
            ),
            [chat.into(), id.into(), (&*json!(rows).to_string()).into()],
        ))
    }

    /// The same for older messages that `by` sent on to us `at` this time. It was for them to tell
    /// everybody else, but they may not know who came after us, or came back.
    pub(crate) fn note_given(
        &mut self,
        chat: &str,
        (by, at): (&str, u64),
        out: &Outside,
    ) -> Option<Statement> {
        let now = self.next_time(out);
        let mut rows = self.rooms.get(chat)?.came_later(self.began, now);
        // What was sent later our other devices have themselves, and who sent it has it. So it never
        // goes round, among however many: who is not the admin can only give to the admin.
        rows.retain(|(who, _, _, invited, _)| (*who != self.me() && who != by) || at < *invited);
        if rows.is_empty() {
            return None;
        }
        Some(Statement::new(
            concat!(
                "INSERT OR REPLACE INTO older (chat, reader, message, at)
                 SELECT ?1, value ->> 0, m.id, value ->> 4
                 FROM json_each(?2) JOIN message AS m
                     ON m.chat = ?1 AND given_by = ?3 AND given_at = ?4
                 WHERE written_at >= value ->> 1 AND written_at < value ->> 3 AND NOT (",
                too_old!("m", "value ->> 2", "value ->> 3"),
                ")"
            ),
            [
                chat.into(),
                (&*json!(rows).to_string()).into(),
                by.into(),
                (at as i64).into(),
            ],
        ))
    }

    /// Something for a new member that waits, without what it will say.
    pub(crate) fn older(&self, chat: &str, to: PublicKey, ids: Vec<String>, at: u64) -> Packet {
        let event = self.group_control(chat, &[to], json!({}), at);
        Packet::new(event, to, "").older(ids)
    }

    /// Takes over what [`waiting`] found.
    pub(crate) fn older_waits(&mut self, rows: &[Row]) {
        // A hand-over is later than what it has to leave behind, also by another clock.
        let dates = rows.iter().filter_map(|row| row.integer(2).ok());
        self.last_written = dates.fold(self.last_written, |last, at| last.max(at as u64));
        let packets = rows.iter().filter_map(|row| {
            let (chat, reader) = (row.text(0).ok()?, row.text(1).ok()?);
            // Some of these are done. That write looks again when the store has it.
            let name = done(chat, reader);
            if self.writing.contains_key(&name) || self.failed.contains_key(&name) {
                return None;
            }
            let at = row.integer(2).ok()? as u64;
            Some(self.older(chat, key(reader)?, Vec::new(), at))
        });
        self.relays.add(packets.collect(), self.now);
    }

    /// Their turn has come: reads what there is for them at this moment.
    pub(crate) fn read_older(&mut self, out: &mut Outside) {
        for (number, packet) in std::mem::take(&mut self.relays.to_read) {
            let chat = tag(&packet.event, "group").unwrap_or_default();
            let read = ready(chat, &packet.reader);
            self.submit(read.into(), After::Older(number, packet), out);
        }
    }

    /// Sends it in this step, so the text never waits.
    pub(crate) fn older_found(
        &mut self,
        (number, packet): (u64, Packet),
        answer: Answer,
        out: &mut Outside,
    ) {
        // If it failed: at the next attempt.
        let Ok(rows) = answer else { return };
        let chat = tag(&packet.event, "group").unwrap_or_default();
        let at = rumor_instant(&packet.event);
        match self.next_older(chat, &packet.reader, [&rows[0], &rows[1]], at) {
            Some((event, notes)) => self.relays.give_older(number, event, notes, self.now, out),
            None => {
                self.relays.withdraw(|n, _| n == number);
            }
        }
    }

    /// The next of it that goes in one envelope, with the numbers of its notes: first the deletes.
    fn next_older(
        &self,
        chat: &str,
        reader: &PublicKey,
        rows: [&[Row]; 2],
        at: u64,
    ) -> Option<(Rumor, Vec<i64>)> {
        let deletes = rows[1].iter().take(MAX_DELETE_IDS);
        let deleted = deletes.clone().filter_map(|row| row.text(0).ok());
        let deleted: Vec<&str> = deleted.collect();
        let (content, notes) = if deleted.is_empty() {
            part(rows[0], reader)
        } else {
            let content = json!({"type": "group_delete_message", "eventIds": deleted});
            let notes = deletes.filter_map(|row| row.integer(2).ok());
            (content, notes.collect())
        };
        if notes.is_empty() {
            return None;
        }
        // What was noted after this packet was made is in it too, and so is done with it.
        let dates = |rows: &[Row], column| {
            rows.iter()
                .filter_map(move |row| row.integer(column).ok())
                .max()
        };
        let noted = dates(rows[0], 6).max(dates(rows[1], 1));
        let at = at.max(noted.unwrap_or(0) as u64);
        Some((self.group_control(chat, &[*reader], content, at), notes))
    }

    /// We leave, and then nobody else can give them this. So it waits for a relay as the leaving
    /// does, but closed: nothing that can be read stays of a group that we left. `rows` is what is
    /// [`ready`] for each of `readers`.
    pub(crate) fn leave_behind(
        &self,
        group: &str,
        readers: &[PublicKey],
        rows: &[Vec<Row>],
        out: &mut Outside,
    ) -> Vec<Packet> {
        let (mut packets, now) = (Vec::new(), out.clock.now_ms());
        let dates: Vec<u64> = (0..=CLOSED_DAYS).map(|n| now + n * DAY * 1000).collect();
        for (reader, rows) in readers.iter().zip(rows.chunks(2)) {
            let mut rows = [&*rows[0], &*rows[1]];
            while let Some((event, notes)) = self.next_older(group, reader, rows, 0) {
                let from = usize::from(!rows[1].is_empty());
                rows[from] = &rows[from][notes.len()..];
                let closed = envelopes(&mut out.random, &event, &self.keys, reader, &dates);
                packets.extend(closed.ok().and_then(|all| Packet::sealed(&all, *reader)));
            }
        }
        packets
    }

    /// Nobody has to send the messages in this packet any more.
    pub(crate) fn older_done(&mut self, packet: &Packet, out: &mut Outside) {
        let chat = tag(&packet.event, "group").unwrap_or_default();
        let told = Statement::new(
            "UPDATE deleted SET told = json_insert(told, '$[#]', ?3)
             WHERE what = 'message' AND chat = ?1 AND told IS NOT NULL AND id IN (
                 SELECT message FROM older WHERE number IN (SELECT value FROM json_each(?2)))",
            [
                chat.into(),
                (&*json!(packet.notes).to_string()).into(),
                (&*packet.reader.to_hex()).into(),
            ],
        );
        let batch = [told, packet.remove()].into_iter().chain(views(&[], ""));
        let name = done(chat, &packet.reader.to_hex());
        self.keep(Write::new(name, batch.collect()), out);
    }
}

/// Saves what the admin sent, if it is for `me` and could be true. It counts as read.
/// Returns the ids, the batch, and whether every writer is or was a member, as far as we
/// know: if not, that may still be on its way.
pub(crate) fn take_in(
    room: &Room,
    said: &Json,
    (by, sent_at): (&str, i64),
    me: &str,
    now: u64,
) -> (Vec<String>, Vec<Statement>, bool) {
    let chat = &*room.entry.id;
    // The first statement says that there is something to show.
    let mut batch = vec![Statement::new("SELECT 1", [])];
    let (mut ids, mut all_known) = (Vec::new(), true);
    let items = said["historyItems"].as_array().into_iter().flatten();
    let for_me = said["historyTargetPubkey"] == *me;
    let mut size = 0;
    for item in items.take(MOST).filter(|_| for_me) {
        let words = |from: &Json, field: &str| from[field].as_str().map(str::to_owned);
        let (Some(id), Some(sender)) = (words(item, "rumorId"), words(item, "senderPubkey")) else {
            continue;
        };
        let payload = words(item, "payload").unwrap_or_default();
        let payload: Json = serde_json::from_str(&payload).unwrap_or_default();
        let seconds = item["createdAt"].as_u64().unwrap_or(u64::MAX);
        let text = words(&payload, "content").unwrap_or_default();
        size += text.len();
        // The time to the millisecond, if it is that of the message.
        let exact = payload["timestamp"].as_u64();
        let exact = exact.filter(|at| at / 1000 == seconds);
        let at = exact.unwrap_or(seconds.saturating_mul(1000));
        // An id is a hash, as a key is.
        let fits = id.len() == 64 && payload["type"] == "text" && size <= MOST_TEXT;
        if !fits || at > now + AHEAD_MS || key(&sender).is_none() {
            continue;
        }
        if !room.state.knows(&sender) {
            all_known = false;
            continue;
        }
        let edited_at = payload["editedAt"].as_u64();
        let edited_at = edited_at.filter(|edited| (at..=now + AHEAD_MS).contains(edited));
        let edited_at = edited_at.map(|edited| edited as i64);
        let message = Message {
            state: (sender == me).then_some(State::Sent),
            id,
            chat: chat.into(),
            sender,
            written_at: at as i64,
            text,
            edited_at,
            reply_to: words(&payload, "replyToRumorId"),
            quote: None,
            reactions: Vec::new(),
        };
        let position = message_position(seconds, None, &message.id);
        // It is from before we came, and may be from before we were out. What the admin sends
        // on since then counts.
        batch.extend(message.save(position, sent_at, &[], Some((by, sent_at))));
        // The writer's own copy may still come, and says nothing of this.
        if let Some(edited) = edited_at.filter(|_| at < room.start().0) {
            let words = (&*message.text).into();
            let values = [
                (&*message.id).into(),
                (&*message.sender).into(),
                edited.into(),
                words,
                folded(&message.text),
            ];
            batch.push(early("edit", chat, values));
        }
        ids.push(message.id);
    }
    batch.extend(no_old_words(chat));
    // However many of these somebody sends.
    batch.push(Statement::new(
        "DELETE FROM message WHERE chat = ?1 AND written_at < ?2 AND id NOT IN (
             SELECT id FROM message WHERE chat = ?1 AND written_at < ?2
             ORDER BY written_at DESC LIMIT ?3)",
        [
            chat.into(),
            (room.start().0 as i64).into(),
            (MOST as i64).into(),
        ],
    ));
    (ids, batch, all_known)
}
