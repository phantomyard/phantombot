//! `groups.md`, GRP-070 to GRP-074: what a phantom may ask of the admin's app.
use nostr::ToBech32;
use phantomyard_chat_core::{Command, Mark, Role};
use phantomyard_chat_protocol::crypto::unwrap_nip17;
use serde_json::{json, Value};

use crate::groups::{face, faced};
use crate::tasks::mark;
use crate::ticks::by_hand;
use crate::world::{id, keys, World};

/// Anna has Ben and Dora as phantoms and Carl as a person. Ben and Carl are in the group.
fn phantoms() -> (World, usize, String) {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    world.knows(anna, "ben", Some(Role::Phantom));
    world.knows(anna, "dora", Some(Role::Provider));
    world.knows(anna, "carl", Some(Role::Human));
    let group = world.group(anna, "Harbour", &["ben", "carl"]);
    (world, anna, group)
}

/// Lets `who` ask, and returns what it hears: the status and the words.
fn ask(world: &mut World, who: &str, group: &str, n: u32, mut request: Value) -> Option<Value> {
    request["type"] = "phantomchat-group-request".into();
    request["t"] = "request".into();
    request["requestId"] = format!("request {n}").into();
    request["groupId"] = group.into();
    let tags: [&[&str]; 2] = [&["phantomchat-group-request", "1"], &["control", "true"]];
    world.sleep(2_000);
    world.deliver(by_hand(
        who,
        "anna",
        &request.to_string(),
        &tags,
        world.now(),
    ));
    world.settle();
    let keys = keys(who);
    let heard = world.relays[0]
        .events
        .iter()
        .filter_map(|e| unwrap_nip17(e, &keys).ok());
    let heard = heard.filter_map(|rumor| serde_json::from_str::<Value>(&rumor.content).ok());
    let id = request["requestId"].clone();
    let mut answers = heard.filter(|said| said["t"] == "result" && said["requestId"] == id);
    let answer = answers.next();
    assert!(answers.next().is_none(), "one answer");
    answer
}

fn status(answer: Option<Value>) -> String {
    let answer = answer.expect("an answer");
    assert!(!answer["message"].as_str().unwrap().is_empty());
    answer["status"].as_str().unwrap().into()
}

#[test]
fn grp_070_a_phantom_can_ask_and_hears_the_result() {
    let (mut world, anna, group) = phantoms();
    let ben = world.device("ben");
    world.settle();
    let add = json!({"action": "add_member", "target": "Dora"});
    let answer = ask(&mut world, "ben", &group, 1, add).unwrap();
    assert_eq!(
        (&answer["status"], &answer["target"]),
        (&json!("ok"), &json!(id("dora")))
    );
    assert!(answer["members"]
        .as_array()
        .unwrap()
        .contains(&json!(id("dora"))));
    let everyone = ["anna", "ben", "carl", "dora"];
    assert_eq!(
        face(&world, ben, &group),
        faced("Harbour", "anna", &everyone)
    );
    let rename = json!({"action": "rename", "name": "Pier", "asked": true});
    let answer = ask(&mut world, "ben", &group, 2, rename).unwrap();
    assert_eq!(
        (&answer["status"], &answer["name"]),
        (&json!("ok"), &json!("Pier"))
    );
    assert_eq!(face(&world, ben, &group), faced("Pier", "anna", &everyone));
    let remove = json!({"action": "remove_member", "target": id("dora")});
    assert_eq!(status(ask(&mut world, "ben", &group, 3, remove)), "ok");
    let itself = json!({"action": "remove_member", "target": "ben"});
    assert_eq!(status(ask(&mut world, "ben", &group, 4, itself)), "ok");
    assert_eq!(
        face(&world, anna, &group),
        faced("Pier", "anna", &["anna", "carl"])
    );
    for device in [anna, ben] {
        assert!(world.sql(device, "SELECT 1 FROM message", &[]).is_empty());
        assert!(world
            .row(device, if device == anna { "ben" } else { "anna" })
            .is_none_or(|row| row.last.is_none()));
    }
    for private in ["request 1", "phantomchat-group-request"] {
        assert!(world.tables_with(anna, private).is_empty());
    }
}

