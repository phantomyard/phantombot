//! Dora is a phantom, and everyone has an old-style group in which Kai writes.
//! Four accounts make, rename, fill, leave and delete groups in a random order, while
//! relays come and go and send old events again. Afterwards they agree.
use std::collections::{BTreeMap, BTreeSet};

use nostr::secp256k1::rand::{rngs::StdRng, seq::SliceRandom, Rng, SeedableRng};
use phantomyard_chat_core::{Change, Command, Role};
use phantomyard_chat_protocol::crypto::{create_rumor, envelope};
use serde_json::{json, Value};

use crate::groups::{control, face, text};
use crate::members::history;
use crate::old_groups::{learned, old, OLD};
use crate::ticks::by_hand;
use crate::world::{id, keys, World};

const NAMES: [&str; 4] = ["anna", "ben", "carl", "dora"];
const SEEDS: u64 = 120;
/// They found a fault once.
const FOUND: [u64; 2] = [1243, 1420];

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
    for fact in facts {
        let time = fact["at"].as_i64().unwrap();
        let real = fact["asOf"].as_i64().unwrap_or(time);
        let named = fact["targetPubkey"] == *who;
        match fact["type"].as_str().unwrap() {
            "group_leave" if fact["by"] == *who => goings.push((time, time)),
            "group_remove_member" if named => {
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
        None => (0..SEEDS).chain(FOUND).collect(),
    };
    std::thread::scope(|scope| {
        for first in 0..6 {
            let mine = seeds.iter().skip(first).step_by(6);
            scope.spawn(move || mine.copied().for_each(storm));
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
    // What a relay took from somebody who left a moment later.
    let mut early: Vec<String> = Vec::new();
    // What they wrote after it, and when they had left.
    let mut late: BTreeMap<String, u64> = BTreeMap::new();
    for n in 0..70 {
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
        match (random.gen_range(0..23), group) {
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
            (9, Some(group)) if is_admin => {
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
                let gave = facts.iter().rfind(|fact| fact["adminPubkey"] == *admin);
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
                        // The app never tells it to the one it is about.
                        for to in NAMES.iter().filter(|name| *name != other) {
                            let now = world.now();
                            world.deliver(control(NAMES[who], to, &group, what.clone(), now));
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
            (21 | 22, Some(group)) if is_admin && *other != NAMES[who] => {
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
    world.wait(1_800_000);
    for round in 0..2 {
        for group in &groups {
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
                for claim in claims.iter().filter(|claim| claim.group == *group) {
                    if went(number) || !claim.to.contains(&number) || over.contains(group) {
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
                    let gets = went_out && sent.members.contains(&number) && !went(number);
                    assert!(
                        has || !counts || !gets || over.contains(group),
                        "seed {seed}: {name} misses {}",
                        sent.text
                    );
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
