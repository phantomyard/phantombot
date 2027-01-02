//! What a group is. Every member keeps the changes that counted and works out from
//! them, in the order of their dates, what the group is now. So it does not matter in
//! which order they arrive (GRP-040, GRP-042, GRP-045, GRP-048).
use std::collections::{BTreeMap, BTreeSet};

use nostr::PublicKey;
use phantomyard_chat_protocol::numbers::group_number;
use serde::{de::Error, Deserialize, Deserializer, Serialize};
use serde_json::{json, Value as Json};

use crate::groups::usable_name;
use crate::history::LATE_MS;
use crate::people::json;
use crate::proofs;
use crate::records::{Entry, Group};
use crate::store::{Row, Statement};

/// As far as a number in the store goes.
pub(crate) const ALWAYS: u64 = i64::MAX as u64;
/// No group is older: 2020, in milliseconds. A leaving from before it is a damaged date, such
/// as 0 or one in seconds.
const EARLIEST: u64 = 1_577_836_800_000;
/// The name of a task that has none. Shown as "New task" (GRP-022).
pub(crate) const UNNAMED: &str = "New session";

/// One change, by someone who may make it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Fact {
    /// Milliseconds.
    pub(crate) at: u64,
    pub(crate) by: String,
    #[serde(flatten)]
    pub(crate) what: What,
}

/// As it is sent to the members.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
pub(crate) enum What {
    /// The whole group, for a new one and for a new member.
    #[serde(rename = "group_create")]
    Start {
        #[serde(deserialize_with = "a_name")]
        group_name: String,
        /// When it got that name; 0 is at this moment.
        #[serde(default)]
        group_name_at: u64,
        #[serde(default)]
        auto: bool,
        #[serde(deserialize_with = "keys")]
        member_pubkeys: Vec<String>,
        /// When each was added last, as far as its sender knows. Who left after that is out, also
        /// if its sender did not know it.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        added_at: BTreeMap<String, u64>,
        /// `session` for a task.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group_kind: Option<String>,
        /// The old-style group it replaces.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        supersedes_group_id: Option<String>,
        /// The hand-overs since the admin whose key is in the id, each signed by the
        /// admin of that time.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        admin_proofs: Vec<Json>,
        /// These do not prove that its sender is admin. Not sent: whoever gets it finds out.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_said: bool,
    },
    #[serde(rename = "group_add_member")]
    Add {
        #[serde(deserialize_with = "a_key")]
        target_pubkey: String,
        /// When it was changed, if the admin only passes it on here. What was changed after
        /// that still counts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        as_of: Option<u64>,
    },
    #[serde(rename = "group_remove_member")]
    Remove {
        #[serde(deserialize_with = "a_key")]
        target_pubkey: String,
        /// May also be later than this news: then they left after the time in which its
        /// sender was admin.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        as_of: Option<u64>,
        /// The date of such news, if the admin of now passes it on. It still undoes nothing
        /// that was changed after that.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        said_at: Option<u64>,
        /// If they left: what they signed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        proof: Option<Json>,
    },
    #[serde(rename = "group_leave")]
    Leave {
        /// Who knows it, if that is not everybody. Not sent: it is in the tags of the message.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        told: Vec<String>,
        /// Signed by who left. Today's app has none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        proof: Option<Json>,
    },
    #[serde(rename = "group_info_update")]
    Name {
        #[serde(deserialize_with = "a_name")]
        group_name: String,
        #[serde(default)]
        auto: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        as_of: Option<u64>,
    },
    #[serde(rename = "group_admin_transfer")]
    Admin {
        #[serde(deserialize_with = "a_key")]
        admin_pubkey: String,
        #[serde(default)]
        proof: Option<Json>,
        /// As in `Leave`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        told: Vec<String>,
    },
    #[serde(rename = "group_delete")]
    End,
    /// Somebody passes on what another one signed: a hand-over or a leaving. Whoever gets it
    /// takes it as if that one had sent it.
    #[serde(rename = "group_signed")]
    Signed { proof: Json },
}

/// A change with a key or a name that cannot be one is no change.
fn a_key<'a, D: Deserializer<'a>>(from: D) -> Result<String, D::Error> {
    let who = key(&String::deserialize(from)?).map(|key| key.to_hex());
    who.ok_or_else(|| D::Error::custom("no key"))
}

fn keys<'a, D: Deserializer<'a>>(from: D) -> Result<Vec<String>, D::Error> {
    let all = Vec::<String>::deserialize(from)?;
    let all: Option<_> = all.iter().map(|who| Some(key(who)?.to_hex())).collect();
    all.ok_or_else(|| D::Error::custom("no key"))
}

fn a_name<'a, D: Deserializer<'a>>(from: D) -> Result<String, D::Error> {
    let name = usable_name(&String::deserialize(from)?);
    let name = Some(name).filter(|name| !name.is_empty());
    name.ok_or_else(|| D::Error::custom("no name"))
}

/// What `group_chat.facts` holds.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Facts {
    /// Whose device this is.
    me: String,
    /// When it was deleted, or we left or were removed. Milliseconds. Only what is
    /// later counts, and nothing before that is kept.
    pub(crate) gone: u64,
    /// The hand-overs by which its admin took it from us. Nothing if we left ourselves.
    pub(crate) gone_by: Option<Vec<Json>>,
    /// Somebody took us out, and did not delete it.
    pub(crate) removed: bool,
    /// We deleted it for everyone.
    pub(crate) ended: bool,
    /// How we left it ourselves: who was added and is not among those we told has to hear it.
    pub(crate) left: Option<Fact>,
    /// The same of a group that we knew only by the word of who invited us. It keeps such an
    /// invitation out and no other: the real group may have the same id.
    pub(crate) said_gone: u64,
    /// By date.
    pub(crate) list: Vec<Fact>,
    /// The dates of changes by earlier admins that counted for nothing, and after which we
    /// invited whoever they took out once more: when, and whom.
    pub(crate) answered: Vec<(u64, u64, Vec<String>)>,
    /// Members who may not know of a change, by its key.
    pub(crate) missed: BTreeMap<String, Vec<String>>,
}

