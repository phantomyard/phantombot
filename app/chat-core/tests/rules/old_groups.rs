//! `groups.md`, GRP-082 to GRP-084, and `sync-format.md`, section 5; and what waits for
//! a group that is not there yet.
use phantomyard_chat_core::{Command, Input};
use serde_json::{json, Value};

use crate::groups::{control, create, face, faced, ids, on_screen, text};
use crate::world::{id, World};

pub const OLD: &str = "0123456789abcdef0123456789abcdef";

pub fn learned(groups: &[Value]) -> Input {
    let groups = groups
        .iter()
        .map(|group| serde_json::from_value(group.clone()).unwrap());
    Input::Learned {
        contacts: Vec::new(),
        groups: groups.collect(),
    }
}

pub fn old(admin: &str, members: &[&str]) -> Value {
    json!({"id": OLD, "updatedAt": 1_700_000_000, "data": {
        "groupId": OLD, "name": "Old friends", "adminPubkey": id(admin),
        "members": ids(members), "kind": "group", "updatedAt": 1_700_000_000_000_u64,
        "createdAt": 1_700_000_000_000_u64, "peerId": -7, "somethingNew": {"a": 1}}})
}

/// Ben has an old-style group of Anna, in which Carl wrote.
fn ben_with_an_old_group() -> (World, usize) {
    let mut world = World::new();
    let ben = world.device("ben");
    world.settle();
    world.give(ben, learned(&[old("anna", &["anna", "ben", "carl"])]));
    world.settle();
    world.deliver(text("carl", "ben", OLD, "Hello", world.now()));
    world.settle();
    (world, ben)
}

#[test]
fn grp_082_a_row_without_a_group_goes_and_a_failed_read_takes_nothing() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    let group = world.group(anna, "Harbour", &["ben"]);
    let dead = format!("{}{:032x}", id("anna"), 3);
    world.sql(anna, "INSERT INTO chat (id) VALUES (?1)", &[&dead]);
    world.restart(anna);
    world.store_fails(anna, 3);
    world.give(anna, Input::Start);
    world.settle();
    world.restart(anna);
    world.settle();
    assert!(world.chat(anna, &dead).is_none());
    assert!(world.chat(anna, &group).is_some());
    world.relay_goes_away(0);
    world.restart(anna);
    world.wait(600_000);
    assert!(world.chat(anna, &group).is_some());
    // Data that nobody can read is not a group that is gone.
    world.sql(anna, "UPDATE group_chat SET facts = 'x'", &[]);
    world.restart(anna);
    world.settle();
    assert!(world.chat(anna, &group).is_some());
    assert_eq!(world.sql(anna, "SELECT 1 FROM group_chat", &[]).len(), 1);
}

#[test]
fn grp_083_a_group_has_one_history() {
    let (mut world, ben) = ben_with_an_old_group();
    assert_eq!(world.chat(ben, OLD).unwrap().unread, 1);
    assert_eq!(on_screen(&mut world, ben, OLD), ["Hello"]);
    for _ in 0..2 {
        world.replay(0);
        world.restart(ben);
        world.settle();
        assert_eq!(world.chat(ben, OLD).unwrap().unread, 0);
        assert_eq!(world.stored(ben, OLD), ["Hello"]);
    }
    assert_eq!(world.list(ben).len(), 1);
}