#[test]
fn grp_071_only_your_own_phantoms_in_your_own_groups() {
    let (mut world, anna, group) = phantoms();
    let add = |who: &str| json!({"action": "add_member", "target": who});
    let remove = |who: &str| json!({"action": "remove_member", "target": who});
    let all = face(&world, anna, &group);
    let forbidden = [
        // A person, a phantom that is no member, and then whom it may not be about.
        ("carl", add("dora")),
        ("dora", add("dora")),
        ("ben", add("carl")),
        ("ben", remove("carl")),
        ("ben", remove(&id("carl"))),
        ("ben", add(&id("kai"))),
        ("ben", remove(&id("anna"))),
        ("ben", json!({"action": "delete", "target": "dora"})),
        (
            "ben",
            json!({"action": "rename", "name": " ", "asked": true}),
        ),
        ("ben", json!({"action": "add_member"})),
    ];
    for (n, (who, request)) in forbidden.into_iter().enumerate() {
        let answer = ask(&mut world, who, &group, n as u32, request);
        assert_eq!(status(answer), "refused", "{n}");
        assert_eq!(face(&world, anna, &group), all);
    }
    // A stranger hears nothing at all.
    assert_eq!(ask(&mut world, "kai", &group, 20, add("dora")), None);
    // Not in the archive, not where someone else is admin, and not in an unknown group.
    world.command(anna, mark(&group, Mark::Archived(true)));
    world.settle();
    assert_eq!(
        status(ask(&mut world, "ben", &group, 21, add("dora"))),
        "refused"
    );
    world.command(anna, mark(&group, Mark::Archived(false)));
    let member = id("carl");
    world.command(
        anna,
        Command::MakeAdmin {
            group: group.clone(),
            member,
        },
    );
    world.settle();
    assert_eq!(
        status(ask(&mut world, "ben", &group, 22, add("dora"))),
        "refused"
    );
    let other = format!("{}{:032x}", id("anna"), 1);
    assert_eq!(
        status(ask(&mut world, "ben", &other, 23, add("dora"))),
        "refused"
    );
    assert_eq!(face(&world, anna, &group).unwrap().2, all.unwrap().2);
}

#[test]
fn grp_072_a_phantom_does_not_take_away_a_name_you_chose() {
    let (mut world, anna, group) = phantoms();
    let rename = |name: &str, asked| json!({"action": "rename", "name": name, "asked": asked});
    assert_eq!(
        status(ask(&mut world, "ben", &group, 1, rename("Pier", false))),
        "refused"
    );
    world.changes(anna);
    world.command(anna, Command::NewTask { contact: id("ben") });
    world.settle();
    let task = world.added(anna);
    world.write(anna, &task, "a first text");
    world.settle();
    let name = |world: &World| face(world, anna, &task).unwrap().0;
    assert_eq!(
        status(ask(&mut world, "ben", &task, 2, rename("Roof", false))),
        "ok"
    );
    assert_eq!(name(&world), "Roof");
    let mine = Command::Rename {
        chat: task.clone(),
        name: "Mine".into(),
    };
    world.command(anna, mine);
    world.settle();
    assert_eq!(
        status(ask(&mut world, "ben", &task, 3, rename("Roof", false))),
        "refused"
    );
    assert_eq!(name(&world), "Mine");
    assert_eq!(
        status(ask(&mut world, "ben", &task, 4, rename("Asked", true))),
        "ok"
    );
    assert_eq!(
        status(ask(&mut world, "ben", &task, 5, rename("Roof", false))),
        "refused"
    );
    assert_eq!(name(&world), "Asked");
    // The person was quicker: with the request on its way, and with it being looked at.
    let request = |world: &World, n: u32, at: u64| {
        let content = json!({"type": "phantomchat-group-request", "t": "request", "asked": true,
            "requestId": n.to_string(), "groupId": task, "action": "rename", "name": "Late"});
        let tags: [&[&str]; 2] = [&["phantomchat-group-request", "1"], &["control", "true"]];
        by_hand("ben", "anna", &content.to_string(), &tags, world.now() - at)
    };
    let mine = |name: &str| Command::Rename {
        chat: task.clone(),
        name: name.into(),
    };
    world.wait(20_000);
    world.command(anna, mine("Mine again"));
    world.settle();
    world.deliver(request(&world, 100, 5_000));
    world.settle();
    assert_eq!(name(&world), "Mine again");
    world.store_is_stuck(anna, true);
    world.command(anna, mine("Mine at last"));
    world.deliver(request(&world, 101, 5_000));
    world.settle();
    world.store_is_stuck(anna, false);
    world.settle();
    assert_eq!(name(&world), "Mine at last");
}