/// The sum of the facts.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct State {
    pub(crate) name: String,
    pub(crate) named_at: u64,
    /// Nobody chose the name.
    pub(crate) auto: bool,
    pub(crate) admin: String,
    /// Who became admin, and when.
    admins: Vec<(u64, String)>,
    /// When each came and went, in order.
    members: BTreeMap<String, Vec<(u64, bool)>>,
    /// Who was added, and when: a list of all members may have them without that.
    added: BTreeSet<(String, u64)>,
    /// When each was added last, if we know: see `added_at` in [`What::Start`].
    added_at: BTreeMap<String, u64>,
    /// As of when each was last added or went, other than in a list of all members.
    moved: BTreeMap<String, (u64, bool)>,
    /// Signed hand-overs and leavings, each by the admin whom the one before names.
    pub(crate) proofs: Vec<Json>,
    /// Who was admin first is only what the one who invited us says.
    pub(crate) is_said: bool,
    /// A hand-over counted that only a later list brought, and that list has not come yet.
    unheard: bool,
    /// When the admin deleted it.
    over: Option<u64>,
}

#[derive(Clone)]
pub(crate) struct Room {
    pub(crate) entry: Entry<Group>,
    pub(crate) facts: Facts,
    pub(crate) state: State,
}

pub(crate) fn stored() -> Statement {
    Statement::new("SELECT id, entry, facts FROM group_chat", [])
}

/// An id that does not contain the key of who made it (GRP-084).
pub(crate) fn is_old(id: &str) -> bool {
    id.len() == 32
}

/// The mark of a task.
fn is_session(kind: &Option<String>) -> bool {
    kind.as_deref() == Some("session")
}

/// Whether it is a group's id at all, and not that of a person.
pub(crate) fn is_group(id: &str) -> bool {
    group_number(id, false).is_some() && !id.contains(char::is_uppercase)
}

/// See [`State::behind`].
pub(crate) type Behind = (String, u64, u64, bool, u64, u64);

/// How old a message may be that reaches the admin after somebody was added, and still goes to
/// them. What was written before this device `began` came in long ago at another one, which did
/// that. Without that limit a new device of the admin sent everybody all it finds.
fn reaches(since: u64, began: u64) -> u64 {
    since.saturating_sub(LATE_MS).min(began)
}

impl State {
    /// Whether they came. `is_sure` is not for a list by somebody who may not know that they left.
    fn come(&mut self, who: &str, as_of: u64, is_sure: bool) -> bool {
        let out = self.moved.get(who).filter(|(_, here)| !here);
        // In the same second, going wins (DEL-065).
        let gone = out.is_some_and(|(gone, _)| gone / 1000 >= as_of / 1000);
        // Only a list was without them, and who made it did not know this.
        let was_dropped = is_sure && out.is_none() && self.went().contains_key(who);
        if !was_dropped && out.is_none_or(|(gone, _)| gone / 1000 > as_of / 1000) {
            // This may be about an earlier stay, which ended.
            if !gone || is_sure {
                let times = self.members.entry(who.into()).or_default();
                let place = times.partition_point(|(time, _)| *time <= as_of);
                times.insert(place, (as_of, true));
            }
        } else if !gone {
            self.note(who, as_of, true);
        }
        if is_sure {
            self.added.insert((who.into(), as_of));
        }
        !gone
    }

    fn added_last(&mut self, who: &str, at: u64) {
        let last = self.added_at.entry(who.into()).or_default();
        *last = at.max(*last);
    }

    /// Whether they are out if they left then: we know when they were added last, and it was
    /// before that.
    fn ends(&self, who: &str, left: u64) -> bool {
        let added = self.added_at.get(who);
        added.is_some_and(|added| added / 1000 <= left / 1000)
    }

    /// Whether this is from before we were invited, and who invited us did not know it.
    pub(crate) fn lacks(&self, fact: &Fact) -> bool {
        match &fact.what {
            What::Name { .. } => fact.at > self.named_at,
            _ => fact.goes().is_some_and(|(who, left)| self.ends(who, left)),
        }
    }

    /// They were added then.
    fn join(&mut self, who: &str, at: u64) {
        self.added_last(who, at);
        if self.come(who, at, true) {
            // An older addition does not take back a later one.
            let before = self.moved.get(who).map_or(0, |(time, _)| *time);
            self.moved.insert(who.into(), (at.max(before), true));
        }
    }

    /// What was noted for later than this does not count any more: see [`Self::go`].
    fn note(&mut self, who: &str, at: u64, here: bool) {
        let times = self.members.entry(who.into()).or_default();
        times.retain(|(time, _)| *time <= at);
        times.push((at, here));
    }

    /// They left before the change that says so. That ends the stay of that time, and
    /// nothing of a later one: that begins when they are added again.
    fn left_before(&mut self, who: &str, left: u64) {
        let Some(times) = self.members.get_mut(who) else {
            return;
        };
        let split = times.partition_point(|(time, _)| *time <= left);
        let mut later = times.split_off(split);
        let is_added = |time: u64| self.added.contains(&(who.to_owned(), time));
        if times.is_empty() {
            // All we know is later. In a list they were there before it too.
            if !later
                .first()
                .is_some_and(|(time, here)| *here && !is_added(*time))
            {
                *times = later;
                return;
            }
            times.push((left, true));
        }
        times.push((left, false));
        later.retain(|(time, here)| !here || time / 1000 > left / 1000 && is_added(*time));
        times.append(&mut later);
    }

    /// `left` is when they really left, before or after the change that says so: what they
    /// wrote until then counts. For all else they are out as of the change.
    fn go(&mut self, who: &str, (at, left): (u64, u64), as_of: u64) {
        let came = self.moved.get(who).filter(|(_, here)| *here);
        let again = came
            .map(|(came, _)| came / 1000)
            .filter(|came| *came > as_of / 1000);
        if left < at && again.is_none_or(|came| came > left / 1000) {
            self.left_before(who, left);
        }
        // Was added again since.
        if again.is_some() {
            return;
        }
        let before = self.moved.get(who).map_or(0, |(time, _)| *time);
        self.moved.insert(who.into(), (as_of.max(before), false));
        if left >= at || !self.went().contains_key(who) {
            self.note(who, left.max(at), false);
        }
        // Every app chooses the same new admin (GRP-047).
        if self.admin == who {
            let next = self.members().next();
            self.crown(next.unwrap_or_default(), at);
        }
    }

    fn crown(&mut self, who: String, at: u64) {
        self.admins.push((at, who.clone()));
        self.admin = who;
    }

    /// Whether they ever were admin.
    pub(crate) fn was_admin(&self, who: &str) -> bool {
        self.admins.iter().any(|(_, admin)| admin == who)
    }

    /// Whether they were admin at this time. Before the first we know of counts as then.
    pub(crate) fn had_admin(&self, who: &str, at: u64) -> bool {
        let last = self.admins.iter().rev().find(|(time, _)| *time <= at);
        last.or(self.admins.first())
            .is_some_and(|(_, admin)| admin == who)
    }