#[test]
fn grp_084_an_old_group_can_only_be_read() {
    let (mut world, ben) = ben_with_an_old_group();
    world.changes(ben);
    let group = || OLD.to_owned();
    let message = world.chat(ben, OLD).unwrap().last.clone().unwrap().id;
    world.write(ben, OLD, "not sent");
    for command in [
        Command::Rename {
            chat: group(),
            name: "Mine".into(),
        },
        Command::AddMembers {
            group: group(),
            members: vec![id("dora")],
        },
        Command::RemoveMember {
            group: group(),
            member: id("carl"),
        },
        Command::MakeAdmin {
            group: group(),
            member: id("ben"),
        },
        Command::LeaveGroup { group: group() },
        Command::DeleteGroup { group: group() },
        Command::React {
            id: message,
            emoji: "👍".into(),
            on: true,
        },
    ] {
        world.command(ben, command);
    }
    world.settle();
    assert_eq!(world.failures(ben).len(), 8);
    world.relays[0].events.retain(|event| {
        let to = nostr::Tag::parse(["p", &id("ben")]).unwrap();
        event.tags.iter().any(|tag| *tag == to)
    });
    for who in ["anna", "carl", "kai"] {
        for (n, change) in [
            create("Mine", &[who, "ben"]),
            json!({"type": "group_info_update", "groupName": "Mine"}),
            json!({"type": "group_remove_member", "targetPubkey": id("ben")}),
            json!({"type": "group_add_member", "targetPubkey": id("kai")}),
            json!({"type": "group_admin_transfer", "adminPubkey": id(who)}),
            json!({"type": "group_leave"}),
            json!({"type": "group_delete"}),
        ]
        .into_iter()
        .enumerate()
        {
            world.deliver(control(who, "ben", OLD, change, world.now() + n as u64));
        }
    }
    world.deliver(text("kai", "ben", OLD, "from outside", world.now()));
    world.deliver(text("anna", "ben", OLD, "Hi", world.now() + 1));
    for _ in 0..2 {
        world.settle();
        let info = world.chat(ben, OLD).unwrap().group.clone().unwrap();
        assert!(info.is_old);
        let expected = faced("Old friends", "anna", &["anna", "ben", "carl"]);
        assert_eq!(face(&world, ben, OLD), expected);
        assert_eq!(world.stored(ben, OLD), ["Hello", "Hi"]);
        // With what a later version may know.
        let entry = world.sql(ben, "SELECT entry FROM group_chat", &[]);
        assert!(entry[0].text(0).unwrap().contains("somethingNew"));
        world.restart(ben);
    }
    // No stranger makes one.
    let other = OLD.replace('0', "1");
    world.deliver(control(
        "anna",
        "ben",
        &other,
        create("New", &["anna", "ben"]),
        world.now(),
    ));
    world.settle();
    assert!(world.chat(ben, &other).is_none());
}

#[test]
fn grp_084_an_old_group_can_be_deleted_and_stays_gone() {
    let (mut world, ben) = ben_with_an_old_group();
    world.command(ben, Command::DeleteChat { chat: OLD.into() });
    world.settle();
    for _ in 0..3 {
        assert!(world.chat(ben, OLD).is_none());
        for private in ["Hello", "Old friends"] {
            assert!(world.tables_with(ben, private).is_empty());
        }
        world.deliver(text("carl", "ben", OLD, "Hello?", world.now() - 1));
        world.replay(0);
        world.give(ben, learned(&[old("anna", &["anna", "ben", "carl"])]));
        world.restart(ben);
        world.settle();
    }
}

