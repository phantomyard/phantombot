//! The server-side wiring of `unmatchedMentions`/`unmatchedNotice`
//! (`server.ts` sendTextReply, 2377-2387): a phantom's text reply in a team
//! group that @mentions a name matching no member is answered with a group
//! notice.
//!
//! The pure check lives in `channels/group_context.rs` (ported in #1069). This
//! module builds the `GroupMember` list the check needs from the persisted
//! roster and the members' kind-0 profiles, exactly like the TS `groupMember`
//! helper (`server.ts:586-600`).

use std::collections::{BTreeMap, HashSet};

use nostr::{Keys, PublicKey};
use serde_json::Value;

use super::relay_catchup::{RelayCatchUp, RelayProfile};
use super::{channel_relays, group_roster};
use crate::channels::group_context::{
    unmatched_mentions, unmatched_notice, GroupMember, MemberKind,
};

/// Decode `allowed_npubs` / `relay_npubs` the way the TS load does
/// (`decodeAllowedNpubs`): npub or 64-char hex, lowercased, junk skipped.
pub(crate) fn configured_key_set(channel: &Value, field: &str) -> HashSet<String> {
    channel[field]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(crate::persona::decode_npub_to_hex)
        .collect()
}

/// `groupMember(hex)` in server.ts: a member as this phantom may describe it.
/// Callers pass only hexes the principal's own roster listed, so a profile
/// name is vouched for here.
pub(crate) fn group_member(
    hex: &str,
    own_hex: &str,
    self_name: &str,
    allowed: &HashSet<String>,
    relays: &HashSet<String>,
    siblings: &HashSet<PublicKey>,
    profiles: &BTreeMap<PublicKey, RelayProfile>,
) -> GroupMember {
    let key = hex.to_ascii_lowercase();
    let fallback = format!("{}\u{2026}", &key[..key.len().min(8)]);
    if key == own_hex {
        return GroupMember {
            name: Some(self_name.to_owned()),
            kind: MemberKind::Self_,
            fallback,
        };
    }
    let public_key = PublicKey::from_hex(&key).ok();
    let meta = public_key.and_then(|key| profiles.get(&key));
    let name = meta
        .and_then(|profile| profile.name.as_deref())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let is_bot = public_key.is_some_and(|key| siblings.contains(&key))
        || meta.is_some_and(|profile| profile.bot);
    // No profile means no bot flag either: never call that a principal.
    let kind = if is_bot {
        MemberKind::Phantom
    } else if meta.is_none() {
        MemberKind::Unknown
    } else if allowed.contains(&key) && !relays.contains(&key) {
        MemberKind::Principal
    } else {
        MemberKind::Human
    };
    GroupMember {
        name,
        kind,
        fallback,
    }
}

/// The members of one group: the persisted roster, each resolved with its
/// kind-0 profile from the relays. A relay failure leaves profiles empty, so
/// nameless members silence the check rather than guessing.
pub(crate) async fn group_members(
    channel: &Value,
    keys: &Keys,
    own_hex: &str,
    self_name: &str,
    member_hexes: &[String],
) -> Vec<GroupMember> {
    let own_hex = own_hex.to_ascii_lowercase();
    let allowed = configured_key_set(channel, "allowed_npubs");
    let relays = configured_key_set(channel, "relay_npubs");
    let siblings = group_roster(channel).siblings;
    let asked: Vec<PublicKey> = member_hexes
        .iter()
        .map(|hex| hex.to_ascii_lowercase())
        .filter(|hex| *hex != own_hex)
        .filter_map(|hex| PublicKey::from_hex(&hex).ok())
        .collect();
    let profiles = if asked.is_empty() {
        BTreeMap::new()
    } else {
        match RelayCatchUp::new(channel_relays(channel), keys.clone()) {
            Ok(catchup) => catchup.profiles(asked).await,
            Err(_) => BTreeMap::new(),
        }
    };
    member_hexes
        .iter()
        .map(|hex| {
            group_member(
                hex, &own_hex, self_name, &allowed, &relays, &siblings, &profiles,
            )
        })
        .collect()
}

