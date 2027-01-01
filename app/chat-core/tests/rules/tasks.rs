//! `groups.md`, GRP-020 to GRP-025 and GRP-060 to GRP-064: tasks, and what a person sets
//! on a chat. With NTF-002, as far as it is stored.
use phantomyard_chat_core::{Command, Input, Mark};
use serde_json::{json, Value};

use crate::groups::{control, create, face, text};
use crate::world::{id, World};

fn task(world: &mut World, device: usize, with: &str) -> String {
    world.changes(device);
    world.command(device, Command::NewTask { contact: id(with) });
    world.settle();
    world.added(device)
}

fn name(world: &World, device: usize, task: &str) -> Option<String> {
    let group = world.chat(device, task).unwrap().group.clone().unwrap();
    assert!(group.is_task);
    group.name
}

pub fn mark(chat: &str, mark: Mark) -> Command {
    Command::Mark {
        chat: chat.into(),
        mark,
    }
}

fn entry(world: &mut World, device: usize, group: &str) -> Value {
    let row = world.sql(
        device,
        "SELECT entry FROM group_chat WHERE id = ?1",
        &[group],
    );
    serde_json::from_str(row[0].text(0).unwrap()).unwrap()
}

#[test]
fn grp_020_choosing_a_contact_makes_one_task() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    world.open(anna, "ben");
    world.settle();
    world.changes(anna);
    let press = || Command::NewTask { contact: id("ben") };
    world.command(anna, press());
    world.command(anna, press());
    world.settle();
    let first = world.added(anna);
    let second = task(&mut world, anna, "ben");
    assert_ne!(first, second);
    for device in [anna, ben] {
        for task in [&first, &second] {
            assert_eq!(name(&world, device, task), None);
        }
    }
    // As today's app and the phantoms know it.
    assert_eq!(
        entry(&mut world, ben, &first)["data"]["name"],
        "New session"
    );
    assert_eq!(entry(&mut world, ben, &first)["data"]["kind"], "session");
    world.command(
        anna,
        Command::NewTask {
            contact: "x".into(),
        },
    );
    world.settle();
    assert_eq!(world.failures(anna).len(), 1);
}

#[test]
fn grp_022_the_first_text_is_the_name_and_only_once() {
    let long = format!("One\n two  {}", "ä".repeat(200));
    let cut = format!("One two {}", "ä".repeat(120));
    for (first, expected) in [("Fix the roof...", "Fix the roof"), (&*long, &*cut)] {
        let mut world = World::new();
        let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
        world.settle();
        let task = task(&mut world, anna, "ben");
        world.write(anna, &task, "...");
        world.settle();
        assert_eq!(name(&world, ben, &task), None);
        world.write(anna, &task, first);
        world.write(anna, &task, "something else");
        world.settle();
        for _ in 0..2 {
            for device in [anna, ben] {
                assert_eq!(name(&world, device, &task).as_deref(), Some(expected));
                assert_eq!(
                    world.stored(device, &task),
                    ["...", first, "something else"]
                );
                world.restart(device);
                world.settle();
            }
        }
    }
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    let group = world.group(anna, "New session", &["ben"]);
    world.write(anna, &group, "a first text");
    world.settle();
    assert_eq!(face(&world, anna, &group).unwrap().0, "New session");
}

/// The name that was typed, in every order with the first text.
#[test]
fn grp_023_a_name_that_a_person_chose_always_wins() {
    for steps in 0..8 {
        let mut world = World::new();
        let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
        let laptop = world.device("anna");
        world.settle();
        let task = task(&mut world, anna, "ben");
        let rename = Command::Rename {
            chat: task.clone(),
            name: "Roof".into(),
        };
        if steps % 2 == 0 {
            world.write(anna, &task, "a first text");
            (0..steps / 2).for_each(|_| _ = world.step());
            world.command(anna, rename);
        } else {
            world.command(anna, rename);
            (0..steps / 2).for_each(|_| _ = world.step());
            world.write(anna, &task, "a first text");
        }
        world.settle();
        // An automatic name that comes later, from another app.
        let content = json!({"type": "group_info_update", "groupName": "a first text",
            "auto": true});
        for to in ["anna", "ben"] {
            world.deliver(control(
                "anna",
                to,
                &task,
                content.clone(),
                world.now() + 2_000,
            ));
        }
        world.settle();
        for _ in 0..2 {
            for device in [anna, ben, laptop] {
                assert_eq!(
                    name(&world, device, &task).as_deref(),
                    Some("Roof"),
                    "{steps}"
                );
                world.restart(device);
                world.settle();
            }
            world.replay(0);
        }
    }
}

