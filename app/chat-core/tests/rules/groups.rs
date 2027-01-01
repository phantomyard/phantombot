//! `groups.md`, GRP-001 to GRP-019 and what members write to each other.
use nostr::Event;
use phantomyard_chat_core::{Change, Command, State};
use serde_json::{json, Value};

use crate::ticks::{by_hand, naming_nobody};
use crate::world::{id, World};

/// What a member sees of a group: its name, its admin and who is in it.
pub fn face(world: &World, device: usize, group: &str) -> Option<(String, String, Vec<String>)> {
    let info = world.chat(device, group)?.group.clone()?;
    let name = info.name.unwrap_or_default();
    Some((name, info.admin, info.members))
}

pub fn ids(names: &[&str]) -> Vec<String> {
    let mut ids: Vec<String> = names.iter().map(|name| id(name)).collect();
    ids.sort();
    ids
}

pub fn faced(name: &str, admin: &str, members: &[&str]) -> Option<(String, String, Vec<String>)> {
    Some((name.into(), id(admin), ids(members)))
}

/// A message about a group, as today's app writes it: one for each reader, which names only
/// them.
pub fn control(from: &str, to: &str, group: &str, mut content: Value, at: u64) -> Event {
    content["groupId"] = group.into();
    let tags: [&[&str]; 2] = [&["control", "true"], &["group", group]];
    by_hand(from, to, &content.to_string(), &tags, at)
}

/// A text in a group, as any app can write it. It does not say who gets it.
pub fn text(from: &str, to: &str, group: &str, text: &str, at: u64) -> Event {
    let content = json!({"type": "text", "content": text, "id": at.to_string()});
    naming_nobody(from, to, &content.to_string(), &[&["group", group]], at)
}

pub fn create(name: &str, members: &[&str]) -> Value {
    json!({"type": "group_create", "groupName": name, "memberPubkeys": ids(members)})
}

/// The texts on screen after someone goes to the chat.
pub fn on_screen(world: &mut World, device: usize, group: &str) -> Vec<String> {
    world.command(device, Command::Open { chat: group.into() });
    world.settle();
    let changes = world.changes(device);
    let history = changes.iter().rev().find_map(|change| match change {
        Change::History { chat, messages, .. } if chat == group => Some(messages),
        _ => None,
    });
    let texts = history.unwrap().iter().map(|m| m.text.clone()).collect();
    world.command(device, Command::Leave);
    texts
}

pub fn members(world: &mut World) -> [usize; 3] {
    ["anna", "ben", "carl"].map(|name| world.device(name))
}

#[test]
fn grp_001_018_a_new_group_is_there_at_once_for_everyone() {
    let mut world = World::new();
    let all = members(&mut world);
    let laptop = world.device("ben");
    world.settle();
    let group = world.group(all[0], "  Harbour \n tour ", &["ben", "carl"]);
    for _ in 0..2 {
        for device in [all[0], all[1], all[2], laptop] {
            let expected = faced("Harbour tour", "anna", &["anna", "ben", "carl"]);
            assert_eq!(face(&world, device, &group), expected);
            let row = world.chat(device, &group).unwrap();
            assert!(row.last.is_none() && row.unread == 0);
            assert_eq!(world.list(device)[0], group);
        }
        for device in [all[0], all[1], all[2], laptop] {
            world.restart(device);
        }
        world.settle();
    }
    for (n, device) in all.into_iter().enumerate() {
        world.write(device, &group, &format!("from {n}"));
        world.settle();
    }
    for device in [all[0], all[1], all[2], laptop] {
        assert_eq!(world.stored(device, &group), ["from 0", "from 1", "from 2"]);
    }
}

#[test]
fn grp_001_a_second_press_makes_no_second_group() {
    let mut world = World::new();
    let [anna, ben, _] = members(&mut world);
    world.settle();
    world.changes(anna);
    let press = || Command::NewGroup {
        name: "Harbour".into(),
        members: vec![id("ben")],
    };
    world.command(anna, press());
    world.command(anna, press());
    world.settle();
    world.added(anna);
    assert_eq!(world.list(ben).len(), 1);
    // The same later is a second group.
    world.command(anna, press());
    world.settle();
    assert_eq!(world.list(ben).len(), 2);
}

