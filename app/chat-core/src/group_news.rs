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
use crate::room::{is_group, is_old, Fact, Room, What};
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
        if !is_group(&group) || is_control && said["groupId"] != *group {
            return self.ignore(envelope, out);
        }
        let change = serde_json::from_value(said.clone()).ok();
        if let Some(mut what) = change.filter(|_| is_control) {
            if let What::Leave { told, .. } = &mut what {
                let named = rumor
                    .tags
                    .iter()
                    .filter(|tag| tag.len() > 1 && tag[0] == "p");
                *told = named.map(|tag| tag[1].clone()).collect();
            }
            // Nobody can prove that they may change one with an old-style id.
            if is_old(&group) {
                return self.ignore(envelope, out);
            }
            let by = by.to_owned();
            return self.take_in_fact(event, rumor, (group, Fact { at, by, what }), out);
        }
        let room = self.rooms.get(&group);
        if self.people.is_blocked(by) || room.is_some_and(|room| room.is_over(at)) {
            return self.ignore(envelope, out);
        }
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
        (group, mut fact): (String, Fact),
        out: &mut Outside,
    ) {
        let (me, by, envelope) = (self.me(), fact.by.clone(), event.id.to_hex());
        let mut last = fact.at;
        if let What::Remove {
            target_pubkey,
            as_of,
            said_at,
        } = &mut fact.what
        {
            // Nobody can tell a leaving before it. The date of the envelope says when they
            // told it, whenever it gets here.
            let sent = event.created_at.as_secs().saturating_mul(1000);
            let most = sent.saturating_add(999 + AHEAD_MS);
            as_of.take_if(|left| *left > last && *left > most);
            // When we are out, that is as of the news. An invitation after `asOf` still wins.
            if *target_pubkey == me {
                let left = as_of.take().filter(|left| *left <= last);
                *said_at = left.into_iter().chain(*said_at).min();
            }
            last = last.max(as_of.unwrap_or(0));
        }
        fact.check(&group);
        if matches!(fact.what, What::Admin { proof: None, .. }) {
            return self.ignore(envelope, out);
        }
        let known = by == me || self.people.is_contact(&by);
        let mut room = self.rooms.get(&group).cloned();
        let mut room = room.take().unwrap_or_else(|| Room::new(&group));
        if room.was_taken(&fact.what) {
            room.facts.gone = room.facts.gone.min(fact.at.saturating_sub(1_000));
        }
        if room.is_over(fact.at) {
            return self.ignore(envelope, out);
        }
        let counts = if room.is_live() {
            let is_older = fact.at / 1000 < room.start().0 / 1000;
            // A better proof counts also if it is older. Then the rest from that time may too.
            let is_better = room.state.gives_way(&fact.what);
            if room.facts.list.contains(&fact) || is_older && !room.state.is_said && !is_better {
                return self.ignore(envelope, out);
            }
            is_better || !is_older && room.facts.allows(&fact)
        } else {
            if self.people.is_blocked(&by) {
                return self.ignore(envelope, out);
            }
            // Who is not in the group believes the one who invites them (GRP-047). If that is a
            // false group, the real admin can still invite them to the real one.
            let old_word = fact.at / 1000 <= room.facts.said_gone / 1000;
            matches!(&fact.what, What::Start { member_pubkeys: all, is_said, .. }
                if known && all.contains(&me) && all.contains(&by) && !(*is_said && old_word))
        };
        if !counts || last > out.clock.now_ms() + AHEAD_MS {
            return self.wait_for(event, rumor, out);
        }
        let by_other = by != me;
        let before = room.clone();
        room.facts.add(fact.clone());
        room.settle(&me, fact.at);
        let mut packets = Vec::new();
        if room.is_live() && before.is_live() {
            packets = self.catch_up(&before, &room, fact.at);
            // Who was out already may have left before that.
            let left = match &fact.what {
                What::Leave { .. } => Some((&fact.by, fact.at)),
                What::Remove {
                    target_pubkey,
                    as_of,
                    ..
                } => Some((target_pubkey, as_of.unwrap_or(fact.at))),
                _ => None,
            };
            let earlier = left.is_some_and(|(who, left)| {
                before.state.had(who, left) && !room.state.had(who, left)
            });
            if earlier || room.face() != before.face() {
                packets.extend(self.pass_on(&mut room, rumor, fact, out));
            }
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

    /// What came in, dated `since`, may say that we were admin already, or that somebody was
    /// a member already, when something changed after it. Then nobody may have told them of
    /// that change, and it is for the admin of that time to do. It keeps its date, so it
    /// undoes nothing that came later. The same news a second time does not get here.
    fn catch_up(&self, before: &Room, room: &Room, since: u64) -> Vec<Packet> {
        let me = self.me();
        let mut packets = Vec::new();
        for fact in room.facts.list.iter().filter(|fact| fact.at > since) {
            let (what, told, at, was_ours) = match &fact.what {
                What::Leave { told, .. } => {
                    let tells = |room: &Room| {
                        let then = room.facts.until(fact.at);
                        then.tells(&me, &fact.by, told, fact.at)
                    };
                    let Some(at) = tells(room) else { continue };
                    let what = What::Remove {
                        target_pubkey: fact.by.clone(),
                        as_of: Some(fact.at),
                        said_at: None,
                    };
                    (what, &told[..], at, tells(before) == Some(at))
                }
                What::Add { .. } | What::Remove { .. } | What::Name { .. } | What::Admin { .. }
                    if fact.by == me =>
                {
                    (fact.what.clone(), &[][..], fact.at, true)
                }
                _ => continue,
            };
            let (then, seemed) = (room.facts.until(at), before.facts.until(at));
            // Who is a member after all may not hear that they are out.
            let about = match &what {
                What::Remove { target_pubkey, .. } => target_pubkey,
                _ => "",
            };
            let mut missed = self.others(room);
            missed.retain(|who| {
                let who = who.to_hex();
                who != about
                    && then.has(&who)
                    && !(was_ours && seemed.has(&who))
                    && !told.contains(&who)
            });
            if !missed.is_empty() {
                packets.extend(self.say(room, &what, (&missed, &missed), at));
            }
        }
        packets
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
        let me = self.me();
        let named = rumor
            .tags
            .iter()
            .filter(|tag| tag.len() > 1 && tag[0] == "p");
        let named: Vec<String> = named.map(|tag| tag[1].clone()).collect();
        let told = |who: &PublicKey| {
            let who = who.to_hex();
            // Who was invited after that got the members as they were known then.
            let heard = named.contains(&who) && room.state.came_after(&who, fact.at).is_none();
            who == rumor.pubkey || heard
        };
        let came = |who: &PublicKey| room.state.came_after(&who.to_hex(), fact.at);
        let invited_by_us = |at: &u64| room.facts.until(*at).admin == me;
        // What another own device changed is its own to tell. But whom we invited without
        // knowing it has to hear it from us.
        let then = room.facts.until(fact.at);
        let tells = then.tells(&me, &rumor.pubkey, &named, fact.at);
        let to_all = rumor.pubkey != me && (tells.is_some() || room.admin() == me);
        let (mut know, mut missed): (Vec<_>, Vec<_>) =
            self.others(room).into_iter().partition(told);
        missed.retain(|who| to_all || came(who).as_ref().is_some_and(invited_by_us));
        let mut what = match fact.what {
            What::Leave { .. } => What::Remove {
                target_pubkey: rumor.pubkey.clone(),
                as_of: None,
                said_at: None,
            },
            what => what,
        };
        if let What::Add { target_pubkey, .. } = &what {
            // Was invited.
            missed.retain(|who| who.to_hex() != *target_pubkey);
        }
        let is_so = match &what {
            What::Add { target_pubkey, .. } => room.state.has(target_pubkey),
            What::Remove { target_pubkey, .. } => !room.state.has(target_pubkey),
            What::Name { group_name, .. } => room.state.name == *group_name,
            _ => false,
        };
        if missed.is_empty() || !is_so {
            return Vec::new();
        }
        let invited = missed.iter().filter_map(came).max();
        let at = match invited.filter(invited_by_us) {
            // Puts our own invitation right as of then: they may know a later admin.
            Some(at) => at,
            None if room.admin() == me => self.next_time(out),
            // Who is not admin any more can only tell it as of then.
            None => tells.unwrap_or(fact.at),
        };
        match &mut what {
            // Nothing counts for later than it was said, whoever passes it on.
            What::Add { as_of, .. } | What::Name { as_of, .. } => {
                *as_of = Some(as_of.map_or(fact.at, |as_of| as_of.min(fact.at)));
            }
            What::Remove { as_of, said_at, .. } => {
                if *as_of.get_or_insert(fact.at) > fact.at {
                    said_at.get_or_insert(fact.at);
                }
            }
            _ => {}
        }
        know.extend(&missed);
        let packets = self.say(room, &what, (&missed, &know), at);
        room.facts.add(Fact {
            at,
            by: me.clone(),
            what,
        });
        room.settle(&me, at);
        packets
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
