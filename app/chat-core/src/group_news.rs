//! What comes in about groups: from their members, from strangers, and from the other
//! devices of this account.
use nostr::{Event, PublicKey};
use phantomyard_chat_protocol::crypto::Rumor;
use phantomyard_chat_protocol::envelope::{parse_envelope, Envelope};
use phantomyard_chat_protocol::group_control::rumor_instant;
use serde_json::Value as Json;

use crate::groups::{usable_name, After, How, AHEAD_MS};
use crate::messages::{tag, views_in};
use crate::receiving::handled;
use crate::records::{Entry, Group};
use crate::relays::Packet;
use crate::room::{admin_after, is_group, is_old, key, Fact, Room, What, UNNAMED};
use crate::{history, reactions, sending, Core, Outside, Then, Write};

/// Makes a change usable that somebody else wrote. `None` if it is damaged.
fn checked(what: What, by: &str, at: u64) -> Option<What> {
    let who = |who: String| Some(key(&who)?.to_hex());
    let named = |name: String| Some(usable_name(&name)).filter(|name| !name.is_empty());
    Some(match what {
        What::Start {
            group_name,
            group_name_at,
            auto,
            member_pubkeys,
            group_kind,
            supersedes_group_id,
            admin_proofs,
        } => {
            let members: Option<Vec<String>> = member_pubkeys.into_iter().map(who).collect();
            let group_kind = group_kind.filter(|kind| kind == "session");
            let group_name = named(group_name)?;
            What::Start {
                group_name_at: if group_name_at == 0 {
                    at
                } else {
                    group_name_at
                },
                auto: auto || group_kind.is_some() && group_name == UNNAMED,
                group_name,
                member_pubkeys: members.filter(|all| all.iter().any(|who| who == by))?,
                group_kind,
                supersedes_group_id,
                admin_proofs,
            }
        }
        What::Add { target_pubkey } => What::Add {
            target_pubkey: who(target_pubkey)?,
        },
        What::Remove { target_pubkey } => match who(target_pubkey)? {
            itself if itself == by => What::Leave,
            target_pubkey => What::Remove { target_pubkey },
        },
        What::Name { group_name, auto } => What::Name {
            group_name: named(group_name)?,
            auto,
        },
        What::Admin {
            admin_pubkey,
            proof,
        } => What::Admin {
            admin_pubkey: who(admin_pubkey)?,
            proof,
        },
        What::Leave | What::End => what,
    })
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
        let gone = self.rooms.get(&group).map_or(0, |room| room.facts.gone);
        if !is_group(&group) || at / 1000 <= gone / 1000 || is_control && said["groupId"] != *group
        {
            return self.ignore(envelope, out);
        }
        let change = serde_json::from_value(said.clone()).ok();
        if let Some(what) = change.filter(|_| is_control) {
            return match checked(what, by, at) {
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
        let what = match what {
            What::Leave => What::Remove {
                target_pubkey: rumor.pubkey.clone(),
            },
            what => what,
        };
        let is_so = match &what {
            What::Add { target_pubkey } => room.state.has(target_pubkey),
            What::Remove { target_pubkey } => !room.state.has(target_pubkey),
            What::Name { group_name, .. } => room.state.name == *group_name,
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
            if let Some(room) = Room::learned(entry, &self.me()) {
                self.save_room(room, Vec::new(), How::Heard { by_other: false }, out);
            }
        }
    }
}