#[test]
fn grp_001_003_a_group_that_cannot_be_made_is_not_there_at_all() {
    let mut world = World::new();
    let [anna, ben, _] = members(&mut world);
    world.settle();
    let group = world.group(anna, "Harbour", &["ben"]);
    world.changes(ben);
    let before = world.tables(anna);
    // 32 bytes that are no point of the curve, and a piece of a key.
    let bad = ["f".repeat(64), id("carl")[..63].to_owned(), String::new()];
    for bad in bad {
        let members = vec![id("carl"), bad];
        let name = "Broken".to_owned();
        let both = members.clone();
        world.command(anna, Command::NewGroup { name, members });
        let group = group.clone();
        world.command(
            anna,
            Command::AddMembers {
                group,
                members: both,
            },
        );
        world.settle();
        assert_eq!(world.failures(anna).len(), 2);
    }
    let empty = [("Empty", vec![]), (" \n", vec![id("ben")])];
    for (name, members) in empty {
        let name = name.into();
        world.command(anna, Command::NewGroup { name, members });
        world.settle();
        assert_eq!(world.failures(anna).len(), 1);
    }
    // Neither when the store fails.
    world.store_fails(anna, 1);
    let members = vec![id("ben")];
    let name = "Broken".to_owned();
    world.command(anna, Command::NewGroup { name, members });
    world.settle();
    assert_eq!(world.failures(anna).len(), 1);
    assert_eq!(world.tables(anna), before);
    assert!(world.changes(ben).is_empty());
}

#[test]
fn grp_004_twenty_groups_of_one_admin_stay_apart() {
    let mut world = World::new();
    let all = members(&mut world);
    world.settle();
    let mut groups = Vec::new();
    for n in 0..20 {
        groups.push(world.group(all[0], &format!("Group {n}"), &["ben", "carl"]));
        assert!(groups[n].len() == 96 && groups[n].starts_with(&id("anna")));
    }
    for (n, group) in groups.iter().enumerate() {
        world.write(all[n % 3], group, &format!("only in {n}"));
        world.settle();
    }
    for device in all {
        assert_eq!(world.list(device).len(), 20);
        for (n, group) in groups.iter().enumerate() {
            let name = face(&world, device, group).unwrap().0;
            assert_eq!(name, format!("Group {n}"));
            assert_eq!(world.stored(device, group), [format!("only in {n}")]);
        }
    }
}

#[test]
fn grp_005_an_empty_chat_has_no_message() {
    let mut world = World::new();
    let [anna, ben, _] = members(&mut world);
    world.settle();
    let group = world.group(anna, "Harbour", &["ben"]);
    for device in [anna, ben] {
        assert!(on_screen(&mut world, device, &group).is_empty());
    }
    world.write(anna, &group, "first");
    world.settle();
    for device in [anna, ben] {
        world.restart(device);
        world.settle();
        let last = world.chat(device, &group).unwrap().last.clone();
        assert_eq!(last.unwrap().text, "first");
        assert_eq!(on_screen(&mut world, device, &group), ["first"]);
    }
}

#[test]
fn grp_010_011_a_message_is_once_on_every_device_with_its_writer() {
    let mut world = World::new();
    let all = members(&mut world);
    let laptop = world.device("anna");
    world.settle();
    let group = world.group(all[0], "Harbour", &["ben", "carl"]);
    world.relays[0].doubles = true;
    for (device, name) in [(all[0], "anna"), (all[1], "ben"), (laptop, "anna")] {
        world.write(device, &group, name);
        world.settle();
    }
    for restarted in [false, true] {
        for device in [all[0], all[1], all[2], laptop] {
            if restarted {
                world.restart(device);
                world.settle();
            }
            let rows = world.sql(
                device,
                "SELECT text, sender, state IS NULL FROM message WHERE chat = ?1
                 ORDER BY written_at",
                &[&group],
            );
            assert_eq!(rows.len(), 3);
            for row in rows {
                let writer = id(row.text(0).unwrap());
                assert_eq!(row.text(1).unwrap(), writer);
                // A state is what makes it an own one.
                let own = all[0] == device || laptop == device;
                let is_own = own && writer == id("anna") || device == all[1] && writer == id("ben");
                assert_eq!(row.integer(2).unwrap() == 0, is_own);
            }
        }
    }
}

/// The store of this device says it: -1 failed to 3 read.
fn state(world: &mut World, device: usize, text: &str) -> i64 {
    let rows = world.sql(device, "SELECT state FROM message WHERE text = ?1", &[text]);
    rows[0].integer(0).unwrap()
}

