//! The people this account knows: its contacts, what they say about themselves, and
//! who was deleted and so may not write any more.
use std::collections::{BTreeMap, BTreeSet};

use nostr::{Event, JsonUtil, Metadata, PublicKey, ToBech32};
use phantomyard_chat_protocol::text::trim;
use serde::{de::DeserializeOwned, Serialize};

use crate::deletes::wipe;
use crate::groups::usable_name;
use crate::messages::row;
use crate::records::{Contact, Entry};
use crate::room::ALWAYS;
use crate::store::{Answer, Row, Statement, StoreError, Value};
use crate::{Change, Command, Core, Held, Outside, Write};

/// What a contact is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Human,
    Phantom,
    Provider,
}

impl Role {
    const ALL: [(Self, &'static str); 3] = [
        (Self::Human, "human"),
        (Self::Phantom, "phantom"),
        (Self::Provider, "provider"),
    ];

    pub(crate) fn is_phantom(self) -> bool {
        self != Self::Human
    }
}

/// A contact, or someone who is only in a group with us.
#[derive(Debug, Clone, PartialEq)]
pub struct Person {
    pub id: String,
    /// What to call them, everywhere. A piece of the address if nothing else is known.
    pub name: String,
    /// `None` while nobody has said it.
    pub role: Option<Role>,
    pub is_contact: bool,
}

#[derive(Clone)]
pub(crate) struct Known {
    pub(crate) entry: Entry<Contact>,
    /// As the person chose it.
    role: Option<Role>,
    name_typed: bool,
}

/// What someone says about themselves.
struct Profile {
    name: String,
    is_phantom: bool,
}

#[derive(Default)]
pub(crate) struct People {
    pub(crate) contacts: BTreeMap<String, Known>,
    profiles: BTreeMap<String, Profile>,
}

/// A contact was saved, or not.
pub(crate) struct After {
    id: String,
    known: Known,
    /// The person asked for it here, and it was not learned from another device.
    asked: bool,
    added: bool,
}

pub(crate) fn stored() -> [Statement; 2] {
    [
        Statement::new("SELECT id, entry, kind, name_typed FROM contact", []),
        Statement::new("SELECT id, name, phantom FROM profile", []),
    ]
}

impl Known {
    fn read(row: &Row) -> Result<Self, StoreError> {
        let kind = row.text(2).ok();
        let role = Role::ALL.iter().find(|(_, name)| kind == Some(name));
        Ok(Self {
            entry: serde_json::from_str(row.text(1)?)
                .map_err(|_| StoreError("a contact cannot be read".into()))?,
            role: role.map(|(role, _)| *role),
            name_typed: row.integer(3)? != 0,
        })
    }

    fn save(&self) -> Statement {
        let role = Role::ALL.iter().find(|(role, _)| self.role == Some(*role));
        Statement::new(
            "INSERT OR REPLACE INTO contact (id, entry, kind, name_typed)
             VALUES (?1, ?2, ?3, ?4) RETURNING 1",
            [
                (&*self.entry.id).into(),
                (&*json(&self.entry)).into(),
                role.map_or(Value::Null, |(_, name)| (*name).into()),
                i64::from(self.name_typed).into(),
            ],
        )
    }

    /// Without a type, a name or anything else that says who it was.
    fn deleted(id: &str, at: u64) -> Self {
        Self {
            entry: Entry::deleted(id, at),
            role: None,
            name_typed: false,
        }
    }
}

pub(crate) fn json(entry: &impl Serialize) -> String {
    serde_json::to_string(entry).expect("an entry is always JSON")
}

impl<T: Serialize + DeserializeOwned> Entry<T> {
    pub(crate) fn deleted(id: &str, at: u64) -> Self {
        Self {
            id: id.into(),
            updated_at: at,
            data: None,
            deleted: true,
            deliberate_add_at: None,
            unknown: Default::default(),
        }
    }