/// `sync-format.md`, section 5.
#[test]
fn grp_084_an_old_group_that_was_replaced_keeps_its_history() {
    let new = |admin: &str| {
        let group = format!("{}{:032x}", id(admin), 5);
        json!({"id": group, "updatedAt": 1_798_761_600, "data": {
            "groupId": group, "name": "Old friends", "adminPubkey": id(admin),
            "members": ids(&["anna", "ben", "carl"]), "supersededGroupIds": [OLD]}})
    };
    let gone = json!({"id": OLD, "updatedAt": 1_798_761_600, "deleted": true});
    // Together, the new one first, and with the message that makes it.
    for how in 0..3 {
        let (mut world, ben) = ben_with_an_old_group();
        let replaces = new("anna");
        let group = replaces["id"].as_str().unwrap().to_owned();
        match how {
            0 => world.give(ben, learned(&[gone.clone(), replaces])),
            1 => {
                world.give(ben, learned(&[replaces]));
                world.settle();
                world.give(ben, learned(std::slice::from_ref(&gone)));
            }
            _ => {
                let mut made = create("Old friends", &["anna", "ben", "carl"]);
                made["supersedesGroupId"] = OLD.into();
                world.deliver(control("anna", "ben", &group, made, world.now()));
                world.settle();
                world.give(ben, learned(std::slice::from_ref(&gone)));
            }
        }
        world.settle();
        for _ in 0..2 {
            assert_eq!(world.stored(ben, OLD), ["Hello"], "{how}");
            assert!(world.chat(ben, OLD).is_some() && world.chat(ben, &group).is_some());
            world.restart(ben);
            world.settle();
        }
    }
    // Without such a group, or with one of somebody else, a person deleted it.
    for replaces in [vec![], vec![new("carl")]] {
        let (mut world, ben) = ben_with_an_old_group();
        world.give(ben, learned(&[vec![gone.clone()], replaces].concat()));
        world.settle();
        assert!(world.stored(ben, OLD).is_empty());
        assert!(world.chat(ben, OLD).is_none());
    }
}

/// A flood of false messages for groups that do not exist, by people nobody knows, and
/// one of a real group whose invitation is late.
#[test]
fn msg_046_false_group_messages_push_out_no_real_one() {
    let mut world = World::new();
    let ben = world.device("ben");
    world.settle();
    let group = format!("{}{:032x}", id("anna"), 7);
    let now = world.now();
    world.deliver(text("anna", "ben", &group, "a real one", now + 1_000));
    world.settle();
    let long = "x".repeat(30_000);
    for n in 0..260 {
        let who = format!("s{}", n % 16);
        let false_one = format!("{}{n:032x}", id(&who));
        // Also in the name of the real one.
        let to = if n % 2 == 0 { &false_one } else { &group };
        world.deliver(text(&who, "ben", to, &long, now + n));
        world.settle();
        world.relays[0].events.clear();
    }
    let bytes = "SELECT sum(bytes), min(spare), count(*) FROM unread WHERE spare = ?1 + 0";
    let spare = world.sql(ben, bytes, &["1"])[0].integer(0).unwrap();
    assert!((7_000_000..=8_000_000).contains(&spare), "{spare}");
    let real = world.sql(ben, "SELECT 1 FROM unread WHERE spare = 0", &[]);
    assert_eq!(real.len(), 1);
    world.deliver(control(
        "anna",
        "ben",
        &group,
        create("Harbour", &["anna", "ben"]),
        now,
    ));
    world.settle();
    assert_eq!(world.stored(ben, &group), ["a real one"]);
}

/// Kai is no contact, and the change that makes them a member is late; or the group is.
#[test]
fn msg_046_a_message_of_a_member_we_do_not_know_yet_is_not_lost() {
    for group_is_late in [false, true] {
        let mut world = World::new();
        let ben = world.device("ben");
        world.settle();
        let group = format!("{}{:032x}", id("anna"), 7);
        let now = world.now();
        let made = control(
            "anna",
            "ben",
            &group,
            create("Harbour", &["anna", "ben"]),
            now,
        );
        let add = json!({"type": "group_add_member", "targetPubkey": id("kai")});
        let add = control("anna", "ben", &group, add, now + 2_000);
        world.wait(5_000);
        if !group_is_late {
            world.deliver(made.clone());
        }
        world.deliver(text("kai", "ben", &group, "I am new here", now + 4_000));
        world.settle();
        assert!(world.stored(ben, &group).is_empty());
        world.restart(ben);
        world.settle();
        world.deliver(add);
        if group_is_late {
            world.deliver(made);
        }
        for _ in 0..2 {
            world.settle();
            assert_eq!(world.stored(ben, &group), ["I am new here"]);
            assert!(world.sql(ben, "SELECT 1 FROM unread", &[]).is_empty());
            world.restart(ben);
        }
    }
}
