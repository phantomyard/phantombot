//! What a person does with a group or task, and how it is saved. What a group is stands in
//! `room.rs`, and what comes in about one in `group_news.rs`.
use nostr::PublicKey;
use phantomyard_chat_protocol::crypto::{hand_over, leaving, Rumor};
use serde_json::{json, Value as Json};

use crate::deletes::wipe;
use crate::history::too_old;
use crate::messages::views_in;
use crate::proofs;
use crate::receiving::{chat_of, handled};
use crate::relays::{outgoing, Packet};
use crate::requests::Request;
use crate::room::{key, Behind, Fact, Room, What, UNNAMED};
use crate::store::{Answer, Row, Statement};
use crate::{history, Change, Core, Outside};

/// A change with a later date than this waits (GRP-049).
pub(crate) const AHEAD_MS: u64 = 60_000;
/// How much `outside` keeps of one person in one group, in characters.
const OUTSIDE: i64 = 1_000_000;
/// In characters.
const LONGEST_NAME: usize = 128;

/// A group was saved, or not.
pub(crate) struct After {
    pub(crate) room: Room,
    pub(crate) packets: Vec<Packet>,
    /// Who is not in it any more.
    pub(crate) went: Vec<String>,
    pub(crate) how: How,
}

pub(crate) enum How {
    /// The person did it.
    Asked,
    /// The person made it, with this name for the press.
    Made(String),
    /// A phantom asked for it.
    For(Request),
    /// They are in it, but an earlier admin took them out at this time, and they may believe it.
    Again(u64),
    /// It came in, from someone else or from another device.
    Heard { by_other: bool },
}

/// One line without spaces around it, and not too long.
pub(crate) fn usable_name(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    let name: String = words.join(" ").chars().take(LONGEST_NAME).collect();
    name.trim_end().to_owned()
}

/// What goes out for a change, with what today's app wants to know besides.
pub(crate) fn content(what: &What, by: &str, room: &Room) -> Json {
    let mut content = json!(what);
    match what {
        What::Start { .. } => content["adminPubkey"] = by.into(),
        What::Add { .. } => {
            content["memberPubkeys"] = json!(room.members());
            content["groupName"] = json!(room.state.name);
        }
        _ => {}
    }
    content
}

impl Core {
    /// Who gets what is written in this chat, besides the own devices. `None` if nobody
    /// can write in it.
    pub(crate) fn readers(&self, chat: &str) -> Option<Vec<PublicKey>> {
        if self.people.is_contact(chat) {
            return self.reader(chat).map(|reader| vec![reader]);
        }
        let room = self.rooms.get(chat)?;
        let open = room.is_live() && !room.is_old() && !room.is_archived();
        open.then(|| self.others(room))
    }

    pub(crate) fn others(&self, room: &Room) -> Vec<PublicKey> {
        let members = room.members();
        members.iter().filter_map(|who| self.reader(who)).collect()
    }

    /// A message that is about a group and is not shown.
    pub(crate) fn group_control(
        &self,
        group: &str,
        readers: &[PublicKey],
        mut content: Json,
        now: u64,
    ) -> Rumor {
        content["groupId"] = group.into();
        let tags: [&[&str]; 3] = [&["control", "true"], &["group", group], &["named", "all"]];
        self.rumor(readers, content.to_string(), &tags, now)
    }

    /// Makes one change to `room`, and the packets that tell `to` and the own devices.
    pub(crate) fn tell(
        &self,
        room: &mut Room,
        what: What,
        to: &[PublicKey],
        at: u64,
    ) -> Vec<Packet> {
        let me = self.me();
        let fact = Fact {
            at,
            by: me.clone(),
            what,
        };
        room.facts.add(fact.clone());
        room.settle(&me, at);
        self.say(room, &fact.what, (to, to), at)
    }

    /// The same without noting it here. `know` are all who know it then.
    pub(crate) fn say(
        &self,
        room: &Room,
        what: &What,
        (to, know): (&[PublicKey], &[PublicKey]),
        at: u64,
    ) -> Vec<Packet> {
        let content = content(what, &self.me(), room);
        let rumor = self.group_control(&room.entry.id, know, content, at);
        self.packets(rumor, to, "")
    }

