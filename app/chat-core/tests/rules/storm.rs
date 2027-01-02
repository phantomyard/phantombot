//! Dora is a phantom, and everyone has an old-style group in which Kai writes.
//! Four accounts make, rename, fill, leave and delete groups in a random order, while
//! relays come and go and send old events again. Afterwards they agree.
use std::collections::{BTreeMap, BTreeSet};

use nostr::secp256k1::rand::{rngs::StdRng, seq::SliceRandom, Rng, SeedableRng};
use phantomyard_chat_core::{Change, Command, Role};
use phantomyard_chat_protocol::crypto::{create_rumor, envelope};
use serde_json::{json, Value};

use crate::groups::{control, face, text};
use crate::members::{history, names};
use crate::old_groups::{learned, old, OLD};
use crate::ticks::by_hand;
use crate::world::{id, keys, World};

const NAMES: [&str; 4] = ["anna", "ben", "carl", "dora"];
const SEEDS: u64 = 120;
/// From this seed on, somebody also leaves while the admin takes another one out and back in.
const AND_BACK: u64 = 10_000;
/// They found a fault once. (Those below `SEEDS` too: 7, 28, 52, 55, 75, 82 and 111.)
const FOUND: [u64; 58] = [
    194, 199, 342, 395, 400, 445, 495, 524, 561, 603, 675, 833, 936, 975, 1045, 1145, 1151, 1169,
    1243, 1397, 1420, 1551, 1572, 1741, 1967, 2214, 2907, 10058, 10237, 10353, 10526, 10533, 10536,
    10740, 11172, 11369, 11461, 11620, 11640, 11813, 11837, 11957, 12003, 12116, 12160, 12243,
    12319, 12365, 12473, 13043, 13063, 13180, 13227, 13644, 14853, 15250, 15270, 15466,
];

/// Who was admin, by group, and which device of them had which text.
type Admins = (BTreeSet<(String, String)>, BTreeSet<(usize, String)>);

struct Sent {
    text: String,
    group: String,
    by: usize,
    /// Who wrote it and who was to get it, as numbers in `NAMES`.
    members: Vec<usize>,
}

/// Somebody sends on an older message, or deletes one of somebody else for everyone.
struct Claim {
    text: String,
    writer: usize,
    group: String,
    by: usize,
    at: i64,
    to: Vec<usize>,
    deletes: bool,
    /// Dated after the hand-over.
    is_after: bool,
}

/// Who was admin at this time, or at the first we know. Worked out here once more, too.
fn admin_then(facts: &[Value], at: i64) -> String {
    let mut admin = String::new();
    // What is signed in our invitation says who it was before that.
    let first = facts.iter().find(|fact| fact["type"] == "group_create");
    for (time, by, _) in first.into_iter().flat_map(signed) {
        if time > at {
            return by;
        }
    }
    for (n, fact) in facts.iter().enumerate() {
        let time = fact["at"].as_i64().unwrap();
        if !admin.is_empty() && time > at {
            break;
        }
        let is_in = |who: &String| was_in(&facts[..=n], who, time);
        let by = fact["by"].as_str().unwrap();
        match fact["type"].as_str().unwrap() {
            "group_create" if admin.is_empty() => admin = by.to_owned(),
            "group_admin_transfer" if by == admin => {
                let heir = fact["adminPubkey"].as_str().unwrap().to_owned();
                admin = Some(heir).filter(is_in).unwrap_or(admin);
            }
            // The lowest key is next (GRP-047).
            "group_leave" if by == admin => {
                admin = NAMES.map(id).into_iter().filter(is_in).min().unwrap();
            }
            _ => {}
        }
    }
    admin
}

/// The hand-overs in an invitation: when, by whom and to whom.
fn signed(fact: &Value) -> Vec<(i64, String, String)> {
    let all = fact["adminProofs"].as_array().into_iter().flatten();
    let of = |proof: &Value, name: &str| {
        let tags = proof["tags"].as_array().unwrap();
        let tag = tags.iter().find(|tag| tag[0] == name)?;
        Some(tag[1].as_str().unwrap().to_owned())
    };
    let all = all.filter_map(|proof| {
        let time = of(proof, "at")?.parse().unwrap();
        let by = proof["pubkey"].as_str().unwrap().to_owned();
        Some((time, by, of(proof, "p")?))
    });
    all.collect()
}

/// Whether this change is by `who`, or names them.
fn is_about(fact: &Value, who: &str) -> bool {
    let listed = fact["memberPubkeys"].as_array();
    fact["by"] == *who
        || fact["targetPubkey"] == *who
        || listed.is_some_and(|all| all.contains(&json!(who)))
}

/// When the last invitation was from with which `who` has the group, by what they know.
fn last_came(facts: &[Value], who: &str) -> i64 {
    let comes = |fact: &&Value| match fact["type"].as_str().unwrap() {
        "group_create" => true,
        "group_add_member" => fact["targetPubkey"] == *who,
        _ => false,
    };
    let all = facts.iter().filter(comes);
    all.map(|fact| fact["at"].as_i64().unwrap()).max().unwrap()
}

/// Whether they were in the group at this time, and have been since then.
fn has_stayed(facts: &[Value], who: &str, at: i64) -> bool {
    let times = facts.iter().map(|fact| fact["at"].as_i64().unwrap());
    let mut later = times.filter(|time| *time >= at);
    was_in(facts, who, at) && later.all(|time| was_in(facts, who, time))
}