    /// Whether this one wins from what this device has (`sync-format.md`, section 2).
    pub(crate) fn wins(&self, here: &Self) -> bool {
        let brought_back = |live: &Self, gone: &Self| {
            let added = live.deliberate_add_at;
            added.is_some_and(|at| at > gone.updated_at)
        };
        match (self.deleted, here.deleted) {
            (true, false) => !brought_back(here, self),
            (false, true) => brought_back(self, here),
            _ => {
                // By UTF-16, as today's app compares.
                let text = |entry: &Self| {
                    let data = serde_json::to_value(&entry.data).unwrap_or_default();
                    data.to_string().encode_utf16().collect::<Vec<_>>()
                };
                let order = self.updated_at.cmp(&here.updated_at);
                order.then_with(|| text(self).cmp(&text(here))).is_gt()
            }
        }
    }
}

/// The start and the end of the address.
fn short(id: &str) -> String {
    let key = PublicKey::from_hex(id).ok();
    let npub = key.and_then(|key| key.to_bech32().ok()).unwrap_or_default();
    format!(
        "{}…{}",
        npub.get(..9).unwrap_or(id),
        npub.get(59..).unwrap_or_default()
    )
}

impl People {
    pub(crate) fn read(&mut self, contacts: &[Row], profiles: &[Row]) {
        // One damaged row does not hide the others.
        let contact = |row: &Row| Some((row.text(0).ok()?.into(), Known::read(row).ok()?));
        self.contacts = contacts.iter().filter_map(contact).collect();
        let profile = |row: &Row| {
            let name = row.text(1).ok()?.into();
            let is_phantom = row.integer(2).ok()? != 0;
            Some((row.text(0).ok()?.into(), Profile { name, is_phantom }))
        };
        self.profiles = profiles.iter().filter_map(profile).collect();
    }

    pub(crate) fn is_contact(&self, id: &str) -> bool {
        self.contacts.get(id).is_some_and(|k| !k.entry.deleted)
    }

    pub(crate) fn is_blocked(&self, id: &str) -> bool {
        self.contacts.get(id).is_some_and(|k| k.entry.deleted)
    }

    pub(crate) fn person(&self, id: &str) -> Person {
        let known = self.contacts.get(id).filter(|k| !k.entry.deleted);
        let profile = self.profiles.get(id);
        let name = known.and_then(|k| k.entry.data.as_ref()?.display_name.clone());
        let own = profile.map(|profile| profile.name.clone());
        let own = own.filter(|name| !name.is_empty());
        let (first, second) = match known {
            Some(known) if known.name_typed => (name, own),
            _ => (own, name),
        };
        let says = profile.filter(|p| p.is_phantom).map(|_| Role::Phantom);
        Person {
            id: id.into(),
            name: first.or(second).unwrap_or_else(|| short(id)),
            role: known.and_then(|known| known.role).or(says),
            is_contact: known.is_some(),
        }
    }
}

impl Core {
    /// The contacts and everyone who is in a group with us.
    fn everyone(&self) -> BTreeSet<String> {
        let contacts = self.people.contacts.keys();
        let contacts = contacts.filter(|id| self.people.is_contact(id));
        let members = self.rooms.values().flat_map(|room| room.members());
        let mut all: BTreeSet<String> = contacts.cloned().chain(members).collect();
        all.remove(&self.me());
        all
    }

    /// After any change to the contacts and the members of groups: whose profiles to
    /// follow, whose envelopes of today's app to open, and what everyone is called.
    pub(crate) fn people_changed(&mut self, out: &mut Outside) {
        let everyone = self.everyone();
        let keys = everyone
            .iter()
            .filter_map(|id| PublicKey::from_hex(id).ok());
        let keys: Vec<PublicKey> = keys.collect();
        for key in keys.iter().chain([&self.keys.public_key()]) {
            // It fails for something that is no key, and nobody can write with that.
            let _ = self.v2.warm(key);
        }
        self.people.profiles.retain(|id, _| everyone.contains(id));
        self.relays.follow(keys, out);
        self.show_people();
    }

    fn show_people(&mut self) {
        let all = self.everyone();
        let people = all.iter().map(|id| self.people.person(id)).collect();
        self.changes.push(Change::People(people));
    }