#[test]
fn grp_025_a_task_is_a_task_whatever_made_or_synced_it() {
    let mut world = World::new();
    let ben = world.device("ben");
    world.settle();
    let learned = |n: u64, field: &str, value: Value| {
        let task = format!("{}{n:032x}", id("anna"));
        let mut data = json!({"groupId": task, "name": "Roof", "adminPubkey": id("anna"),
            "members": [id("anna"), id("ben")], "pinnedAt": 5});
        data[field] = value;
        (
            task.clone(),
            json!({"id": task, "updatedAt": 5, "data": data}),
        )
    };
    let all = [
        learned(1, "kind", "session".into()),
        learned(2, "tags", json!(["session"])),
        learned(3, "peerId", json!(-12_000_000_000_000_001_i64)),
    ];
    let groups = all
        .iter()
        .map(|(_, entry)| serde_json::from_value(entry.clone()).unwrap());
    let groups = groups.collect();
    world.give(
        ben,
        Input::Learned {
            contacts: Vec::new(),
            groups,
        },
    );
    world.settle();
    for (task, learned) in &all {
        world.deliver(text("anna", "ben", task, "Hello", world.now()));
        world.settle();
        for _ in 0..2 {
            assert_eq!(name(&world, ben, task).as_deref(), Some("Roof"));
            let row = world.chat(ben, task).unwrap();
            assert!(row.is_pinned && row.unread == 1);
            assert_eq!(entry(&mut world, ben, task), *learned);
            world.restart(ben);
            world.settle();
        }
    }
    // One made by today's app.
    let task = format!("{}{:032x}", id("anna"), 9);
    let mut made = create("New session", &["anna", "ben"]);
    made["groupKind"] = "session".into();
    world.deliver(control("anna", "ben", &task, made, world.now()));
    world.settle();
    assert_eq!(name(&world, ben, &task), None);
}

#[test]
fn grp_060_the_archive_takes_it_away_and_makes_it_read_only() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    for chat in [
        world.group(anna, "Harbour", &["ben"]),
        task(&mut world, anna, "ben"),
    ] {
        let is_archived = |world: &World| {
            world
                .chat(anna, &chat)
                .unwrap()
                .group
                .as_ref()
                .unwrap()
                .is_archived
        };
        world.write(ben, &chat, "before");
        world.settle();
        world.command(anna, mark(&chat, Mark::Archived(true)));
        world.settle();
        let now = world.now();
        world.wait(5_000);
        world.changes(anna);
        world.write(ben, &chat, "after");
        world.write(anna, &chat, "not sent");
        let last = world.chat(anna, &chat).unwrap().last.clone().unwrap();
        let (id, emoji) = (last.id.clone(), "👍".to_owned());
        world.command(
            anna,
            Command::React {
                id,
                emoji,
                on: true,
            },
        );
        world.settle();
        assert_eq!(world.failures(anna).len(), 2);
        for _ in 0..2 {
            assert!(is_archived(&world));
            assert_eq!(world.stored(anna, &chat), ["before", "after"]);
            world.restart(anna);
            world.settle();
        }
        // As today's app wants to find it: in the entry, and as a press in the catalog.
        let data = entry(&mut world, anna, &chat)["data"].clone();
        assert_eq!(
            (&data["archivedAt"], &data["archiveUpdatedAt"]),
            (&json!(now), &json!(now))
        );
        let key = format!("archive:{chat}");
        let press = world.sql(anna, "SELECT entry FROM catalog WHERE key = ?1", &[&key]);
        let press: Value = serde_json::from_str(press[0].text(0).unwrap()).unwrap();
        assert_eq!(press["revision"], data["catalogArchiveRevision"]);
        let value = json!({"groupId": chat, "archivedAt": now, "archiveUpdatedAt": now});
        assert_eq!(press["value"], value);
        let first = press["revision"]["counter"].as_u64().unwrap();
        world.wait(1_000);
        world.command(anna, mark(&chat, Mark::Archived(false)));
        world.write(anna, &chat, "sent");
        world.settle();
        assert!(!is_archived(&world));
        assert_eq!(world.stored(ben, &chat), ["before", "after", "sent"]);
        let data = entry(&mut world, anna, &chat)["data"].clone();
        assert_eq!(data["archivedAt"], 0);
        assert_eq!(data["catalogArchiveRevision"]["counter"], first + 1);
    }
    world.changes(anna);
    world.command(anna, mark(&id("ben"), Mark::Archived(true)));
    world.settle();
    assert_eq!(world.failures(anna).len(), 1);
}

