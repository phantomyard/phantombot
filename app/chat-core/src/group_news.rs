//! What comes in about groups: from their members, from strangers, and from the other
//! devices of this account.
use std::collections::BTreeSet;

use nostr::{Event, PublicKey};
use phantomyard_chat_protocol::crypto::Rumor;
use phantomyard_chat_protocol::envelope::{parse_envelope, Envelope};
use phantomyard_chat_protocol::group_control::rumor_instant;
use serde_json::Value as Json;

use crate::groups::{content, After, How, AHEAD_MS};
use crate::messages::{named, tag, views_in};
use crate::receiving::handled;
use crate::records::{Entry, Group};
use crate::relays::Packet;
use crate::room::{is_group, is_old, Fact, Room, What};
use crate::{history, reactions, sending, Core, Outside, Then, Write};

/// The form in which somebody else tells what was changed at this time. Nothing counts for
/// later than it was said, whoever passes it on.
fn passed(mut what: What, at: u64) -> What {
    match &mut what {
        What::Add { as_of, .. } | What::Name { as_of, .. } => {
            *as_of = Some(as_of.map_or(at, |as_of| as_of.min(at)));
        }
        What::Remove { as_of, said_at, .. } => {
            if *as_of.get_or_insert(at) > at {
                said_at.get_or_insert(at);
            }
        }
        _ => {}
    }
    what
}