    /// Who was admin, from when, and until when.
    fn reigns(&self) -> Vec<(&str, u64, u64)> {
        let mut all: Vec<(&str, u64, u64)> = Vec::new();
        for (at, who) in &self.admins {
            let since = match all.last_mut() {
                Some(before) => {
                    before.2 = *at;
                    *at
                }
                None => 0,
            };
            all.push((who, since, ALWAYS));
        }
        all
    }

    /// As of when `me` can say that `by` left, if it is for us: for the last admin whom they
    /// told. Later ones may not know it, and believe us for the time when we were admin.
    /// This is the state at that time, and `at` its date.
    pub(crate) fn tells(&self, me: &str, by: &str, told: &[String], at: u64) -> Option<u64> {
        let mut reigns = self.reigns().into_iter().rev();
        let knows = |who: &str| told.iter().any(|one| one == who) && self.has(who);
        let last = reigns.find(|(who, ..)| *who == me || *who == by || knows(who));
        let (_, _, until) = last.filter(|(who, ..)| *who == me)?;
        Some(at.min(until.saturating_sub(1)))
    }

    pub(crate) fn has(&self, who: &str) -> bool {
        let last = self.members.get(who).and_then(|times| times.last());
        last.is_some_and(|(_, here)| *here)
    }

    fn members(&self) -> impl Iterator<Item = String> + '_ {
        self.members.keys().filter(|who| self.has(who)).cloned()
    }

    /// Whether they were a member at this time, as far as we know. A clock may be a bit
    /// behind, so before they first came counts as after it.
    pub(crate) fn had(&self, who: &str, at: u64) -> bool {
        let times = self.members.get(who).map_or(&[][..], |times| times);
        let last = times.iter().rev().find(|(time, _)| *time <= at);
        // Who is back was there before they went, also if we know only that.
        let last = last.or(times.first().filter(|_| !self.has(who)));
        last.map_or(!times.is_empty(), |(_, here)| *here)
    }

    /// When they were last invited, if that was after this time.
    pub(crate) fn came_after(&self, who: &str, at: u64) -> Option<u64> {
        let added = self.added.range((who.to_owned(), at + 1)..);
        let added = added.take_while(|(one, _)| one == who).last();
        // Who is in a list has come before it.
        let came = added.map(|(_, time)| *time).max(self.since(who));
        came.filter(|time| *time > at)
    }

    /// Whether we know that they were added after this time. A list does not say that.
    pub(crate) fn was_added_after(&self, who: &str, at: u64) -> bool {
        let times = self.added.range((who.to_owned(), at + 1)..);
        times.take(1).any(|(one, _)| one == who)
    }

    /// Whether they ever were a member, as far as we know.
    pub(crate) fn knows(&self, who: &str) -> bool {
        self.members.contains_key(who)
    }

    /// Who was not a member, from when, and until when: the times for which
    /// [`Self::had`] says no.
    fn absent(&self) -> Vec<(&str, u64, u64)> {
        let mut all = Vec::new();
        for (who, times) in &self.members {
            let first = times.first().filter(|(_, here)| !here);
            let mut since = first.filter(|_| !self.has(who)).map(|_| 0);
            for (at, here) in times {
                if !here {
                    since = since.or(Some(*at));
                } else if let Some(since) = since.take() {
                    all.push((&**who, since, *at));
                }
            }
            all.extend(since.map(|since| (&**who, since, ALWAYS)));
        }
        all
    }

    /// Since when they have been in it without a break, as far as we know.
    fn since(&self, who: &str) -> Option<u64> {
        let times = self.members.get(who).filter(|_| self.has(who))?;
        let last = times.iter().rposition(|(_, here)| !here);
        Some(times[last.map_or(0, |last| last + 1)].0)
    }

    /// Whether they should have what was written at this time and was not sent to them: they
    /// were a member, or we as the admin invited them soon after it.
    fn misses(&self, who: &str, at: u64, admin_since: Option<u64>) -> bool {
        let since = self.since(who).unwrap_or(ALWAYS);
        at >= since || admin_since.is_some_and(|began| at >= reaches(since, began))
    }

    /// Who may miss messages, now that this is the state: of which time, and whether those are
    /// all of that time, because we did not know then that they were a member or did not invite
    /// them, or only those that count again. Then when they came and when we last invited them:
    /// not more from before that than a new member gets. 0 if all of it is from after that.
    pub(crate) fn behind(&self, before: &Self, facts: &Facts, began: u64) -> Vec<Behind> {
        let mut all = Vec::new();
        for who in self.members().filter(|who| *who != facts.me) {
            let since = self.since(&who).unwrap_or_default();
            let invited = facts.invited(&who, since);
            let from = reaches(since, began);
            all.push((who.clone(), from, ALWAYS, false, since, invited));
            // An earlier admin may get what is from before they came only after handing over.
            // They may not send it on then, and we do not hear of it.
            let by_other = before.since(&who) != Some(since) && !self.had_admin(&facts.me, invited);
            if self.admin == facts.me && (before.admin != facts.me || by_other) {
                all.push((who.clone(), from, invited, true, since, invited));
            }
            let times = self.members[&who].iter().map(|(time, _)| *time);
            let before_times = before.members.get(&who).into_iter().flatten();
            let times: BTreeSet<u64> = times.chain(before_times.map(|(time, _)| *time)).collect();
            let ends = times.iter().skip(1).copied().chain([ALWAYS]);
            for (from, until) in times.iter().copied().zip(ends) {
                let knew = before.knows(&who) && before.had(&who, from);
                if self.had(&who, from) && !knew {
                    all.push((who.clone(), from, until, true, 0, 0));
                }
            }
        }
        all
    }

    /// When each of those who are not in it any more went.
    pub(crate) fn went(&self) -> BTreeMap<&str, u64> {
        let gone = self.members.iter().filter_map(|(who, times)| {
            let (at, here) = times.last()?;
            (!here).then_some((&**who, *at))
        });
        gone.collect()
    }

    fn call(&mut self, name: &str, auto: bool, at: u64) {
        // What a person chose always wins (GRP-023).
        if !auto && self.auto || auto == self.auto && at >= self.named_at {
            (self.name, self.auto, self.named_at) = (name.into(), auto, at);
        }
    }

    /// Whether this invitation proves another admin than the one we know. Who has only a word
    /// goes over to any proof, unless they know more signatures already. A member only takes
    /// what goes on from there.
    pub(crate) fn gives_way(&self, what: &What) -> bool {
        let What::Start {
            admin_proofs: new,
            is_said: false,
            ..
        } = what
        else {
            return false;
        };
        let alike = proofs::alike(new, &self.proofs);
        if self.is_said {
            return alike < new.len() || alike == self.proofs.len();
        }
        alike == self.proofs.len()
            && new
                .get(alike)
                .is_some_and(|next| next["pubkey"] == *self.admin)
    }

    fn add(&mut self, fact: &Fact, me: &str) {
        let is_admin = self.admin == fact.by;
        let since = |as_of: &Option<u64>| as_of.map_or(fact.at, |as_of| as_of.min(fact.at));
        match &fact.what {
            What::Start {
                group_name,
                group_name_at,
                auto,
                member_pubkeys,
                added_at,
                group_kind,
                admin_proofs,
                is_said,
                ..
            } => {
                if !is_admin && self.gives_way(&fact.what) {
                    if self.is_said {
                        // We were in a false group, or know less than we need. Who is not in
                        // this list never was a member.
                        let before = std::mem::take(self).members.into_keys();
                        let others = before.filter(|who| !member_pubkeys.contains(who));
                        self.members = others.map(|who| (who, vec![(0, false)])).collect();
                    } else {
                        // Hand-overs that we did not hear of.
                        for proof in &admin_proofs[self.proofs.len()..] {
                            let next = proofs::tag(proof, "p").unwrap_or_default();
                            self.crown(next.into(), proofs::at(proof).unwrap_or(fact.at));
                        }
                        self.proofs = admin_proofs.clone();
                        self.unheard = true;
                    }
                }
                let is_admin = self.admin == fact.by;
                if is_admin && std::mem::take(&mut self.unheard) {
                    // Who was only in the list of an earlier admin went since.
                    let is_added = |who: &str| self.added.iter().any(|(one, _)| one == who);
                    let mut went: Vec<String> = self.members().collect();
                    went.retain(|who| !member_pubkeys.contains(who) && !is_added(who));
                    for who in went {
                        self.note(&who, fact.at, false);
                    }
                }
                if self.admin.is_empty() {
                    self.is_said = *is_said;
                    // Who was it before, as the signatures say.
                    let mut since = 0;
                    for proof in admin_proofs {
                        self.crown(proof["pubkey"].as_str().unwrap_or_default().into(), since);
                        since = proofs::at(proof).unwrap_or(fact.at).clamp(since, fact.at);
                    }
                    let is_proven = !is_said && !admin_proofs.is_empty();
                    self.crown(fact.by.clone(), if is_proven { since } else { fact.at });
                    // A name from before it is here only if it is newer than the one in it.
                    self.auto |= self.named_at == 0;
                    self.proofs = admin_proofs.clone();
                } else if !is_admin {
                    return;
                }
                // The one that made the group has the date of its first name.
                let is_first = *group_name_at == fact.at;
                for who in member_pubkeys {
                    let added = added_at.get(who).copied();
                    match added.or(is_first.then_some(fact.at)) {
                        // Who hands over, gets it or invites us was in it then.
                        Some(added) => {
                            let signed = admin_proofs.iter();
                            let signed = signed.filter(|proof| proofs::names(proof, who, true));
                            let was_in = signed.filter_map(proofs::at);
                            let was_in = was_in.chain((*who == fact.by).then_some(fact.at));
                            let last = was_in.fold(added, u64::max);
                            self.added_last(who, last.min(fact.at));
                        }
                        // They may have been added again since what we know.
                        None => drop(self.added_at.remove(who)),
                    }
                    let out = self.moved.get(who).filter(|(_, here)| !here);
                    let left = out.map(|(left, _)| *left);
                    if who == me {
                        // We were not only in a list: they invited us.
                        self.join(me, fact.at);
                    } else if let Some(left) = left.filter(|left| self.ends(who, *left)) {
                        // What they wrote before it still counts.
                        let times = self.members.entry(who.clone()).or_default();
                        if times.iter().all(|(_, here)| !here) {
                            times.insert(0, (left, true));
                        }
                    } else {
                        // Back is from the first date after they went that says they were in it. A list may
                        // still have the date of an earlier time, and a later signature. They also went if
                        // a later list was without them: `moved` does not have that.
                        let signed = admin_proofs.iter();
                        let signed = signed.filter(|proof| proofs::names(proof, who, true));
                        let dates = signed.filter_map(proofs::at).chain(added);
                        let back = match self.went().get(&**who) {
                            Some(left) => dates.filter(|at| at / 1000 > left / 1000).min(),
                            None => added,
                        };
                        self.come(who, back.unwrap_or(fact.at).min(fact.at), is_first);
                    }
                }
                let auto = *auto || is_session(group_kind) && group_name == UNNAMED;
                let named_at = Some(*group_name_at).filter(|at| *at > 0);
                self.call(group_name, auto, since(&named_at));
            }
            What::Leave { proof, .. } => {
                let proof = proof.iter().filter(|_| is_admin);
                let proof = proof.filter(|proof| proofs::fits(&self.proofs, proof));
                self.proofs.extend(proof.cloned().collect::<Vec<_>>());
                self.go(&fact.by, (fact.at, fact.at), fact.at);
            }
            // Without an admin it is from the second in which we were invited.
            What::Remove {
                target_pubkey,
                as_of,
                said_at,
                ..
            } if is_admin || *target_pubkey == fact.by || self.admin.is_empty() => {
                let left = as_of.filter(|left| *left >= EARLIEST).unwrap_or(fact.at);
                let since = since(as_of).min(said_at.unwrap_or(ALWAYS));
                self.go(target_pubkey, (fact.at, left), since);
            }
            What::Name {
                group_name,
                auto,
                as_of,
            } if is_admin || self.admin.is_empty() => {
                self.call(group_name, *auto, since(as_of));
            }
            _ if !is_admin => {}
            What::Add {
                target_pubkey,
                as_of,
            } => {
                self.join(target_pubkey, since(as_of));
            }
            What::Admin {
                admin_pubkey,
                proof: Some(proof),
                ..
            } if self.has(admin_pubkey) && proofs::fits(&self.proofs, proof) => {
                self.crown(admin_pubkey.clone(), fact.at);
                self.proofs.push(proof.clone());
            }
            What::End => self.over = Some(fact.at),
            // See [`Facts::unheard`].
            What::Signed { proof } if proofs::fits(&self.proofs, proof) => {
                let next = proofs::tag(proof, "p").unwrap_or_default();
                self.crown(next.into(), fact.at);
                self.proofs.push(proof.clone());
                self.unheard = true;
            }
            _ => {}
        }
    }
}

