//! What a group message says about the group: its name, its members, and who
//! may change them. Classified before anything is shown or acted on.
use super::crypto::Rumor;
use super::text::trim;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupKind {
    Session,
    Group,
}

impl GroupKind {
    pub fn as_str(self) -> &'static str {
        match self {
            GroupKind::Session => "session",
            GroupKind::Group => "group",
        }
    }
}

/// `groupNameFromControl` (channel.ts:187-207): the name a group control
/// states for its own group, and on a create its class.
#[derive(Debug, PartialEq, Eq)]
pub struct GroupName {
    pub group_id: String,
    pub name: String,
    pub kind: Option<GroupKind>,
}

const NAMING_CONTROLS: [&str; 3] = ["group_create", "group_add_member", "group_info_update"];

/// The name a group control rumor states, if it states one for its own group.
pub fn group_name(rumor: &Rumor) -> Option<GroupName> {
    let group_id = rumor
        .tags
        .iter()
        .find(|tag| tag.first().is_some_and(|name| name == "group"))?
        .get(1)?
        .clone();
    if group_id.is_empty() {
        return None;
    }
    let value: Value = serde_json::from_str(&rumor.content).ok()?;
    let kind = value["type"].as_str()?;
    if !NAMING_CONTROLS.contains(&kind) || value["groupId"].as_str()? != group_id {
        return None;
    }
    let name = value["groupName"].as_str()?;
    if trim(name).is_empty() {
        return None;
    }
    let class = (kind == "group_create").then(|| {
        if value["groupKind"] == "session" {
            GroupKind::Session
        } else {
            GroupKind::Group
        }
    });
    Some(GroupName {
        group_id,
        name: name.to_string(),
        kind: class,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum Membership {
    Roster(Vec<String>),
    Removed(String),
    Deleted,
}

#[derive(Debug, PartialEq, Eq)]
pub struct GroupControl<'a> {
    pub group_id: &'a str,
    pub membership: Option<Membership>,
    pub at_ms: u64,
}

/// Per-group membership state. A legacy seen list is still used for delivery
/// until the first authoritative roster or removal materializes a roster.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GroupMembership {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seen: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub roster: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub roster_at: Option<u64>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub removed_at: BTreeMap<String, u64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub left: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    deleted_at: Option<u64>,
    #[serde(flatten)]
    metadata: BTreeMap<String, Value>,
}

impl GroupMembership {
    /// Whether `key` is on the group's stored roster.
    pub fn on_roster(&self, key: &str) -> bool {
        !self.left
            && self.roster.as_deref().is_some_and(|members| {
                members
                    .iter()
                    .any(|member| member.eq_ignore_ascii_case(key))
            })
    }

    /// Members eligible for live addressing. An explicit empty roster still
    /// supersedes legacy observations.
    pub fn live_members(&self) -> &[String] {
        if self.left {
            return &[];
        }
        self.roster
            .as_deref()
            .or(self.seen.as_deref())
            .unwrap_or_default()
    }

    /// `principal` is resolved by the caller after checking the sender's
    /// allow-list, relay status and profile. Unresolved senders pass None.
    pub fn apply(&mut self, control: GroupControl<'_>, principal: Option<&str>, own_key: &str) {
        let Some(sender) = principal else {
            return;
        };
        let at = control.at_ms;
        match control.membership {
            Some(Membership::Roster(mut members))
                if members.iter().any(|member| member == sender)
                    && self.roster_at.is_none_or(|stamp| at >= stamp)
                    && self.deleted_at.is_none_or(|stamp| at > stamp)
                    && self.removed_at.get(own_key).is_none_or(|stamp| at > *stamp) =>
            {
                self.removed_at.retain(|_, stamp| *stamp >= at);
                members.retain(|member| !self.removed_at.contains_key(member));
                if members.iter().any(|member| member == own_key) {
                    self.left = false;
                }
                self.roster = Some(members);
                self.roster_at = Some(at);
            }
            Some(Membership::Removed(member))
                if self.roster_at.is_none_or(|stamp| at >= stamp)
                    && self.removed_at.get(&member).is_none_or(|stamp| at > *stamp) =>
            {
                if member == own_key {
                    self.left = true;
                }
                if let Some(mut roster) = self.roster.take().or_else(|| self.seen.clone()) {
                    roster.retain(|key| !key.eq_ignore_ascii_case(&member));
                    self.roster = Some(roster);
                }
                self.removed_at.insert(member, at);
            }
            Some(Membership::Deleted) if self.deleted_at.is_none_or(|stamp| at >= stamp) => {
                self.deleted_at = Some(at);
                self.left = true;
            }
            _ => {}
        }
    }
}

fn pubkey(value: &Value) -> Option<String> {
    let value = value.as_str()?;
    (value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| value.to_ascii_lowercase())
}

fn membership(content: &str, group_id: &str) -> Option<Membership> {
    let value: Value = serde_json::from_str(content).ok()?;
    if value["groupId"].as_str()? != group_id {
        return None;
    }
    match value["type"].as_str()? {
        "group_create" | "group_add_member" => {
            let mut members = Vec::new();
            for member in value["memberPubkeys"].as_array()?.iter().filter_map(pubkey) {
                if !members.contains(&member) {
                    members.push(member);
                }
            }
            (!members.is_empty()).then_some(Membership::Roster(members))
        }
        "group_remove_member" => pubkey(&value["targetPubkey"]).map(Membership::Removed),
        "group_delete" => Some(Membership::Deleted),
        _ => None,
    }
}

/// `rumorInstant`: when it was written, in ms, from its `ms` tag when that is
/// usable.
pub fn rumor_instant(rumor: &Rumor) -> u64 {
    let slot = rumor
        .tags
        .iter()
        .find(|tag| tag.first().is_some_and(|name| name == "ms"))
        .and_then(|tag| tag.get(1))
        .and_then(|value| trim(value).parse::<f64>().ok())
        .filter(|value| (0.0..=999.0).contains(value) && value.fract() == 0.0)
        .unwrap_or_default() as u64;
    rumor.created_at.saturating_mul(1000).saturating_add(slot)
}

/// Everyone a group message was addressed to, and its sender.
pub fn addressed_members(rumor: &Rumor) -> Vec<String> {
    let mut members = Vec::new();
    let tagged = rumor.tags.iter().filter_map(|tag| match tag.as_slice() {
        [kind, key, ..] if kind == "p" => Some(key),
        _ => None,
    });
    for key in tagged.chain([&rumor.pubkey]) {
        let key = key.to_ascii_lowercase();
        if !members.contains(&key) {
            members.push(key);
        }
    }
    members
}

/// A recognized control never becomes user text, even when its body is invalid.
/// The caller still authorizes the sender before applying membership changes.
pub fn classify(rumor: &Rumor, live: bool, from_self: bool) -> Option<GroupControl<'_>> {
    let tag = |key| {
        rumor
            .tags
            .iter()
            .find(|tag| tag.first().is_some_and(|name| name == key))
    };
    let group_id = tag("group")?.get(1).map_or("", String::as_str);
    if tag("control").is_none()
        || !rumor.tags.iter().any(|tag| {
            tag.first().is_some_and(|key| key == "group")
                && tag.get(1).is_some_and(|id| !id.is_empty())
        })
    {
        return None;
    }
    Some(GroupControl {
        group_id,
        membership: if live && !from_self && !group_id.is_empty() {
            membership(&rumor.content, group_id)
        } else {
            None
        },
        at_ms: rumor_instant(rumor),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[cfg(target_arch = "wasm32")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    #[test]
    fn membership_orders_removals_independently_and_fences_old_lists() {
        let mut state = GroupMembership {
            seen: Some(["admin", "self", "a", "b"].map(str::to_owned).to_vec()),
            ..Default::default()
        };
        let control = |membership, at_ms| GroupControl {
            group_id: "room",
            membership: Some(membership),
            at_ms,
        };
        state.apply(control(Membership::Removed("a".into()), 30), None, "self");
        assert!(state.roster.is_none());
        for (member, at) in [("a", 30), ("b", 20)] {
            state.apply(
                control(Membership::Removed(member.into()), at),
                Some("admin"),
                "self",
            );
        }
        assert_eq!(state.roster.as_deref().unwrap(), ["admin", "self"]);
        let list = || Membership::Roster(["admin", "self", "a", "b"].map(str::to_owned).to_vec());
        state.apply(control(list(), 20), Some("admin"), "self");
        assert_eq!(state.roster.as_deref().unwrap(), ["admin", "self"]);
        state.apply(
            control(Membership::Removed("self".into()), 40),
            Some("admin"),
            "self",
        );
        state.apply(control(list(), 40), Some("admin"), "self");
        assert!(state.left);
        state.apply(control(list(), 41), Some("admin"), "self");
        assert!(!state.left);
        state.apply(control(Membership::Deleted, 50), Some("admin"), "self");
        state.apply(control(list(), 49), Some("admin"), "self");
        assert!(state.left);
    }

    #[test]
    fn legacy_membership_round_trips_with_metadata_and_deletion_fence() {
        let legacy = json!({
            "name": "Planning", "nameAt": 17, "kind": "session", "turns": 3,
            "seen": ["admin", "self"]
        });
        let mut state: GroupMembership = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(serde_json::to_value(&state).unwrap(), legacy);
        state.apply(
            GroupControl {
                group_id: "room",
                membership: Some(Membership::Deleted),
                at_ms: 20,
            },
            Some("admin"),
            "self",
        );
        let persisted = serde_json::to_value(state).unwrap();
        assert_eq!(persisted["name"], "Planning");
        assert_eq!(persisted["turns"], 3);
        assert_eq!(persisted["left"], true);
        let mut reopened: GroupMembership = serde_json::from_value(persisted).unwrap();
        reopened.apply(
            GroupControl {
                group_id: "room",
                membership: Some(Membership::Roster(vec!["admin".into(), "self".into()])),
                at_ms: 19,
            },
            Some("admin"),
            "self",
        );
        assert!(reopened.left);
        assert!(reopened.roster.is_none());
    }

    #[test]
    fn a_naming_control_states_the_groups_name_and_class() {
        let rumor = |content: Value| Rumor {
            kind: 14,
            created_at: 100,
            tags: vec![vec!["group".into(), "room".into()], vec!["control".into()]],
            content: content.to_string(),
            pubkey: String::new(),
            id: String::new(),
        };
        let named = group_name(&rumor(json!({
            "groupId": "room", "type": "group_create",
            "groupName": "Ops", "groupKind": "session",
        })))
        .unwrap();
        assert_eq!(
            named,
            GroupName {
                group_id: "room".into(),
                name: "Ops".into(),
                kind: Some(GroupKind::Session),
            }
        );
        // Only a create states the class; an add or an info update carries the
        // name alone (groupKind absent = a group).
        let named = group_name(&rumor(json!({
            "groupId": "room", "type": "group_create",
            "groupName": "Team", "groupKind": "group",
        })))
        .unwrap();
        assert_eq!(named.kind, Some(GroupKind::Group));
        let update = group_name(&rumor(json!({
            "groupId": "room", "type": "group_info_update", "groupName": "Ops 2",
        })))
        .unwrap();
        assert_eq!(update.name, "Ops 2");
        assert_eq!(update.kind, None);
        let add = group_name(&rumor(json!({
            "groupId": "room", "type": "group_add_member", "groupName": "Ops 3",
        })))
        .unwrap();
        assert_eq!(add.name, "Ops 3");
        assert_eq!(add.kind, None);
        // Nothing named, an empty name, another group, or a non-naming control.
        assert!(group_name(&rumor(
            json!({"groupId": "room", "type": "group_add_member"})
        ))
        .is_none());
        assert!(group_name(&rumor(json!({
            "groupId": "room", "type": "group_info_update", "groupName": "   ",
        })))
        .is_none());
        assert!(group_name(&rumor(json!({
            "groupId": "other", "type": "group_info_update", "groupName": "X",
        })))
        .is_none());
        assert!(group_name(&rumor(json!({
            "groupId": "room", "type": "group_remove_member", "groupName": "X",
        })))
        .is_none());
    }

    #[test]
    fn only_live_remote_controls_supply_membership() {
        let mut rumor = Rumor {
            kind: 14,
            created_at: 20,
            tags: vec![
                vec!["group".into(), "room".into()],
                vec!["control".into()],
                vec!["ms".into(), "17".into()],
            ],
            content: json!({"groupId":"room","type":"group_delete"}).to_string(),
            pubkey: String::new(),
            id: String::new(),
        };
        let control = classify(&rumor, true, false).unwrap();
        assert_eq!(control.at_ms, 20_017);
        assert_eq!(control.membership, Some(Membership::Deleted));
        assert_eq!(classify(&rumor, false, false).unwrap().membership, None);
        assert_eq!(classify(&rumor, true, true).unwrap().membership, None);
        rumor.content = json!({"groupId":"other","type":"group_delete"}).to_string();
        assert_eq!(classify(&rumor, true, false).unwrap().membership, None);

        let key = "AB".repeat(32);
        rumor.content = json!({"groupId":"room","type":"group_add_member",
            "memberPubkeys":[key, key.to_lowercase(), "invalid", 4]})
        .to_string();
        assert_eq!(
            classify(&rumor, true, false).unwrap().membership,
            Some(Membership::Roster(vec![key.to_lowercase()]))
        );
        rumor.content = json!({"groupId":"room","type":"group_remove_member",
            "targetPubkey":key})
        .to_string();
        assert_eq!(
            classify(&rumor, true, false).unwrap().membership,
            Some(Membership::Removed(key.to_lowercase()))
        );
        rumor.tags.remove(1);
        assert!(classify(&rumor, true, false).is_none());
    }
}

#[cfg(test)]
mod live_members_tests {
    use super::GroupMembership;
    #[cfg(target_arch = "wasm32")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    #[test]
    fn authoritative_roster_and_left_override_legacy_observations() {
        let mut group = GroupMembership {
            seen: Some(vec!["observed".into()]),
            ..GroupMembership::default()
        };
        assert_eq!(group.live_members(), ["observed"]);
        group.roster = Some(vec!["current".into()]);
        assert_eq!(group.live_members(), ["current"]);
        group.left = true;
        assert!(group.live_members().is_empty());
        group.left = false;
        group.roster = Some(vec![]);
        assert!(group.live_members().is_empty());
    }
}