/// The names a reply @mentions that match nobody, and the notice for them.
/// `None` when every mention woke a member.
pub(crate) fn reply_notice(text: &str, members: &[GroupMember]) -> Option<(Vec<String>, String)> {
    let vain = unmatched_mentions(text, members);
    if vain.is_empty() {
        return None;
    }
    let notice = unmatched_notice(&vain, members);
    Some((vain, notice))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::nips::nip19::ToBech32;
    use serde_json::json;

    fn member(name: &str, kind: MemberKind, fallback: &str) -> GroupMember {
        GroupMember {
            name: Some(name.to_string()),
            kind,
            fallback: fallback.to_string(),
        }
    }

    #[test]
    fn configured_sets_decode_npubs_and_hex_and_skip_junk() {
        let peer = Keys::generate().public_key();
        let channel = json!({
            "allowed_npubs": [peer.to_bech32().unwrap(), "bad key", "AB".repeat(32)],
            "relay_npubs": ["not-a-key"],
        });
        let allowed = configured_key_set(&channel, "allowed_npubs");
        assert_eq!(allowed.len(), 2);
        assert!(allowed.contains(&peer.to_hex()));
        assert!(allowed.contains(&"ab".repeat(32)));
        assert!(configured_key_set(&channel, "relay_npubs").is_empty());
    }

    #[test]
    fn members_are_kinded_like_the_ts_group_member() {
        let own = Keys::generate();
        let principal = Keys::generate().public_key();
        let human = Keys::generate().public_key();
        let sibling = Keys::generate().public_key();
        let bot = Keys::generate().public_key();
        let unknown = Keys::generate().public_key();
        let relay_member = Keys::generate().public_key();
        let own_hex = own.public_key().to_hex();
        let allowed: HashSet<String> = [principal, relay_member]
            .iter()
            .map(|key| key.to_hex())
            .collect();
        let relays: HashSet<String> = [relay_member.to_hex()].into_iter().collect();
        let siblings: HashSet<PublicKey> = [sibling].into_iter().collect();
        let profiles = BTreeMap::from([
            (
                principal,
                RelayProfile {
                    bot: false,
                    name: Some("Andrew".into()),
                },
            ),
            (
                human,
                RelayProfile {
                    bot: false,
                    name: Some("eve".into()),
                },
            ),
            (
                bot,
                RelayProfile {
                    bot: true,
                    name: Some("Omar".into()),
                },
            ),
            (
                relay_member,
                RelayProfile {
                    bot: false,
                    name: Some("Bridge".into()),
                },
            ),
        ]);

        let hex = |key: PublicKey| key.to_hex();
        let got = |key: PublicKey| {
            group_member(
                &hex(key),
                &own_hex,
                "lena",
                &allowed,
                &relays,
                &siblings,
                &profiles,
            )
        };

        let me = group_member(
            &own_hex, &own_hex, "lena", &allowed, &relays, &siblings, &profiles,
        );
        assert_eq!(me.kind, MemberKind::Self_);
        assert_eq!(me.name.as_deref(), Some("lena"));
        assert_eq!(me.fallback, format!("{}\u{2026}", &own_hex[..8]));

        assert_eq!(got(principal).kind, MemberKind::Principal);
        assert_eq!(got(principal).name.as_deref(), Some("Andrew"));
        assert_eq!(got(human).kind, MemberKind::Human);
        // A relay member is listed as human, never principal.
        assert_eq!(got(relay_member).kind, MemberKind::Human);
        // A profile bot and a configured sibling are both phantoms.
        assert_eq!(got(bot).kind, MemberKind::Phantom);
        assert_eq!(got(sibling).kind, MemberKind::Phantom);
        assert_eq!(got(sibling).name, None);
        // No profile: not identified, name unknown.
        assert_eq!(got(unknown).kind, MemberKind::Unknown);
        assert_eq!(got(unknown).name, None);
        assert_eq!(
            got(unknown).fallback,
            format!("{}\u{2026}", &hex(unknown)[..8])
        );
    }

    #[test]
    fn a_reply_to_nobody_reports_the_notice_and_a_member_mention_does_not() {
        let team = vec![
            member("Andrew", MemberKind::Principal, "aaaaaaaa\u{2026}"),
            member("lena", MemberKind::Self_, "bbbbbbbb\u{2026}"),
            member("Kai", MemberKind::Phantom, "cccccccc\u{2026}"),
            member("Omar", MemberKind::Phantom, "dddddddd\u{2026}"),
        ];
        let (vain, notice) = reply_notice("PR is up. Please review.\n\n@kaiwork", &team).unwrap();
        assert_eq!(vain, ["kaiwork"]);
        assert_eq!(
            notice,
            "\u{26A0}\u{FE0F} Nobody in this group is called \"kaiwork\", so that mention woke no one. Phantoms here: Kai, Omar."
        );
        assert!(reply_notice("Over to you @Andrew", &team).is_none());
        assert!(reply_notice("the @media rule is fixed", &team).is_none());
        // A nameless member could be the one called: stay silent.
        let mut silent = team.clone();
        silent.push(member("", MemberKind::Human, "eeeeeeee\u{2026}"));
        assert!(reply_notice("@kaiwork", &silent).is_none());
    }
}