/// What the admin tells of somebody who left.
fn left(who: &str, proof: Option<Json>) -> What {
    What::Remove {
        target_pubkey: who.into(),
        as_of: None,
        said_at: None,
        proof,
    }
}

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
            // Nobody can prove that they may change one with an old-style id.
            if is_old(&group) {
                return self.ignore(envelope, out);
            }
            let mut by = by.to_owned();
            let mut at = at;
            if let What::Signed { proof } = what {
                let Some(fact) = Fact::signed(proof) else {
                    return self.ignore(envelope, out);
                };
                Fact { at, by, what } = fact;
            }
            return self.take_in_fact(event, rumor, (group, Fact { at, by, what }), out);
        }
        let room = self.rooms.get(&group);
        // In `early` the date 1 says that the writer deleted it.
        if self.people.is_blocked(by) || room.is_some_and(|room| at <= room.end().max(1)) {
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
                let mut batch = batch.to_vec();
                batch.splice(1..1, self.note_behind(rumor, &group, &target, out));
                self.done(envelope, Some(batch), &target, Vec::new(), out);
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
                let (by, named) = ((&*group, by, at as i64), named(rumor));
                self.take_in_delete(envelope, ids, by, named, out);
            }
            ("group_history_backfill", _) if is_control => {
                // Not whether they are now: they may have handed over right after it (GRP-046).
                if !room.state.had_admin(by, at) {
                    return self.wait_for(event, rumor, out);
                }
                let (ids, mut batch, all_known) =
                    history::take_in(room, &said, (by, at as i64), &self.me(), out.clock.now_ms());
                batch.extend(self.note_given(&group, (by, at), out));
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
        let (me, envelope) = (self.me(), event.id.to_hex());
        let mut named = named(rumor).unwrap_or_else(|| match &fact.what {
            // Somebody has to pass these on if it is not certain who got them.
            What::Leave { .. } | What::Admin { .. } => vec![me.clone()],
            _ => self
                .rooms
                .get(&group)
                .map(Room::members)
                .unwrap_or_default(),
        });
        named.push(rumor.pubkey.clone());
        if let What::Leave { told, .. } | What::Admin { told, .. } = &mut fact.what {
            *told = named.clone();
        }
        let mut last = fact.at;
        if let What::Remove {
            target_pubkey,
            as_of,
            said_at,
            ..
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
        let is_proven = fact.told().is_some();
        if !is_proven && (matches!(fact.what, What::Admin { .. }) || fact.by != rumor.pubkey) {
            return self.ignore(envelope, out);
        }
        let mut room = self.rooms.get(&group).cloned();
        let mut room = room.take().unwrap_or_else(|| Room::new(&group));
        let (start, news) = (room.start().0 / 1000, Some(fact.clone()));
        // What the admin says with the date of now has to stay also if we were out and are back.
        let mut also = None;
        if let What::Remove {
            target_pubkey: who,
            as_of: Some(left),
            proof: proof @ Some(_),
            ..
        } = &mut fact.what
        {
            // Their own word says more than that of who passes it on. But who invited us later
            // may have to put their list right.
            if room.is_live() && *left / 1000 >= start && *who != me {
                also = news.filter(|news| news.at / 1000 > *left / 1000 && room.facts.allows(news));
                let (proof, told) = (proof.take(), named.clone());
                let what = What::Leave { proof, told };
                fact = Fact {
                    at: *left,
                    by: who.clone(),
                    what,
                };
            }
        }
        let by = fact.by.clone();
        let known = by == me || self.people.is_contact(&by);
        if room.was_taken(&fact.what) {
            room.facts.gone = room.facts.gone.min(fact.at.saturating_sub(1_000));
        }
        if let What::Add { target_pubkey, .. } = &fact.what {
            if known && !room.is_live() {
                self.tell_end(&mut room, target_pubkey, fact.at, out);
            }
        }
        // Who invited us may not have known that somebody had gone, or a new name, also if we were
        // out then.
        let is_news = match &fact.what {
            What::Name { .. } => true,
            _ => fact.goes().is_some_and(|(who, _)| *who != me),
        };
        // If we are out, it waits for that invitation.
        let is_news =
            is_news && (!room.is_live() || room.state.lacks(&fact) && room.facts.allows(&fact));
        // One from before we were invited ends nothing, but see [`Self::invite_again`]. We may not
        // know yet that we are the admin, or are out at this moment.
        let is_end = matches!(fact.what, What::End);
        if room.is_over(fact.at) && !is_news && !is_end {
            return self.ignore(envelope, out);
        }
        // Somebody else may say who knows of it too.
        let heard = room.facts.hears(&mut fact);
        let counts = if room.is_live() {
            let is_older = fact.at / 1000 < start && !is_news;
            // A better proof counts also if it is older. Then the rest from that time may too.
            let is_better = room.state.gives_way(&fact.what);
            also.take_if(|also| room.facts.list.contains(also));
            // For another device of ours that lost the group: see [`Self::invite_again`].
            let is_ours = matches!(fact.what, What::Start { .. }) && by == me && room.admin() == me;
            let is_known = room.facts.list.contains(&fact)
                || is_ours
                || heard == Some(false) && also.is_none();
            if is_known || is_older && !room.state.is_said && !is_better && !is_end {
                return self.ignore(envelope, out);
            }
            heard.is_some() || is_better || !is_older && room.facts.allows(&fact)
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
        if last > out.clock.now_ms() + AHEAD_MS {
            return self.wait_for(event, rumor, out);
        }
        if !counts {
            self.wait_for(event, rumor, out);
            return self.invite_again(&room, &fact, out);
        }
        let by_other = by != me;
        let before = room.clone();
        if heard.is_none() {
            room.facts.add(fact.clone());
        }
        also.into_iter().for_each(|also| room.facts.add(also));
        room.settle(&me, fact.at);
        // What we tell about it is later, also if this clock is behind: we may be admin by it.
        self.last_written = self.last_written.max(fact.at);
        let mut packets = Vec::new();
        if room.is_live() && before.is_live() {
            if heard.is_none() {
                self.note_missed(&before, &mut room, &named, &fact);
            }
            packets = self.catch_up(&before, &mut room, fact.at);
            // Who was out already may have left before that.
            if room.admin() == me {
                packets.extend(self.take_back(&room, &fact));
            }
            let earlier = fact.goes().is_some_and(|(who, left)| {
                before.state.had(who, left) && !room.state.had(who, left)
            });
            if earlier || room.face() != before.face() {
                packets.extend(self.pass_on(&mut room, &named, fact, out));
            }
            packets.extend(self.pass_missed(&mut room, out));
            packets.extend(self.pass_signed(&mut room, out));
        }
        let (batch, went) = self.room_batch(&room, Some(&envelope), &packets, out);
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

    /// We deleted this group or left it, and now hear that somebody is in it whom we did not know.
    /// So nobody told them, and perhaps nobody else is there who knows.
    fn tell_end(&mut self, room: &mut Room, who: &str, at: u64, out: &mut Outside) {
        let is_over = room.is_over(at);
        let what = match room.facts.left.as_mut().map(|fact| &mut fact.what) {
            _ if room.facts.ended && is_over => What::End,
            Some(What::Leave { proof, told }) if !told.iter().any(|one| one == who) => {
                told.push(who.into());
                match proof.clone() {
                    Some(proof) => What::Signed { proof },
                    // Another device of ours has today's app. We are the one who left, so our
                    // word is enough.
                    None => What::Leave {
                        proof: None,
                        told: Vec::new(),
                    },
                }
            }
            _ => return,
        };
        let to: Vec<_> = self.reader(who).into_iter().collect();
        let packets = self.say(room, &what, (&to, &to), room.facts.gone);
        let saves = packets.iter().map(|packet| packet.save(None));
        let batch = [room.save()].into_iter().chain(saves);
        let batch = batch.chain(views_in(&[], &room.entry.id)).collect();
        let mut write = Write::new(format!("end {} {who}", room.entry.id), batch);
        write.packets = packets;
        self.rooms.insert(room.entry.id.clone(), room.clone());
        self.keep(write, out);
    }

    /// An earlier admin who does not know it yet, or does not want to, deleted the group or
    /// removed somebody. Whoever heard that before the hand-over has lost the group. So the
    /// admin invites them again (GRP-046), once for each such change, and for ten of them at most:
    /// anybody who was admin could go on with it. That may also be another device of the admin, or
    /// of who deleted it.
    pub(crate) fn invite_again(&mut self, room: &Room, fact: &Fact, out: &mut Outside) {
        let me = self.me();
        let mut lost = match &fact.what {
            What::End => room.members(),
            What::Remove { target_pubkey, .. } => vec![target_pubkey.clone()],
            _ => return,
        };
        let answered = &room.facts.answered;
        lost.retain(|who| {
            let mut all = answered.iter().filter(|(at, ..)| *at == fact.at);
            // Later news may say that there was one more.
            let is_answered = all.any(|(.., all)| all.contains(who));
            let is_in = room.state.has(who) && !room.state.was_added_after(who, fact.at);
            is_in && !is_answered
        });
        let is_ours = room.is_live() && room.admin() == me && room.state.was_admin(&fact.by);
        let changes: BTreeSet<u64> = answered.iter().map(|(at, ..)| *at).collect();
        let has_place = changes.contains(&fact.at) || changes.len() < 10;
        if is_ours && !lost.is_empty() && has_place {
            self.add_members(&room.entry.id, lost, How::Again(fact.at), out);
        }
    }

    /// We may have invited somebody again (see [`Self::invite_again`]) who had gone before that.
    /// They are not in the group for anybody else, so they hear it with the date of that
    /// invitation, and nothing later is undone. If it turns out that they were added again
    /// before it too, they are invited once more.
    fn take_back(&mut self, room: &Room, fact: &Fact) -> Vec<Packet> {
        let (who, comes) = match &fact.what {
            What::Leave { .. } => (&fact.by, false),
            What::Remove { target_pubkey, .. } => (target_pubkey, false),
            What::Add { target_pubkey, .. } => (target_pubkey, true),
            _ => return Vec::new(),
        };
        let invited = room
            .invited_again(who)
            .filter(|at| *at > fact.at && room.state.has(who) == comes);
        let (Some(at), Some(reader)) = (invited, self.reader(who)) else {
            return Vec::new();
        };
        let (what, at) = match comes {
            false => (left(who, None), at),
            true => (room.whole(), room.again_at(at)),
        };
        let content = content(&what, &self.me(), room);
        // Not to our other devices: they know who is in it.
        let only = self.group_control(&room.entry.id, &[reader], content, at);
        vec![Packet::new(only, reader, "")]
    }

    /// What came in, dated `since`, may say that we were admin already, or that somebody was
    /// a member already, when something changed after it. Then nobody may have told them of
    /// that change, and it is for the admin of that time to do. It keeps its date, so it
    /// undoes nothing that came later. The same news a second time does not get here.
    fn catch_up(&mut self, before: &Room, room: &mut Room, since: u64) -> Vec<Packet> {
        let me = self.me();
        let (mut packets, mut said) = (Vec::new(), Vec::new());
        for n in 0..room.facts.list.len() {
            let fact = room.facts.list[n].clone();
            if fact.at <= since {
                continue;
            }
            let (what, told, at, was_ours) = match &fact.what {
                What::Leave { told, proof } => {
                    let tells = |room: &Room| {
                        let then = room.facts.until(fact.at);
                        then.tells(&me, &fact.by, told, fact.at)
                    };
                    let Some(at) = tells(room) else { continue };
                    let what = What::Remove {
                        target_pubkey: fact.by.clone(),
                        as_of: Some(fact.at),
                        said_at: None,
                        proof: proof.clone(),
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
            let (about, left) = match &what {
                What::Remove {
                    target_pubkey,
                    as_of,
                    ..
                } => (&**target_pubkey, as_of.unwrap_or(fact.at)),
                _ => ("", 0),
            };
            let mut know = self.others(room);
            know.retain(|who| who.to_hex() != about && then.has(&who.to_hex()));
            let mut missed = know.clone();
            missed.retain(|who| {
                let who = who.to_hex();
                !(was_ours && seemed.has(&who)) && !told.contains(&who)
            });
            // We may have passed on ourselves that somebody left: that is the same news.
            missed
                .retain(|who| about.is_empty() || !said.contains(&(about.to_owned(), left, *who)));
            if !missed.is_empty() {
                said.extend(missed.iter().map(|who| (about.to_owned(), left, *who)));
                packets.extend(self.say(room, &what, (&missed, &know), at));
                room.facts.tell(&fact, &missed);
            }
        }
        packets
    }

    /// Notes who may not have heard of a change because its writer did not know them: of this
    /// one, which comes in now, and of older ones if somebody turns out to have been a member then.
    /// If it is a name from before our last invitation, another device of ours may have thrown it
    /// away with the group, and who invited us did not know it.
    fn note_missed(&self, before: &Room, room: &mut Room, named: &[String], new: &Fact) {
        let others = self.others(room);
        for fact in room.facts.list.clone() {
            let is_new = fact == *new;
            let then = room.facts.until(fact.at);
            let missed = others.iter().map(PublicKey::to_hex).filter(|who| {
                *who != fact.by
                    && match is_new {
                        true => !named.contains(who),
                        false => !before.state.has(who) && then.has(who),
                    }
            });
            let mut missed: Vec<String> = missed.filter(|_| fact.by != self.me()).collect();
            let is_name = matches!(fact.what, What::Name { .. });
            if is_new && is_name && fact.at < room.start().0 {
                missed.push(self.me());
            }
            if !missed.is_empty() {
                let all = room.facts.missed.entry(fact.key()).or_default();
                all.extend(missed);
            }
        }
    }

    /// Whoever changed something tells those who missed it, and if they are gone, the admin does.
    fn pass_missed(&mut self, room: &mut Room, out: &mut Outside) -> Vec<Packet> {
        let mut packets = Vec::new();
        for fact in room.facts.list.clone() {
            let key = fact.key();
            let Fact { at, by, what } = fact;
            let what = match what {
                What::Leave { proof: None, .. } => left(&by, None),
                what => what,
            };
            if room.admin() != self.me() || !room.still_so(&what) {
                continue;
            }
            // Another device of ours hears it from us, and the others from its writer.
            let me = self.me();
            let (mut missed, later): (Vec<_>, Vec<_>) = (room.facts.missed.remove(&key))
                .unwrap_or_default()
                .into_iter()
                .partition(|who| *who == me || !room.state.has(&by));
            if !later.is_empty() {
                room.facts.missed.insert(key, later);
            }
            let is_own = missed.contains(&me);
            missed.retain(|who| room.state.has(who));
            if let What::Add { target_pubkey, .. } = &what {
                missed.retain(|who| who != target_pubkey);
            }
            let missed: Vec<PublicKey> = missed.iter().filter_map(|who| self.reader(who)).collect();
            if is_own || !missed.is_empty() {
                let now = self.next_time(out);
                packets.extend(self.say(room, &passed(what, at), (&missed, &missed), now));
            }
        }
        packets
    }

    /// Who signed something may not have known all members (GRP-046). Nobody has to believe the
    /// one who passes that on, so if the admin does not know it, everybody does it.
    fn pass_signed(&mut self, room: &mut Room, out: &mut Outside) -> Vec<Packet> {
        let (me, others) = (self.me(), self.others(room));
        let mut packets = Vec::new();
        for n in 0..room.facts.list.len() {
            let mut fact = room.facts.list[n].clone();
            let (at, by) = (fact.at, fact.by.clone());
            let Some((proof, told)) = fact.told() else {
                continue;
            };
            let knows = |who: &str| who == by || told.iter().any(|one| one == who);
            let mut missed = others.clone();
            missed.retain(|who| !knows(&who.to_hex()));
            let admin_knows = knows(&room.state.admin) && room.state.admin != me;
            if missed.is_empty() || by == me || admin_knows {
                continue;
            }
            let what = What::Signed {
                proof: proof.clone(),
            };
            // Who came later has it in the invitation, or hears it from who invited them.
            let then = room.facts.until(at.max(room.start().0));
            missed.retain(|who| then.has(&who.to_hex()));
            if missed.is_empty() {
                continue;
            }
            room.facts.tell(&fact, &missed);
            let (_, told) = room.facts.list[n].told().unwrap();
            let know: Vec<PublicKey> = told.iter().filter_map(|who| self.reader(who)).collect();
            let now = self.next_time(out);
            packets.extend(self.say(room, &what, (&missed, &know), now));
        }
        packets
    }

    /// Whoever made this change did not know all members yet. As the admin, tells the
    /// others.
    fn pass_on(
        &mut self,
        room: &mut Room,
        named: &[String],
        fact: Fact,
        out: &mut Outside,
    ) -> Vec<Packet> {
        let (me, by) = (self.me(), fact.by.clone());
        let came = |who: &str| {
            let again = room.invited_again(who).filter(|at| *at > fact.at);
            again.max(room.state.came_after(who, fact.at))
        };
        let told = |who: &PublicKey| {
            let who = who.to_hex();
            // Who was invited after that got the members as they were known then.
            (who == by || named.contains(&who)) && came(&who).is_none()
        };
        let invited_by_us = |at: &u64| room.facts.until(*at).admin == me;
        // What another own device changed is its own to tell. But whom we invited without
        // knowing it has to hear it from us.
        let then = room.facts.until(fact.at);
        let tells = then.tells(&me, &by, named, fact.at);
        let to_all = by != me && (tells.is_some() || room.admin() == me);
        let (mut know, mut missed): (Vec<_>, Vec<_>) =
            self.others(room).into_iter().partition(told);
        missed.retain(|who| to_all || came(&who.to_hex()).as_ref().is_some_and(invited_by_us));
        let mut what = match &fact.what {
            What::Leave { proof, .. } => left(&by, proof.clone()),
            what => what.clone(),
        };
        if let What::Add { target_pubkey, .. } | What::Remove { target_pubkey, .. } = &what {
            // Was invited, perhaps again after they left.
            missed.retain(|who| who.to_hex() != *target_pubkey);
        }
        // Another device of ours may be one that we invited again. It gets a copy of all we send.
        let own = room.invited_again(&me).filter(|at| *at > fact.at);
        if missed.is_empty() && own.is_none() || !room.still_so(&what) {
            return Vec::new();
        }
        let invited = missed.iter().filter_map(|who| came(&who.to_hex()));
        let invited = invited.chain(own).max();
        let at = match invited.filter(invited_by_us) {
            // Puts our own invitation right as of then: they may know a later admin.
            Some(at) => at,
            None if room.admin() == me => self.next_time(out),
            // Who is not admin any more can only tell it as of then.
            None => tells.unwrap_or(fact.at),
        };
        what = passed(what, fact.at);
        know.extend(&missed);
        let packets = self.say(room, &what, (&missed, &know), at);
        room.facts.tell(&fact, &missed);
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
