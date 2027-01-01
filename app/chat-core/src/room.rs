//! What a group is. Every member keeps the changes that counted and works out from
//! them, in the order of their dates, what the group is now. So it does not matter in
//! which order they arrive (GRP-040, GRP-042, GRP-045, GRP-048).
use std::collections::BTreeMap;

use nostr::{Event, JsonUtil, PublicKey};
use phantomyard_chat_protocol::crypto::HAND_OVER;
use phantomyard_chat_protocol::numbers::group_number;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};

use crate::people::json;
use crate::records::{Entry, Group};
use crate::store::{Row, Statement};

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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "what")]
pub(crate) enum What {
    /// The whole group, for a new one and for a new member.
    Start {
        name: String,
        /// When it got that name.
        named_at: u64,
        auto: bool,
        members: Vec<String>,
        task: bool,
        /// The old-style group it replaces.
        replaces: Option<String>,
        /// The hand-overs since the admin whose key is in the id, each signed by the
        /// admin of that time.
        proofs: Vec<Json>,
    },
    Add {
        who: String,
    },
    /// Also when they leave by themselves.
    Remove {
        who: String,
    },
    Name {
        name: String,
        auto: bool,
    },
    Admin {
        who: String,
        proof: Option<Json>,
    },
    End,
}

/// What `group_chat.facts` holds.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Facts {
    /// When it was deleted, or we left or were removed. Milliseconds. Only what is
    /// later counts, and nothing before that is kept.
    pub(crate) gone: u64,
    /// By date.
    pub(crate) list: Vec<Fact>,
}

/// The sum of the facts.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct State {
    pub(crate) name: String,
    pub(crate) named_at: u64,
    /// Nobody chose the name.
    pub(crate) auto: bool,
    pub(crate) admin: String,
    /// When each came and went.
    members: BTreeMap<String, Vec<(u64, bool)>>,
    pub(crate) proofs: Vec<Json>,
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

/// Whether it is a group's id at all, and not that of a person.
pub(crate) fn is_group(id: &str) -> bool {
    group_number(id, false).is_some() && !id.contains(char::is_uppercase)
}

impl State {
    fn come(&mut self, who: &str, at: u64) {
        let times = self.members.entry(who.into()).or_default();
        // In the same second, going wins (DEL-065).
        if !matches!(times.last(), Some((gone, false)) if gone / 1000 >= at / 1000) {
            times.push((at, true));
        }
    }

    fn go(&mut self, who: &str, at: u64) {
        self.members
            .entry(who.into())
            .or_default()
            .push((at, false));
        // Every app chooses the same new admin (GRP-047).
        if self.admin == who {
            let next = self.members().next();
            self.admin = next.unwrap_or_default();
        }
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
        last.or(times.first()).is_some_and(|(_, here)| *here)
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
        if (!auto || self.auto) && at >= self.named_at {
            (self.name, self.auto, self.named_at) = (name.into(), auto, at);
        }
    }

    fn add(&mut self, fact: &Fact) {
        let is_admin = self.admin == fact.by;
        match &fact.what {
            What::Start {
                name,
                named_at,
                auto,
                members,
                proofs,
                ..
            } => {
                if self.admin.is_empty() {
                    (self.admin, self.auto) = (fact.by.clone(), true);
                    self.proofs = proofs.clone();
                } else if !is_admin {
                    return;
                }
                members.iter().for_each(|who| self.come(who, fact.at));
                self.call(name, *auto, *named_at);
            }
            // Without an admin it is from the second in which we were invited.
            What::Remove { who } if is_admin || *who == fact.by || self.admin.is_empty() => {
                self.go(who, fact.at);
            }
            _ if !is_admin => {}
            What::Add { who } => self.come(who, fact.at),
            What::Name { name, auto } => self.call(name, *auto, fact.at),
            What::Admin { who, proof } if self.has(who) => {
                self.admin = who.clone();
                self.proofs.extend(proof.clone());
            }
            What::End => self.over = Some(fact.at),
            _ => {}
        }
    }
}

