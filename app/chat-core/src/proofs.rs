//! Who is admin of a group, proven by signatures (GRP-046, GRP-047). The id of the group has
//! the key of the first admin. Each hand-over is signed by the admin of that time and names
//! the signature before it, so they are a chain, and no date decides what follows on what.
use nostr::{Event, JsonUtil};
use phantomyard_chat_protocol::crypto::HAND_OVER;
use serde_json::Value as Json;

pub(crate) fn tag<'a>(proof: &'a Json, name: &str) -> Option<&'a str> {
    let mut tags = proof["tags"].as_array()?.iter();
    tags.find(|tag| tag[0] == name)?[1].as_str()
}

/// When it was, in milliseconds.
pub(crate) fn at(proof: &Json) -> Option<u64> {
    tag(proof, "at")
        .or_else(|| tag(proof, "left"))?
        .parse()
        .ok()
}

/// What the next hand-over has to name.
pub(crate) fn last(chain: &[Json]) -> Option<&str> {
    chain.last()?["id"].as_str()
}

/// Whether it shows that they were in the group then: they handed over, or `gets` it from
/// somebody.
pub(crate) fn names(proof: &Json, who: &str, gets: bool) -> bool {
    let gives = proof["pubkey"] == *who && tag(proof, "left").is_none();
    gives || gets && tag(proof, "p") == Some(who)
}

/// Who was admin at that time, if `now` is, in milliseconds.
pub(crate) fn admin_at<'a>(chain: &'a [Json], now: &'a str, time: u64) -> Option<&'a str> {
    let next = chain.iter().find(|proof| at(proof) > Some(time));
    next.map_or(Some(now), |proof| proof["pubkey"].as_str())
}

/// Whether this hand-over or leaving of this group is signed by `by`.
pub(crate) fn is_signed(group: &str, by: &str, proof: &Json) -> bool {
    Event::from_json(proof.to_string()).is_ok_and(|proof| {
        proof.kind.as_u16() == HAND_OVER
            && proof.content == group
            && proof.pubkey.to_hex() == by
            && proof.verify().is_ok()
    })
}

/// The place in the chain after the signature that this one names.
fn place(chain: &[Json], proof: &Json) -> Option<usize> {
    let before = tag(proof, "after")?;
    (0..=chain.len()).find(|n| before == last(&chain[..*n]).unwrap_or_default())
}

/// Whether it comes right after these. Who leaves may not know the last of them, also not that
/// they are admin. But they know what they signed, and were there after they became it.
pub(crate) fn fits(chain: &[Json], proof: &Json) -> bool {
    let at = |proof: &Json| proof["created_at"].as_u64();
    place(chain, proof).is_some_and(|place| match chain[place..].last() {
        None => true,
        Some(last) => {
            let unknown = &mut chain[place..].iter();
            tag(proof, "left").is_some()
                && at(last) <= at(proof)
                && unknown.all(|one| one["pubkey"] != proof["pubkey"])
        }
    })
}

/// Whether another one comes already where this hand-over belongs. Who was admin can sign as
/// many as they like, with any date. So whoever knows one keeps to it. Only one by somebody
/// whom no signature made admin gives way to one by who was made it.
pub(crate) fn is_taken(chain: &[Json], proof: &Json) -> bool {
    let group = proof["content"].as_str().unwrap_or_default();
    let here = place(chain, proof).and_then(|place| Some((place, chain.get(place)?)));
    here.is_some_and(|(place, one)| {
        let admin = match &chain[..place] {
            [.., before] => tag(before, "p"),
            [] => group.get(..64),
        };
        let is_sure = |proof: &Json| proof["pubkey"].as_str() == admin;
        one["id"] != proof["id"] && (is_sure(one) || !is_sure(proof))
    })
}

/// Who is admin after these, if each was signed by the admin whom the one before names.
pub(crate) fn admin<'a>(group: &'a str, chain: &'a [Json]) -> Option<&'a str> {
    let mut admin = group.get(..64)?;
    for proof in chain {
        if proof["pubkey"] != admin {
            return None;
        }
        admin = tag(proof, "p")?;
    }
    Some(admin)
}

/// How many of these are the same.
pub(crate) fn alike(one: &[Json], other: &[Json]) -> usize {
    let same = |(one, other): &(&Json, &Json)| one["id"] == other["id"];
    one.iter().zip(other).take_while(same).count()
}