#[test]
fn grp_009_two_ticks_are_every_member() {
    let mut world = World::with_relays(1);
    let all = members(&mut world);
    world.settle();
    let group = world.group(all[0], "Harbour", &["ben", "carl"]);
    world.store_is_stuck(all[2], true);
    world.write(all[0], &group, "Hello");
    world.settle();
    assert_eq!(state(&mut world, all[0], "Hello"), State::Sent as i64);
    world.restart(all[0]);
    world.settle();
    assert_eq!(state(&mut world, all[0], "Hello"), State::Sent as i64);
    // Somebody new does not count for it.
    world.store_is_stuck(all[2], false);
    world.settle();
    assert_eq!(state(&mut world, all[0], "Hello"), State::Delivered as i64);
    // Reading adds nothing, and tells nobody.
    let sent = world.relays[0].events.len();
    world.command(
        all[1],
        Command::Open {
            chat: group.clone(),
        },
    );
    world.settle();
    assert_eq!(world.relays[0].events.len(), sent);
    for _ in 0..2 {
        assert_eq!(state(&mut world, all[0], "Hello"), State::Delivered as i64);
        world.restart(all[0]);
        world.settle();
    }
}

#[test]
fn grp_009_who_comes_later_or_goes_does_not_count() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    // Nobody is there as Carl or Dora.
    let group = world.group(anna, "Harbour", &["ben", "carl"]);
    world.write(anna, &group, "one");
    world.settle();
    assert_eq!(state(&mut world, anna, "one"), State::Sent as i64);
    let (group_, members) = (group.clone(), vec![id("dora")]);
    world.command(
        anna,
        Command::AddMembers {
            group: group_,
            members,
        },
    );
    world.settle();
    world.write(anna, &group, "two");
    world.settle();
    let remove = |who: &str| Command::RemoveMember {
        group: group.clone(),
        member: id(who),
    };
    world.command(anna, remove("carl"));
    world.settle();
    assert_eq!(state(&mut world, anna, "one"), State::Delivered as i64);
    assert_eq!(state(&mut world, anna, "two"), State::Sent as i64);
    world.wait(24 * 3_600_000);
    // It is not sent again because of it.
    let of = |world: &World| world.relays[0].events.len();
    let sent = of(&world);
    world.wait(24 * 3_600_000);
    assert_eq!(of(&world), sent);
    world.command(anna, remove("dora"));
    world.settle();
    assert_eq!(state(&mut world, anna, "two"), State::Delivered as i64);
    assert_eq!(world.stored(ben, &group), ["one", "two"]);
}

#[test]
fn grp_009_a_tick_of_someone_who_is_no_member_says_nothing() {
    let mut world = World::new();
    let [anna, _] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    let group = world.group(anna, "Harbour", &["ben", "carl"]);
    world.write(anna, &group, "one");
    world.settle();
    let message = world.sql(anna, "SELECT id FROM message", &[])[0]
        .text(0)
        .unwrap()
        .to_owned();
    for (n, who) in ["dora", "kai", "ben"].into_iter().enumerate() {
        let tags: [&[&str]; 2] = [&["e", &message], &["receipt-type", "delivery"]];
        world.deliver(by_hand(who, "anna", "", &tags, world.now() + n as u64));
    }
    world.settle();
    assert_eq!(state(&mut world, anna, "one"), State::Sent as i64);
    let tags: [&[&str]; 2] = [&["e", &message], &["receipt-type", "read"]];
    world.deliver(by_hand("carl", "anna", "", &tags, world.now() + 9));
    world.settle();
    assert_eq!(state(&mut world, anna, "one"), State::Delivered as i64);
}

#[test]
fn grp_011_012_someone_from_a_group_has_a_name_and_is_no_contact() {
    let mut world = World::new();
    let [anna, ben, _] = members(&mut world);
    let kai = world.device_that_knows(crate::world::keys("kai"), &[id("anna")]);
    world.settle();
    world.knows(anna, "kai", None);
    let group = world.group(anna, "Harbour", &["ben", "kai"]);
    world.write(kai, &group, "Hello");
    world.settle();
    for _ in 0..2 {
        let last = world.chat(ben, &group).unwrap().last.clone().unwrap();
        assert_eq!((&*last.sender, &*last.text), (&*id("kai"), "Hello"));
        let people = world.people(ben).to_vec();
        let found: Vec<_> = people
            .iter()
            .filter(|person| person.id == id("kai"))
            .collect();
        assert_eq!(found.len(), 1);
        assert!(
            !found[0].is_contact && found[0].name.starts_with("npub1"),
            "{found:?}"
        );
        assert!(people.iter().all(|person| person.id != group));
        world.restart(ben);
        world.settle();
    }
    world.knows(ben, "kai", None);
    let people = world.people(ben).iter();
    let found: Vec<_> = people.filter(|person| person.id == id("kai")).collect();
    assert!(found.len() == 1 && found[0].is_contact && found[0].name == "kai");
}

