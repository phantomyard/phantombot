//! The phantom's stored copy of who is in which group. What a group message
//! says and which change counts is in the shared crate.
use super::crypto::Rumor;
use crate::channels::group_state::lock_group_state;
pub use phantomyard_chat_protocol::group_control::*;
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

#[cfg(test)]
mod tests {
    use super::*;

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