impl Facts {
    /// When we last gave them what a new member gets: when they came, or later, if they lost
    /// the group by a change that counted for nothing.
    fn invited(&self, who: &str, since: u64) -> u64 {
        let all = self.answered.iter();
        let theirs = all.filter(|(.., all)| all.iter().any(|one| one == who));
        theirs.map(|(_, at, _)| *at).fold(since, u64::max)
    }

    pub(crate) fn until(&self, at: u64) -> State {
        self.first(self.list.partition_point(|fact| fact.at <= at), at)
    }

    /// The state after this many, at this time.
    fn first(&self, count: usize, at: u64) -> State {
        self.sum(count, at, &self.unheard())
    }

    /// The hand-overs that only the list of a later admin brought. They count from their own date,
    /// so what the new admin changed before that list counts too.
    fn unheard(&self) -> Vec<Fact> {
        let heard = self.list.iter().filter(|fact| !fact.is_start());
        let heard: Vec<&Json> = heard.flat_map(Fact::signatures).collect();
        let mut all = self.sum(self.list.len(), ALWAYS, &[]).proofs;
        all.retain(|proof| heard.iter().all(|one| one["id"] != proof["id"]));
        let fact = |proof: Json| {
            let (at, by) = (proofs::at(&proof)?, proof["pubkey"].as_str()?.to_owned());
            let what = What::Signed { proof };
            Some(Fact { at, by, what })
        };
        all.into_iter().filter_map(fact).collect()
    }

