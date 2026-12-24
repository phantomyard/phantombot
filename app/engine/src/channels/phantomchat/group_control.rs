//! Group control classification before turn routing.
use super::crypto::Rumor;
use crate::channels::group_state::{lock_group_state, GroupKind};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, fs, io, path::Path};

const GROUP_STATE_FILE: &str = "phantomchat-groups.json";

/// Apply a control to the persona's group-state file. The channel owner
/// serializes mutations. Readers can continue to open the file during replacement.
pub fn persist_control(
    persona_dir: &Path,
    control: GroupControl<'_>,
    principal: Option<&str>,
    own_key: &str,
) -> io::Result<()> {
    if principal.is_none() || control.membership.is_none() {
        return Ok(());
    }
    let _guard = lock_group_state();

    let path = persona_dir.join(GROUP_STATE_FILE);
    let mut groups = read_groups(&path)?;
    let (key, legacy_key) = group_keys(control.group_id);
    let mut state = stored_membership(&groups, &key, &legacy_key)?.unwrap_or_default();
    let before = serde_json::to_value(&state).map_err(io::Error::other)?;
    state.apply(control, principal, own_key);
    let after = serde_json::to_value(state).map_err(io::Error::other)?;
    if before == after {
        return Ok(());
    }

    groups.remove(&legacy_key);
    groups.insert(key, after);
    let mut pending = tempfile::NamedTempFile::new_in(persona_dir)?;
    serde_json::to_writer(pending.as_file_mut(), &groups).map_err(io::Error::other)?;
    pending.as_file().sync_all()?;
    pending.persist(path)?;
    Ok(())
}

/// Read the same membership snapshot and key precedence used by control writes.
pub fn load_membership(persona_dir: &Path, group_id: &str) -> io::Result<Option<GroupMembership>> {
    let groups = read_groups(&persona_dir.join(GROUP_STATE_FILE))?;
    let (key, legacy_key) = group_keys(group_id);
    stored_membership(&groups, &key, &legacy_key)
}

/// Whether `author` is on any group's current roster (TS `inAnyTeamRoster`).
/// A delete-for-everyone arrives as a 1:1 message, so a team member who is not
/// allow-listed would fail the sender gate even though their group message was
/// recorded; this lets their own delete through.
pub fn in_any_roster(persona_dir: &Path, author: &str) -> io::Result<bool> {
    let groups = read_groups(&persona_dir.join(GROUP_STATE_FILE))?;
    for value in groups.values() {
        let Ok(membership) = serde_json::from_value::<GroupMembership>(value.clone()) else {
            continue;
        };
        if membership.left {
            continue;
        }
        if membership
            .roster
            .as_deref()
            .is_some_and(|members| members.iter().any(|key| key.eq_ignore_ascii_case(author)))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn read_groups(path: &Path) -> io::Result<BTreeMap<String, Value>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error),
    }
}

fn group_keys(group_id: &str) -> (String, String) {
    let key = format!("group:{group_id}");
    let legacy_key = format!("phantomchat:{key}");
    (key, legacy_key)
}

fn stored_membership(
    groups: &BTreeMap<String, Value>,
    key: &str,
    legacy_key: &str,
) -> io::Result<Option<GroupMembership>> {
    groups
        .get(key)
        .or_else(|| groups.get(legacy_key))
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(io::Error::other)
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
    if crate::js::trim(name).is_empty() {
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
pub(crate) fn rumor_instant(rumor: &Rumor) -> u64 {
    let slot = rumor
        .tags
        .iter()
        .find(|tag| tag.first().is_some_and(|name| name == "ms"))
        .and_then(|tag| tag.get(1))
        .and_then(|value| crate::js::trim(value).parse::<f64>().ok())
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

/// `noteTeamRoster`: an ordinary group message from a human principal names the
/// team as well as a control does. A phantom that never saw the group being
/// created learns it here. The caller has checked who sent it.
pub fn note_roster(
    persona_dir: &Path,
    group_id: &str,
    rumor: &Rumor,
    own_key: &str,
) -> io::Result<()> {
    let control = GroupControl {
        group_id,
        membership: Some(Membership::Roster(addressed_members(rumor))),
        at_ms: rumor_instant(rumor),
    };
    let sender = rumor.pubkey.to_ascii_lowercase();
    persist_control(persona_dir, control, Some(&sender), own_key)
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

    #[test]
    fn persistence_updates_legacy_key_and_preserves_other_groups() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(GROUP_STATE_FILE);
        fs::write(
            &path,
            r#"{"phantomchat:group:target":{"seen":["self","owner"],"name":"Target"},"group:other":{"turns":2}}"#,
        )
        .unwrap();
        let legacy = load_membership(dir.path(), "target").unwrap().unwrap();
        assert_eq!(legacy.live_members(), ["self", "owner"]);
        assert!(load_membership(dir.path(), "unknown").unwrap().is_none());
        persist_control(
            dir.path(),
            GroupControl {
                group_id: "target",
                membership: Some(Membership::Removed("self".into())),
                at_ms: 10,
            },
            Some("owner"),
            "self",
        )
        .unwrap();
        let removed = load_membership(dir.path(), "target").unwrap().unwrap();
        assert!(removed.left);
        assert!(removed.live_members().is_empty());
        let groups: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(
            groups,
            serde_json::json!({
                "group:target": {"seen": ["self", "owner"], "name": "Target",
                    "left": true, "removedAt": {"self": 10}, "roster": ["owner"]},
                "group:other": {"turns": 2}
            })
        );
    }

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
mod in_any_roster_tests {
    use super::in_any_roster;

    #[test]
    fn a_roster_member_is_found_across_groups_and_ignores_left_or_observed() {
        let dir = tempfile::tempdir().unwrap();
        let roster = vec!["AABB".to_string(), "ccdd".to_string()];
        std::fs::write(
            dir.path().join("phantomchat-groups.json"),
            serde_json::json!({
                "group:left": { "roster": ["aabb"], "left": true },
                "group:observed": { "seen": ["eeff"] },
                "group:room": { "roster": roster },
                "group:legacy": "not an object",
            })
            .to_string(),
        )
        .unwrap();
        assert!(in_any_roster(dir.path(), "aabb").unwrap());
        assert!(in_any_roster(dir.path(), "CCDD").unwrap());
        assert!(!in_any_roster(dir.path(), "eeff").unwrap());
        assert!(!in_any_roster(dir.path(), "9999").unwrap());
    }
}

#[cfg(test)]
mod live_members_tests {
    use super::GroupMembership;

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
