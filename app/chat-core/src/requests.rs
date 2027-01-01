//! A phantom asks for a change to a group, and this app, as the admin's, makes it or
//! says why not (GRP-070 to GRP-074).
use nostr::PublicKey;
use phantomyard_chat_protocol::crypto::Rumor;
use phantomyard_chat_protocol::group_control::rumor_instant;
use phantomyard_chat_protocol::text::trim;
use serde_json::{json, Value as Json};

use crate::groups::{usable_name, How};
use crate::people::Role;
use crate::relays::Packet;
use crate::{Command, Core, Held, Outside};

pub(crate) const TAG: &str = "phantomchat-group-request";
const MOST_AGE_MS: u64 = 120_000;

pub(crate) struct Request {
    id: String,
    from: PublicKey,
    group: String,
    /// Who or what it was about, for the answer.
    target: Option<String>,
}

pub(crate) fn group(rumor: &Rumor) -> Option<String> {
    let said: Json = serde_json::from_str(&rumor.content).ok()?;
    said["groupId"].as_str().map(str::to_owned)
}

/// What to say: that it is so, or in one word and in a sentence why not.
type Outcome<'a> = Result<&'a str, (&'a str, &'a str)>;

const fn refused(why: &str) -> Result<&str, (&str, &str)> {
    Err(("refused", why))
}

impl Core {
    /// The envelope counts as read already: a request that was lost in a crash is over.
    pub(crate) fn request(&mut self, rumor: &Rumor, out: &mut Outside) {
        let said: Json = serde_json::from_str(&rumor.content).unwrap_or_default();
        let text = |field: &str| said[field].as_str().unwrap_or_default().to_owned();
        let asked_at = rumor_instant(rumor);
        let age = out.clock.now_ms().abs_diff(asked_at);
        let id = text("requestId");
        let Some(from) = PublicKey::from_hex(&rumor.pubkey).ok() else {
            return;
        };
        if said["t"] != "request" || age > MOST_AGE_MS || !self.requests.insert(id.clone()) {
            return;
        }
        let group = text("groupId");
        let target = said["target"].as_str().map(str::to_owned);
        let mut request = Request {
            id,
            from,
            group: group.clone(),
            target,
        };
        let action = text("action");
        let outcome = self.allowed(&rumor.pubkey, &group).and_then(|()| {
            if action == "rename" {
                return Ok(None);
            }
            self.who(request.target.as_deref().unwrap_or_default())
                .map(Some)
        });
        let who = match outcome {
            Ok(who) => who,
            Err(why) => return self.answer(&request, refused(why), out),
        };
        if who.is_some() {
            request.target.clone_from(&who);
        }
        let state = &self.rooms[&group].state;
        let outcome = match (&*action, who) {
            ("add_member", Some(who)) if state.has(&who) => Ok("already a member"),
            ("add_member", Some(who)) => {
                return self.add_members(&group, vec![who], How::For(request), out)
            }
            ("remove_member", Some(who)) if !state.has(&who) => Ok("not a member"),
            ("remove_member", Some(who)) => {
                return self.remove_member(&group, &who, How::For(request), out)
            }
            ("rename", _) => {
                let (name, asked) = (usable_name(&text("name")), said["asked"] == true);
                let is_task = self.rooms[&group].is_task();
                if name.is_empty() {
                    refused("a name cannot be empty")
                } else if state.name == name && !(asked && state.auto) {
                    Ok("it has this name")
                } else if !asked && !(is_task && state.auto) {
                    refused("a person chose this name")
                } else if !state.auto && state.named_at >= asked_at {
                    refused("it was renamed since")
                } else {
                    let how = (!asked, How::For(request));
                    return self.rename_group(&group, &name, how, out);
                }
            }
            _ => refused("this cannot be asked for"),
        };
        self.answer(&request, outcome, out);
    }

    /// Whether those it is about are still there, now that the store has answered.
    pub(crate) fn still_allowed(&self, request: &Request) -> bool {
        let from = request.from.to_hex();
        let goes = |held: &Held| match held {
            Held::Command(Command::RemoveMember { group, member }) => {
                *group == request.group && *member == from
            }
            _ => false,
        };
        self.allowed(&from, &request.group).is_ok()
            && request.target.iter().all(|who| self.is_own_phantom(who))
            && !self.held.iter().any(|(_, held)| goes(held))
    }

    fn allowed(&self, from: &str, group: &str) -> Result<(), &'static str> {
        let Some(room) = self.rooms.get(group).filter(|room| room.is_live()) else {
            return Err("this group is not known here");
        };
        if !self.is_own_phantom(from) || !room.state.has(from) {
            return Err("only a phantom that is a contact and a member can ask");
        }
        if room.admin() != self.me() || room.is_old() {
            return Err("only the admin of the group can change it");
        }
        if room.is_archived() {
            return Err("the group is in the archive");
        }
        Ok(())
    }

    /// Not while the contact is being changed: it may be going away.
    fn is_own_phantom(&self, id: &str) -> bool {
        let person = self.people.person(id);
        !self.changing.contains(id)
            && person.is_contact
            && person.role.is_some_and(Role::is_phantom)
    }

    /// The phantom with this key, address or name (GRP-073).
    fn who(&self, target: &str) -> Result<String, &'static str> {
        let target = trim(target);
        if let Ok(key) = PublicKey::parse(target) {
            let id = key.to_hex();
            return if self.is_own_phantom(&id) {
                Ok(id)
            } else {
                Err("this is not a phantom in the contacts")
            };
        }
        let contacts = self.people.contacts.keys();
        let found = contacts.filter(|id| {
            let name = self.people.person(id).name;
            self.is_own_phantom(id) && name.to_lowercase() == target.to_lowercase()
        });
        match found.collect::<Vec<_>>()[..] {
            [id] => Ok(id.clone()),
            [] => Err("no phantom in the contacts has this name"),
            _ => Err("more than one phantom has this name: use the address"),
        }
    }

    /// Goes out while the phantom waits, and is not stored.
    pub(crate) fn answer(&mut self, request: &Request, outcome: Outcome, out: &mut Outside) {
        let (status, message) = match outcome {
            Ok(message) => ("ok", message),
            Err(why) => why,
        };
        let mut content = json!({
            "type": TAG, "t": "result", "requestId": request.id, "status": status,
            "message": message,
        });
        if let Some(target) = &request.target {
            content["target"] = json!(target);
        }
        if let (Ok(_), Some(room)) = (outcome, self.rooms.get(&request.group)) {
            content["members"] = json!(room.members());
            content["name"] = json!(room.state.name);
        }
        let now = self.next_time(out);
        let tags: [&[&str]; 2] = [&[TAG, "1"], &["control", "true"]];
        let rumor = self.rumor(&[request.from], content.to_string(), &tags, now);
        let packet = Packet::new(rumor, request.from, "");
        self.relays.add(vec![packet], self.now);
    }
}