    /// Someone has told all relays who they are. An older one changes nothing.
    pub(crate) fn profile(&mut self, event: &Event, out: &mut Outside) {
        let id = event.pubkey.to_hex();
        let Ok(says) = Metadata::from_json(&event.content) else {
            return;
        };
        let name = says.display_name.filter(|name| !trim(name).is_empty());
        let name = name.or(says.name).unwrap_or_default();
        let bot = says.custom.get("bot").and_then(|bot| bot.as_bool());
        let now = out.clock.now_ms() / 1000;
        let save = Statement::new(
            "INSERT INTO profile (id, at, name, phantom) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT DO UPDATE
                 SET at = excluded.at, name = excluded.name, phantom = excluded.phantom
             WHERE excluded.at > at RETURNING id, name, phantom",
            [
                (&*id).into(),
                // A date in the future does not keep later ones out.
                (event.created_at.as_secs().min(now) as i64).into(),
                (&*usable_name(&name)).into(),
                i64::from(bot == Some(true)).into(),
            ],
        );
        let mut write = Write::new(format!("profile {}", event.id), vec![save]);
        write.then = crate::Then::Profile;
        self.keep(write, out);
    }

    pub(crate) fn profile_saved(&mut self, rows: &[Row]) {
        for row in rows {
            let (Ok(id), Ok(name)) = (row.text(0), row.text(1)) else {
                continue;
            };
            let profile = Profile {
                name: name.into(),
                is_phantom: row.integer(2) == Ok(1),
            };
            self.people.profiles.insert(id.into(), profile);
            self.show_people();
        }
    }

    /// The key in an address that someone typed or scanned.
    fn address(&self, text: &str) -> Result<String, &'static str> {
        let text = trim(text);
        let text = text.strip_prefix("nostr:").unwrap_or(text);
        let length = if text.starts_with("npub1") { 63 } else { 64 };
        if text.len() != length {
            return Err("this is no whole address");
        }
        let key = PublicKey::parse(text).ok();
        let key = key.filter(|key| key.xonly().is_ok());
        let key = key.ok_or("there is a mistake in this address")?;
        if key == self.keys.public_key() {
            return Err("this is your own address");
        }
        Ok(key.to_hex())
    }

    pub(crate) fn add_contact(
        &mut self,
        address: &str,
        name: &str,
        role: Option<Role>,
        muted: bool,
        out: &mut Outside,
    ) {
        let id = match self.address(address) {
            Ok(id) => id,
            Err(why) => return self.failed(why),
        };
        if self.changing.contains(&id) {
            // Without a contact yet, this is a second press (CNT-004).
            if self.people.is_contact(&id) {
                let (address, name) = (address.to_owned(), name.to_owned());
                let again = Command::AddContact {
                    address,
                    name,
                    role,
                    muted,
                };
                self.held.push((id, Held::Command(again)));
            }
            return;
        }
        let now = out.clock.now_ms();
        let name = Some(usable_name(name)).filter(|name| !name.is_empty());
        let mut known = match self.people.contacts.get(&id) {
            Some(known) if !known.entry.deleted => known.clone(),
            before => {
                // Later than the delete it undoes.
                let after = before.map_or(0, |known| known.entry.updated_at + 1);
                let at = after.max(now / 1000);
                let added = [("addedAt".into(), now.into())];
                Known {
                    entry: Entry {
                        data: Some(Contact {
                            pubkey: id.clone(),
                            display_name: None,
                            unknown: added.into_iter().collect(),
                        }),
                        deleted: false,
                        deliberate_add_at: Some(at),
                        ..Entry::deleted(&id, at)
                    },
                    role: None,
                    name_typed: false,
                }
            }
        };
        known.role = role.or(known.role);
        if let Some(name) = name {
            known.call(name, now);
        }
        // An existing chat keeps its sound as it is.
        let list = Statement::new(
            "INSERT INTO chat (id, muted_until) VALUES (?1, ?2) ON CONFLICT DO NOTHING",
            [
                (&*id).into(),
                if muted { i64::MAX.into() } else { Value::Null },
            ],
        );
        self.save_contact(known, vec![list], (true, true), out);
    }