    fn sum(&self, count: usize, at: u64, unheard: &[Fact]) -> State {
        let mut state = State::default();
        let mut unheard = unheard.iter().peekable();
        for (n, fact) in self.list[..count].iter().enumerate() {
            while let Some(signed) = unheard.next_if(|signed| signed.at <= fact.at) {
                state.add(signed, &self.me);
            }
            if !self.is_denied(fact, n + 1) {
                state.add(fact, &self.me);
            }
        }
        for signed in unheard.take_while(|signed| signed.at <= at) {
            state.add(signed, &self.me);
        }
        state
    }

    /// Whether something signed later, from place `since` in the list, says otherwise. Who hands over was in the group, and so
    /// was the one they name. Who leaves as its admin says that it goes on, and that the next
    /// one is in it. So nothing counts that somebody dates before that and that ends it
    /// (GRP-041, GRP-046).
    fn is_denied(&self, fact: &Fact, since: usize) -> bool {
        let Fact { by, what, .. } = fact;
        let out = match what {
            What::End => None,
            What::Leave { .. } => Some(by),
            What::Remove { target_pubkey, .. } => Some(target_pubkey),
            _ => return false,
        };
        let by = match what {
            // Their own word, whoever passes it on.
            What::Remove {
                target_pubkey,
                proof: Some(_),
                ..
            } => target_pubkey,
            _ => by,
        };
        for (n, later) in self.list.iter().enumerate().skip(since) {
            let is_same = later.by == *by;
            let (denies, comes) = match (&later.what, out) {
                (What::Admin { .. } | What::Leave { .. }, None) => (is_same, false),
                (What::Admin { admin_pubkey, .. }, Some(out)) => {
                    let is_heir = admin_pubkey == out && out != by;
                    (later.by == *out || is_heir, false)
                }
                (
                    What::Leave {
                        proof: Some(proof), ..
                    },
                    Some(out),
                ) => {
                    let is_next = proofs::tag(proof, "p") == Some(out);
                    // Who handed over before that says no more than who they thought was there.
                    let mut signed = self.list[..n].iter().flat_map(Fact::signatures);
                    let last = signed.rfind(|one| proofs::names(one, by, true));
                    let gave = last.is_some_and(|last| last["pubkey"] == *by);
                    (is_same && is_next && !gave, false)
                }
                (What::Add { target_pubkey, .. }, Some(out)) => (false, target_pubkey == out),
                (
                    What::Start {
                        member_pubkeys,
                        added_at,
                        admin_proofs,
                        ..
                    },
                    Some(out),
                ) => {
                    // As if those hand-overs were here. And from before we were invited, by who was
                    // not admin then.
                    let is_signed = admin_proofs.iter().any(|proof| {
                        let is_later = proofs::at(proof) > Some(fact.at);
                        is_later && proofs::names(proof, out, out != by)
                    });
                    let is_first = !self.list[..since].iter().any(Fact::is_start);
                    let admin = proofs::admin_at(admin_proofs, &later.by, fact.at);
                    let denies = is_first && by != out && admin != Some(by);
                    // A list can name them without knowing that they went.
                    let added = added_at.get(out).is_none_or(|added| *added > fact.at);
                    (is_signed || denies, added && member_pubkeys.contains(out))
                }
                _ => (false, false),
            };
            if denies || comes {
                return denies;
            }
        }
        false
    }

    /// Whether whoever made this change could make it at that time.
    pub(crate) fn allows(&self, fact: &Fact) -> bool {
        let start = self
            .list
            .iter()
            .position(Fact::is_start)
            .map_or(0, |n| n + 1);
        let place = self.list.partition_point(|one| one.order() < fact.order());
        let at = fact
            .at
            .max(start.checked_sub(1).map_or(0, |n| self.list[n].at));
        let state = self.first(place.max(start), at);
        if self.is_denied(fact, place) {
            return false;
        }
        match &fact.what {
            What::Leave { .. } => state.had(&fact.by, at),
            What::Remove { target_pubkey, .. } if *target_pubkey == fact.by => {
                state.had(&fact.by, at)
            }
            What::Admin {
                proof: Some(proof), ..
            } => {
                let now = self.until(u64::MAX);
                let mut with_it = self.clone();
                with_it.add(fact.clone());
                let chain = with_it.until(u64::MAX).proofs;
                // Who had gone by then, as we know already, hands over nothing. If we hear of their
                // going later, the hand-over stays: nobody who was admin takes it back with an
                // old date (../README.md).
                state.has(&fact.by)
                    && !proofs::is_taken(&now.proofs, proof)
                    && chain.contains(proof)
            }
            what => state.had_admin(&fact.by, fact.at) || state.gives_way(what),
        }
    }

    /// Notes who knows of this change now.
    pub(crate) fn tell(&mut self, fact: &Fact, who: &[PublicKey]) {
        let key = fact.key();
        let who: Vec<String> = who.iter().map(PublicKey::to_hex).collect();
        if let Some(missed) = self.missed.get_mut(&key) {
            missed.retain(|one| !who.contains(one));
        }
        let mut facts = self.list.iter_mut();
        let fact = facts.find(|fact| fact.key() == key);
        if let Some((_, told)) = fact.and_then(Fact::told) {
            told.extend(who);
        }
    }