#[test]
fn grp_013_what_someone_writes_who_is_not_in_it_is_nowhere() {
    let mut world = World::new();
    let all = members(&mut world);
    let dora = world.device("dora");
    world.settle();
    let group = world.group(all[0], "Harbour", &["ben", "carl"]);
    world.write(all[1], &group, "Hello");
    world.settle();
    let message = world.sql(all[0], "SELECT id FROM message", &[])[0]
        .text(0)
        .unwrap()
        .to_owned();
    let member = id("carl");
    world.command(
        all[0],
        Command::RemoveMember {
            group: group.clone(),
            member,
        },
    );
    world.settle();
    world.wait(1_000);
    let attempts = |world: &World, who: &str, to: &str| {
        let now = world.now();
        let edit = json!({"type": "group_edit_message", "targetEventId": message, "newText": "x"});
        let react = json!({"type": "group_reaction", "targetEventId": message, "emoji": "👍"});
        let delete = json!({"type": "group_delete_message", "eventIds": [message]});
        [
            text(who, to, &group, "from outside", now),
            control(who, to, &group, edit, now),
            control(who, to, &group, react, now),
            control(who, to, &group, delete, now),
        ]
    };
    for who in ["carl", "dora", "kai"] {
        for to in ["anna", "ben"] {
            for event in attempts(&world, who, to) {
                world.deliver(event);
            }
        }
    }
    world.settle();
    for device in [all[0], all[1]] {
        for _ in 0..2 {
            let row = world.chat(device, &group).unwrap();
            let last = row.last.clone().unwrap();
            assert_eq!((&*last.text, last.edited_at), ("Hello", None));
            assert!(last.reactions.is_empty());
            assert_eq!(row.unread, i64::from(device == all[0]));
            assert!(world.sql(device, "SELECT 1 FROM reaction", &[]).is_empty());
            world.restart(device);
            world.settle();
        }
    }
    // And they cannot write with this app either.
    for device in [all[2], dora] {
        world.changes(device);
        world.write(device, &group, "me too");
        world.settle();
        assert_eq!(world.failures(device).len(), 1);
    }
}

#[test]
fn grp_015_everyone_sees_a_reaction_and_it_can_be_taken_back() {
    let mut world = World::new();
    let all = members(&mut world);
    world.settle();
    let group = world.group(all[0], "Harbour", &["ben", "carl"]);
    world.write(all[0], &group, "Hello");
    world.settle();
    let message = world.sql(all[0], "SELECT id FROM message", &[])[0]
        .text(0)
        .unwrap()
        .to_owned();
    let ben = id("ben");
    for on in [true, false] {
        let (id, emoji) = (message.clone(), "👍".to_owned());
        world.command(all[1], Command::React { id, emoji, on });
        world.settle();
        world.replay(0);
        for device in all {
            world.restart(device);
            world.settle();
            let last = world.chat(device, &group).unwrap().last.clone().unwrap();
            assert_eq!(last.reactions.len(), usize::from(on));
            if on {
                assert_eq!(last.reactions[0].sender, ben);
            }
        }
        world.wait(2_000);
    }
}

#[test]
fn grp_017_ten_messages_of_one_second_keep_their_order() {
    let mut world = World::new();
    let all = members(&mut world);
    world.settle();
    let group = world.group(all[0], "Harbour", &["ben", "carl"]);
    let texts: Vec<String> = (0..10).map(|n| format!("text {n}")).collect();
    for text in &texts {
        world.write(all[0], &group, text);
    }
    world.settle();
    for device in all {
        world.restart(device);
        world.settle();
        assert_eq!(on_screen(&mut world, device, &group), texts);
    }
}

/// Also an answer and an edit, as in a direct chat.
#[test]
fn grp_010_an_answer_and_an_edit_work_in_a_group() {
    let mut world = World::new();
    let all = members(&mut world);
    world.settle();
    let group = world.group(all[0], "Harbour", &["ben", "carl"]);
    world.write(all[0], &group, "Hello");
    world.settle();
    let first = world.sql(all[0], "SELECT id FROM message", &[])[0]
        .text(0)
        .unwrap()
        .to_owned();
    let answer = Command::Send {
        chat: group.clone(),
        text: "Hi".into(),
        reply_to: Some(first.clone()),
    };
    world.wait(1_000);
    world.command(all[1], answer);
    world.settle();
    let (id, text) = (first.clone(), "Hello all".to_owned());
    world.command(all[0], Command::Edit { id, text });
    world.settle();
    for device in all {
        world.restart(device);
        world.settle();
        assert_eq!(world.stored(device, &group), ["Hello all", "Hi"]);
        let last = world.chat(device, &group).unwrap().last.clone().unwrap();
        assert_eq!(last.reply_to.as_ref(), Some(&first));
        assert_eq!(last.quote.unwrap().text, "Hello all");
    }
}

