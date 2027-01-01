//! What a person does with a group or task, and what comes in about one. What a group
//! is stands in `room.rs`.
use nostr::{Event, PublicKey};
use phantomyard_chat_protocol::crypto::{hand_over, Rumor};
use phantomyard_chat_protocol::envelope::{parse_envelope, Envelope};
use phantomyard_chat_protocol::group_control::rumor_instant;
use serde_json::{json, Value as Json};

use crate::deletes::wipe;
use crate::messages::{tag, views_in};
use crate::receiving::{chat_of, handled};
use crate::records::{Entry, Group};
use crate::relays::Packet;
use crate::requests::Request;
use crate::room::{admin_after, is_group, is_old, key, Fact, Facts, Room, What, UNNAMED};
use crate::store::{Answer, Row, Statement};
use crate::{history, reactions, sending, Change, Core, Outside, Then, Write};

/// A change with a later date than this waits (GRP-049).
pub(crate) const AHEAD_MS: u64 = 60_000;
/// In characters.
const LONGEST_NAME: usize = 128;

/// A group was saved, or not.
pub(crate) struct After {
    room: Room,
    packets: Vec<Packet>,
    /// Who is not in it any more.
    went: Vec<String>,
    how: How,
}

pub(crate) enum How {
    /// The person did it.
    Asked,
    /// The person made it, with this name for the press.
    Made(String),
    /// A phantom asked for it.
    For(Request),
    /// It came in, from someone else or from another device.
    Heard { by_other: bool },
}

/// One line without spaces around it, and not too long.
pub(crate) fn usable_name(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    let name: String = words.join(" ").chars().take(LONGEST_NAME).collect();
    name.trim_end().to_owned()
}

/// What a control message changes. `None` if it is damaged or says nothing.
fn read(kind: &str, said: &Json, by: &str, at: u64) -> Option<What> {
    let who = |field: &str| Some(key(said[field].as_str()?)?.to_hex());
    let name = || Some(usable_name(said["groupName"].as_str()?)).filter(|name| !name.is_empty());
    let auto = said["auto"] == true;
    Some(match kind {
        "group_create" => {
            let members = said["memberPubkeys"].as_array()?.iter();
            let members = members.map(|who| Some(key(who.as_str()?)?.to_hex()));
            let members: Vec<String> = members.collect::<Option<_>>()?;
            let (name, task) = (name()?, said["groupKind"] == "session");
            What::Start {
                named_at: said["groupNameAt"].as_u64().unwrap_or(at),
                auto: auto || task && name == UNNAMED,
                name,
                members: members.contains(&by.to_owned()).then_some(members)?,
                task,
                replaces: said["supersedesGroupId"].as_str().map(str::to_owned),
                proofs: said["adminProofs"].as_array().cloned().unwrap_or_default(),
            }
        }
        "group_add_member" => What::Add {
            who: who("targetPubkey")?,
        },
        "group_remove_member" => What::Remove {
            who: who("targetPubkey")?,
        },
        "group_leave" => What::Remove { who: by.into() },
        "group_info_update" => What::Name {
            name: name()?,
            auto,
        },
        "group_admin_transfer" => What::Admin {
            who: who("adminPubkey")?,
            proof: said.get("proof").cloned(),
        },
        "group_delete" => What::End,
        _ => return None,
    })
}