    /// The group, if this account is its admin.
    fn as_admin(&mut self, group: &str) -> Option<Room> {
        let room = self.rooms.get(group).filter(|room| room.is_live());
        let me = self.me();
        let why = match room {
            None => "you are not in this group any more",
            Some(room) if room.is_old() => "this group can only be read",
            Some(room) if room.admin() != me => "only the admin can do this",
            Some(room) => return Some(room.clone()),
        };
        self.failed(why);
        None
    }

    pub(crate) fn new_group(
        &mut self,
        name: &str,
        members: &[String],
        task: bool,
        out: &mut Outside,
    ) {
        let press = format!("{task} {name} {members:?}");
        if self.changing.contains(&press) {
            return;
        }
        let name = if task {
            UNNAMED.into()
        } else {
            usable_name(name)
        };
        let keys: Option<Vec<PublicKey>> = members.iter().map(|who| key(who)).collect();
        let Some(keys) = keys.filter(|keys| !keys.is_empty()) else {
            return self.failed("nothing was made: a member has no valid key");
        };
        if name.is_empty() {
            return self.failed("a name cannot be empty");
        }
        let now = self.next_time(out);
        let me = self.me();
        let mut random = [0; 16];
        out.random.fill_bytes(&mut random);
        let id = format!("{me}{:032x}", u128::from_be_bytes(random));
        let mut all: Vec<String> = keys.iter().map(PublicKey::to_hex).chain([me]).collect();
        all.sort();
        all.dedup();
        let what = What::Start {
            group_name: name,
            group_name_at: now,
            auto: task,
            member_pubkeys: all,
            added_at: Default::default(),
            group_kind: task.then(|| "session".into()),
            supersedes_group_id: None,
            admin_proofs: Vec::new(),
            is_said: false,
        };
        let to: Vec<PublicKey> = keys
            .into_iter()
            .filter(|k| *k != self.keys.public_key())
            .collect();
        let mut room = Room::new(&id);
        let packets = self.tell(&mut room, what, &to, now);
        self.changing.insert(press.clone());
        self.save_room(room, packets, How::Made(press), out);
    }

    pub(crate) fn rename_group(
        &mut self,
        group: &str,
        name: &str,
        (auto, how): (bool, How),
        out: &mut Outside,
    ) {
        let name = usable_name(name);
        if name.is_empty() {
            return self.failed("a name cannot be empty");
        }
        let Some(mut room) = self.as_admin(group) else {
            return;
        };
        let (now, to) = (self.next_time(out), self.others(&room));
        let packets = self.tell(
            &mut room,
            What::Name {
                group_name: name,
                auto,
                as_of: None,
            },
            &to,
            now,
        );
        self.save_room(room, packets, how, out);
    }

    /// The first text names a task that has no name (GRP-022).
    pub(crate) fn name_task(&mut self, chat: &str, text: &str, out: &mut Outside) {
        let me = self.me();
        let unnamed = |room: &&Room| {
            room.is_task() && room.state.auto && room.state.name == UNNAMED && room.admin() == me
        };
        let name = usable_name(text);
        let name = name.trim_end_matches(['.', '…']);
        if self.rooms.get(chat).filter(unnamed).is_some() && !name.is_empty() {
            self.rename_group(chat, name, (true, How::Asked), out);
        }
    }

    /// First looks for what the new members will see of the conversation (GRP-043).
    pub(crate) fn add_members(
        &mut self,
        group: &str,
        members: Vec<String>,
        how: How,
        out: &mut Outside,
    ) {
        if members.iter().any(|who| key(who).is_none()) {
            return self.failed("nobody was added: a member has no valid key");
        }
        let Some(room) = self.as_admin(group) else {
            return;
        };
        // Who comes back wrote some of it.
        let batch = vec![history::last(&room, &members)];
        self.changing.insert(group.into());
        let after = crate::After::Adding(group.into(), members, how);
        self.submit(batch, after, out);
    }

