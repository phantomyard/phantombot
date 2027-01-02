//! `deletes.md`: what is deleted is gone for good, down to the tables.
use nostr::secp256k1::rand::{rngs::StdRng, Rng, SeedableRng};
use phantomyard_chat_core::records::{Contact, Entry};
use phantomyard_chat_core::{Change, Command, Input, Role, State};
use serde_json::{json, Value};

use crate::contacts::{attempts, name, says};
use crate::ticks::by_hand;
use crate::world::{id, World};

fn delete_chat(chat: &str) -> Command {
    Command::DeleteChat { chat: id(chat) }
}

fn delete_contact(who: &str) -> Command {
    Command::DeleteContact { id: id(who) }
}

fn delete(ids: &[&str], for_everyone: bool) -> Command {
    Command::DeleteMessages {
        ids: ids.iter().map(|id| id.to_string()).collect(),
        for_everyone,
    }
}

/// A contact as another device has it. Times in seconds.
fn learned(who: &str, updated_at: u64, added_at: Option<u64>, name: Option<&str>) -> Input {
    let mut entry = json!({"id": id(who), "updatedAt": updated_at});
    match name {
        Some(name) => {
            entry["data"] = json!({"pubkey": id(who), "displayName": name, "addedAt": 1});
        }
        None => entry["deleted"] = true.into(),
    }
    if let Some(at) = added_at {
        entry["deliberateAddAt"] = at.into();
    }
    let contacts: Vec<Entry<Contact>> = vec![serde_json::from_value(entry).unwrap()];
    Input::Learned {
        contacts,
        groups: Vec::new(),
    }
}

fn is_contact(world: &World, device: usize, who: &str) -> bool {
    let who = id(who);
    let mut people = world.people(device).iter();
    people.any(|person| person.id == who && person.is_contact)
}

fn entry(world: &mut World, device: usize, who: &str) -> Value {
    let row = world.sql(
        device,
        "SELECT entry FROM contact WHERE id = ?1",
        &[&id(who)],
    );
    serde_json::from_str(row[0].text(0).unwrap()).unwrap()
}

/// Anna and Ben have talked, with everything that a message can have, and something of
/// Anna's is still on its way. Returns the id of Anna's first message.
fn talk(world: &mut World, anna: usize, ben: usize) -> String {
    world.settle();
    world.send(anna, "ben", "private one");
    world.settle();
    world.send(ben, "anna", "private two");
    world.settle();
    let first = world.messages(anna, "ben")[0].id.clone();
    let text = "private three".into();
    world.command(
        anna,
        Command::Edit {
            id: first.clone(),
            text,
        },
    );
    let emoji = "👍".into();
    world.command(
        ben,
        Command::React {
            id: first.clone(),
            emoji,
            on: true,
        },
    );
    world.open(anna, "ben");
    world.settle();
    // Kept for messages that are not here.
    for (tags, content) in [
        (&["phantomchat-edit", "missing"][..], "private four"),
        (&["e", "missing"][..], ""),
    ] {
        let receipt: &[&str] = &["receipt-type", "delivery"];
        let tags: Vec<&[&str]> = match content {
            "" => vec![tags, receipt],
            _ => vec![tags],
        };
        world.deliver(by_hand("ben", "anna", content, &tags, world.now()));
    }
    // And of a kind that only a later version knows.
    world.deliver(by_hand(
        "ben",
        "anna",
        r#"{"type":"later"}"#,
        &[],
        world.now(),
    ));
    world.settle();
    world.relay_goes_away(0);
    world.send(anna, "ben", "private five");
    world.settle();
    first
}

/// Where anything of Ben or of what was said is left, apart from the record of the
/// delete.
fn left(world: &mut World, device: usize) -> Vec<String> {
    let mut left = world.tables_with(device, "private");
    left.extend(world.tables_with(device, &id("ben")));
    left.retain(|table| table != "deleted");
    left
}

#[test]
fn del_001_002_a_deleted_chat_leaves_nothing_and_a_new_message_starts_a_fresh_one() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    talk(&mut world, anna, ben);
    assert!(left(&mut world, anna).len() >= 6);
    world.changes(anna);
    world.command(anna, delete_chat("ben"));
    world.settle();
    let gone = Change::Gone {
        chat: id("ben"),
        by_admin: false,
    };
    assert!(world.changes(anna).contains(&gone));
    // DEL-029: he is still a contact.
    assert_eq!(left(&mut world, anna), ["contact"]);
    assert!(is_contact(&world, anna, "ben"));
    assert!(world.row(anna, "ben").is_none());
    let sent = world.relays[0].events.len();
    world.relay_comes_back(0);
    for forgets in [false, true] {
        world.replay(0);
        world.wait(60_000);
        assert_eq!(left(&mut world, anna), ["contact"]);
        // Also without the note that it has seen these envelopes.
        if forgets {
            world.sql(anna, "DELETE FROM handled", &[]);
            world.replay(0);
            world.wait(60_000);
        }
        assert!(world.tables_with(anna, "private").is_empty());
        assert!(world.row(anna, "ben").is_none());
        world.restart(anna);
        world.settle();
    }
    // What was still on its way never went out. Ben has no more than before.
    assert_eq!(world.relays[0].events.len(), sent);
    assert_eq!(world.stored(ben, &id("anna")).len(), 2);
    world.send(ben, "anna", "really new");
    world.settle();
    assert_eq!(world.stored(anna, &id("ben")), ["really new"]);
    assert_eq!(world.row(anna, "ben").unwrap().unread, 1);
}