    /// If this is signed and known: notes who else knows it, and returns if that is more.
    pub(crate) fn hears(&mut self, fact: &mut Fact) -> Option<bool> {
        let (proof, more) = fact.told()?;
        let mut known = self.list.iter_mut().filter_map(Fact::told);
        let (_, told) = known.find(|(known, _)| known["id"] == proof["id"])?;
        more.retain(|who| !told.contains(who));
        let is_more = !more.is_empty();
        told.append(more);
        Some(is_more)
    }

    pub(crate) fn add(&mut self, fact: Fact) {
        let place = self.list.partition_point(|one| one.order() <= fact.order());
        self.list.insert(place, fact);
    }
}

/// A key that can be one: half of all damaged ones cannot (GRP-003).
pub(crate) fn key(text: &str) -> Option<PublicKey> {
    PublicKey::from_hex(text)
        .ok()
        .filter(|key| text.len() == 64 && key.xonly().is_ok())
}

impl Fact {
    /// By date. A list of all members first: the rest of that moment changes it.
    fn order(&self) -> (u64, bool, String) {
        (self.at, !self.is_start(), json(&self.what))
    }

    fn is_start(&self) -> bool {
        matches!(self.what, What::Start { .. })
    }

    /// The signatures in it that say who is admin.
    fn signatures(&self) -> &[Json] {
        match &self.what {
            What::Start { admin_proofs, .. } => admin_proofs,
            What::Admin { proof, .. } | What::Leave { proof, .. } => proof.as_slice(),
            _ => &[],
        }
    }

    /// Whom it takes out, and when they went.
    pub(crate) fn goes(&self) -> Option<(&str, u64)> {
        match &self.what {
            What::Leave { .. } => Some((&self.by, self.at)),
            What::Remove {
                target_pubkey,
                as_of,
                ..
            } => Some((target_pubkey, as_of.unwrap_or(self.at))),
            _ => None,
        }
    }

    /// What tells it from every other change, also of the same moment.
    pub(crate) fn key(&self) -> String {
        let mut fact = self.clone();
        if let What::Leave { told, .. } | What::Admin { told, .. } = &mut fact.what {
            told.clear();
        }
        json(&fact)
    }

    /// Leaves out of a change from somebody else what is not proven about this group.
    pub(crate) fn check(&mut self, group: &str) {
        let (by, at) = (&*self.by, self.at);
        let signed = |proof: &Json| {
            let date = proof["created_at"].as_u64();
            date == Some(at / 1000) && proofs::is_signed(group, by, proof)
        };
        match &mut self.what {
            What::Start {
                admin_proofs: all,
                is_said,
                ..
            } => {
                let is_so = |n: usize| {
                    let by = all[n]["pubkey"].as_str().unwrap_or_default();
                    proofs::fits(&all[..n], &all[n]) && proofs::is_signed(group, by, &all[n])
                };
                let count = (0..all.len()).take_while(|n| is_so(*n)).count();
                all.truncate(count);
                *is_said = proofs::admin(group, all) != Some(by);
            }
            What::Admin {
                admin_pubkey,
                proof,
                ..
            } => {
                let is_so = |proof: &Json| {
                    proofs::tag(proof, "p") == Some(admin_pubkey)
                        && proofs::tag(proof, "after").is_some()
                        && proofs::at(proof) == Some(at)
                };
                proof.take_if(|proof| !(is_so(proof) && signed(proof)));
            }
            What::Leave { proof, .. } => {
                let is_so = |proof: &Json| {
                    proofs::tag(proof, "left") == Some(&*at.to_string())
                        && proofs::tag(proof, "after").is_some()
                };
                proof.take_if(|proof| !(is_so(proof) && signed(proof)));
            }
            What::Remove {
                target_pubkey,
                as_of,
                proof,
                ..
            } => {
                let is_so = |proof: &Json| {
                    as_of.is_some()
                        && proofs::tag(proof, "left") == as_of.map(|at| at.to_string()).as_deref()
                        && proofs::is_signed(group, target_pubkey, proof)
                };
                proof.take_if(|proof| !is_so(proof));
            }
            _ => {}
        }
    }

    /// What this hand-over or leaving says, if it is one.
    pub(crate) fn signed(proof: Json) -> Option<Self> {
        let (at, by) = (proofs::at(&proof)?, proof["pubkey"].as_str()?.to_owned());
        let told = Vec::new();
        let what = match proofs::tag(&proof, "left") {
            Some(_) => What::Leave {
                told,
                proof: Some(proof),
            },
            None => What::Admin {
                admin_pubkey: proofs::tag(&proof, "p")?.to_owned(),
                proof: Some(proof),
                told,
            },
        };
        Some(Self { at, by, what })
    }

    /// What was signed, and who knows of it.
    pub(crate) fn told(&mut self) -> Option<(&Json, &mut Vec<String>)> {
        match &mut self.what {
            What::Leave { proof, told } | What::Admin { proof, told, .. } => {
                Some((proof.as_ref()?, told))
            }
            _ => None,
        }
    }
}

impl Room {
    pub(crate) fn new(id: &str) -> Self {
        Self {
            entry: Entry::deleted(id, 0),
            facts: Facts::default(),
            state: State::default(),
        }
    }

    pub(crate) fn read(row: &Row) -> Option<Self> {
        let facts: Facts = serde_json::from_str(row.text(2).ok()?).ok()?;
        Some(Self {
            entry: serde_json::from_str(row.text(1).ok()?).ok()?,
            state: facts.until(u64::MAX),
            facts,
        })
    }

    pub(crate) fn save(&self) -> Statement {
        Statement::new(
            "INSERT OR REPLACE INTO group_chat (id, entry, facts, absent, admins)
             VALUES (?1, ?2, ?3, ?4, ?5) RETURNING 1",
            [
                (&*self.entry.id).into(),
                (&*json(&self.entry)).into(),
                (&*json(&self.facts)).into(),
                (&*json(&self.state.absent())).into(),
                (&*json(&self.state.reigns())).into(),
            ],
        )
    }

    pub(crate) fn is_live(&self) -> bool {
        !self.entry.deleted
    }

    /// Whether an admin took it from us who was none any more when they invited us, as this
    /// invitation proves. Then it counts, also if it is older.
    pub(crate) fn was_taken(&self, by: &What) -> bool {
        matches!((by, &self.facts.gone_by), (What::Start { admin_proofs: new, is_said: false, .. }, Some(old))
            if !self.is_live() && new.len() > old.len() && proofs::alike(new, old) == old.len())
    }

