//! Group control classification before turn routing.
use super::crypto::Rumor;
use serde_json::Value;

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
    let slot = tag("ms")
        .and_then(|tag| tag.get(1))
        .and_then(|value| crate::js::trim(value).parse::<f64>().ok())
        .filter(|value| (0.0..=999.0).contains(value) && value.fract() == 0.0)
        .unwrap_or_default() as u64;
    Some(GroupControl {
        group_id,
        membership: if live && !from_self && !group_id.is_empty() {
            membership(&rumor.content, group_id)
        } else {
            None
        },
        at_ms: rumor.created_at.saturating_mul(1000).saturating_add(slot),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
