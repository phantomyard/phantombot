//! Dora is a phantom, and everyone has an old-style group in which Kai writes.
//! Four accounts make, rename, fill, leave and delete groups in a random order, while
//! relays come and go and send old events again. Afterwards they agree.
use std::collections::BTreeSet;

use nostr::secp256k1::rand::{rngs::StdRng, seq::SliceRandom, Rng, SeedableRng};
use phantomyard_chat_core::{Change, Command, Role};
use serde_json::json;

use crate::groups::{control, face, text};
use crate::old_groups::{learned, old, OLD};
use crate::ticks::by_hand;
use crate::world::{id, World};

const NAMES: [&str; 4] = ["anna", "ben", "carl", "dora"];
const SEEDS: u64 = 120;

struct Sent {
    text: String,
    group: String,
    /// Who wrote it and who was to get it, as numbers in `NAMES`.
    members: Vec<usize>,
}

fn members(world: &World, device: usize, group: &str) -> Vec<usize> {
    let (_, _, members) = face(world, device, group).unwrap();
    let number = |who: &String| NAMES.iter().position(|name| id(name) == *who).unwrap();
    members.iter().map(number).collect()
}

#[test]
fn grp_010_013_040_048_del_060_all_members_agree_after_a_storm() {
    std::thread::scope(|scope| {
        for first in 0..6 {
            scope.spawn(move || (first..SEEDS).step_by(6).for_each(storm));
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
    let (mut groups, mut sent): (Vec<String>, Vec<Sent>) = (Vec::new(), Vec::new());
    // Who was once told to go, or went: for them a message may be missing.
    let mut went: BTreeSet<(String, usize)> = BTreeSet::new();
    let mut over: BTreeSet<String> = BTreeSet::new();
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
        match (random.gen_range(0..19), group) {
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
                world.command(device, Command::LeaveGroup { group });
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
            (15, _) => world.relays[random.gen_range(0..2)].doubles ^= true,
            _ => {}
        }
        for _ in 0..random.gen_range(0..40) {
            world.step();
        }
        world.wait(random.gen_range(0..4) * random.gen_range(0..2_000));
        for device in &devices[..4] {
            for change in world.changes(*device) {
                if let Change::Added { chat } = change {
                    groups.push(chat);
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
                for sent in sent.iter().filter(|sent| sent.group == *group) {
                    let stayed = sent
                        .members
                        .iter()
                        .all(|m| !went.contains(&(group.clone(), *m)));
                    let has = stored.contains(&sent.text);
                    if stayed && sent.members.contains(&number) && !over.contains(group) {
                        assert!(has, "seed {seed}: {} misses {}", NAMES[number], sent.text);
                    }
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