    pub(crate) fn add_with_history(
        &mut self,
        (group, members, how): (String, Vec<String>, How),
        answer: Answer,
        out: &mut Outside,
    ) {
        let rows = match answer {
            Ok(rows) => rows,
            Err(error) => {
                self.free(&group, out);
                return self.not_changed(how, &error.0, out);
            }
        };
        if let How::For(request) = &how {
            if !self.still_allowed(request) {
                let why = "the phantom that asked, or the one to add, is being taken out";
                self.answer(request, Err(("refused", why)), out);
                return self.free(&group, out);
            }
        }
        let mut room = self.rooms[&group].clone();
        let mut packets = Vec::new();
        for new in members.iter().filter_map(|who| key(who)) {
            let who = new.to_hex();
            let (is_in, went) = match how {
                How::Again(at) => (true, Some(at)),
                _ => (false, room.state.went().get(&*who).copied()),
            };
            if room.state.has(&who) != is_in {
                continue;
            }
            let after = went.map_or(0, |at| room.again_at(at));
            let now = self.next_time(out).max(after);
            self.last_written = now;
            let at = if is_in { after } else { now };
            let to = self.others(&room);
            if !is_in {
                let what = What::Add {
                    target_pubkey: who,
                    as_of: None,
                };
                packets.extend(self.tell(&mut room, what, &to, at));
            }
            let content = content(&room.whole(), &self.me(), &room);
            let invitation = self.group_control(&group, &[new], content, at);
            packets.push(Packet::new(invitation, new, ""));
            let ids = history::newest(&rows[0]);
            if !ids.is_empty() {
                let now = self.next_time(out);
                packets.push(self.older(&group, new, ids, now));
            }
        }
        if let How::Again(at) = how {
            let now = self.next_time(out);
            room.facts.answered.push((at, now, members));
        }
        self.save_room(room, packets, how, out);
    }

    pub(crate) fn remove_member(&mut self, group: &str, who: &str, how: How, out: &mut Outside) {
        let Some(mut room) = self.as_admin(group) else {
            return;
        };
        if who == self.me() || !room.state.has(who) {
            return self.failed("this cannot be removed from the group");
        }
        // Also the one who goes is told (GRP-050).
        let (now, to) = (self.next_time(out), self.others(&room));
        let what = What::Remove {
            target_pubkey: who.into(),
            as_of: None,
            said_at: None,
            proof: None,
        };
        let packets = self.tell(&mut room, what, &to, now);
        self.save_room(room, packets, how, out);
    }

    pub(crate) fn make_admin(&mut self, group: &str, who: &str, out: &mut Outside) {
        let Some(mut room) = self.as_admin(group) else {
            return;
        };
        let new = key(who).filter(|_| room.state.has(who) && who != self.me());
        let now = self.next_time(out);
        let after = proofs::last(&room.state.proofs).unwrap_or_default();
        let proof = new
            .and_then(|new| hand_over(&mut out.random, &self.keys, group, &new, after, now).ok());
        let Some(proof) = proof else {
            return self.failed("this is no member of the group");
        };
        let what = What::Admin {
            admin_pubkey: who.into(),
            proof: Some(json!(proof)),
            told: Vec::new(),
        };
        let to = self.others(&room);
        let packets = self.tell(&mut room, what, &to, now);
        self.save_room(room, packets, How::Asked, out);
    }

    /// The admin deletes a group for everyone, a member leaves it.
    pub(crate) fn end_group(&mut self, group: &str, for_everyone: bool, out: &mut Outside) {
        let me = self.me();
        let room = self
            .rooms
            .get(group)
            .filter(|room| room.is_live() && !room.is_old());
        let Some(mut room) = room.cloned() else {
            return self.failed("you are not in this group any more");
        };
        if (room.admin() == me) != for_everyone {
            return self.failed(if for_everyone {
                "only the admin can delete a group"
            } else {
                "the admin cannot leave: make someone else admin, or delete the group"
            });
        }
        let to = self.others(&room);
        if for_everyone {
            let now = self.next_time(out);
            let packets = self.tell(&mut room, What::End, &to, now);
            return self.save_room(room, packets, How::Asked, out);
        }
        // First what we still have to give them.
        let reads = to.iter().flat_map(|who| history::ready(group, who));
        self.changing.insert(group.into());
        self.submit(reads.collect(), crate::After::Leaving(group.into()), out);
    }

    /// The group is as it was when the person left it, because it was in `changing` since. If the
    /// store could not say what there is to give, we leave all the same.
    pub(crate) fn leave(&mut self, group: &str, answer: Answer, out: &mut Outside) {
        let mut room = self.rooms[group].clone();
        let (now, to) = (self.next_time(out), self.others(&room));
        let mut packets = self.leave_behind(group, &to, &answer.unwrap_or_default(), out);
        // They may have made us admin, and then this says who is next (GRP-047).
        let next = to.iter().min();
        let after = proofs::last(&room.state.proofs).unwrap_or_default();
        let proof = next
            .and_then(|next| leaving(&mut out.random, &self.keys, group, next, after, now).ok());
        let what = What::Leave {
            told: Vec::new(),
            proof: proof.map(|proof| json!(proof)),
        };
        packets.extend(self.tell(&mut room, what, &to, now));
        self.save_room(room, packets, How::Asked, out);
    }