/// A relay that wants a sign-in has the packet, and another has taken it.
#[test]
fn del_001_nothing_of_a_deleted_chat_goes_out_after_a_late_sign_in() {
    let mut world = World::with_relays(2);
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.wait(5_000);
    for relay in 0..2 {
        world.relays[relay].refuses = true;
    }
    world.send(anna, "ben", "private");
    world.settle();
    world.command(anna, delete_chat("ben"));
    world.settle();
    for relay in 0..2 {
        world.relays[relay].refuses = false;
        world.asks_for_sign_in(relay);
    }
    world.wait(3_600_000);
    assert!(world.stored(ben, &id("anna")).is_empty());
    assert!(world.relays.iter().all(|relay| relay.events.is_empty()));
}

#[test]
fn del_004_006_without_a_record_nothing_is_wiped_and_the_person_hears_it() {
    for command in [delete_chat as fn(&str) -> Command, delete_contact] {
        let mut world = World::new();
        let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
        let message = talk(&mut world, anna, ben);
        let before = world.tables(anna);
        world.changes(anna);
        for command in [command("ben"), delete(&[&message], false)] {
            // Nothing can be written but the record, or only the record not.
            for trigger in ["BEFORE INSERT ON deleted", "BEFORE DELETE ON message"] {
                let fail = format!(
                    "CREATE TRIGGER broken {trigger} BEGIN SELECT RAISE(ABORT, 'broken'); END"
                );
                world.sql(anna, fail.leak(), &[]);
                world.command(anna, clone(&command));
                world.settle();
                world.sql(anna, "DROP TRIGGER broken", &[]);
                assert_eq!(world.failures(anna).len(), 1, "{trigger}");
                assert_eq!(world.tables(anna), before);
                assert_eq!(world.messages(anna, "ben").len(), 3);
                assert!(is_contact(&world, anna, "ben"));
            }
        }
        // It still goes out, and still comes in.
        world.relay_comes_back(0);
        world.wait(1_000);
        assert_eq!(world.stored(ben, &id("anna")).len(), 3);
        world.command(anna, command("ben"));
        world.settle();
        assert!(world.failures(anna).is_empty());
        assert!(world.stored(anna, &id("ben")).is_empty());
    }
}

fn clone(command: &Command) -> Command {
    match command {
        Command::DeleteChat { chat } => Command::DeleteChat { chat: chat.clone() },
        Command::DeleteContact { id } => Command::DeleteContact { id: id.clone() },
        Command::DeleteMessages { ids, for_everyone } => Command::DeleteMessages {
            ids: ids.clone(),
            for_everyone: *for_everyone,
        },
        _ => unreachable!(),
    }
}

#[test]
fn del_006_not_finding_what_to_delete_is_a_failure() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    world.changes(anna);
    for command in [
        delete_chat("kai"),
        delete_contact("kai"),
        delete(&["ab"], false),
        delete(&["ab"], true),
        delete(&[], false),
    ] {
        world.command(anna, command);
        world.settle();
        assert_eq!(world.failures(anna).len(), 1);
    }
    assert!(world.sql(anna, "SELECT 1 FROM deleted", &[]).is_empty());
}

#[test]
fn del_008_a_chat_without_a_contact_can_be_deleted() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.send(ben, "anna", "private");
    world.settle();
    world.sql(anna, "DELETE FROM contact", &[]);
    world.sql(anna, "DELETE FROM chat", &[]);
    world.restart(anna);
    world.settle();
    assert!(world.row(anna, "ben").is_some());
    world.command(anna, delete_chat("ben"));
    world.settle();
    for _ in 0..2 {
        assert!(world.row(anna, "ben").is_none());
        assert!(left(&mut world, anna).is_empty());
        world.restart(anna);
        world.settle();
    }
}