#[test]
fn grp_073_a_phantom_can_name_another_one() {
    let npub = keys("dora").public_key().to_bech32().unwrap();
    for target in ["dora", " DORA\n", &npub, &id("dora")] {
        let (mut world, anna, group) = phantoms();
        let add = json!({"action": "add_member", "target": target});
        assert_eq!(status(ask(&mut world, "ben", &group, 1, add)), "ok");
        assert!(face(&world, anna, &group).unwrap().2.contains(&id("dora")));
    }
    let (mut world, anna, group) = phantoms();
    world.knows(anna, "emil", Some(Role::Phantom));
    let rename = Command::Rename {
        chat: id("emil"),
        name: "dora".into(),
    };
    world.command(anna, rename);
    world.settle();
    let add = json!({"action": "add_member", "target": "dora"});
    let answer = ask(&mut world, "ben", &group, 1, add).unwrap();
    assert!(answer["message"]
        .as_str()
        .unwrap()
        .contains("more than one"));
    assert_eq!(face(&world, anna, &group).unwrap().2.len(), 3);
}

#[test]
fn grp_074_a_request_counts_once_and_only_now() {
    let (mut world, anna, group) = phantoms();
    let laptop = world.device("anna");
    world.knows(laptop, "ben", Some(Role::Phantom));
    world.knows(laptop, "dora", Some(Role::Phantom));
    world.replay(0);
    world.settle();
    let request = |n: u32, action: &str| {
        json!({"type": "phantomchat-group-request", "t": "request", "requestId": n.to_string(),
            "groupId": group, "action": action, "target": "dora"})
        .to_string()
    };
    let tags: [&[&str]; 2] = [&["phantomchat-group-request", "1"], &["control", "true"]];
    world.wait(3_600_000);
    for at in [3_600_000, 121_000] {
        let now = world.now();
        world.deliver(by_hand(
            "ben",
            "anna",
            &request(at as u32, "add_member"),
            &tags,
            now - at,
        ));
        world.settle();
        assert_eq!(face(&world, anna, &group).unwrap().2.len(), 3);
    }
    // Both devices of hers do it, and it comes twice and in two envelopes.
    for at in 0..3 {
        let event = by_hand(
            "ben",
            "anna",
            &request(1, "add_member"),
            &tags,
            world.now() + at,
        );
        world.deliver(event.clone());
        world.deliver(event);
    }
    world.settle();
    for device in [anna, laptop] {
        assert_eq!(face(&world, device, &group).unwrap().2.len(), 4);
    }
    let again = json!({"action": "add_member", "target": "dora"});
    world.relays[0].events.clear();
    assert_eq!(status(ask_one(&mut world, &group, again)), "ok");
    // Removed since: the old request does not bring it back, also after a restart.
    let remove = Command::RemoveMember {
        group: group.clone(),
        member: id("dora"),
    };
    world.command(anna, remove);
    world.settle();
    world.deliver(by_hand(
        "ben",
        "anna",
        &request(1, "add_member"),
        &tags,
        world.now(),
    ));
    world.settle();
    for device in [anna, laptop] {
        world.restart(device);
        world.settle();
        assert_eq!(face(&world, device, &group).unwrap().2.len(), 3);
    }
}

/// Two devices of hers answer the same.
fn ask_one(world: &mut World, group: &str, request: Value) -> Option<Value> {
    let laptop = 1;
    world.store_is_stuck(laptop, true);
    let answer = ask(world, "ben", group, 50, request);
    world.store_is_stuck(laptop, false);
    world.settle();
    answer
}

/// A request as it comes in, and the answers that Ben has heard to it.
fn asks(world: &World, group: &str, request: Value) -> nostr::Event {
    let mut content = json!({"type": "phantomchat-group-request", "t": "request",
        "requestId": "1", "groupId": group});
    content
        .as_object_mut()
        .unwrap()
        .extend(request.as_object().unwrap().clone());
    let tags: [&[&str]; 2] = [&["phantomchat-group-request", "1"], &["control", "true"]];
    by_hand("ben", "anna", &content.to_string(), &tags, world.now())
}

fn answers(world: &World) -> Vec<String> {
    let keys = keys("ben");
    let heard = world.relays[0]
        .events
        .iter()
        .filter_map(|e| unwrap_nip17(e, &keys).ok());
    let heard = heard.filter_map(|rumor| serde_json::from_str::<Value>(&rumor.content).ok());
    let results = heard.filter(|said| said["t"] == "result");
    results
        .map(|said| said["status"].as_str().unwrap().into())
        .collect()
}

