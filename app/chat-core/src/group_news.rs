//! What comes in about groups: from their members, from strangers, and from the other
//! devices of this account.
use nostr::{Event, PublicKey};
use phantomyard_chat_protocol::crypto::Rumor;
use phantomyard_chat_protocol::envelope::{parse_envelope, Envelope};
use phantomyard_chat_protocol::group_control::rumor_instant;
use serde_json::Value as Json;

use crate::groups::{After, How, AHEAD_MS};
use crate::messages::{tag, views_in};
use crate::receiving::handled;
use crate::records::{Entry, Group};
use crate::relays::Packet;
use crate::room::{admin_after, is_group, is_old, Fact, Room, What};
use crate::{history, reactions, sending, Core, Outside, Then, Write};

impl Core {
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
        let change = serde_json::from_value(said.clone()).ok();
        if let Some(what) = change.filter(|_| is_control) {
            // Nobody can prove that they may change one with an old-style id.
            if is_old(&group) {
                return self.ignore(envelope, out);
            }
            let by = by.to_owned();
            return self.take_in_fact(event, rumor, (group, Fact { at, by, what }), out);
        }
        if self.people.is_blocked(by) {
            return self.ignore(envelope, out);
        }
        let room = self.rooms.get(&group);
        let Some(room) = room.filter(|r| r.is_live() && r.state.had(by, at)) else {
            // Perhaps we do not know yet that they are a member, or that we are.
            return self.wait_for(event, rumor, out);
        };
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
                self.take_in_delete(envelope, ids, (&group, by, at as i64), out);
            }
            ("group_history_backfill", _) if is_control => {
                // Not whether they are now: they may have handed over right after it (GRP-046).
                if !room.state.had_admin(by, at) {
                    return self.wait_for(event, rumor, out);
                }
                let (ids, mut batch, all_known) =
                    history::take_in(room, &said, (by, at as i64), &self.me(), out.clock.now_ms());
                if all_known {
                    batch.push(handled(&envelope));
                }
                batch.extend(views_in(&ids, &group));
                self.keep(Write::new(envelope, batch), out);
                if !all_known {
                    self.wait_for(event, rumor, out);
                }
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
        let room = self.rooms.get(group);
        let is_member = room.is_some_and(|room| room.state.has(by));
        // Who was removed may not take the room of others, also if they are a contact.
        let went = room.is_some_and(|room| room.state.went().contains_key(by));
        let known = is_member || by == self.me() || self.people.is_contact(by) && !went;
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
                members.contains(&me)
                    && members.contains(&by)
                    && admin_after(&group, proofs).as_ref() == Some(&by)
            };
            matches!(&fact.what, What::Start { member_pubkeys, admin_proofs, .. }
                if known && invited(member_pubkeys, admin_proofs))
        };
        if !counts || fact.at > out.clock.now_ms() + AHEAD_MS {
            return self.wait_for(event, rumor, out);
        }
        let by_other = by != me;
        let before = room.clone();
        room.facts.add(fact.clone());
        room.settle(&me, fact.at);
        let mut packets = Vec::new();
        // What another own device changed is its own to tell: here it may be old, and would
        // get a new date.
        // Who leaves may not know who became admin: then whoever was it has to tell them.
        let was_admin = before.facts.until(fact.at).admin == me;
        let may_tell = by_other && (was_admin || room.admin() == me);
        let may_miss = may_tell && room.face() != before.face();
        if may_miss && room.is_live() && before.is_live() {
            packets = self.pass_on(&mut room, rumor, fact, out);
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
        fact: Fact,
        out: &mut Outside,
    ) -> Vec<Packet> {
        let told = |who: &PublicKey| {
            let who = who.to_hex();
            let named = |tag: &Vec<String>| tag.len() > 1 && tag[0] == "p" && tag[1] == who;
            // Who was invited after that got the members as they were known then.
            let heard =
                rumor.tags.iter().any(named) && room.state.came_after(&who, fact.at).is_none();
            who == rumor.pubkey || heard
        };
        let mut missed = self.others(room);
        missed.retain(|who| !told(who));
        let what = match fact.what {
            What::Leave => What::Remove {
                target_pubkey: rumor.pubkey.clone(),
            },
            what => what,
        };
        if let What::Add { target_pubkey } = &what {
            // Was invited.
            missed.retain(|who| who.to_hex() != *target_pubkey);
        }
        let is_so = match &what {
            What::Add { target_pubkey } => room.state.has(target_pubkey),
            What::Remove { target_pubkey } => !room.state.has(target_pubkey),
            What::Name { group_name, .. } => room.state.name == *group_name,
            _ => false,
        };
        if missed.is_empty() || !is_so {
            return Vec::new();
        }
        let came = |who: &PublicKey| room.state.came_after(&who.to_hex(), fact.at);
        let invited = missed.iter().filter_map(came).max();
        let at = match invited.filter(|at| room.facts.until(*at).admin == self.me()) {
            // Puts our own invitation right as of then: they may know a later admin.
            Some(at) => at,
            None if room.admin() == self.me() => self.next_time(out),
            // Who is not admin any more can only tell it as of then.
            None => fact.at,
        };
        self.tell(room, what, &missed, at)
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
            if let Some(room) = Room::learned(entry, &self.me()) {
                self.save_room(room, Vec::new(), How::Heard { by_other: false }, out);
            }
        }
    }
}