    /// Nobody can be told: such a group can only be read (GRP-084).
    pub(crate) fn delete_old_group(&mut self, group: &str, out: &mut Outside) {
        let mut room = self.rooms[group].clone();
        let now = self.next_time(out);
        room.settle("", now);
        self.save_room(room, Vec::new(), How::Asked, out);
    }

    /// Saves what a group is now, with everything that follows from it.
    pub(crate) fn save_room(
        &mut self,
        room: Room,
        packets: Vec<Packet>,
        how: How,
        out: &mut Outside,
    ) {
        let (batch, went) = self.room_batch(&room, None, &packets, out);
        self.changing.insert(room.entry.id.clone());
        let after = After {
            room,
            packets,
            went,
            how,
        };
        self.submit(batch, crate::After::Room(after.into()), out);
    }

    pub(crate) fn room_batch(
        &mut self,
        room: &Room,
        envelope: Option<&str>,
        packets: &[Packet],
        out: &Outside,
    ) -> (Vec<Statement>, Vec<String>) {
        let (id, now) = (&*room.entry.id, self.next_time(out));
        let none = Room::new(id);
        let before = self.rooms.get(id).unwrap_or(&none);
        let mut went = before.members();
        went.retain(|who| !room.state.has(who));
        let mut came = room.members();
        came.retain(|who| !before.state.has(who));
        let mut batch = vec![room.save()];
        if room.is_live() {
            batch.push(Statement::new(
                "INSERT INTO chat (id) VALUES (?1) ON CONFLICT DO NOTHING",
                [id.into()],
            ));
            let behind = room.state.behind(&before.state, &room.facts, self.began);
            batch.extend(sort_out(id, &came, &behind, now));
            batch.push(history::note_deletes(room, now, self.began, true));
            // An end that turned out to be false keeps nothing out.
            batch.push(Statement::new(
                "UPDATE deleted SET at = ?2 WHERE what = 'chat' AND id = ?1 AND at > ?2",
                [id.into(), (room.facts.gone as i64).into()],
            ));
        } else {
            let until = room.facts.gone.max(room.facts.said_gone);
            batch.extend(wipe(
                id,
                room.facts.gone,
                until,
                (false, room.facts.removed),
            ));
        }
        batch.extend(envelope.map(handled));
        batch.extend(packets.iter().map(|packet| packet.save(None)));
        batch.extend(views_in(&[], id));
        (batch, went)
    }

    pub(crate) fn room_saved(&mut self, after: After, answer: Answer, out: &mut Outside) {
        let id = after.room.entry.id.clone();
        let rows = match answer {
            Ok(rows) => rows,
            Err(error) => {
                self.free(&id, out);
                return self.not_changed(after.how, &error.0, out);
            }
        };
        let (live, last) = (after.room.is_live(), after.room.facts.list.last());
        // What is written now builds on this change, so it is later.
        self.last_written = self.last_written.max(last.map_or(0, |fact| fact.at));
        let before = self.rooms.insert(id.clone(), after.room);
        let was_live = before.as_ref().is_some_and(Room::is_live);
        if live {
            let me = self.me();
            // What waits about a message that is back. Not for those who went now.
            self.relays.read_packets(&rows[7], self.now);
            self.relays.withdraw(|_, packet| {
                let gone = after.went.contains(&packet.reader.to_hex());
                gone && packet.is_about_a_message() && chat_of(&packet.event, &me) == id
            });
            // What [`sort_out`] deleted, took out and put back.
            let (deleted, gone, back) = (&rows[3], &rows[5], &rows[6]);
            self.messages_gone(deleted);
            self.messages_gone(gone);
            let changed = !(gone.is_empty() && back.is_empty() && after.went.is_empty());
            if changed && self.is_open(&id) {
                self.history(id.clone(), None, out);
            }
        } else if was_live {
            let by_other = matches!(after.how, How::Heard { by_other: true });
            self.chat_gone(&id, by_other);
        }
        self.show(&rows, after.packets, out);
        let members = before.map(|room| room.members()).unwrap_or_default();
        let mut came = self.rooms[&id].members();
        if members != came {
            self.people_changed(out);
        }
        // Who is no contact may have confirmed a message before we knew them.
        came.retain(|who| !members.contains(who) && !self.people.is_contact(who));
        came.into_iter()
            .for_each(|who| self.read_waiting(Some(who)));
        self.read_waiting(Some(id.clone()));
        match after.how {
            How::Made(press) => {
                self.free(&press, out);
                self.changes.push(Change::Added { chat: id.clone() });
            }
            How::For(request) => self.answer(&request, Ok("done"), out),
            How::Asked | How::Again(_) | How::Heard { .. } => {}
        }
        self.free(&id, out);
        // Others may have lost it to the same delete. If what waited changes the group, we look after that.
        let room = self.rooms[&id].clone();
        if let Some(end) = room.lost_to().filter(|_| !self.changing.contains(&id)) {
            self.invite_again(&room, &end, out);
        }
    }