/// Lets the request and the press meet with so many answers of the store in between: of
/// all that is before it, if the press comes first.
fn meet(world: &mut World, request: nostr::Event, press: Command, first: bool, steps: usize) {
    let anna = 0;
    world.store_is_stuck(anna, true);
    let mut press = Some(press);
    if first {
        world.command(anna, press.take().unwrap());
    }
    world.deliver(request);
    world.settle();
    for _ in 0..steps {
        if world.is_storing(anna) {
            world.step_store(anna);
            world.settle();
        }
    }
    if let Some(press) = press {
        world.command(anna, press);
    }
    world.store_is_stuck(anna, false);
    world.settle();
}

/// The person goes before the request is done: then nothing is done for them.
#[test]
fn grp_071_who_is_gone_when_the_store_answers_changes_nothing() {
    for gone in ["asker", "asker's contact", "target's contact"] {
        for first in [true, false] {
            for steps in 0..6 {
                let (mut world, anna, group) = phantoms();
                let press = match gone {
                    "asker" => Command::RemoveMember {
                        group: group.clone(),
                        member: id("ben"),
                    },
                    "asker's contact" => Command::DeleteContact { id: id("ben") },
                    _ => Command::DeleteContact { id: id("dora") },
                };
                let add = json!({"action": "add_member", "target": id("dora")});
                let request = asks(&world, &group, add);
                // The third answer is that of the look for the history, and after that
                // the change is on its way to the store before the press is.
                let before = !first && steps >= 3;
                meet(&mut world, request, press, first, steps);
                world.wait(600_000);
                let at = format!("{gone} {first} {steps}");
                let heard = answers(&world);
                for _ in 0..2 {
                    let (name, admin, members) = face(&world, anna, &group).unwrap();
                    assert_eq!((name, admin), ("Harbour".into(), id("anna")), "{at}");
                    let added = members.contains(&id("dora"));
                    assert_eq!(added, before, "{at}");
                    assert_eq!(members.contains(&id("ben")), gone != "asker", "{at}");
                    world.restart(anna);
                    world.settle();
                }
                assert!(heard.len() <= 1, "{at}: {heard:?}");
                if gone != "asker's contact" {
                    assert_eq!(heard.len(), 1, "{at}");
                }
                if gone == "asker's contact" && first {
                    assert!(heard.is_empty(), "{at}: {heard:?}");
                }
                if first {
                    assert!(!heard.contains(&"ok".into()), "{at}");
                }
            }
        }
    }
}

/// An answer that no relay had yet does not go to someone who was deleted.
#[test]
fn grp_071_del_020_no_answer_goes_to_a_deleted_contact() {
    let (mut world, anna, group) = phantoms();
    world.relays[0].refuses_for = Some("ben".into());
    let rename = json!({"action": "rename", "name": "Mine", "asked": false});
    let request = asks(&world, &group, rename);
    world.deliver(request);
    world.settle();
    world.command(anna, Command::DeleteContact { id: id("ben") });
    world.settle();
    world.relays[0].refuses_for = None;
    world.wait(3_600_000);
    assert!(answers(&world).is_empty());
}

/// The name that the person types in the same moment stays, whichever comes first.
#[test]
fn grp_072_a_rename_in_the_same_moment_is_the_persons() {
    for asked in [true, false] {
        for first in [true, false] {
            for steps in 0..5 {
                let (mut world, anna, _) = phantoms();
                let ben = world.device("ben");
                world.settle();
                world.changes(anna);
                world.command(anna, Command::NewTask { contact: id("ben") });
                world.settle();
                let task = world.added(anna);
                world.wait(5_000);
                // The same millisecond on both clocks.
                let rename = json!({"action": "rename", "name": "Roof", "asked": asked});
                let request = asks(&world, &task, rename);
                let mine = Command::Rename {
                    chat: task.clone(),
                    name: "Mine".into(),
                };
                meet(&mut world, request, mine, first, steps);
                for _ in 0..2 {
                    for device in [anna, ben] {
                        let name = face(&world, device, &task).unwrap().0;
                        assert_eq!(name, "Mine", "{asked} {first} {steps}");
                        world.restart(device);
                        world.settle();
                    }
                    world.replay(0);
                }
                assert_eq!(answers(&world).len(), 1, "{asked} {first} {steps}");
            }
        }
    }
}