#[test]
fn del_009_the_list_repairs_itself_and_a_failed_read_takes_nothing_away() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.send(ben, "anna", "Hello");
    world.settle();
    let group = world.group(anna, "Harbour", &["ben"]);
    world.sql(anna, "DELETE FROM chat", &[]);
    world.restart(anna);
    world.settle();
    assert!(world.row(anna, "ben").is_some() && world.chat(anna, &group).is_some());
    // A read that fails shows an error and no empty list.
    world.restart(anna);
    world.store_fails(anna, 1);
    world.give(anna, Input::Start);
    world.settle();
    assert_eq!(world.sql(anna, "SELECT 1 FROM chat", &[]).len(), 2);
    world.restart(anna);
    world.settle();
    assert_eq!(world.list(anna).len(), 2);
    world.command(anna, delete_contact("ben"));
    world.settle();
    world.restart(anna);
    world.settle();
    assert_eq!(world.list(anna), [&*group]);
}

#[test]
fn del_020_021_a_deleted_contact_is_gone_and_blocked() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    world.knows(anna, "ben", Some(Role::Phantom));
    let shared = world.group(anna, "Harbour", &["ben", "carl"]);
    talk(&mut world, anna, ben);
    world.command(anna, delete_contact("ben"));
    world.settle();
    assert!(!is_contact(&world, anna, "ben"));
    // He is still in the group, and only there.
    let mut all = left(&mut world, anna);
    all.retain(|table| table != "group_chat");
    assert_eq!(all, ["contact"]);
    assert_eq!(
        entry(&mut world, anna, "ben"),
        json!({"id": id("ben"), "updatedAt": world.now() / 1000, "deleted": true})
    );
    let kind = world.sql(
        anna,
        "SELECT 1 FROM contact WHERE kind IS NOT NULL OR name_typed",
        &[],
    );
    assert!(kind.is_empty());
    world.relay_comes_back(0);
    world.wait(1_000);
    world.changes(anna);
    let counts = |world: &mut World| {
        ["message", "chat", "reaction", "early", "outgoing"].map(|table| {
            let count = format!("SELECT 1 FROM {table}").leak();
            world.sql(anna, count, &[]).len()
        })
    };
    let before = counts(&mut world);
    let own = format!("{}{:032x}", id("ben"), 7);
    for group in [&own, &shared] {
        for event in attempts(&world, "ben", group) {
            world.deliver(event);
        }
        world.settle();
        // One change to the shared group waits: he may be its admin by now.
        let waiting = world.sql(anna, "SELECT 1 FROM unread", &[]).len();
        assert_eq!(waiting, usize::from(*group == shared));
    }
    world.write(ben, &shared, "in the shared group");
    for _ in 0..2 {
        world.settle();
        assert_eq!(counts(&mut world), before);
        assert!(world.stored(anna, &shared).is_empty());
        let chat = world.chat(anna, &shared).unwrap().group.clone().unwrap();
        assert_eq!(chat.name.as_deref(), Some("Harbour"));
        assert!(world.row(anna, "ben").is_none());
        world.restart(anna);
    }
}

#[test]
fn del_022_only_adding_them_on_purpose_brings_them_back() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    world.send(ben, "anna", "old");
    world.settle();
    world.command(anna, delete_contact("ben"));
    world.settle();
    let now = world.now() / 1000;
    // Sync data with a later date, also with an older time of adding.
    world.give(anna, learned("ben", now + 500, None, Some("Ben")));
    world.give(anna, learned("ben", now + 500, Some(now), Some("Ben")));
    world.settle();
    world.replay(0);
    world.settle();
    world.restart(anna);
    world.settle();
    assert!(!is_contact(&world, anna, "ben"));
    // By hand on another device.
    world.give(anna, learned("ben", now + 1, Some(now + 1), Some("Ben")));
    world.settle();
    assert!(is_contact(&world, anna, "ben"));
    // By hand here, in the same second as another delete.
    world.command(anna, delete_contact("ben"));
    world.knows(anna, "ben", None);
    assert!(is_contact(&world, anna, "ben"));
    let entry = entry(&mut world, anna, "ben");
    assert!(entry["deliberateAddAt"].as_u64() > Some(now + 1), "{entry}");
    world.wait(10_000);
    world.send(ben, "anna", "new");
    world.settle();
    assert_eq!(world.stored(anna, &id("ben")), ["new"]);
}

#[test]
fn del_023_adding_again_is_all_or_nothing() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    world.command(anna, delete_contact("ben"));
    world.settle();
    let before = world.tables(anna);
    world.changes(anna);
    world.store_fails(anna, 1);
    world.knows(anna, "ben", None);
    assert_eq!(world.failures(anna).len(), 1);
    assert_eq!(world.tables(anna), before);
    world.send(ben, "anna", "Hello");
    world.settle();
    assert!(!is_contact(&world, anna, "ben"));
    assert!(world.stored(anna, &id("ben")).is_empty());
}