    fn not_changed(&mut self, how: How, why: &str, out: &mut Outside) {
        match how {
            How::Made(press) => {
                self.free(&press, out);
                self.failed(why);
            }
            How::Asked => self.failed(why),
            How::For(request) => self.answer(&request, Err(("error", why)), out),
            How::Again(_) | How::Heard { .. } => {}
        }
    }

    pub(crate) fn read_rooms(&mut self, rows: &[Row]) {
        let rooms = rows.iter().filter_map(Room::read);
        self.rooms = rooms.map(|room| (room.entry.id.clone(), room)).collect();
        // The next change is later than all before it, also by another clock.
        let facts = self.rooms.values().flat_map(|room| &room.facts.list);
        self.last_written = facts.map(|fact| fact.at).max().unwrap_or(0);
    }
}

macro_rules! written_away {
    () => {
        "SELECT m.id FROM away CROSS JOIN message AS m ON m.chat = away.chat AND m.sender = who
             AND m.written_at >= since AND m.written_at < until WHERE away.chat = ?1
         UNION ALL SELECT id FROM message AS m WHERE chat = ?1 AND given_by IS NOT NULL
             AND NOT EXISTS (SELECT 1 FROM reign WHERE reign.chat = m.chat AND who = given_by
                 AND given_at >= since AND given_at < until)"
    };
}
macro_rules! columns {
    () => {
        "id, chat, sender, written_at, position, text, folded, file, reply_to, edited_at, state,
         given_by, given_at"
    };
}

pub(crate) use columns;