#[test]
fn grp_061_062_pin_and_mark_stay_and_opening_takes_the_mark_away() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    let group = world.group(anna, "Harbour", &["ben"]);
    for chat in [group, id("ben")] {
        let to = if chat == id("ben") {
            id("anna")
        } else {
            chat.clone()
        };
        world.write(ben, &to, "older");
        world.settle();
        world.wait(10_000);
        world.send(anna, "carl", "newer");
        world.settle();
        assert_eq!(world.list(anna)[0], id("carl"));
        world.command(anna, mark(&chat, Mark::Pinned(true)));
        world.command(anna, mark(&chat, Mark::Unread(true)));
        world.settle();
        for _ in 0..2 {
            let row = world.chat(anna, &chat).unwrap();
            assert!(row.is_pinned && row.is_marked);
            assert_eq!(world.list(anna)[0], chat);
            world.restart(anna);
            world.settle();
        }
        world.command(anna, Command::Open { chat: chat.clone() });
        world.command(anna, Command::Leave);
        world.command(anna, mark(&chat, Mark::Pinned(false)));
        world.settle();
        for _ in 0..2 {
            let row = world.chat(anna, &chat).unwrap();
            assert!(!row.is_pinned && !row.is_marked);
            let place = world.list(anna).iter().position(|id| *id == chat).unwrap();
            assert!(place > 0);
            world.restart(anna);
            world.settle();
        }
        world.wait(1_000);
        world.write(ben, &to, "newest");
        world.settle();
        assert_eq!(world.list(anna)[0], chat);
        world.wait(10_000);
    }
}

#[test]
fn grp_061_a_mark_and_a_change_of_the_group_do_not_undo_each_other() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    let group = world.group(anna, "Harbour", &["ben"]);
    world.command(anna, mark(&group, Mark::Unread(true)));
    world.settle();
    let rename = |n: u32| Command::Rename {
        chat: group.clone(),
        name: format!("Pier {n}"),
    };
    world.command(anna, rename(1));
    world.command(
        anna,
        Command::Open {
            chat: group.clone(),
        },
    );
    world.command(anna, mark(&group, Mark::Pinned(true)));
    world.command(anna, rename(2));
    world.command(anna, mark(&group, Mark::Archived(true)));
    world.settle();
    for _ in 0..2 {
        let row = world.chat(anna, &group).unwrap();
        assert!(row.is_pinned && !row.is_marked);
        let info = row.group.clone().unwrap();
        assert!(info.is_archived && info.name.as_deref() == Some("Pier 2"));
        world.restart(anna);
        world.settle();
    }
}

#[test]
fn grp_064_the_number_is_of_what_is_really_unread() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    let task = task(&mut world, anna, "ben");
    for n in 0..5 {
        world.write(anna, &task, &format!("text {n}"));
        world.settle();
    }
    let unread = |world: &World, device: usize| world.chat(device, &task).unwrap().unread;
    assert_eq!((unread(&world, anna), unread(&world, ben)), (0, 5));
    world.command(ben, Command::Open { chat: task.clone() });
    world.write(anna, &task, "while it is open");
    world.settle();
    for _ in 0..2 {
        assert_eq!(unread(&world, ben), 0);
        world.restart(ben);
        world.settle();
    }
}

#[test]
fn ntf_002_a_mute_is_kept_until_its_time_is_over() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    let group = world.group(anna, "Harbour", &["ben"]);
    for (chat, to) in [(id("ben"), id("anna")), (group.clone(), group)] {
        world.write(ben, &to, "hello");
        world.settle();
        let until = world.now() as i64 + 3_600_000;
        world.command(anna, mark(&chat, Mark::Muted(until)));
        world.settle();
        for _ in 0..2 {
            assert_eq!(world.chat(anna, &chat).unwrap().muted_until, until);
            world.restart(anna);
            world.write(ben, &to, "psst");
            world.settle();
        }
        world.command(anna, mark(&chat, Mark::Muted(0)));
        world.settle();
        assert_eq!(world.chat(anna, &chat).unwrap().muted_until, 0);
    }
}