/// There is no cleanup apart: the block and the wipe are one step. So one that fails is
/// tested by DEL-004, and here that nothing is left to do that could hit the new one.
#[test]
fn del_024_028_a_contact_that_was_added_again_keeps_everything() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    world.store_fails(anna, 1);
    world.command(anna, delete_contact("ben"));
    world.command(anna, delete_contact("ben"));
    world.knows(anna, "ben", None);
    world.wait(5_000);
    world.send(ben, "anna", "new");
    world.settle();
    for _ in 0..3 {
        world.restart(anna);
        world.wait(600_000);
        assert!(is_contact(&world, anna, "ben"));
        assert_eq!(world.stored(anna, &id("ben")), ["new"]);
    }
}

#[test]
fn del_026_a_delete_from_another_device_removes_everything_here_too() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    talk(&mut world, anna, ben);
    world.changes(anna);
    let now = world.now() / 1000;
    world.give(anna, learned("ben", now, None, None));
    world.settle();
    for _ in 0..2 {
        assert!(!is_contact(&world, anna, "ben"));
        assert!(world.row(anna, "ben").is_none());
        assert_eq!(left(&mut world, anna), ["contact"]);
        world.restart(anna);
        world.settle();
    }
    world.relay_comes_back(0);
    world.wait(3_600_000);
    assert_eq!(world.stored(ben, &id("anna")).len(), 2);
}

#[test]
fn del_040_041_missing_is_not_deleted_and_an_old_record_still_counts() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    // Nothing, and someone else.
    let nothing = Input::Learned {
        contacts: Vec::new(),
        groups: Vec::new(),
    };
    world.give(anna, nothing);
    world.give(anna, learned("kai", 5, None, Some("Kai")));
    world.settle();
    for who in ["ben", "carl", "dora", "kai"] {
        assert!(is_contact(&world, anna, who));
    }
    // Years old, and later than when she was added without a word of a person.
    world.give(anna, learned("kai", 6, None, None));
    world.settle();
    world.sleep(3 * 365 * 24 * 3_600_000);
    world.restart(anna);
    world.give(anna, learned("kai", 7, None, Some("Kai")));
    world.settle();
    assert!(!is_contact(&world, anna, "kai"));
    assert_eq!(entry(&mut world, anna, "kai")["updatedAt"], 6);
}

#[test]
fn del_042_043_in_the_same_second_and_in_any_order_the_delete_wins() {
    for at in [1_000, 1_798_761_600] {
        let add = || learned("kai", at, Some(at), Some("Kai"));
        let gone = || learned("kai", at, None, None);
        let old = || learned("kai", at - 10, Some(at - 10), Some("Kai"));
        for order in [
            vec![add(), gone()],
            vec![gone(), add()],
            // A device that never had the contact.
            vec![gone(), old(), add()],
            vec![old(), gone(), add(), gone()],
        ] {
            let mut world = World::new();
            let anna = world.device("anna");
            world.settle();
            for input in order {
                world.give(anna, input);
                world.settle();
            }
            world.restart(anna);
            world.settle();
            assert!(!is_contact(&world, anna, "kai"));
            let deleted = json!({"id": id("kai"), "updatedAt": at, "deleted": true});
            assert_eq!(entry(&mut world, anna, "kai"), deleted);
        }
    }
}

#[test]
fn del_047_a_date_moves_only_when_something_changed() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    world.knows(anna, "ben", Some(Role::Human));
    let before = entry(&mut world, anna, "ben");
    world.wait(100_000);
    world.knows(anna, "ben", Some(Role::Human));
    let name = || "ben".to_owned();
    world.command(
        anna,
        Command::Rename {
            chat: id("ben"),
            name: name(),
        },
    );
    world.settle();
    assert_eq!(entry(&mut world, anna, "ben"), before);
    world.command(
        anna,
        Command::Rename {
            chat: id("ben"),
            name: "Benny".into(),
        },
    );
    world.settle();
    let after = entry(&mut world, anna, "ben");
    assert_eq!(after["updatedAt"], world.now() / 1000);
    // As `sync-format.md` has it, and ready for the record.
    let contact = json!({"pubkey": id("ben"), "displayName": "Benny", "addedAt": 1});
    assert_eq!(
        after,
        json!({"id": id("ben"), "updatedAt": world.now() / 1000, "data": contact})
    );
}