    pub(crate) fn rename_contact(&mut self, id: &str, name: &str, out: &mut Outside) {
        let name = usable_name(name);
        let known = self.people.contacts.get(id);
        match known.filter(|known| !known.entry.deleted).cloned() {
            _ if name.is_empty() => self.failed("a name cannot be empty"),
            None => self.failed("this contact is not there any more"),
            Some(mut known) => {
                known.call(name, out.clock.now_ms());
                self.save_contact(known, Vec::new(), (true, false), out);
            }
        }
    }

    /// Also blocks them, until the person adds them again (DEL-020).
    pub(crate) fn delete_contact(&mut self, id: &str, out: &mut Outside) {
        let known = self.people.contacts.get(id);
        let Some(known) = known.filter(|known| !known.entry.deleted) else {
            return self.failed("this contact is not there any more");
        };
        let before = known
            .entry
            .deliberate_add_at
            .max(Some(known.entry.updated_at));
        let now = self.next_time(out);
        let at = (now / 1000).max(before.unwrap_or(0));
        self.save_contact(Known::deleted(id, at), forget(id, now), (true, false), out);
    }

    /// A contact as another device of this account has it.
    pub(crate) fn learn_contact(&mut self, entry: Entry<Contact>, out: &mut Outside) {
        let here = self.people.contacts.get(&entry.id);
        // What the person does at this moment is newer.
        let is_busy = self.changing.contains(&entry.id);
        if is_busy || here.is_some_and(|here| !entry.wins(&here.entry)) {
            return;
        }
        let (known, more) = if entry.deleted {
            let more = forget(&entry.id, entry.updated_at.saturating_mul(1000) + 999);
            (Known::deleted(&entry.id, entry.updated_at), more)
        } else {
            let here = here.filter(|here| !here.entry.deleted);
            let known = Known {
                role: here.and_then(|here| here.role),
                name_typed: here.is_some_and(|here| here.name_typed),
                entry,
            };
            (known, Vec::new())
        };
        self.save_contact(known, more, (false, false), out);
    }

    fn save_contact(
        &mut self,
        known: Known,
        more: Vec<Statement>,
        (asked, added): (bool, bool),
        out: &mut Outside,
    ) {
        let id = known.entry.id.clone();
        self.changing.insert(id.clone());
        let mut batch = vec![known.save()];
        batch.extend(more);
        batch.push(row(&id));
        let after = After {
            id,
            known,
            asked,
            added,
        };
        self.submit(batch, crate::After::Contact(after.into()), out);
    }

    pub(crate) fn contact_saved(&mut self, after: After, answer: Answer, out: &mut Outside) {
        let After { id, known, .. } = after;
        match answer {
            Ok(rows) => {
                let here = !known.entry.deleted;
                let is_new = here && !self.people.is_contact(&id);
                self.people.contacts.insert(id.clone(), known);
                if here {
                    self.show_row(rows.last());
                } else {
                    self.chat_gone(&id, false);
                }
                self.people_changed(out);
                if is_new || !here {
                    // What they wrote before may be readable now, or nobody wants it.
                    self.read_waiting(None);
                }
                if after.added {
                    self.changes.push(Change::Added { chat: id.clone() });
                }
            }
            Err(error) if after.asked => self.failed(&error.0),
            // The other device's record is read again.
            Err(_) => {}
        }
        self.free(&id, out);
    }
}

impl Known {
    fn call(&mut self, name: String, now: u64) {
        self.name_typed = true;
        let Some(data) = &mut self.entry.data else {
            return;
        };
        if data.display_name.as_ref() != Some(&name) {
            data.display_name = Some(name);
            // Later than the name it replaces, whatever the clock says.
            self.entry.updated_at = (self.entry.updated_at + 1).max(now / 1000);
        }
    }
}

/// Everything there is of a contact, except the record that they were deleted, and the
/// profile: a trigger takes that, unless they are in a group with us.
fn forget(id: &str, at: u64) -> Vec<Statement> {
    let mut batch = wipe(id, at, ALWAYS, (false, false));
    batch.push(Statement::new(
        "INSERT OR IGNORE INTO handled (event) SELECT id FROM unread WHERE control_by = ?1",
        [id.into()],
    ));
    batch
}