/// Whether this list only says that they left after this time, and then that they came: whoever has it
/// was invited in between, and so without what they had written (GRP-043).
fn had_left(facts: &[Value], who: &str, at: i64) -> bool {
    let knows = |fact: &&Value| is_about(fact, who) && fact["asOf"].is_null();
    let first = facts.iter().find(knows).map(|fact| &fact["at"]);
    let first = first.and_then(Value::as_i64).unwrap_or(i64::MAX);
    let mut all = facts.iter().filter(|fact| fact["targetPubkey"] == *who);
    all.any(|fact| {
        fact["asOf"]
            .as_i64()
            .is_some_and(|left| (at..first).contains(&left))
    })
}

/// The invitation that the admin of this time sends to `new`.
fn whole(facts: &[Value], at: u64, new: &str) -> Value {
    let mut whole = facts[0].clone();
    let members = NAMES.map(id);
    let is_in = |who: &&String| *who == new || was_in(facts, who, at as i64);
    whole["memberPubkeys"] = members.iter().filter(is_in).cloned().collect();
    let mut proofs = whole["adminProofs"].as_array().cloned().unwrap_or_default();
    for fact in facts
        .iter()
        .filter(|fact| fact["at"].as_u64().unwrap() <= at)
    {
        if fact["type"] == "group_info_update" {
            whole["groupName"] = fact["groupName"].clone();
            whole["groupNameAt"] = fact.get("asOf").unwrap_or(&fact["at"]).clone();
        }
        // Without those by somebody who left as the admin: then nobody knows more than a word.
        proofs.extend(
            fact.get("proof")
                .filter(|_| fact["adminPubkey"].is_string())
                .cloned(),
        );
    }
    whole["adminProofs"] = proofs.into();
    whole
}

/// Notes who was admin of a group so far, and which texts those have or had.
fn note_admins(world: &mut World, devices: &[usize], groups: &[String], admins: &mut Admins) {
    for group in groups {
        let all = devices
            .iter()
            .filter_map(|device| face(world, *device, group));
        let all: Vec<String> = all.map(|(_, admin, _)| admin).collect();
        admins
            .0
            .extend(all.into_iter().map(|who| (group.clone(), who)));
        for (device, number) in devices.iter().zip([0, 1, 2, 3, 0]) {
            if admins.0.contains(&(group.clone(), id(NAMES[number]))) {
                let texts = world.stored(*device, group).into_iter();
                admins.1.extend(texts.map(|text| (*device, text)));
            }
        }
    }
}

/// Whether something that is delivered is not heard at once.
fn is_quiet(world: &World) -> bool {
    world.relays[0].away || world.relays[0].announces_nothing
}

/// The changes of a group that this device knows, in the order of their dates.
fn facts(world: &mut World, device: usize, group: &str) -> Vec<Value> {
    let rows = world.sql(
        device,
        "SELECT facts FROM group_chat WHERE id = ?1",
        &[group],
    );
    let facts: Value = serde_json::from_str(rows[0].text(0).unwrap()).unwrap();
    facts["list"].as_array().unwrap().clone()
}

/// Whether `who` was in the group at this time, or at the first we know of them. Worked
/// out here once more, so that the storm does not ask the code that it tests.
fn was_in(facts: &[Value], who: &str, at: i64) -> bool {
    // When each coming was, and whether it is only a list. Who made that may not know that
    // they had left. And as of when each going was said, and when it was.
    let (mut comings, mut goings) = (Vec::new(), Vec::new());
    for (n, fact) in facts.iter().enumerate() {
        let time = fact["at"].as_i64().unwrap();
        let real = fact["asOf"].as_i64().unwrap_or(time);
        // Who hands over later, or gets it, was there: a removal before it counts for nothing, if
        // they were not added again between the two.
        let is_signed = fact["proof"].is_object();
        let says = facts[n + 1..].iter().find_map(|later| {
            let adds = later["type"] == "group_add_member" && later["targetPubkey"] == *who;
            let gives = later["adminPubkey"].is_string();
            let is_there = later["by"] == *who || later["adminPubkey"] == *who && !is_signed;
            let listed = later["memberPubkeys"].as_array();
            let listed = listed.is_some_and(|all| all.contains(&json!(who)));
            let proven = signed(later)
                .into_iter()
                .any(|(at, by, heir)| at > time && (by == who || heir == who && !is_signed));
            (adds || listed || gives && is_there).then_some(proven || gives)
        });
        let named = fact["targetPubkey"] == *who;
        match fact["type"].as_str().unwrap() {
            "group_leave" if fact["by"] == *who => goings.push((time, time)),
            "group_remove_member" if named && says != Some(true) => {
                goings.push((fact["saidAt"].as_i64().unwrap_or(time), real));
            }
            "group_add_member" if named => comings.push((real.min(time), false)),
            "group_create" => {
                let all = fact["memberPubkeys"].as_array().unwrap();
                if all.contains(&who.into()) {
                    comings.push((time, fact["groupNameAt"] != time));
                }
            }
            _ => {}
        }
    }
    // In the same second, going wins.
    let seconds = |time: i64| time / 1000;
    let is_before = |(said, left): &(i64, i64), came: i64, is_list: bool| {
        let added =
            |(one, list): &(i64, bool)| !list && seconds(*one) > seconds(*left) && *one <= came;
        is_list && *left < came && *said >= came && !comings.iter().any(added)
    };
    let ends = |going: &&(i64, i64), came: i64, is_list: bool| {
        let (said, left) = **going;
        seconds(left) >= seconds(came) && seconds(said) >= seconds(came)
            || is_before(going, came, is_list)
    };
    let first = comings.iter().map(|(came, _)| *came).min();
    comings.iter().any(|(came, is_list)| {
        let mut ending = goings.iter().filter(|going| ends(going, *came, *is_list));
        // Before the first that we know of them counts as then.
        (*came <= at || Some(*came) == first) && !ending.any(|(_, left)| *left <= at)
    })
}