#[test]
fn del_080_a_deleted_message_is_gone_everywhere_and_stays_gone() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    let message = talk(&mut world, anna, ben);
    world.relay_comes_back(0);
    world.wait(1_000);
    let ids: Vec<String> = world
        .messages(anna, "ben")
        .iter()
        .map(|m| m.id.clone())
        .collect();
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    world.answer(ben, "anna", "an answer", Some(&message));
    world.settle();
    world.changes(anna);
    world.command(anna, delete(&ids, false));
    world.settle();
    assert_eq!(world.shown(anna, "ben"), ["an answer"]);
    assert!(world.messages(anna, "ben")[0].quote.is_none());
    for _ in 0..2 {
        let last = world.row(anna, "ben").unwrap().last.clone().unwrap();
        assert_eq!(last.text, "an answer");
        assert_eq!(world.stored(anna, &id("ben")), ["an answer"]);
        let here = world.tables_with(anna, "private");
        // Of a message that never came, and so was not deleted.
        assert_eq!(here, ["early"]);
        world.sql(anna, "DELETE FROM handled", &[]);
        world.replay(0);
        world.settle();
        world.restart(anna);
        world.settle();
    }
    // Ben keeps his.
    assert_eq!(world.stored(ben, &id("anna")).len(), 4);
}

#[test]
fn del_080_a_message_that_was_still_waiting_does_not_go_out_any_more() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    world.relay_goes_away(0);
    world.send(anna, "ben", "private");
    world.settle();
    let message = world.messages(anna, "ben")[0].id.clone();
    world.command(anna, delete(&[&message], false));
    world.settle();
    assert!(world.tables_with(anna, "private").is_empty());
    world.relay_comes_back(0);
    world.wait(3_600_000);
    assert!(world.stored(ben, &id("anna")).is_empty());
}

#[test]
fn del_081_delete_for_everyone_reaches_the_other_side_and_the_own_devices() {
    for offline in [false, true] {
        let mut world = World::new();
        let [anna, laptop, ben] = ["anna", "anna", "ben"].map(|name| world.device(name));
        world.settle();
        world.open(anna, "ben");
        world.send(anna, "ben", "private one");
        world.send(anna, "ben", r#"{"type":"text","content":"private two"}"#);
        world.send(ben, "anna", "private three");
        world.send(anna, "ben", "stays");
        world.settle();
        world.open(ben, "anna");
        world.settle();
        if offline {
            world.relay_goes_away(0);
        }
        let messages = world.messages(anna, "ben");
        let stays = |m: &&&phantomyard_chat_core::Message| m.text != "stays";
        let ids: Vec<String> = messages
            .iter()
            .filter(stays)
            .map(|m| m.id.clone())
            .collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        world.command(anna, delete(&ids, true));
        world.settle();
        if offline {
            // It goes out also when the chat is deleted, and after a restart.
            world.command(anna, delete_chat("ben"));
            world.settle();
            world.restart(anna);
            world.relay_comes_back(0);
        }
        world.wait(60_000);
        for device in [anna, laptop, ben] {
            let left = world.tables_with(device, "private");
            assert!(left.is_empty(), "{device} {offline} {left:?}");
        }
        assert_eq!(world.stored(ben, &id("anna")), ["stays"]);
        assert_eq!(world.shown(ben, "anna"), ["stays"]);
        // A delete that comes again, or first, does the same.
        world.sql(ben, "DELETE FROM handled", &[]);
        world.sql(ben, "DELETE FROM deleted", &[]);
        world.replay(0);
        world.settle();
        world.sql(ben, "DELETE FROM handled", &[]);
        world.replay(0);
        world.settle();
        assert_eq!(world.stored(ben, &id("anna")), ["stays"]);
    }
}

/// A phantom knows a text in an envelope by the id in there.
#[test]
fn del_081_a_phantom_hears_the_id_it_knows() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    world.send(anna, "ben", r#"{"type":"text","content":"a password"}"#);
    world.settle();
    let message = world.messages(anna, "ben")[0].clone();
    world.command(anna, delete(&[&message.id], true));
    world.settle();
    let keys = crate::world::keys("ben");
    let heard = world.relays[0].events.iter();
    let heard =
        heard.filter_map(|e| phantomyard_chat_protocol::crypto::unwrap_nip17(e, &keys).ok());
    let notice = heard.last().unwrap();
    let content: Value = serde_json::from_str(&notice.content).unwrap();
    assert_eq!(content["type"], "delete-notification");
    assert_eq!(
        content["eventIds"],
        json!([message.id, message.written_at.to_string()])
    );
}

/// Nobody deletes in a chat they are not in.
#[test]
fn del_081_a_delete_counts_only_in_its_own_chat() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    world.send(anna, "ben", "Hello");
    world.settle();
    let message = world.messages(anna, "ben")[0].id.clone();
    let notice = json!({"type": "delete-notification", "eventIds": [message, "missing"]});
    world.deliver(by_hand(
        "carl",
        "ben",
        &notice.to_string(),
        &[],
        world.now(),
    ));
    world.deliver(by_hand(
        "carl",
        "anna",
        &notice.to_string(),
        &[],
        world.now() + 1,
    ));
    world.settle();
    assert_eq!(world.stored(anna, &id("ben")), ["Hello"]);
    assert_eq!(world.stored(ben, &id("anna")), ["Hello"]);
    assert_eq!(world.messages(anna, "ben")[0].state, Some(State::Delivered));
}