/// The other way round.
fn write(what: &What, by: &str, room: &Room) -> Json {
    let members = room.members();
    match what {
        What::Start {
            name,
            named_at,
            auto,
            members,
            task,
            proofs,
            ..
        } => {
            let mut content = json!({
                "type": "group_create", "groupName": name, "groupNameAt": named_at, "auto": auto,
                "memberPubkeys": members, "adminPubkey": by,
            });
            if *task {
                content["groupKind"] = "session".into();
            }
            if !proofs.is_empty() {
                content["adminProofs"] = json!(proofs);
            }
            content
        }
        What::Add { who } => json!({
            "type": "group_add_member", "targetPubkey": who, "memberPubkeys": members,
            "groupName": room.state.name,
        }),
        What::Remove { who } if who == by => json!({"type": "group_leave"}),
        What::Remove { who } => json!({"type": "group_remove_member", "targetPubkey": who}),
        What::Name { name, auto } => {
            json!({"type": "group_info_update", "groupName": name, "auto": auto})
        }
        What::Admin { who, proof } => {
            json!({"type": "group_admin_transfer", "adminPubkey": who, "proof": proof})
        }
        What::End => json!({"type": "group_delete"}),
    }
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

    fn others(&self, room: &Room) -> Vec<PublicKey> {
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
        let tags: [&[&str]; 2] = [&["control", "true"], &["group", group]];
        self.rumor(readers, content.to_string(), &tags, now)
    }

    /// Makes one change to `room`, and the packets that tell `to` and the own devices.
    fn tell(&self, room: &mut Room, what: What, to: &[PublicKey], at: u64) -> Vec<Packet> {
        let me = self.me();
        let fact = Fact {
            at,
            by: me.clone(),
            what,
        };
        room.facts.add(fact.clone());
        let id = room.entry.id.clone();
        room.settle(&me, at);
        let content = write(&fact.what, &me, room);
        self.packets(self.group_control(&id, to, content, at), to, "")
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
            name,
            named_at: now,
            auto: task,
            members: all,
            task,
            replaces: None,
            proofs: Vec::new(),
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
        let packets = self.tell(&mut room, What::Name { name, auto }, &to, now);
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
        let batch = vec![history::last(&room)];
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
        let mut room = self.rooms[&group].clone();
        let mut packets = Vec::new();
        for new in members.iter().filter_map(|who| key(who)) {
            let who = new.to_hex();
            if room.state.has(&who) {
                continue;
            }
            let went = room.state.went().get(&*who).copied();
            // In the same second as the removal it would not count.
            let after = went.map_or(0, |at| (at / 1000 + 1) * 1000);
            let at = self.next_time(out).max(after);
            self.last_written = at;
            let to = self.others(&room);
            packets.extend(self.tell(&mut room, What::Add { who }, &to, at));
            let whole = What::Start {
                name: room.state.name.clone(),
                named_at: room.state.named_at,
                auto: room.state.auto,
                members: room.members(),
                task: room.is_task(),
                replaces: None,
                proofs: room.state.proofs.clone(),
            };
            let content = write(&whole, &self.me(), &room);
            let invitation = self.group_control(&group, &[new], content, at);
            packets.push(Packet::new(invitation, new, ""));
            for content in history::parts(&rows[0], &new) {
                let now = self.next_time(out);
                let part = self.group_control(&group, &[new], content, now);
                packets.push(Packet::new(part, new, ""));
            }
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
        let what = What::Remove { who: who.into() };
        let packets = self.tell(&mut room, what, &to, now);
        self.save_room(room, packets, how, out);
    }

    pub(crate) fn make_admin(&mut self, group: &str, who: &str, out: &mut Outside) {
        let Some(mut room) = self.as_admin(group) else {
            return;
        };
        let new = key(who).filter(|_| room.state.has(who) && who != self.me());
        let now = self.next_time(out);
        let proof =
            new.and_then(|new| hand_over(&mut out.random, &self.keys, group, &new, now).ok());
        let Some(proof) = proof else {
            return self.failed("this is no member of the group");
        };
        let what = What::Admin {
            who: who.into(),
            proof: Some(json!(proof)),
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
        let what = if for_everyone {
            What::End
        } else {
            What::Remove { who: me }
        };
        let (now, to) = (self.next_time(out), self.others(&room));
        let packets = self.tell(&mut room, what, &to, now);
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
    fn save_room(&mut self, room: Room, packets: Vec<Packet>, how: How, out: &mut Outside) {
        let (batch, went) = self.room_batch(&room, None, &packets);
        self.changing.insert(room.entry.id.clone());
        let after = After {
            room,
            packets,
            went,
            how,
        };
        self.submit(batch, crate::After::Room(after.into()), out);
    }

    fn room_batch(
        &self,
        room: &Room,
        envelope: Option<&str>,
        packets: &[Packet],
    ) -> (Vec<Statement>, Vec<String>) {
        let id = &*room.entry.id;
        let before = self.rooms.get(id);
        let before = before.map(|room| room.state.went()).unwrap_or_default();
        let mut went = room.state.went();
        went.retain(|who, at| before.get(who) != Some(at));
        let mut batch = vec![room.save()];
        if room.is_live() {
            batch.push(Statement::new(
                "INSERT INTO chat (id) VALUES (?1) ON CONFLICT DO NOTHING",
                [id.into()],
            ));
        } else {
            batch.extend(wipe(id, room.facts.gone, false));
        }
        if !went.is_empty() {
            batch.extend(without(id, &json!(went).to_string()));
        }
        batch.extend(envelope.map(handled));
        batch.extend(packets.iter().map(|packet| packet.save(None)));
        batch.extend(views_in(&[], id));
        (batch, went.into_keys().map(str::to_owned).collect())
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
            self.relays.withdraw(|_, packet| {
                let gone = after.went.contains(&packet.reader.to_hex());
                gone && packet.is_about_a_message() && chat_of(&packet.event, &me) == id
            });
            if !after.went.is_empty() {
                self.messages_gone(&rows[2]);
                if self.is_open(&id) {
                    self.history(id.clone(), None, out);
                }
            }
        } else if was_live {
            let by_other = matches!(after.how, How::Heard { by_other: true });
            self.chat_gone(&id, by_other);
        }
        self.show(&rows, after.packets, out);
        let members = before.map(|room| room.members()).unwrap_or_default();
        if members != self.rooms[&id].members() {
            self.people_changed(out);
        }
        self.read_waiting(Some(id.clone()));
        match after.how {
            How::Made(press) => {
                self.free(&press, out);
                self.changes.push(Change::Added { chat: id.clone() });
            }
            How::For(request) => self.answer(&request, Ok("done"), out),
            How::Asked | How::Heard { .. } => {}
        }
        self.free(&id, out);
    }

    fn not_changed(&mut self, how: How, why: &str, out: &mut Outside) {
        match how {
            How::Made(press) => {
                self.free(&press, out);
                self.failed(why);
            }
            How::Asked => self.failed(why),
            How::For(request) => self.answer(&request, Err(("error", why)), out),
            How::Heard { .. } => {}
        }
    }

    /// Takes in what someone wrote in a group, or about one.
    pub(crate) fn take_in_group(
        &mut self,
        event: &Event,
        rumor: &Rumor,
        group: String,
        out: &mut Outside,
    ) {
        let (by, at) = (&*rumor.pubkey, rumor_instant(rumor));
        let envelope = event.id.to_hex();
        let said: Json = serde_json::from_str(&rumor.content).unwrap_or_default();
        let kind = said["type"].as_str().unwrap_or_default();
        let is_control = tag(rumor, "control").is_some();
        let gone = self.rooms.get(&group).map_or(0, |room| room.facts.gone);
        if !is_group(&group) || at / 1000 <= gone / 1000 || is_control && said["groupId"] != *group
        {
            return self.ignore(envelope, out);
        }
        if is_control && is_change(kind) {
            return match read(kind, &said, by, at) {
                // Nobody can prove that they may change one with an old-style id.
                Some(what) if !is_old(&group) => {
                    let by = by.to_owned();
                    self.take_in_fact(event, rumor, (group, Fact { at, by, what }), out);
                }
                _ => self.ignore(envelope, out),
            };
        }
        if self.people.is_blocked(by) {
            return self.ignore(envelope, out);
        }
        let room = self.rooms.get(&group);
        let Some(room) = room.filter(|r| r.is_live() && r.state.had(by, at)) else {
            // Perhaps we do not know yet that they are a member, or that we are.
            return self.wait_for(event, rumor, out);
        };
        let is_admin = room.admin() == by;
        let text = |field: &str| said[field].as_str().unwrap_or_default().to_owned();
        let target = text("targetEventId");
        match (kind, parse_envelope(&rumor.content)) {
            ("group_edit_message", _) if is_control => {
                let batch = sending::edit(&target, &group, by, &text("newText"), at as i64);
                self.done(envelope, Some(batch.to_vec()), &target, Vec::new(), out);
            }
            ("group_reaction", _) if is_control => {
                let (emoji, on) = (text("emoji"), said["removed"] != true);
                if !reactions::is_emoji(&emoji) {
                    return self.ignore(envelope, out);
                }
                let save = reactions::save(&target, &group, by, &emoji, on, at as i64);
                self.done(envelope, Some(vec![save]), &target, Vec::new(), out);
            }
            ("group_delete_message", _) if is_control => {
                let ids = said["eventIds"].as_array().into_iter().flatten();
                let ids = ids.filter_map(|id| Some(id.as_str()?.to_owned())).collect();
                self.take_in_delete(envelope, ids, (&group, by, is_admin), out);
            }
            ("group_history_backfill", _) if is_control => {
                if !is_admin {
                    return self.wait_for(event, rumor, out);
                }
                let (ids, mut batch) =
                    history::take_in(room, &said, &self.me(), out.clock.now_ms());
                batch.push(handled(&envelope));
                batch.extend(views_in(&ids, &group));
                self.keep(Write::new(envelope, batch), out);
            }
            (_, Envelope::Plain(text) | Envelope::Text { content: text, .. }) if !is_control => {
                self.take_in_text(envelope, rumor, group, text, out);
            }
            // A later version reads it.
            _ => {
                self.unread(event, false, (Some(&group), None), out);
            }
        }
    }

    /// Keeps it until the group or the rights of this member have changed: perhaps what
    /// makes them a member is still on its way. Anybody can write such a thing, so what
    /// is from nobody we know goes first when there is no room.
    fn wait_for(&mut self, event: &Event, rumor: &Rumor, out: &mut Outside) {
        let (by, group) = (&*rumor.pubkey, tag(rumor, "group").unwrap_or_default());
        let is_member = self.rooms.get(group).is_some_and(|room| room.state.has(by));
        let known = is_member || by == self.me() || self.people.is_contact(by);
        let control_by = tag(rumor, "control").map(|_| by);
        self.unread(event, !known, (Some(group), control_by), out);
    }

    fn take_in_fact(
        &mut self,
        event: &Event,
        rumor: &Rumor,
        (group, fact): (String, Fact),
        out: &mut Outside,
    ) {
        let (me, by, envelope) = (self.me(), fact.by.clone(), event.id.to_hex());
        let known = by == me || self.people.is_contact(&by);
        let mut room = self.rooms.get(&group).cloned();
        let mut room = room.take().unwrap_or_else(|| Room::new(&group));
        let counts = if room.is_live() {
            if fact.at / 1000 < room.start().0 / 1000 || room.facts.list.contains(&fact) {
                return self.ignore(envelope, out);
            }
            room.facts.allows(&fact)
        } else {
            if self.people.is_blocked(&by) {
                return self.ignore(envelope, out);
            }
            let invited = |members: &Vec<String>, proofs: &Vec<Json>| {
                members.contains(&me) && admin_after(&group, proofs).as_ref() == Some(&by)
            };
            matches!(&fact.what, What::Start { members, proofs, .. }
                if known && invited(members, proofs))
        };
        if !counts || fact.at > out.clock.now_ms() + AHEAD_MS {
            return self.wait_for(event, rumor, out);
        }
        let by_other = by != me;
        let before = room.clone();
        room.facts.add(fact.clone());
        room.settle(&me, fact.at);
        let mut packets = Vec::new();
        if room.is_live() && before.is_live() && room.admin() == me && room.face() != before.face()
        {
            packets = self.pass_on(&mut room, rumor, fact.what, out);
        }
        let (batch, went) = self.room_batch(&room, Some(&envelope), &packets);
        self.changing.insert(group);
        let mut write = Write::new(envelope, batch);
        write.then = Then::Room(Box::new(After {
            room,
            packets,
            went,
            how: How::Heard { by_other },
        }));
        self.keep(write, out);
    }

    /// Whoever made this change did not know all members yet. As the admin, tells the
    /// others.
    fn pass_on(
        &mut self,
        room: &mut Room,
        rumor: &Rumor,
        what: What,
        out: &mut Outside,
    ) -> Vec<Packet> {
        let told = |who: &PublicKey| {
            let who = who.to_hex();
            let named = |tag: &Vec<String>| tag.len() > 1 && tag[0] == "p" && tag[1] == who;
            who == rumor.pubkey || rumor.tags.iter().any(named)
        };
        let mut missed = self.others(room);
        missed.retain(|who| !told(who));
        let is_so = match &what {
            What::Add { who } => room.state.has(who),
            What::Remove { who } => !room.state.has(who),
            What::Name { name, .. } => room.state.name == *name,
            _ => false,
        };
        if missed.is_empty() || !is_so {
            return Vec::new();
        }
        let now = self.next_time(out);
        self.tell(room, what, &missed, now)
    }

    /// Groups as another device of this account has them. All that belongs together
    /// has to come at once: a replaced group and the one that replaces it.
    pub(crate) fn learn_groups(&mut self, entries: Vec<Entry<Group>>, out: &mut Outside) {
        let data = entries.iter().filter_map(|entry| entry.data.clone());
        let here = self
            .rooms
            .values()
            .filter_map(|room| room.entry.data.clone());
        let live: Vec<Group> = data.chain(here).collect();
        for entry in entries {
            let id = entry.id.clone();
            let before = self.rooms.get(&id);
            let was_live = before.is_some_and(Room::is_live);
            if !is_group(&id)
                || self.changing.contains(&id)
                // Putting two live ones together is up to part 5.
                || was_live && !entry.deleted
                || before.is_some_and(|room| !entry.wins(&room.entry))
            {
                continue;
            }
            // Nobody deleted this one: another took its place, and its history stays.
            if let Some(room) = before.filter(|room| was_live && room.is_old()) {
                let replaces = |group: &Group| {
                    let old = group
                        .unknown
                        .get("supersededGroupIds")
                        .and_then(Json::as_array);
                    group.group_id.starts_with(room.admin())
                        && old.is_some_and(|old| old.iter().any(|old| *old == *id))
                };
                if live.iter().any(replaces) {
                    continue;
                }
            }
            let mut room = Room::new(&id);
            let end = entry.updated_at.saturating_mul(1000);
            match &entry.data {
                Some(data) if !entry.deleted => {
                    let more = |field: &str| data.unknown.get(field);
                    let number = |field: &str| more(field).and_then(Json::as_u64);
                    let named = more("infoUpdatedAt").and_then(|info| info["name"].as_u64());
                    let proofs = more("adminProofs").and_then(Json::as_array);
                    room.facts.list = vec![Fact {
                        at: number("updatedAt").unwrap_or(end),
                        by: data.admin_pubkey.clone(),
                        what: What::Start {
                            name: data.name.clone(),
                            named_at: named.unwrap_or(0) * 1000,
                            auto: data.is_task()
                                && more("autoName").is_none_or(|name| *name == *data.name),
                            members: data.members.clone(),
                            task: data.is_task(),
                            replaces: None,
                            proofs: proofs.cloned().unwrap_or_default(),
                        },
                    }];
                    let kept = entry.clone();
                    room.entry = entry;
                    room.settle(&self.me(), end);
                    if !room.is_live() {
                        continue;
                    }
                    // It says itself when it changed.
                    room.entry = kept;
                }
                _ => {
                    room.entry = Entry::deleted(&id, entry.updated_at);
                    room.facts = Facts {
                        gone: end + 999,
                        ..Facts::default()
                    };
                }
            }
            self.save_room(room, Vec::new(), How::Heard { by_other: false }, out);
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

fn is_change(kind: &str) -> bool {
    const CHANGES: [&str; 7] = [
        "group_create",
        "group_add_member",
        "group_remove_member",
        "group_leave",
        "group_info_update",
        "group_admin_transfer",
        "group_delete",
    ];
    CHANGES.contains(&kind)
}

/// What goes when people leave, or are removed. `went` is who and when, as JSON. The
/// first statement returns the ids of what they wrote after that.
fn without(group: &str, went: &str) -> [Statement; 4] {
    let values = || [group.into(), went.into()];
    [
        Statement::new(
            "DELETE FROM message WHERE chat = ?1 AND EXISTS (
                 SELECT 1 FROM json_each(?2) WHERE key = sender AND value < written_at)
             RETURNING id",
            values(),
        ),
        // Nobody waits for them any more (GRP-009).
        Statement::new(
            "UPDATE message SET state = 2 WHERE state IN (0, 1) AND chat = ?1
                 AND id IN (SELECT message FROM unconfirmed
                     WHERE reader IN (SELECT key FROM json_each(?2)))
                 AND NOT EXISTS (SELECT 1 FROM unconfirmed WHERE message = message.id AND has = 0
                     AND reader NOT IN (SELECT key FROM json_each(?2)))",
            values(),
        ),
        Statement::new(
            "DELETE FROM unconfirmed WHERE reader IN (SELECT key FROM json_each(?2))
                 AND message IN (SELECT id FROM message WHERE chat = ?1)",
            values(),
        ),
        Statement::new(
            "DELETE FROM outgoing WHERE reader IN (SELECT key FROM json_each(?2))
                 AND about IN (SELECT id FROM message WHERE chat = ?1)",
            values(),
        ),
    ]
}

/// The text of a group message, as today's app writes it.
pub(crate) fn text(text: &str, reply_to: Option<&str>, now: u64) -> String {
    let mut content = json!({
        "type": "text", "content": text, "id": now.to_string(), "timestamp": now,
    });
    if let Some(id) = reply_to {
        content["replyToRumorId"] = id.into();
    }
    content.to_string()
}