#[test]
fn grp_019_what_is_done_offline_reaches_everyone_once() {
    let mut world = World::new();
    let all = members(&mut world);
    let dora = world.device("dora");
    world.settle();
    let group = world.group(all[0], "Harbour", &["ben", "carl"]);
    world.relay_goes_away(0);
    world.write(all[0], &group, "offline");
    world.settle();
    assert_eq!(state(&mut world, all[0], "offline"), State::Sending as i64);
    let (chat, name) = (group.clone(), "Lighthouse".to_owned());
    world.command(all[0], Command::Rename { chat, name });
    let members = vec![id("dora")];
    world.command(
        all[0],
        Command::AddMembers {
            group: group.clone(),
            members,
        },
    );
    world.settle();
    world.restart(all[0]);
    world.wait(300_000);
    world.relay_comes_back(0);
    world.wait(60_000);
    for device in [all[0], all[1], all[2], dora] {
        let everyone = ["anna", "ben", "carl", "dora"];
        let expected = faced("Lighthouse", "anna", &everyone);
        assert_eq!(face(&world, device, &group), expected);
        assert_eq!(world.stored(device, &group), ["offline"]);
    }
}

/// Every answer of the store comes late, and the group goes in between.
#[test]
fn grp_013_what_is_pressed_while_the_group_goes_does_not_stay() {
    for command in 0..7 {
        for steps in 0..4 {
            let mut world = World::new();
            let [anna, ben, _] = members(&mut world);
            world.settle();
            let group = world.group(anna, "Harbour", &["ben", "carl"]);
            world.write(ben, &group, "private");
            world.settle();
            let last = world.chat(anna, &group).unwrap().last.clone().unwrap().id;
            let sent = world.relays[0].events.len();
            world.store_is_stuck(anna, true);
            let group_ = || group.clone();
            let press = match command {
                0 => Command::Send {
                    chat: group_(),
                    text: "private".into(),
                    reply_to: None,
                },
                1 => Command::Rename {
                    chat: group_(),
                    name: "private".into(),
                },
                2 => Command::AddMembers {
                    group: group_(),
                    members: vec![id("dora")],
                },
                3 => Command::RemoveMember {
                    group: group_(),
                    member: id("carl"),
                },
                4 => Command::React {
                    id: last,
                    emoji: "👍".into(),
                    on: true,
                },
                5 => Command::DeleteMessages {
                    ids: vec![last],
                    for_everyone: true,
                },
                _ => Command::MakeAdmin {
                    group: group_(),
                    member: id("ben"),
                },
            };
            world.relay_goes_away(0);
            // Both orders: the delete comes `steps` answers after it, or before.
            let delete = Command::DeleteGroup { group: group_() };
            if steps == 3 {
                world.command(anna, delete);
                world.command(anna, press);
            } else {
                world.command(anna, press);
                for _ in 0..steps {
                    if world.is_storing(anna) {
                        world.step_store(anna);
                    }
                }
                world.command(anna, delete);
            }
            world.store_is_stuck(anna, false);
            world.settle();
            world.relay_comes_back(0);
            world.wait(600_000);
            let at = format!("{command} {steps}");
            // The one who handed it over could not delete it any more, and did not leave.
            if command == 6 && steps < 3 {
                assert_eq!(face(&world, ben, &group).unwrap().1, id("ben"), "{at}");
                continue;
            }
            for _ in 0..2 {
                assert!(world.chat(anna, &group).is_none(), "{at}");
                for private in ["private", "Harbour"] {
                    assert!(world.tables_with(anna, private).is_empty(), "{at}");
                }
                assert!(
                    world.sql(anna, "SELECT 1 FROM outgoing", &[]).is_empty(),
                    "{at}"
                );
                assert!(world.chat(ben, &group).is_none(), "{at}");
                world.restart(anna);
                world.settle();
            }
            assert!(world.relays[0].events.len() > sent, "{at}");
        }
    }
}