/// The store fails while it saves a message that is dated ahead, and does it again after
/// the delete.
#[test]
fn del_005_020_a_write_that_is_repeated_does_not_bring_anything_back() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    let group = world.group(anna, "Harbour", &["ben", "carl"]);
    let ahead = world.now() + 50_000;
    let react = json!({"type": "reaction", "targetEventId": "missing", "emoji": "👍",
        "removed": false});
    let in_group = crate::groups::text("carl", "anna", &group, "private", ahead);
    let direct = by_hand("ben", "anna", "private", &[], ahead);
    let edit = by_hand(
        "ben",
        "anna",
        "private",
        &[&["phantomchat-edit", "x"]],
        ahead,
    );
    let react = by_hand("ben", "anna", &react.to_string(), &[], ahead);
    world.store_is_stuck(anna, true);
    for event in [direct, in_group, edit, react] {
        world.deliver(event);
    }
    world.settle();
    for _ in 0..4 {
        world.step_store(anna);
    }
    world.settle();
    for _ in 0..4 {
        world.fail_store(anna);
    }
    world.store_is_stuck(anna, false);
    world.command(anna, delete_contact("ben"));
    world.command(anna, Command::DeleteGroup { group });
    world.settle();
    world.wait(600_000);
    for table in ["message", "early", "reaction", "chat"] {
        let select = format!("SELECT * FROM {table}").leak();
        assert_eq!(world.sql(anna, select, &[]), [], "{table}");
    }
}

/// Nothing of what `who` said about themselves is stored or known any more: when they
/// are added and no relay answers, they have no name.
fn has_no_name(world: &mut World, device: usize, who: &str, at: &str) {
    assert!(world.tables_with(device, "Captain").is_empty(), "{at}");
    for _ in 0..2 {
        world.relay_goes_away(0);
        let command = Command::AddContact {
            address: id(who),
            name: String::new(),
            role: None,
            muted: false,
        };
        world.command(device, command);
        world.settle();
        let now = name(world, device, who);
        assert!(now.starts_with("npub1"), "{at}: {now}");
        world.restart(device);
        world.settle();
    }
}

/// What a contact says about themselves crosses the delete, in every order the store can
/// have, and the store may fail at it.
#[test]
fn del_020_022_a_name_that_crosses_the_delete_does_not_come_back() {
    for (first, fails) in [(false, false), (true, false), (true, true)] {
        for steps in 0..3 {
            let mut world = World::new();
            let anna = world.device("anna");
            world.settle();
            world.store_is_stuck(anna, true);
            if first {
                says(&mut world, "ben", "Captain", true);
                world.settle();
            }
            if fails {
                world.fail_store(anna);
            }
            world.command(anna, delete_contact("ben"));
            for _ in 0..steps {
                if world.is_storing(anna) {
                    world.step_store(anna);
                }
            }
            if !first {
                says(&mut world, "ben", "Captain", true);
                world.settle();
            }
            world.store_is_stuck(anna, false);
            world.wait(600_000);
            let at = format!("{first} {fails} {steps}");
            assert!(!is_contact(&world, anna, "ben"), "{at}");
            has_no_name(&mut world, anna, "ben", &at);
        }
    }
}

/// Kai is no contact of Anna, and has a name as long as there is a group with both.
#[test]
fn del_020_060_who_is_in_no_group_with_us_any_more_has_no_name_here() {
    for (end, fails) in (0..4).flat_map(|end| [(end, false), (end, true)]) {
        let mut world = World::new();
        let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
        world.settle();
        world.knows(ben, "kai", None);
        let groups = ["Harbour", "Pier"].map(|n| world.group(ben, n, &["anna", "kai"]));
        world.wait(5_000);
        says(&mut world, "kai", "Kai", false);
        world.settle();
        assert_eq!(name(&world, anna, "kai"), "Kai");
        let tick: [&[&str]; 2] = [&["e", "missing"], &["receipt-type", "delivery"]];
        world.deliver(by_hand("kai", "anna", "", &tick, world.now()));
        // A new name, for which the store has no room until both groups are gone.
        world.wait(2_000);
        world.store_is_stuck(anna, fails);
        says(&mut world, "kai", "Captain", false);
        world.settle();
        if fails {
            world.fail_store(anna);
            world.store_is_stuck(anna, false);
        }
        for (left, group) in [(1, &groups[0]), (0, &groups[1])] {
            let group = group.clone();
            let member = id("kai");
            match end {
                0 => world.command(ben, Command::RemoveMember { group, member }),
                1 => world.command(ben, Command::DeleteGroup { group }),
                2 => world.command(anna, Command::LeaveGroup { group }),
                _ => {
                    let leaves = json!({"type": "group_leave"});
                    let now = world.now();
                    world.deliver(crate::groups::control("kai", "anna", &group, leaves, now));
                }
            }
            world.settle();
            let there = world.sql(anna, "SELECT 1 FROM profile", &[]).len();
            assert_eq!(there, left, "{end} {fails}");
            // They may turn out to have been there, so their ticks stay for 30 days.
            world.restart(anna);
            world.wait(31 * 24 * 3_600_000);
            world.restart(anna);
            world.settle();
            let ticks = world.sql(anna, "SELECT 1 FROM early", &[]).len();
            assert_eq!(ticks, left, "{end} {fails}");
        }
        world.wait(600_000);
        has_no_name(&mut world, anna, "kai", &format!("{end} {fails}"));
    }
}