fn members(world: &World, device: usize, group: &str) -> Vec<usize> {
    let (_, _, members) = face(world, device, group).unwrap();
    let number = |who: &String| NAMES.iter().position(|name| id(name) == *who).unwrap();
    members.iter().map(number).collect()
}

#[test]
fn grp_010_013_040_048_del_060_all_members_agree_after_a_storm() {
    // Others with SEEDS=1700-1799.
    let other = std::env::var("SEEDS").ok();
    let other = other.as_deref().map(|range| {
        let (first, last) = range.split_once('-').unwrap();
        first.parse().unwrap()..=last.parse().unwrap()
    });
    let seeds: Vec<u64> = match other {
        Some(range) => range.collect(),
        None => (0..SEEDS)
            .chain(FOUND)
            .chain(AND_BACK..AND_BACK + 30)
            .collect(),
    };
    std::thread::scope(|scope| {
        for first in 0..6 {
            let mine = seeds.iter().skip(first).step_by(6);
            scope.spawn(move || {
                for seed in mine {
                    let ended = std::panic::catch_unwind(|| storm(*seed));
                    assert!(ended.is_ok(), "seed {seed}");
                }
            });
        }
    });
}

fn storm(seed: u64) {
    let mut random = StdRng::seed_from_u64(seed);
    let mut world = World::with_relays(2);
    // The last one is a second device of Anna, where nobody presses anything.
    let devices: Vec<usize> = NAMES
        .iter()
        .chain([&"anna"])
        .map(|n| world.device(n))
        .collect();
    world.wait(5_000);
    for device in &devices {
        world.knows(*device, "dora", Some(Role::Phantom));
        world.give(
            *device,
            learned(&[old("kai", &["kai", "anna", "ben", "carl", "dora"])]),
        );
    }
    world.settle();
    for device in &devices {
        world.changes(*device);
    }
    let mut said = Vec::new();
    // When each text was written.
    let mut written: BTreeMap<String, i64> = BTreeMap::new();
    let (mut groups, mut sent): (Vec<String>, Vec<Sent>) = (Vec::new(), Vec::new());
    // Who was once told to go, or went: for them a message may be missing.
    let mut went: BTreeSet<(String, usize)> = BTreeSet::new();
    let mut over: BTreeSet<String> = BTreeSet::new();
    let mut claims: Vec<Claim> = Vec::new();
    // Where somebody who was admin may have taken the group from the admin of now: if all their
    // devices heard that before the hand-over, nobody can give it back (../../README.md).
    let mut lost: BTreeSet<String> = BTreeSet::new();
    // Who left with today's app. A hand-over to them by who did not hear it is signed, and
    // their leaving is not: that is a limit (../../README.md).
    let mut unsigned: BTreeSet<(String, String)> = BTreeSet::new();
    // What a relay took from somebody who left a moment later.
    let mut early: Vec<String> = Vec::new();
    // What they wrote after it, and when they had left.
    let mut late: BTreeMap<String, u64> = BTreeMap::new();
    let mut admins = Admins::default();
    for n in 0..70 {
        note_admins(&mut world, &devices, &groups, &mut admins);
        let who = random.gen_range(0..4);
        let device = devices[who];
        let here: Vec<String> = groups
            .iter()
            .filter(|g| world.chat(device, g).is_some())
            .cloned()
            .collect();
        let group = here.choose(&mut random).cloned();
        let other = NAMES.choose(&mut random).unwrap();
        let is_admin = group.as_ref().is_some_and(|g| {
            face(&world, device, g).is_some_and(|(_, admin, _)| admin == NAMES.map(id)[who])
        });
        let is_back = seed >= AND_BACK && random.gen_bool(0.1);
        if let Some(group) = group.as_ref().filter(|_| is_admin && is_back) {
            let mut all = members(&world, device, group);
            all.retain(|one| *one != who);
            all.shuffle(&mut random);
            if let [heir, leaver, ..] = all[..] {
                went.extend([who, heir, leaver].map(|one| (group.clone(), one)));
                for relay in &mut world.relays {
                    relay.announces_nothing = true;
                }
                let (group, member) = (group.clone(), id(NAMES[heir]));
                let chat = group.clone();
                world.command(devices[leaver], Command::LeaveGroup { group: chat });
                let members = vec![member.clone()];
                let (one, two, three) = (group.clone(), group.clone(), group.clone());
                let commands = [
                    Command::RemoveMember {
                        group: one,
                        member: member.clone(),
                    },
                    Command::AddMembers {
                        group: two,
                        members,
                    },
                    Command::MakeAdmin {
                        group: three,
                        member,
                    },
                    Command::LeaveGroup { group },
                ];
                let count = random.gen_range(2..=commands.len());
                for command in commands.into_iter().take(count) {
                    world.wait(random.gen_range(1_000..3_000));
                    world.command(device, command);
                }
                world.wait(1_500);
                for relay in 0..2 {
                    world.relays[relay].announces_nothing = false;
                    world.relays[relay].events.shuffle(&mut random);
                    world.replay(relay);
                }
                world.wait(5_000);
                continue;
            }
        }
        match (random.gen_range(0..27), group) {
            (0, _) if groups.len() < 4 => {
                let others = NAMES.iter().filter(|name| **name != NAMES[who]);
                let some = random.gen_range(1..4);
                let members = others.take(some).map(|name| id(name)).collect();
                let name = format!("name {n}");
                world.command(device, Command::NewGroup { name, members });
            }
            (1 | 2, Some(group)) if is_admin => {
                world.command(
                    device,
                    Command::Rename {
                        chat: group,
                        name: format!("name {n}"),
                    },
                );
            }
            (3..=5, Some(chat)) => {
                let text = format!("text {n}");
                let members = members(&world, device, &chat);
                let command = Command::Send {
                    chat: chat.clone(),
                    text: text.clone(),
                    reply_to: None,
                };
                world.command(device, command);
                sent.push(Sent {
                    text,
                    group: chat,
                    by: who,
                    members,
                });
            }
            (6 | 7, Some(group)) if is_admin => {
                let members = vec![id(other)];
                world.command(device, Command::AddMembers { group, members });
            }
            (8, Some(group)) if is_admin && *other != NAMES[who] => {
                let number = NAMES.iter().position(|name| name == other).unwrap();
                went.insert((group.clone(), number));
                world.command(
                    device,
                    Command::RemoveMember {
                        group,
                        member: id(other),
                    },
                );
            }
            (9, Some(group)) if is_admin && !unsigned.contains(&(group.clone(), id(other))) => {
                world.command(
                    device,
                    Command::MakeAdmin {
                        group,
                        member: id(other),
                    },
                );
            }
            (10, Some(group)) if !is_admin => {
                went.insert((group.clone(), who));
                let (_, admin, all) = face(&world, device, &group).unwrap();
                let facts = facts(&mut world, device, &group);
                // Not if the admin has added them since: then what the other one says is from before that.
                let came = last_came(&facts, &id(NAMES[who]));
                let gave = facts.iter().rfind(|fact| fact["adminPubkey"] == *admin);
                let gave = gave.filter(|fact| {
                    let is_later = fact["at"].as_i64() >= Some(came);
                    if n % 4 == 1 && !is_later {
                        println!("seed {seed}, not asked: {} leaves unheard", NAMES[who]);
                    }
                    is_later
                });
                let gave = gave.map(|fact| fact["by"].as_str().unwrap().to_owned());
                let gave = gave.filter(|gave| all.contains(gave) && *gave != id(NAMES[who]));
                // Somebody whom that device of theirs does not know: the admin of now, if who was
                // it before can tell them, or another one.
                let other = all
                    .iter()
                    .find(|one| **one != admin && **one != id(NAMES[who]));
                let unknown = match n % 4 {
                    1 => gave.map(|_| admin.clone()),
                    3 => other.cloned(),
                    _ => None,
                };
                let away = world.relays.iter().any(|relay| relay.away);
                let Some(unknown) = unknown.filter(|_| !away) else {
                    world.command(device, Command::LeaveGroup { group });
                    continue;
                };
                // It leaves between two texts from the other.
                for relay in &mut world.relays {
                    relay.announces_nothing = true;
                }
                let mut left = 0;
                for part in ["early", "late"] {
                    left = world.now();
                    world.wait(1_500);
                    if world.chat(device, &group).is_none() {
                        break;
                    }
                    let text = format!("{part} {n}");
                    let members = members(&world, device, &group);
                    let (chat, reply_to) = (group.clone(), None);
                    let words = text.clone();
                    let command = Command::Send {
                        chat,
                        text,
                        reply_to,
                    };
                    world.command(device, command);
                    world.wait(1_500);
                    let taken = "SELECT 1 FROM message WHERE text = ?1 AND state > 0";
                    let went_out = !world.sql(device, taken, &[&words]).is_empty();
                    let (group, by) = (group.clone(), who);
                    let text = words;
                    let sent_one = Sent {
                        text,
                        group,
                        by,
                        members,
                    };
                    if went_out && part == "early" {
                        early.push(sent_one.text.clone());
                    } else if part == "late" {
                        late.insert(sent_one.text.clone(), left);
                    }
                    sent.push(sent_one);
                }
                let told: Vec<String> = all.into_iter().filter(|who| *who != unknown).collect();
                let mut tags = vec![vec!["control", "true"], vec!["group", &group]];
                tags.push(vec!["named", "all"]);
                tags.extend(told.iter().map(|who| vec!["p", &**who]));
                let tags: Vec<&[&str]> = tags.iter().map(|tag| &**tag).collect();
                let leave = json!({"type": "group_leave", "groupId": group}).to_string();
                for to in NAMES.iter().filter(|name| told.contains(&id(name))) {
                    world.deliver(by_hand(NAMES[who], to, &leave, &tags, left));
                }
                for relay in 0..2 {
                    world.relays[relay].announces_nothing = false;
                    world.relays[relay].events.shuffle(&mut random);
                    world.replay(relay);
                }
                // Who was admin before has to hear it before they leave too (../../README.md).
                world.wait(5_000);
            }
            (11, Some(group)) if is_admin && random.gen_bool(0.3) => {
                over.insert(group.clone());
                world.command(device, Command::DeleteGroup { group });
            }
            (12, _) => {
                let relay = random.gen_range(0..2);
                match world.relays[relay].away {
                    true => world.relay_comes_back(relay),
                    false => world.relay_goes_away(relay),
                }
            }
            (13, _) => world.replay(random.gen_range(0..2)),
            (14, _) => {
                // What the store had not done is lost, and the person sees that.
                let device = *devices.choose(&mut random).unwrap();
                while world.is_storing(device) {
                    world.step();
                }
                world.restart(device);
            }
            (16 | 17, Some(group)) if is_admin && who != 3 => {
                let (action, target) = match random.gen_range(0..3) {
                    0 => ("rename", ""),
                    1 => ("add_member", "dora"),
                    _ => ("remove_member", "dora"),
                };
                if action == "remove_member" {
                    went.insert((group.clone(), 3));
                }
                let request = json!({"type": "phantomchat-group-request", "t": "request",
                    "requestId": n.to_string(), "groupId": group, "action": action,
                    "target": target, "name": format!("asked {n}"), "asked": true});
                let tags: [&[&str]; 2] =
                    [&["phantomchat-group-request", "1"], &["control", "true"]];
                let now = world.now();
                world.deliver(by_hand(
                    "dora",
                    NAMES[who],
                    &request.to_string(),
                    &tags,
                    now,
                ));
            }
            (18, _) => {
                let now = world.now();
                said.push(format!("old {n}"));
                for to in NAMES {
                    world.deliver(text("kai", to, OLD, &format!("old {n}"), now));
                    let over = json!({"type": "group_delete"});
                    world.deliver(control("kai", to, OLD, over, now + 1));
                }
            }
            // Removed and added again, while they write. Nobody hears any of it until the
            // end, and then in any order.
            (19 | 20, Some(group)) if is_admin && *other != NAMES[who] => {
                let by = NAMES.iter().position(|name| name == other).unwrap();
                went.insert((group.clone(), by));
                let quiet = random.gen_bool(0.7);
                for relay in &mut world.relays {
                    relay.announces_nothing = quiet;
                }
                let member = id(other);
                let command = Command::RemoveMember {
                    group: group.clone(),
                    member: member.clone(),
                };
                world.command(device, command);
                for part in ["between", "back"] {
                    world.wait(random.gen_range(0..2_000));
                    if world.chat(devices[by], &group).is_some() {
                        let text = format!("{part} {n}");
                        sent.push(Sent {
                            text: text.clone(),
                            group: group.clone(),
                            by,
                            members: members(&world, devices[by], &group),
                        });
                        let chat = group.clone();
                        let reply_to = None;
                        let command = Command::Send {
                            chat,
                            text,
                            reply_to,
                        };
                        world.command(devices[by], command);
                    }
                    let (group, members) = (group.clone(), vec![member.clone()]);
                    world.command(device, Command::AddMembers { group, members });
                }
                world.settle();
                // The admin passes on once more how they came before that, and how they went.
                let facts = facts(&mut world, device, &group);
                let is_out = |fact: &&Value| {
                    fact["type"] == "group_remove_member" && fact["targetPubkey"] == *member
                };
                let out = facts
                    .iter()
                    .rfind(is_out)
                    .map_or(0, |fact| fact["at"].as_i64().unwrap());
                let came = facts.iter().rfind(|fact| {
                    let listed = fact["memberPubkeys"].as_array();
                    fact["at"].as_i64().unwrap() < out
                        && (fact["type"] == "group_add_member" && fact["targetPubkey"] == *member
                            || listed.is_some_and(|all| all.contains(&json!(member))))
                });
                if let Some(came) = came.filter(|_| n % 2 == 0) {
                    let parts = [
                        ("group_add_member", &came["at"]),
                        ("group_remove_member", &json!(out)),
                    ];
                    for (kind, as_of) in parts {
                        world.wait(1_000);
                        let what = json!({"type": kind, "targetPubkey": member, "asOf": as_of});
                        // The app never tells it to the one it is about, or to who is not in it.
                        let to = members(&world, device, &group);
                        for to in to.into_iter().filter(|number| *number != by) {
                            let now = world.now();
                            let what = what.clone();
                            world.deliver(control(NAMES[who], NAMES[to], &group, what, now));
                        }
                    }
                }
                for relay in 0..2 {
                    world.relays[relay].announces_nothing = false;
                    world.relays[relay].events.shuffle(&mut random);
                    world.replay(relay);
                }
            }
            // The admin hands over. Both of them send on an older message and delete a text
            // of the other, a second before and a second after it. Everybody may hear of
            // the hand-over later than of these.
            (21 | 22, Some(group))
                if is_admin
                    && *other != NAMES[who]
                    && !unsigned.contains(&(group.clone(), id(other))) =>
            {
                let heir = NAMES.iter().position(|name| name == other).unwrap();
                let quiet = random.gen_bool(0.7);
                for relay in &mut world.relays {
                    relay.announces_nothing = quiet;
                }
                world.wait(3_000);
                let to = members(&world, device, &group);
                let chat = group.clone();
                let member = id(other);
                world.command(
                    device,
                    Command::MakeAdmin {
                        group: chat,
                        member,
                    },
                );
                world.settle();
                let last = facts(&mut world, device, &group).pop().unwrap();
                let at = last["at"].as_u64().unwrap();
                let is_done = last["adminPubkey"] == id(other) && at + 3_000 > world.now();
                let both = [(who, heir), (heir, who)];
                for (by, writer) in both.into_iter().filter(|_| is_done) {
                    for (at, deletes) in [-1, 1].into_iter().flat_map(|side| {
                        let at = at.saturating_add_signed(side * 1_000);
                        [(at, false), (at, true)]
                    }) {
                        let words = format!("claim {n} {by} {at} {deletes}");
                        let chat = vec!["group".to_owned(), group.clone()];
                        let content = json!({"type": "text", "content": words}).to_string();
                        let writes = keys(NAMES[writer]);
                        let message =
                            create_rumor(&writes, &content, vec![chat], at - 500).unwrap();
                        for to in to.iter().map(|to| NAMES[*to]) {
                            let content = if deletes {
                                let to = keys(to).public_key();
                                let own = envelope(&mut random, &message, &writes, &to, at);
                                world.deliver(own.unwrap());
                                json!({"type": "group_delete_message", "eventIds": [message.id]})
                            } else {
                                history(to, &[(&message.id, NAMES[writer], at - 500, &words)])
                            };
                            world.deliver(control(NAMES[by], to, &group, content, at));
                        }
                        claims.push(Claim {
                            text: words,
                            writer,
                            group: group.clone(),
                            by,
                            at: at as i64,
                            to: to.clone(),
                            deletes,
                            is_after: at > last["at"].as_u64().unwrap(),
                        });
                    }
                }
                for relay in 0..2 {
                    world.relays[relay].announces_nothing = false;
                    world.relays[relay].events.shuffle(&mut random);
                    world.replay(relay);
                }
            }
            // The admin leaves with today's app, which tells each reader by itself and signs
            // nothing. Nobody hands over: the others choose, and whoever they choose goes on.
            // Their own devices hear it before they do anything else (../../README.md).
            (23, Some(group)) if is_admin && !is_quiet(&world) => {
                let all = members(&world, device, &group);
                if all.len() > 1 {
                    went.insert((group.clone(), who));
                    unsigned.insert((group.clone(), id(NAMES[who])));
                    // No app dates two changes alike.
                    let now = world.now() + 1_000;
                    for to in all {
                        let leaves = json!({"type": "group_leave"});
                        world.deliver(control(NAMES[who], NAMES[to], &group, leaves, now));
                    }
                    let own = |n: &usize| NAMES[n % 4] == NAMES[who];
                    let own: Vec<usize> = (0..devices.len()).filter(own).collect();
                    let knows =
                        |world: &World, n: &usize| world.chat(devices[*n], &group).is_none();
                    while !own.iter().all(|n| knows(&world, n)) && world.step() {}
                }
            }
            // Somebody who was admin and handed over sends something from that time, or what
            // looks like it. It counts for all or for nobody.
            (24 | 25, Some(group)) if !is_admin => {
                let facts = facts(&mut world, device, &group);
                let me = id(NAMES[who]);
                let gave = facts
                    .iter()
                    .rposition(|fact| fact["by"] == *me && fact["adminPubkey"].is_string());
                let Some(gave) = gave else { continue };
                let until = facts[gave]["at"].as_u64().unwrap();
                let since = facts[..gave]
                    .iter()
                    .rfind(|fact| fact["adminPubkey"] == *me);
                let since = since.or(facts.first()).unwrap()["at"].as_u64().unwrap();
                let at = random.gen_range(since..=until);
                let target = NAMES.iter().position(|name| name == other).unwrap();
                let was_there = was_in(&facts, &id(other), at as i64);
                let what = match random.gen_range(0..4) {
                    0 => json!({"type": "group_info_update", "groupName": format!("late {n}")}),
                    // No app adds who is there.
                    1 if was_there => continue,
                    1 => json!({"type": "group_add_member", "targetPubkey": id(other)}),
                    2 if target != who => {
                        went.insert((group.clone(), target));
                        lost.insert(group.clone());
                        json!({"type": "group_remove_member", "targetPubkey": id(other)})
                    }
                    _ => {
                        lost.insert(group.clone());
                        json!({"type": "group_delete"})
                    }
                };
                let all = ["anna", "ben", "carl", "dora"];
                for to in all {
                    world.deliver(names(NAMES[who], to, &group, what.clone(), &all, at));
                }
                if what["type"] == "group_add_member" {
                    // Who adds somebody invites them too.
                    let invites = whole(&facts, at, &id(other));
                    world.deliver(names(NAMES[who], other, &group, invites, &[other], at));
                }
            }
            // For a while nobody hears anything new.
            (26, _) => {
                let quiet = !world.relays[0].announces_nothing;
                for relay in 0..2 {
                    world.relays[relay].announces_nothing = quiet;
                    if !quiet {
                        world.relays[relay].events.shuffle(&mut random);
                        world.replay(relay);
                    }
                }
            }
            (15, _) => world.relays[random.gen_range(0..2)].doubles ^= true,
            _ => {}
        }
        for _ in 0..random.gen_range(0..40) {
            world.step();
        }
        world.wait(random.gen_range(0..4) * random.gen_range(0..2_000));
        for device in &devices[..4] {
            for change in world.changes(*device) {
                match change {
                    Change::Added { chat } => groups.push(chat),
                    Change::Message(message) => {
                        written.insert(message.text, message.written_at);
                    }
                    _ => {}
                }
            }
        }
    }
    for relay in 0..2 {
        if world.relays[relay].away {
            world.relay_comes_back(relay);
        }
    }
    for relay in 0..2 {
        world.relays[relay].announces_nothing = false;
        world.replay(relay);
    }
    world.wait(1_800_000);
    note_admins(&mut world, &devices, &groups, &mut admins);
    for round in 0..2 {
        for group in &groups {
            let admin = |device| face(&world, device, group).map(|(_, admin, _)| admin);
            let admin = devices.iter().find_map(|device| admin(*device));
            let has = |number: usize| world.chat(devices[number], group).is_some();
            let of_admin = |number: &usize| Some(id(NAMES[number % 4])) == admin;
            if lost.contains(group) && !(0..devices.len()).filter(of_admin).any(has) {
                continue;
            }
            agree(
                &mut world,
                &devices,
                group,
                &format!("seed {seed}, round {round}"),
            );
            let is_there = |device| world.chat(device, group).is_some();
            let back = over.contains(group) && devices.iter().copied().any(is_there);
            assert!(!back, "seed {seed}: a deleted group is there");
        }
        // What each device knows of each group that it has.
        let mut known: BTreeMap<&String, Vec<Vec<Value>>> = BTreeMap::new();
        for group in &groups {
            for device in &devices {
                if world.chat(*device, group).is_some() {
                    let facts = facts(&mut world, *device, group);
                    known.entry(group).or_default().push(facts);
                }
            }
        }
        for (device, number) in devices.iter().zip([0, 1, 2, 3, 0]) {
            let mut old = world.stored(*device, OLD);
            old.sort();
            said.sort();
            assert_eq!(old, said, "seed {seed}");
            let name = face(&world, *device, OLD).unwrap().0;
            assert_eq!(name, "Old friends", "seed {seed}");
            for group in &groups {
                let mut stored = world.stored(*device, group);
                stored.sort();
                let count = stored.len();
                stored.dedup();
                assert_eq!(stored.len(), count, "seed {seed}: twice");
                if world.chat(*device, group).is_none() {
                    continue;
                }
                let facts = facts(&mut world, *device, group);
                let went = |who| went.contains(&(group.clone(), who));
                // What is from before their invitation counts only from who was admin (GRP-044). So
                // who is admin now has it from an earlier one, if it reached one of those, or from
                // their own other device, if that still has it.
                let is_admin = face(&world, *device, group).unwrap().1 == id(NAMES[number]);
                let own = |other: usize| NAMES[other % 4] == NAMES[number];
                let others = (0..devices.len()).filter(|n| own(*n) && devices[*n] != *device);
                let others = others.flat_map(|n| world.stored(devices[n], group));
                let others: Vec<String> = others.collect();
                let came = last_came(&facts, &id(NAMES[number]));
                let (_, _, here) = face(&world, *device, group).unwrap();
                let invited_by = admin_then(&facts, came);
                let has_giver = |text: &String, at: i64| {
                    let who = |device: &usize| {
                        let number = devices.iter().position(|d| d == device).unwrap() % 4;
                        id(NAMES[number])
                    };
                    let mut had = admins.1.iter().filter(|(_, one)| one == text);
                    let gave = had
                        .clone()
                        .any(|(other, _)| who(other) != id(NAMES[number]));
                    // Who invited them has left and never had it. If nobody who was admin when it was
                    // written is there with it either, they may miss it (../../README.md).
                    let wrote_then = admin_then(&facts, at);
                    let is_lost = !here.contains(&invited_by)
                        && !had.any(|(other, _)| {
                            let other = who(other);
                            other == invited_by || other == wrote_then && here.contains(&other)
                        });
                    if is_admin && gave && is_lost && !stored.contains(text) {
                        println!("seed {seed}, let go: {} misses {text}", NAMES[number]);
                    }
                    !is_admin || others.contains(text) || gave && !is_lost
                };
                // Who lost the group and was invited again has what fits in an invitation.
                let start = facts.iter().find(|fact| fact["type"] == "group_create");
                let is_first = start.is_some_and(|start| start["groupNameAt"] == start["at"]);
                let is_new = lost.contains(group) && !is_first;
                for claim in claims.iter().filter(|claim| claim.group == *group) {
                    if !claim.to.contains(&number) || over.contains(group) {
                        continue;
                    }
                    let (by, writer) = (id(NAMES[claim.by]), id(NAMES[claim.writer]));
                    if (is_new || went(number)) && claim.at - 500 < came {
                        // From before their last invitation: what that has to give.
                        let gives = |facts: &Vec<Value>| {
                            admin_then(facts, claim.at) == by
                                && has_stayed(facts, &writer, claim.at - 500)
                        };
                        let gives = !claim.deletes && known[group].iter().all(gives);
                        let gives = gives && has_giver(&claim.text, claim.at - 500);
                        // It was sent on while a relay was away. If each of them had left by then, nobody
                        // can give it.
                        let gives = gives && {
                            let had = admins.1.iter().any(|(_, text)| *text == claim.text);
                            if !had && !stored.contains(&claim.text) {
                                let (name, text) = (NAMES[number], &claim.text);
                                println!("seed {seed}, no admin had: {name} misses {text}");
                            }
                            had
                        };
                        assert!(
                            !gives || stored.contains(&claim.text),
                            "seed {seed}: {} misses {}",
                            NAMES[number],
                            claim.text
                        );
                        continue;
                    }
                    // Who was invited anew after the writer went does not know them.
                    if !facts
                        .iter()
                        .any(|fact| is_about(fact, &id(NAMES[claim.writer])))
                    {
                        continue;
                    }
                    let counts = admin_then(&facts, claim.at) == id(NAMES[claim.by]);
                    let written = was_in(&facts, &id(NAMES[claim.writer]), claim.at - 500);
                    let has = stored.contains(&claim.text);
                    // What somebody deletes who seems to be admin, and turns out not to have
                    // been, is gone for who heard of the delete first.
                    if counts || !(claim.deletes && claim.is_after) {
                        let (name, words) = (NAMES[number], &claim.text);
                        let expected = written && counts != claim.deletes;
                        assert_eq!(has, expected, "seed {seed}: {name}, {words}");
                    }
                }
                for sent in sent.iter().filter(|sent| sent.group == *group) {
                    let Some(at) = written.get(&sent.text) else {
                        continue;
                    };
                    if !facts.iter().any(|fact| is_about(fact, &id(NAMES[sent.by]))) {
                        continue;
                    }
                    let (has, name) = (stored.contains(&sent.text), NAMES[number]);
                    let counts = was_in(&facts, &id(NAMES[sent.by]), *at);
                    assert!(counts || !has, "seed {seed}: {name} has {}", sent.text);
                    if let Some(left) = late.get(&sent.text) {
                        let who = id(NAMES[sent.by]);
                        let tells = |fact: &Value| {
                            fact["by"] == *who && fact["at"] == *left
                                || fact["targetPubkey"] == *who && fact["asOf"] == *left
                        };
                        let knows = facts.iter().any(tells);
                        assert!(!knows || !has, "seed {seed}: {name} has {}", sent.text);
                    }
                    // Who hears that they were removed loses what no relay has yet.
                    let went_out = !went(sent.by)
                        || early.contains(&sent.text)
                        || world.stored(devices[sent.by], group).contains(&sent.text);
                    // An invitation has what is from who is still there. Who came back does
                    // not know that somebody was out before that, but others do.
                    let by = id(NAMES[sent.by]);
                    let stayed = |facts: &Vec<Value>| has_stayed(facts, &by, *at);
                    let nobody_has = !devices
                        .iter()
                        .any(|device| world.stored(*device, group).contains(&sent.text));
                    let left = known[group].iter().any(|facts| had_left(facts, &by, *at));
                    let fits = || {
                        let is_left = left && nobody_has;
                        if is_left && known[group].iter().all(stayed) {
                            println!("seed {seed}, had left: {name} misses {}", sent.text);
                        }
                        known[group].iter().all(stayed) && !is_left && has_giver(&sent.text, *at)
                    };
                    let gets = went_out && sent.members.contains(&number) && counts;
                    let gets = gets && !has && !over.contains(group);
                    let is_missed = gets && (!went(number) || *at >= came || fits());
                    assert!(!is_missed, "seed {seed}: {name} misses {}", sent.text);
                }
            }
        }
        for device in &devices {
            world.sql(*device, "DELETE FROM handled", &[]);
            world.restart(*device);
        }
        world.replay(0);
        world.replay(1);
        world.wait(600_000);
    }
    // No two devices go on answering each other.
    let sent = |world: &World| {
        world
            .relays
            .iter()
            .map(|relay| relay.events.len())
            .sum::<usize>()
    };
    let before = sent(&world);
    world.wait(600_000);
    assert_eq!(sent(&world), before, "seed {seed}: it does not end");
}

fn agree(world: &mut World, devices: &[usize], group: &str, when: &str) {
    let faces: Vec<_> = devices
        .iter()
        .map(|device| face(world, *device, group))
        .collect();
    let Some((name, admin, members)) = faces.iter().flatten().next().cloned() else {
        return;
    };
    assert!(members.contains(&admin), "{when}");
    for (number, face) in faces.iter().enumerate() {
        let is_member = members.contains(&id(NAMES[number % 4]));
        let expected = (name.clone(), admin.clone(), members.clone());
        assert_eq!(
            *face,
            is_member.then_some(expected),
            "{when}: {}",
            NAMES[number % 4]
        );
        if !is_member {
            assert!(world.stored(devices[number], group).is_empty(), "{when}");
        }
    }
}