/// What the person asked for is their choice, also if the task had that name already.
#[test]
fn grp_072_an_asked_name_is_chosen_also_if_it_is_the_same() {
    let (mut world, anna, _) = phantoms();
    world.changes(anna);
    world.command(anna, Command::NewTask { contact: id("ben") });
    world.settle();
    let task = world.added(anna);
    let rename = |name: &str, asked| json!({"action": "rename", "name": name, "asked": asked});
    assert_eq!(
        status(ask(&mut world, "ben", &task, 1, rename("Roof", false))),
        "ok"
    );
    assert_eq!(
        status(ask(&mut world, "ben", &task, 2, rename("Roof", true))),
        "ok"
    );
    assert_eq!(
        status(ask(&mut world, "ben", &task, 3, rename("Other", false))),
        "refused"
    );
    assert_eq!(face(&world, anna, &task).unwrap().0, "Roof");
}

/// Twice while the store has not answered to the first, and too old by the time that the
/// store is done with what came before.
#[test]
fn grp_074_twice_or_too_late_while_the_store_is_busy() {
    for waits in [1_000, 121_000] {
        let (mut world, anna, group) = phantoms();
        let add = json!({"action": "add_member", "target": "dora"});
        let first = asks(&world, &group, add.clone());
        world.sleep(1);
        // The same request in another envelope.
        let second = asks(&world, &group, add);
        world.store_is_stuck(anna, true);
        let name = "Pier".to_owned();
        world.command(
            anna,
            Command::Rename {
                chat: group.clone(),
                name,
            },
        );
        for event in [&first, &second, &first] {
            world.deliver(event.clone());
        }
        world.settle();
        world.sleep(waits);
        world.store_is_stuck(anna, false);
        world.settle();
        let in_time = waits < 120_000;
        let members = face(&world, anna, &group).unwrap().2;
        assert_eq!(members.contains(&id("dora")), in_time);
        assert_eq!(answers(&world), vec!["ok"; usize::from(in_time)]);
        assert!(world.sql(anna, "SELECT 1 FROM unread", &[]).is_empty());
    }
}

/// The store fails: the phantom hears that, and nothing has changed.
#[test]
fn grp_070_a_request_that_cannot_be_saved_is_answered_as_failed() {
    // How many answers there are before the one that fails: to the look for the envelope
    // and the note that it was read, and for a new member to the look for the history.
    for (request, steps) in [
        (json!({"action": "add_member", "target": "dora"}), 2),
        (json!({"action": "add_member", "target": "dora"}), 3),
        (json!({"action": "remove_member", "target": "ben"}), 2),
        (
            json!({"action": "rename", "name": "Pier", "asked": true}),
            2,
        ),
    ] {
        let (mut world, anna, group) = phantoms();
        let before = face(&world, anna, &group);
        world.sleep(1_000);
        world.store_is_stuck(anna, true);
        let request = asks(&world, &group, request);
        world.deliver(request);
        world.settle();
        for _ in 0..steps {
            world.step_store(anna);
            world.settle();
        }
        world.fail_store(anna);
        world.store_is_stuck(anna, false);
        world.settle();
        assert_eq!(answers(&world), ["error"]);
        assert_eq!(face(&world, anna, &group), before);
        // And the group is not stuck.
        let name = "Lighthouse".to_owned();
        world.command(
            anna,
            Command::Rename {
                chat: group.clone(),
                name,
            },
        );
        world.settle();
        assert_eq!(face(&world, anna, &group).unwrap().0, "Lighthouse");
    }
}

/// The contact goes while its request is being done.
#[test]
fn grp_071_a_request_of_someone_who_goes_is_not_answered_with_a_change() {
    for steps in 0..4 {
        let (mut world, anna, group) = phantoms();
        world.store_is_stuck(anna, true);
        let content = json!({"type": "phantomchat-group-request", "t": "request",
            "requestId": "1", "groupId": group, "action": "add_member", "target": "dora"});
        let tags: [&[&str]; 2] = [&["phantomchat-group-request", "1"], &["control", "true"]];
        world.deliver(by_hand(
            "ben",
            "anna",
            &content.to_string(),
            &tags,
            world.now(),
        ));
        world.settle();
        for _ in 0..steps {
            if world.is_storing(anna) {
                world.step_store(anna);
            }
        }
        world.command(
            anna,
            Command::DeleteGroup {
                group: group.clone(),
            },
        );
        world.command(anna, Command::DeleteContact { id: id("dora") });
        world.store_is_stuck(anna, false);
        world.settle();
        world.restart(anna);
        world.settle();
        assert!(world.chat(anna, &group).is_none());
        assert!(world.row(anna, "dora").is_none());
        assert!(world.tables_with(anna, "Harbour").is_empty());
    }
}