/// Also what is kept for a message, or for a version, that is not here yet.
#[test]
fn del_020_what_waits_and_is_saved_again_after_the_delete_does_not_stay() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    let tick: [&[&str]; 2] = [&["e", "missing"], &["receipt-type", "delivery"]];
    let events = [
        by_hand("ben", "anna", "", &tick, world.now()),
        by_hand("ben", "anna", r#"{"type":"later"}"#, &[], world.now()),
    ];
    world.store_is_stuck(anna, true);
    for event in events {
        world.deliver(event);
    }
    world.settle();
    for _ in 0..2 {
        world.step_store(anna);
    }
    world.settle();
    for _ in 0..2 {
        world.fail_store(anna);
    }
    world.store_is_stuck(anna, false);
    world.command(anna, delete_contact("ben"));
    world.wait(600_000);
    assert_eq!(left(&mut world, anna), ["contact"]);
}

/// The store of Carl fails at what Ben writes, and does it when Carl has heard that Ben
/// was removed.
#[test]
fn del_065_grp_013_a_repeated_write_brings_no_message_of_who_was_removed() {
    for deleted in [false, true] {
        let mut world = World::new();
        let [anna, carl] = ["anna", "carl"].map(|name| world.device(name));
        world.settle();
        let group = world.group(anna, "Harbour", &["ben", "carl"]);
        world.wait(5_000);
        let now = world.now();
        world.store_is_stuck(carl, true);
        for (words, at) in [("before", now - 1_000), ("after", now + 1_000)] {
            world.deliver(crate::groups::text("ben", "carl", &group, words, at));
        }
        world.settle();
        for _ in 0..2 {
            world.step_store(carl);
        }
        world.settle();
        for _ in 0..2 {
            world.fail_store(carl);
        }
        world.store_is_stuck(carl, false);
        let gone = json!({"type": "group_remove_member", "targetPubkey": id("ben")});
        world.deliver(crate::groups::control("anna", "carl", &group, gone, now));
        world.settle();
        if deleted {
            world.command(carl, Command::DeleteContact { id: id("ben") });
        }
        world.wait(600_000);
        assert_eq!(world.stored(carl, &group), ["before"]);
        // Out of sight, in case he comes back. Not if he was deleted (DEL-020).
        let kept: &[&str] = if deleted { &[] } else { &["outside"] };
        assert_eq!(world.tables_with(carl, "after"), kept);
    }
}

/// The same for what Anna wrote on her other device: it does not wait for Ben for ever.
#[test]
fn grp_009_a_repeated_write_does_not_wait_for_who_was_removed() {
    let mut world = World::new();
    let [anna, _, other] = ["anna", "carl", "anna"].map(|name| world.device(name));
    world.settle();
    let group = world.group(anna, "Harbour", &["ben", "carl"]);
    world.wait(5_000);
    world.store_is_stuck(other, true);
    world.write(anna, &group, "Hello");
    world.settle();
    world.step_store(other);
    world.settle();
    // The ticks are there too.
    while world.is_storing(other) {
        world.fail_store(other);
    }
    assert!(world.stored(other, &group).is_empty());
    let member = id("ben");
    world.command(anna, Command::RemoveMember { group, member });
    world.settle();
    world.store_is_stuck(other, false);
    world.wait(600_000);
    for device in [anna, other] {
        let state = world.sql(device, "SELECT state FROM message", &[]);
        assert_eq!(state[0].integer(0), Ok(State::Delivered as i64));
        let waits = "SELECT 1 FROM awaits WHERE reader = ?1";
        assert!(world.sql(device, waits, &[&id("ben")]).is_empty());
    }
}