/// Deletes what somebody deleted who was admin then, takes out what was written by
/// somebody who was not in the group then, or sent on by somebody who was not admin, and
/// puts back what was taken out and does count, as the changes of the group are now. It is
/// as read or unread as it was. The second returns the ids that are deleted, the fourth those
/// that went, the fifth those that are back, and the sixth what waits to be sent about these.
fn sort_out(group: &str, came: &[String], behind: &[Behind], now: u64) -> [Statement; 11] {
    let id = || Vec::from([group.into()]);
    let new = |sql| Statement::new(sql, id());
    [
        new(
            "DELETE FROM deleted WHERE chat = ?1 AND by IS NOT NULL AND NOT EXISTS (
                 SELECT 1 FROM deleted_by_admin AS d WHERE d.chat = ?1 AND message = id)",
        ),
        Statement::new("INSERT INTO deleted (what, id, chat, at, by, maker, made, told)
                 SELECT 'message', message, chat, ?2, who, who, at, told FROM deleted_by_admin AS d
                 WHERE chat = ?1 AND EXISTS (
                     SELECT 1 FROM message WHERE id = d.message AND chat = ?1
                     UNION ALL SELECT 1 FROM outside WHERE id = d.message AND chat = ?1)
                 ON CONFLICT DO NOTHING RETURNING id", [group.into(), (now as i64).into()]),
        new(concat!(
            "INSERT INTO outside (",
            columns!(),
            ", unread) SELECT ",
            columns!(),
            ", unread FROM message WHERE id IN (",
            written_away!(),
            ") ON CONFLICT DO NOTHING"
        )),
        new(concat!(
            "DELETE FROM message WHERE id IN (",
            written_away!(),
            ") RETURNING id"
        )),
        // A trigger keeps those out that still do not count.
        new(concat!(
            "INSERT INTO message (",
            columns!(),
            ", unread) SELECT ",
            columns!(),
            ", unread AND position > coalesce((SELECT elsewhere FROM read_position
                 WHERE read_position.chat = outside.chat), 0)
             FROM outside WHERE chat = ?1 ON CONFLICT DO NOTHING RETURNING id"
        )),
        outgoing(Some((group, came))),
        // What we noted while another one was admin is for us to tell now. That one may never
        // have got it. A delete goes also to who was out since: they may have got the message again.
        Statement::new(
            "UPDATE older SET at = ?2, kept_since = NULL WHERE chat = ?1 AND at > 0
                 AND (NOT EXISTS (SELECT 1 FROM away WHERE chat = ?1 AND who = reader AND until > at)
                     OR EXISTS (SELECT 1 FROM deleted WHERE what = 'message' AND id = message AND chat = ?1))
                 AND NOT EXISTS (SELECT 1 FROM own_reign WHERE chat = ?1 AND at >= since AND at < until)
                 AND EXISTS (SELECT 1 FROM own_reign WHERE chat = ?1 AND ?2 >= since AND ?2 < until)",
            [group.into(), (now as i64).into()],
        ),
        // What somebody may miss: see [`State::behind`].
        Statement::new(
            concat!("INSERT INTO older (chat, reader, message, at)
             SELECT ?1, value ->> 0, m.id, ?3 FROM json_each(?2) JOIN message AS m ON chat = ?1
             WHERE (sender != value ->> 0 OR written_at < value ->> 5)
                 AND written_at >= value ->> 1 AND written_at < value ->> 2
                 AND (value ->> 3 OR EXISTS (SELECT 1 FROM outside
                     WHERE id = m.id AND coalesce(given_by || given_at, '') = coalesce(m.given_by || m.given_at, '')))
                 AND NOT (", too_old!("m", "value ->> 4", "value ->> 5"), ")
                 -- What its writer sent to them they have, if they were not invited after it.
                 AND (written_at < value ->> 5
                     OR NOT EXISTS (SELECT 1 FROM unconfirmed WHERE message = m.id AND reader = value ->> 0)
                     AND NOT EXISTS (SELECT 1 FROM older WHERE chat = ?1
                         AND reader = value ->> 0 AND message = m.id))
             ON CONFLICT DO UPDATE SET at = excluded.at, kept_since = NULL WHERE NOT EXISTS (
                 SELECT 1 FROM own_reign WHERE chat = ?1 AND at > 0 AND at >= since AND at < until)"),
            [
                group.into(),
                (&*json!(behind).to_string()).into(),
                (now as i64).into(),
            ],
        ),
        new("DELETE FROM outside WHERE chat = ?1 AND EXISTS (SELECT 1 FROM message AS m
                 WHERE m.id = outside.id AND (m.given_by IS NULL
                     OR m.given_by = outside.given_by AND m.given_at = outside.given_at))"),
        // Nobody waits any more for those who went (GRP-009). What failed has to be with somebody.
        new("UPDATE message SET state = 2 WHERE state < 2 AND chat = ?1
                 AND EXISTS (SELECT 1 FROM unconfirmed WHERE message = id)
                 AND NOT EXISTS (SELECT 1 FROM awaits WHERE message = id)
                 AND (state >= 0 OR EXISTS (SELECT 1 FROM unconfirmed JOIN member
                     ON member.chat = ?1 AND member.id = reader WHERE message = message.id AND has = 1))"),
        // The newest of each, however much somebody sends.
        Statement::new(
            "DELETE FROM outside WHERE rowid IN (SELECT rowid FROM (
                 SELECT rowid, sum(length(text) + 200) OVER (
                     PARTITION BY coalesce(given_by, sender) ORDER BY written_at DESC, id) AS so_far
                 FROM outside WHERE chat = ?1) WHERE so_far > ?2)",
            [group.into(), OUTSIDE.into()],
        ),
    ]
}

/// The text of a group message, as today's app writes it.
pub(crate) fn text(text: &str, reply_to: Option<&str>, now: u64) -> Json {
    let mut content = json!({
        "type": "text", "content": text, "id": now.to_string(), "timestamp": now,
    });
    if let Some(id) = reply_to {
        content["replyToRumorId"] = id.into();
    }
    content
}