    /// The delete by somebody else to which we lost the group, if we are back since.
    pub(crate) fn lost_to(&self) -> Option<Fact> {
        let was_deleted = self.facts.gone_by.is_some() && !self.facts.removed;
        let (_, by) = self.state.admins.first()?;
        was_deleted.then(|| Fact {
            at: self.facts.gone,
            by: by.clone(),
            what: What::End,
        })
    }

    /// When we left, or lost it.
    pub(crate) fn end(&self) -> u64 {
        let said = self.state.is_said.then_some(self.facts.said_gone);
        self.facts.gone.max(said.unwrap_or_default())
    }

    /// Whether a change is from before that. In the same second the end wins.
    pub(crate) fn is_over(&self, at: u64) -> bool {
        at / 1000 <= self.end() / 1000
    }

    pub(crate) fn is_old(&self) -> bool {
        is_old(&self.entry.id)
    }

    pub(crate) fn is_archived(&self) -> bool {
        self.number("archivedAt") > 0
    }

    pub(crate) fn is_task(&self) -> bool {
        self.entry.data.as_ref().is_some_and(Group::is_task)
    }

    pub(crate) fn number(&self, field: &str) -> i64 {
        let data = self.entry.data.as_ref();
        let number = data.and_then(|data| data.unknown.get(field)?.as_i64());
        number.unwrap_or(0)
    }

    pub(crate) fn admin(&self) -> &str {
        &self.state.admin
    }

    /// The date with which the admin invites somebody who is out since `at`, if that is no
    /// change of now: what was changed later counts.
    pub(crate) fn again_at(&self, at: u64) -> u64 {
        // In the same second as the removal it would not count.
        let after = (at / 1000 + 1) * 1000;
        let reign = self.state.admins.last();
        reign.map_or(after, |(since, _)| after.max(*since))
    }

    /// The date with which we last invited them again, after a change that counted for nothing.
    pub(crate) fn invited_again(&self, who: &str) -> Option<u64> {
        let all = self.facts.answered.iter();
        let theirs = all.filter(|(.., all)| all.iter().any(|one| one == who));
        theirs.map(|(at, ..)| self.again_at(*at)).max()
    }

    /// Our other devices hear everything themselves, unless they lost the group and we invited them
    /// again: then they have thrown it away.
    pub(crate) fn may_miss(&self, who: &str) -> bool {
        who != self.facts.me || self.invited_again(who).is_some()
    }

    /// Nobody, once it is gone.
    pub(crate) fn members(&self) -> Vec<String> {
        self.state.members().collect()
    }

    /// Whether we invited the one who is admin now. Nobody else can give them older messages, and
    /// we can only as of then.
    pub(crate) fn can_only(&self, who: &str, invited: u64) -> bool {
        who == self.admin() && self.state.had_admin(&self.facts.me, invited)
    }

    /// Whether it is for us to give this member what comes in late.
    pub(crate) fn gives(&self, who: &str) -> bool {
        self.admin() == self.facts.me || self.date_for(who, 0) > 0
    }

    /// The others: from when a delete may be for them, when we invited them, or 0 if it was
    /// somebody else, and the date for what we give them `now`.
    pub(crate) fn invited_by_whom(&self, now: u64, began: u64) -> Vec<(String, u64, u64, u64)> {
        let mut all = self.members();
        all.retain(|who| *who != self.facts.me);
        let invited = |who: String| {
            let since = self.state.since(&who).unwrap_or_default();
            let invited = self.facts.invited(&who, since);
            let by_us = self.state.had_admin(&self.facts.me, invited);
            let date = self.date_for(&who, now);
            let when = if by_us { invited } else { 0 };
            (who, reaches(invited, began), when, date)
        };
        all.into_iter().map(invited).collect()
    }

    /// The date for what we give this member `now`.
    pub(crate) fn date_for(&self, who: &str, now: u64) -> u64 {
        let since = self.state.since(who).unwrap_or_default();
        let invited = self.facts.invited(who, since);
        if self.can_only(who, invited) {
            invited
        } else {
            now
        }
    }

    /// Who was invited after us. For each from when late messages go to them, when they came,
    /// when we last invited them, and the date for what we give them `now`.
    pub(crate) fn came_later(&self, began: u64, now: u64) -> Vec<(String, u64, u64, u64, u64)> {
        let all = self.state.members().filter(|who| self.may_miss(who));
        let times = all.map(|who| {
            let since = self.state.since(&who).unwrap_or_default();
            let invited = self.facts.invited(&who, since);
            let date = self.date_for(&who, now);
            (who, reaches(since, began), since, invited, date)
        });
        times
            .filter(|(.., invited, _)| *invited > self.start().0)
            .collect()
    }

    /// Whoever should have what was written at this time, when they came, and when we last
    /// invited them. With who was added, and that does not count now: it may count again.
    pub(crate) fn readers(&self, at: u64, began: u64) -> Vec<(String, u64, u64)> {
        let since = |who: String| {
            let since = self.state.since(&who).unwrap_or_default();
            let invited = self.facts.invited(&who, since);
            (who, since, invited)
        };
        let mut all: Vec<_> = self.members().into_iter().map(since).collect();
        all.retain(|(who, ..)| self.state.misses(who, at, self.gives(who).then_some(began)));
        let went = self.state.went();
        all.extend(self.facts.list.iter().filter_map(|fact| match &fact.what {
            What::Add {
                target_pubkey: who, ..
            } if !self.state.has(who)
                && went.get(&**who).is_none_or(|went| *went < fact.at)
                && at >= reaches(fact.at, began) =>
            {
                Some((who.clone(), fact.at, fact.at))
            }
            _ => None,
        }));
        all
    }

    /// Whether the group still is as this change made it.
    pub(crate) fn still_so(&self, what: &What) -> bool {
        match what {
            What::Add { target_pubkey, .. } => self.state.has(target_pubkey),
            What::Remove { target_pubkey, .. } => !self.state.has(target_pubkey),
            What::Name { group_name, .. } => self.state.name == *group_name,
            _ => false,
        }
    }

    /// When we came in, whether it was a task then, and which group it replaces.
    pub(crate) fn start(&self) -> (u64, bool, Option<&str>) {
        let starts = self.facts.list.iter().filter_map(|fact| match &fact.what {
            What::Start {
                group_kind,
                supersedes_group_id,
                ..
            } => Some((
                fact.at,
                is_session(group_kind),
                supersedes_group_id.as_deref(),
            )),
            _ => None,
        });
        starts.min().unwrap_or_default()
    }