/// Press, store and relays in any order: what was deleted is never back, and what was
/// written after it is there.
#[test]
fn del_001_005_020_deletes_hold_in_any_order_of_things() {
    std::thread::scope(|scope| {
        for first in 0..4 {
            scope.spawn(move || (first..60).step_by(4).for_each(deletes_hold));
        }
    });
}

fn deletes_hold(seed: u64) {
    {
        let mut random = StdRng::seed_from_u64(seed);
        let mut world = World::new();
        let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
        world.settle();
        world.relays[0].doubles = true;
        for n in 0..30 {
            match random.gen_range(0..9) {
                0 | 1 => world.send(anna, "ben", &format!("private {n}")),
                2 | 3 => world.send(ben, "anna", &format!("private {n}")),
                4 => world.store_fails(anna, random.gen_range(1..3)),
                5 => world.replay(0),
                6 => world.open(anna, "ben"),
                _ => {}
            }
            for _ in 0..random.gen_range(0..12) {
                world.step();
            }
            world.sleep(random.gen_range(0..3_000));
        }
        world.store_fails(anna, 0);
        let blocks = seed.is_multiple_of(2);
        let command = if blocks { delete_contact } else { delete_chat };
        world.command(anna, command("ben"));
        for _ in 0..random.gen_range(0..20) {
            world.step();
        }
        world.wait(600_000);
        world.sql(anna, "DELETE FROM handled", &[]);
        world.replay(0);
        world.restart(anna);
        world.wait(600_000);
        assert!(world.stored(anna, &id("ben")).is_empty(), "{seed}");
        assert!(world.tables_with(anna, "private").is_empty(), "{seed}");
        world.send(ben, "anna", "after it");
        world.wait(600_000);
        let after = world.stored(anna, &id("ben"));
        assert_eq!(after.len(), usize::from(!blocks), "{seed}");
    }
}

/// The clock of who wrote it was ahead, so its date is after the delete.
#[test]
fn del_003_a_deleted_message_is_known_by_its_id() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    let group = world.group(anna, "Harbour", &["ben", "carl"]);
    let (now, ahead) = (world.now(), world.now() + 50_000);
    world.deliver(by_hand("ben", "anna", "private", &[], ahead));
    world.deliver(crate::groups::text(
        "carl", "anna", &group, "private", ahead,
    ));
    world.settle();
    for chat in [id("ben"), group.clone()] {
        assert_eq!(world.stored(anna, &chat), ["private"]);
    }
    world.command(anna, delete_chat("ben"));
    let all = world.sql(anna, "SELECT id FROM message WHERE chat = ?1", &[&group]);
    world.command(anna, delete(&[all[0].text(0).unwrap()], false));
    world.settle();
    let at = world.sql(anna, "SELECT max(at) FROM deleted", &[])[0].integer(0);
    assert!((now as i64..ahead as i64).contains(&at.unwrap()));
    for _ in 0..2 {
        world.sql(anna, "DELETE FROM handled", &[]);
        world.replay(0);
        world.wait(60_000);
        assert!(world.tables_with(anna, "private").is_empty());
        assert!(world.row(anna, "ben").is_none());
        assert!(world.chat(anna, &group).unwrap().last.is_none());
        world.restart(anna);
        world.settle();
    }
}

/// What no relay has yet keeps its first words in `outgoing` after an edit (README.md), but not after a
/// delete: that takes them at once, in both kinds of chat.
#[test]
fn del_081_del_082_msg_100_the_first_words_of_what_still_waits_go_at_once() {
    for in_group in [false, true] {
        for restarts in [false, true] {
            let mut world = World::new();
            let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
            world.settle();
            let chat = if in_group {
                world.group(anna, "Harbour", &["ben"])
            } else {
                id("ben")
            };
            world.settle();
            world.relay_goes_away(0);
            world.write(anna, &chat, "first words");
            world.settle();
            let row = "SELECT id FROM message WHERE text = 'first words'";
            let message = world.sql(anna, row, &[])[0].text(0).unwrap().to_owned();
            let edit = Command::Edit {
                id: message.clone(),
                text: "new words".into(),
            };
            world.command(anna, edit);
            world.settle();
            if restarts {
                world.restart(anna);
            }
            assert_eq!(world.tables_with(anna, "first words"), ["outgoing"]);
            world.command(anna, delete(&[&message], true));
            world.settle();
            for words in ["first words", "new words"] {
                assert!(world.tables_with(anna, words).is_empty(), "{in_group}");
            }
            world.relay_comes_back(0);
            world.wait(3_600_000);
            let chat = if in_group { chat } else { id("anna") };
            assert!(world.stored(ben, &chat).is_empty());
            let first = world.tables_with(ben, "first words");
            assert!(first.is_empty(), "{in_group}: {first:?}");
        }
    }
}