impl Facts {
    fn until(&self, at: u64) -> State {
        let mut state = State::default();
        let facts = self.list.iter().take_while(|fact| fact.at <= at);
        facts.for_each(|fact| state.add(fact));
        state
    }

    /// Whether whoever made this change could make it at that time.
    pub(crate) fn allows(&self, fact: &Fact) -> bool {
        let first = self
            .list
            .iter()
            .find(|fact| matches!(fact.what, What::Start { .. }));
        let state = self.until(fact.at.max(first.map_or(0, |fact| fact.at)));
        match &fact.what {
            What::Remove { who } if *who == fact.by => state.has(who),
            _ => state.admin == fact.by,
        }
    }

    pub(crate) fn add(&mut self, fact: Fact) {
        self.list.push(fact);
        self.list
            .sort_by_cached_key(|fact| (fact.at, json(&fact.what)));
    }
}

/// Who is admin after these hand-overs, if each was signed by the one before.
pub(crate) fn admin_after(id: &str, proofs: &[Json]) -> Option<String> {
    let mut admin = id.get(..64)?.to_owned();
    for proof in proofs {
        let proof = Event::from_json(proof.to_string()).ok()?;
        let tags = serde_json::to_value(&proof.tags).ok()?;
        let signed = proof.kind.as_u16() == HAND_OVER && proof.verify().is_ok();
        if !signed || proof.pubkey.to_hex() != admin || proof.content != id {
            return None;
        }
        admin = tags[0][1].as_str()?.to_owned();
    }
    Some(admin)
}

/// A key that can be one: half of all damaged ones cannot (GRP-003).
pub(crate) fn key(text: &str) -> Option<PublicKey> {
    PublicKey::from_hex(text)
        .ok()
        .filter(|key| text.len() == 64 && key.xonly().is_ok())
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
            "INSERT OR REPLACE INTO group_chat (id, entry, facts) VALUES (?1, ?2, ?3) RETURNING 1",
            [
                (&*self.entry.id).into(),
                (&*json(&self.entry)).into(),
                (&*json(&self.facts)).into(),
            ],
        )
    }

    pub(crate) fn is_live(&self) -> bool {
        !self.entry.deleted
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

    /// Nobody, once it is gone.
    pub(crate) fn members(&self) -> Vec<String> {
        self.state.members().collect()
    }

    /// When we came in, whether it was a task then, and which group it replaces.
    pub(crate) fn start(&self) -> (u64, bool, Option<&str>) {
        let starts = self.facts.list.iter().filter_map(|fact| match &fact.what {
            What::Start { task, replaces, .. } => Some((fact.at, *task, replaces.as_deref())),
            _ => None,
        });
        starts.min().unwrap_or_default()
    }

    /// What a member sees of it.
    pub(crate) fn face(&self) -> (&str, &str, Vec<String>) {
        (&self.state.name, &self.state.admin, self.members())
    }

    /// Works out what the group is now, for `me`. `now` in milliseconds.
    pub(crate) fn settle(&mut self, me: &str, now: u64) {
        self.state = self.facts.until(u64::MAX);
        if self.state.over.is_some() || !self.state.has(me) {
            let went = self.state.went().get(me).copied();
            let gone = self.state.over.or(went).unwrap_or(now);
            // No name, key or anything else of it stays, unless something later came
            // first: that is for when we are invited again.
            self.facts.list.retain(|fact| fact.at > gone);
            self.facts.gone = gone;
            let seconds = (gone / 1000).max(self.entry.updated_at);
            self.entry = Entry::deleted(&self.entry.id, seconds);
            self.state = State::default();
            return;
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
            self.entry.deliberate_add_at = Some(start / 1000);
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
        if !self.state.proofs.is_empty() {
            more.insert("adminProofs".into(), json!(self.state.proofs));
        }
        self.entry.deleted = false;
        self.entry.updated_at = self.entry.updated_at.max(last / 1000);
        self.entry.data = Some(data);
    }
}