    /// All that a new member has to know.
    pub(crate) fn whole(&self) -> What {
        What::Start {
            group_name: self.state.name.clone(),
            group_name_at: self.state.named_at,
            auto: self.state.auto,
            member_pubkeys: self.members(),
            added_at: {
                let all = self.state.added_at.clone().into_iter();
                all.filter(|(who, _)| self.state.has(who)).collect()
            },
            group_kind: self.is_task().then(|| "session".into()),
            supersedes_group_id: None,
            admin_proofs: self.state.proofs.clone(),
            is_said: false,
        }
    }

    /// As another device of this account has it. `None` if `me` is not in it.
    pub(crate) fn learned(entry: Entry<Group>, me: &str) -> Option<Self> {
        let mut room = Self::new(&entry.id);
        room.facts.me = me.into();
        let end = entry.updated_at.saturating_mul(1000);
        let Some(data) = entry.data.as_ref().filter(|_| !entry.deleted) else {
            room.entry.updated_at = entry.updated_at;
            room.facts.gone = end + 999;
            return Some(room);
        };
        let more = |field: &str| data.unknown.get(field);
        let named = more("infoUpdatedAt").and_then(|info| info["name"].as_u64());
        let proofs = more("adminProofs").and_then(Json::as_array);
        let is_task = data.is_task();
        room.facts.list = vec![Fact {
            at: more("updatedAt").and_then(Json::as_u64).unwrap_or(end),
            by: data.admin_pubkey.clone(),
            what: What::Start {
                group_name: data.name.clone(),
                group_name_at: named.unwrap_or(0) * 1000,
                auto: is_task && more("autoName").is_none_or(|name| *name == *data.name),
                member_pubkeys: data.members.clone(),
                added_at: BTreeMap::new(),
                group_kind: is_task.then(|| "session".into()),
                supersedes_group_id: None,
                admin_proofs: proofs.cloned().unwrap_or_default(),
                is_said: more("adminIsSaid").is_some_and(|said| *said == true),
            },
        }];
        room.state = room.facts.until(u64::MAX);
        // The entry says itself when it changed.
        room.entry = entry;
        room.state.has(me).then_some(room)
    }

    /// What a member sees of it.
    pub(crate) fn face(&self) -> (&str, &str, Vec<String>) {
        (&self.state.name, &self.state.admin, self.members())
    }

    /// Works out what the group is now, for `me`. `now` in milliseconds.
    pub(crate) fn settle(&mut self, me: &str, now: u64) {
        if self.facts.me != me {
            self.facts.me = me.into();
        }
        self.state = self.facts.until(u64::MAX);
        while self.state.over.is_some() || !self.state.has(me) {
            let went = self.state.went().get(me).copied();
            let news = self.state.over.or(went).unwrap_or(now);
            // An invitation from after we were out may still come, also if it is older than
            // the news.
            let out = self.state.moved.get(me).filter(|(_, here)| !here);
            let out = out.filter(|_| self.state.over.is_none());
            let gone = out.map_or(news, |(at, _)| news.min(*at));
            let mut facts = self.facts.list.iter();
            let is_own = facts.any(|fact| fact.at == gone && fact.by == me);
            // No name, key or anything else of it stays, unless something later came
            // first: that is for when we are invited again. And who ended a group that we had
            // only by word may turn out to be its admin.
            let is_said = self.state.is_said;
            self.facts.removed = !is_own && self.state.over.is_none();
            self.facts.ended = is_own && self.state.over.is_some();
            let mut facts = self.facts.list.iter();
            let left = facts.find(|fact| {
                fact.at == gone && fact.by == me && matches!(fact.what, What::Leave { .. })
            });
            self.facts.left = left.cloned();
            // But who had gone by then stays known: who invites us again may not have heard it. Not
            // how they went before they were added again: nothing else says that they were.
            let went = self.state.went();
            let is_out =
                |who: &str, left: u64| who != me && went.get(who).is_some_and(|last| *last <= left);
            let over = self.state.over;
            self.facts.list.retain(|fact| {
                let ended = matches!(fact.what, What::End | What::Remove { .. });
                fact.at / 1000 > news / 1000
                    || is_said && ended && fact.at == news
                    || over.is_none() && fact.goes().is_some_and(|(who, left)| is_out(who, left))
            });
            if self.state.is_said {
                self.facts.said_gone = gone;
            } else {
                self.facts.gone = gone;
                self.facts.gone_by = (!is_own).then(|| std::mem::take(&mut self.state.proofs));
            }
            let seconds = (gone / 1000).max(self.entry.updated_at);
            self.entry = Entry::deleted(&self.entry.id, seconds);
            let all: BTreeSet<String> = self.facts.list.iter().map(Fact::key).collect();
            self.facts.missed.retain(|key, _| all.contains(key));
            // Perhaps that invitation is here, and its sender was not admin yet in what we knew.
            self.state = self.facts.until(u64::MAX);
            if !self.state.has(me) {
                self.state = State::default();
                return;
            }
        }
        let last = self.facts.list.last().map_or(now, |fact| fact.at);
        let (start, task, old) = self.start();
        let old = old.map(str::to_owned);
        let mut data = self.entry.data.take().unwrap_or_else(|| Group {
            group_id: self.entry.id.clone(),
            name: String::new(),
            admin_pubkey: String::new(),
            members: Vec::new(),
            kind: Some(if task { "session" } else { "group" }.into()),
            unknown: Default::default(),
        });
        data.name = self.state.name.clone();
        data.admin_pubkey = self.state.admin.clone();
        data.members = self.state.members().collect();
        let more = &mut data.unknown;
        more.entry("createdAt").or_insert(start.into());
        more.entry("peerId")
            .or_insert(group_number(&self.entry.id, task).into());
        more.insert("updatedAt".into(), last.into());
        if self.entry.deleted {
            // Somebody added us on purpose, so it wins from an earlier delete.
            self.entry.deliberate_add_at = Some((start / 1000).max(self.entry.updated_at + 1));
            more.insert("deliberateAddAt".into(), start.into());
        }
        let info = more.entry("infoUpdatedAt").or_insert(json!({}));
        info["name"] = (self.state.named_at / 1000).into();
        if self.state.auto {
            more.insert("autoName".into(), self.state.name.clone().into());
        }
        if let Some(old) = old {
            more.insert("supersededGroupIds".into(), json!([old]));
        }
        more.remove("adminProofs");
        more.remove("adminIsSaid");
        if !self.state.proofs.is_empty() {
            more.insert("adminProofs".into(), json!(self.state.proofs));
        }
        if self.state.is_said {
            more.insert("adminIsSaid".into(), true.into());
        }
        self.entry.deleted = false;
        self.entry.updated_at = self.entry.updated_at.max(last / 1000);
        self.entry.data = Some(data);
    }
}
