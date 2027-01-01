//! Edits, answers and reactions.
use phantomyard_chat_core::{Change, Command};
use phantomyard_chat_protocol::crypto::unwrap_nip17;

use crate::direct::delete_chat;
use crate::ticks::by_hand;
use crate::world::{id, keys, World};

const HOUR: u64 = 3_600_000;

fn edit(world: &mut World, device: usize, id: &str, text: &str) {
    let (id, text) = (id.into(), text.into());
    world.command(device, Command::Edit { id, text });
}

fn react(world: &mut World, device: usize, id: &str, emoji: &str, on: bool) {
    let (id, emoji) = (id.into(), emoji.into());
    world.command(device, Command::React { id, emoji, on });
}

fn first(world: &World, device: usize, chat: &str) -> String {
    world.messages(device, chat)[0].id.clone()
}

/// Every reaction on the first message, with who made it.
fn reactions(world: &World, device: usize, chat: &str) -> Vec<(String, String)> {
    let message = world.messages(device, chat)[0];
    let all = message.reactions.iter();
    all.map(|r| (r.emoji.clone(), r.sender.clone())).collect()
}

#[test]
fn msg_100_everyone_sees_the_new_text() {
    for offline in [false, true] {
        let mut world = World::new();
        let [anna, laptop, ben] = ["anna", "anna", "ben"].map(|name| world.device(name));
        world.open(anna, "ben");
        world.send(anna, "ben", "Hello");
        world.send(ben, "anna", "Hi");
        world.settle();
        let message = first(&world, anna, "ben");
        if offline {
            world.relay_goes_away(0);
        }
        world.wait(1);
        edit(&mut world, anna, &message, "Goodbye");
        world.settle();
        assert_eq!(world.shown(anna, "ben"), ["Goodbye", "Hi"]);
        if offline {
            world.restart(anna);
            world.relay_comes_back(0);
        }
        world.wait(1_000);
        for (device, chat) in [(anna, "ben"), (laptop, "ben"), (ben, "anna")] {
            world.open(device, chat);
            world.settle();
            assert_eq!(world.shown(device, chat), ["Goodbye", "Hi"]);
            assert!(world.messages(device, chat)[0].edited_at.is_some());
        }
    }
}

#[test]
fn msg_100_the_newest_edit_wins_in_every_order() {
    let mut world = World::new();
    let ben = world.device("ben");
    let now = world.now();
    let text = by_hand("anna", "ben", "first", &[], now);
    world.deliver(text);
    world.settle();
    let message = first(&world, ben, "anna");
    let tag: [&[&str]; 1] = [&["phantomchat-edit", &message]];
    let edits = [(2, "second"), (3, "third")].map(|(after, text)| {
        let content = serde_json::json!({"type": "text", "content": text, "id": message});
        by_hand("anna", "ben", &content.to_string(), &tag, now + after)
    });
    // On this device the message is there first, on the other the edits are.
    let other = world.device("ben");
    world.sql(other, "DELETE FROM handled", &[]);
    for event in edits.iter().rev() {
        world.deliver(event.clone());
    }
    world.settle();
    world.relays[0].events.reverse();
    let late = world.device("ben");
    world.settle();
    for device in [ben, other, late] {
        world.open(device, "anna");
        world.settle();
        assert_eq!(world.shown(device, "anna"), ["third"]);
        assert!(world.sql(device, "SELECT 1 FROM early", &[]).is_empty());
    }
}

#[test]
fn msg_100_only_the_author_and_only_for_48_hours() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.open(ben, "anna");
    world.send(anna, "ben", "Hello");
    world.settle();
    let message = first(&world, anna, "ben");
    // From someone else: Ben by the app, Carl by hand, before and after the message.
    world.changes(ben);
    edit(&mut world, ben, &message, "not mine");
    world.settle();
    assert!(matches!(world.changes(ben)[..], [Change::Failed(_)]));
    let tag: [&[&str]; 1] = [&["phantomchat-edit", &message]];
    world.deliver(by_hand("carl", "ben", "from Carl", &tag, world.now() + 5));
    world.settle();
    world.relays[0].events.reverse();
    let late = world.device("ben");
    world.settle();
    for device in [ben, late] {
        assert_eq!(world.shown(device, "anna"), ["Hello"]);
    }
    world.wait(48 * HOUR + 1);
    world.changes(anna);
    edit(&mut world, anna, &message, "too late");
    let tag: [&[&str]; 1] = [&["phantomchat-edit", &message]];
    world.deliver(by_hand("anna", "ben", "too late", &tag, world.now()));
    world.settle();
    assert!(matches!(world.changes(anna)[..], [Change::Failed(_)]));
    for (device, chat) in [(anna, "ben"), (ben, "anna")] {
        assert_eq!(world.shown(device, chat), ["Hello"]);
    }
    assert!(world.sql(anna, "SELECT 1 FROM outgoing", &[]).is_empty());
}

#[test]
fn msg_100_an_edit_that_comes_before_its_message_has_the_same_48_hours() {
    for (hours, shown) in [(47, "Goodbye"), (49, "Hello")] {
        let mut world = World::new();
        let ben = world.device("ben");
        let now = world.now() - 50 * HOUR;
        let message = by_hand("anna", "ben", "Hello", &[], now);
        let id = unwrap_nip17(&message, &keys("ben")).unwrap().id;
        let tags: [&[&str]; 1] = [&["phantomchat-edit", &id]];
        world.deliver(by_hand("anna", "ben", "Goodbye", &tags, now + hours * HOUR));
        world.settle();
        world.deliver(message);
        world.settle();
        world.open(ben, "anna");
        world.settle();
        assert_eq!(world.shown(ben, "anna"), [shown], "after {hours} hours");
    }
}

#[test]
fn msg_100_an_edit_that_cannot_be_saved_says_so() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.send(anna, "ben", "Hello");
    world.wait(60_000);
    let message = first(&world, anna, "ben");
    for (text, fails) in [("new", 1), ("", 0), (&*"a".repeat(4097), 0)] {
        world.changes(anna);
        world.store_fails(anna, fails);
        edit(&mut world, anna, &message, text);
        world.settle();
        let changes = world.changes(anna);
        assert!(matches!(&changes[..], [Change::Failed(_)]), "{changes:?}");
    }
    assert_eq!(world.shown(anna, "ben"), ["Hello"]);
}

/// Sent as today's app sends it, so that it can read it.
#[test]
fn msg_100_an_edit_has_the_form_that_was_recorded() {
    use phantomyard_chat_protocol::crypto::unwrap_nip17;
    let mut world = World::new();
    let anna = world.device("anna");
    world.send(anna, "ben", "Hello");
    world.settle();
    let message = first(&world, anna, "ben");
    edit(&mut world, anna, &message, "Goodbye");
    world.settle();
    let recorded = include_str!("../../../chat-protocol/tests/fixtures/phantomchat-recorded.json");
    let recorded: serde_json::Value = serde_json::from_str(recorded).unwrap();
    let events = recorded["events"].as_array().unwrap();
    let recorded = events.iter().find(|e| e["name"] == "edit").unwrap();
    let recorded = recorded["message"]["content"].as_str().unwrap();
    let opened = world.relays[0].events.iter();
    let mut opened = opened.filter_map(|e| unwrap_nip17(e, &keys("ben")).ok());
    let is_edit = |tag: &Vec<String>| tag[..] == ["phantomchat-edit", &message];
    let sent = opened.find(|rumor| rumor.tags.iter().any(is_edit)).unwrap();
    let fields = |content: &str| {
        let content: serde_json::Value = serde_json::from_str(content).unwrap();
        let fields = content.as_object().unwrap().iter();
        let kind = |value: &serde_json::Value| value.is_number();
        fields
            .map(|(k, v)| (k.clone(), kind(v)))
            .collect::<Vec<_>>()
    };
    assert_eq!(fields(&sent.content), fields(recorded));
}

#[test]
fn msg_101_both_sides_see_what_an_answer_answers() {
    let mut world = World::new();
    let [anna, laptop, ben] = ["anna", "anna", "ben"].map(|name| world.device(name));
    world.send(ben, "anna", "At nine?");
    world.settle();
    let question = first(&world, anna, "ben");
    world.answer(anna, "ben", "Yes", Some(&question));
    world.settle();
    for (device, chat) in [(anna, "ben"), (laptop, "ben"), (ben, "anna")] {
        world.restart(device);
        world.open(device, chat);
        world.settle();
        let answer = world.messages(device, chat)[1];
        assert_eq!(answer.reply_to.as_ref(), Some(&question));
        let quote = answer.quote.as_ref().unwrap();
        assert_eq!((&*quote.sender, &*quote.text), (&*id("ben"), "At nine?"));
        assert_eq!(quote.written_at, world.messages(device, chat)[0].written_at);
    }
}

#[test]
fn msg_101_a_quote_is_filled_in_when_its_message_comes() {
    let mut world = World::new();
    let anna = world.device("anna");
    let now = world.now();
    let mut other = World::new();
    let there = other.device("anna");
    let question = by_hand("ben", "anna", "At nine?", &[], now - 5);
    other.deliver(question.clone());
    other.settle();
    let id = first(&other, there, "ben");
    world.open(anna, "ben");
    // Also from an app that leaves out the word "reply".
    let tags: [&[&str]; 1] = [&["e", &id]];
    world.deliver(by_hand("ben", "anna", "Well?", &tags, now));
    world.settle();
    let answer = world.messages(anna, "ben")[0];
    assert_eq!(
        (answer.reply_to.as_ref(), &answer.quote),
        (Some(&id), &None)
    );
    world.deliver(question);
    world.settle();
    let quote = world.messages(anna, "ben")[1].quote.clone();
    assert_eq!(quote.unwrap().text, "At nine?");
    // It follows an edit.
    let tags: [&[&str]; 1] = [&["phantomchat-edit", &id]];
    world.deliver(by_hand("ben", "anna", "At ten?", &tags, now + 5));
    world.settle();
    let quote = world.messages(anna, "ben")[1].quote.clone();
    assert_eq!(quote.unwrap().text, "At ten?");
}

/// Someone who guesses an id of another chat does not get its text shown.
#[test]
fn msg_101_a_quote_is_only_from_the_same_chat() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.send(ben, "anna", "between us");
    world.settle();
    let message = first(&world, anna, "ben");
    let tags: [&[&str]; 1] = [&["e", &message, "", "reply"]];
    world.deliver(by_hand("carl", "anna", "Ha", &tags, world.now()));
    world.settle();
    assert_eq!(world.messages(anna, "carl")[0].quote, None);
}

#[test]
fn cmp_040_reactions_show_on_both_sides_and_stay() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.send(anna, "ben", "Hello");
    world.settle();
    let message = first(&world, anna, "ben");
    for emoji in ["👍", "❤", "🎉"] {
        react(&mut world, ben, &message, emoji, true);
    }
    // CMP-041: also on one's own message. CMP-043: with who it was.
    react(&mut world, anna, &message, "👍", true);
    world.settle();
    let expected = ["👍", "❤", "🎉"].map(|emoji| (emoji.to_owned(), id("ben")));
    for (device, chat) in [(anna, "ben"), (ben, "anna")] {
        world.restart(device);
        world.open(device, chat);
        world.settle();
        let shown = reactions(&world, device, chat);
        assert_eq!(shown.len(), 4);
        assert!(expected.iter().all(|r| shown.contains(r)), "{shown:?}");
        assert!(shown.contains(&("👍".into(), id("anna"))));
    }
}

#[test]
fn cmp_042_a_reaction_can_be_taken_away_by_who_made_it() {
    let mut world = World::new();
    let [anna, laptop, ben] = ["anna", "anna", "ben"].map(|name| world.device(name));
    world.send(anna, "ben", "Hello");
    world.settle();
    let message = first(&world, anna, "ben");
    react(&mut world, ben, &message, "👍", true);
    world.settle();
    // Anna takes one off that she never put on.
    react(&mut world, anna, &message, "👍", false);
    world.settle();
    let ones = [(anna, "ben"), (laptop, "ben"), (ben, "anna")];
    for (device, chat) in ones {
        assert_eq!(reactions(&world, device, chat).len(), 1);
    }
    world.wait(1);
    react(&mut world, ben, &message, "👍", false);
    world.settle();
    // Old copies in any order do not bring it back.
    for device in [anna, laptop, ben] {
        world.sql(device, "DELETE FROM handled", &[]);
    }
    world.relays[0].events.reverse();
    world.replay(0);
    world.settle();
    for (device, chat) in ones {
        assert!(reactions(&world, device, chat).is_empty());
    }
}

#[test]
fn cmp_044_reactions_are_private_and_only_from_that_chat() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.send(anna, "ben", "Hello");
    world.settle();
    let message = first(&world, anna, "ben");
    let before = world.log.len();
    react(&mut world, ben, &message, "👍", true);
    world.settle();
    for line in &world.log[before..] {
        assert!(!line.contains("👍") && !line.contains(&message), "{line}");
    }
    let content = serde_json::json!({"type": "reaction", "targetEventId": message,
        "emoji": "💩", "removed": false});
    world.deliver(by_hand(
        "carl",
        "anna",
        &content.to_string(),
        &[],
        world.now(),
    ));
    world.settle();
    world.open(anna, "ben");
    world.settle();
    assert_eq!(reactions(&world, anna, "ben"), [("👍".into(), id("ben"))]);
    assert!(world.row(anna, "carl").is_none());
}

#[test]
fn cmp_045_a_reaction_waits_for_its_message() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.send(anna, "ben", "Hello");
    world.settle();
    let message = first(&world, anna, "ben");
    react(&mut world, ben, &message, "👍", true);
    world.settle();
    let all = std::mem::take(&mut world.relays[0].events);
    let laptop = world.device("anna");
    world.settle();
    for event in all.into_iter().rev() {
        world.deliver(event);
        world.wait(60_000);
        world.restart(laptop);
    }
    world.settle();
    assert_eq!(reactions(&world, laptop, "ben").len(), 1);
}

#[test]
fn cmp_046_reactions_work_offline_and_on_all_your_devices() {
    let mut world = World::new();
    let [anna, laptop, ben] = ["anna", "anna", "ben"].map(|name| world.device(name));
    world.send(ben, "anna", "Hello");
    world.settle();
    let message = first(&world, anna, "ben");
    world.relay_goes_away(0);
    react(&mut world, anna, &message, "👍", true);
    world.settle();
    assert_eq!(reactions(&world, anna, "ben").len(), 1);
    world.restart(anna);
    world.relay_comes_back(0);
    world.wait(1_000);
    for (device, chat) in [(laptop, "ben"), (ben, "anna")] {
        assert_eq!(reactions(&world, device, chat), [("👍".into(), id("anna"))]);
    }
}

/// With every way in that this part adds.
#[test]
fn del_001_nothing_of_a_deleted_message_comes_back() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.send(anna, "ben", "Hello");
    world.settle();
    let message = first(&world, anna, "ben");
    react(&mut world, anna, &message, "👍", true);
    world.settle();
    delete_chat(&mut world, ben, "anna");
    world.settle();
    world.changes(ben);
    world.wait(5);
    edit(&mut world, anna, &message, "Goodbye");
    react(&mut world, anna, &message, "🎉", true);
    react(&mut world, ben, &message, "❤", true);
    edit(&mut world, ben, &message, "Mine");
    world.answer(anna, "ben", "Still there?", Some(&message));
    world.settle();
    world.sql(ben, "DELETE FROM handled", &[]);
    world.replay(0);
    world.settle();
    world.restart(ben);
    world.open(ben, "anna");
    world.settle();
    let [answer] = world.messages(ben, "anna")[..] else {
        panic!("not only the new message");
    };
    assert_eq!((&*answer.text, &answer.quote), ("Still there?", &None));
    for table in ["early", "reaction", "message WHERE text != 'Still there?'"] {
        let left = format!("SELECT 1 FROM {table}").leak();
        assert!(world.sql(ben, left, &[]).is_empty(), "{table}");
    }
}

/// The chat is deleted after the press, before or after the message was looked up.
#[test]
fn del_005_what_was_pressed_before_a_delete_does_nothing_after_it() {
    for looked_up in [false, true] {
        for press in ["edit", "react", "retry"] {
            let mut world = World::new();
            let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
            world.relays[0].refuses = press == "retry";
            world.send(anna, "ben", "Hello");
            world.wait(if press == "retry" { 25 * HOUR } else { 60_000 });
            world.relays[0].refuses = false;
            let message = first(&world, anna, "ben");
            let before = world.relays[0].events.len();
            world.store_is_stuck(anna, true);
            match press {
                "edit" => edit(&mut world, anna, &message, "Goodbye"),
                "react" => react(&mut world, anna, &message, "👍", true),
                _ => world.command(anna, Command::Retry { id: message }),
            }
            if looked_up && press != "retry" {
                world.step_store(anna);
            }
            delete_chat(&mut world, anna, "ben");
            world.store_is_stuck(anna, false);
            world.settle();
            world.restart(anna);
            world.wait(60_000);
            let what = format!("{press}, looked up: {looked_up}");
            assert_eq!(world.relays[0].events.len(), before, "{what}");
            assert!(world.shown(ben, "anna").iter().all(|t| *t == "Hello"));
            for table in ["message", "early", "reaction", "chat"] {
                let left = format!("SELECT 1 FROM {table}").leak();
                assert!(world.sql(anna, left, &[]).is_empty(), "{table}: {what}");
            }
        }
    }
}

/// Nor does it go out later: a text, a change, a reaction or a confirmation.
#[test]
fn del_001_what_waits_for_a_relay_goes_with_its_chat() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.send(anna, "ben", "Hello");
    world.send(ben, "anna", "Hi");
    world.settle();
    world.relay_goes_away(0);
    world.open(anna, "ben");
    world.settle();
    let message = first(&world, anna, "ben");
    edit(&mut world, anna, &message, "Goodbye");
    react(&mut world, anna, &message, "👍", true);
    world.send(anna, "ben", "too late");
    world.send(anna, "carl", "for Carl");
    world.settle();
    let waiting = |world: &mut World| world.sql(anna, "SELECT 1 FROM outgoing", &[]).len();
    // Each for the other person and the own devices, but the confirmation.
    assert_eq!(waiting(&mut world), 4 * 2 + 1);
    delete_chat(&mut world, anna, "ben");
    assert_eq!(waiting(&mut world), 2);
    let before = world.relays[0].events.len();
    world.restart(anna);
    world.relay_comes_back(0);
    world.settle();
    assert_eq!(world.relays[0].events.len(), before + 2);
}

/// An edit and a reaction from before the delete, for a message that was never here.
#[test]
fn del_001_a_late_edit_for_a_deleted_chat_leaves_no_text() {
    let mut world = World::new();
    let ben = world.device("ben");
    let now = world.now();
    world.deliver(by_hand("anna", "ben", "Hi", &[], now - 20));
    let message = "ab".repeat(32);
    let tags: [&[&str]; 1] = [&["phantomchat-edit", &message]];
    let reaction = serde_json::json!({"type": "reaction", "targetEventId": message,
        "emoji": "👍", "removed": false});
    let come = |world: &mut World, n: u64| {
        world.deliver(by_hand("anna", "ben", "private", &tags, now + n - 10));
        let event = by_hand("anna", "ben", &reaction.to_string(), &[], now + n - 10);
        world.deliver(event);
        world.settle();
    };
    let kept = |world: &mut World| {
        let all = "SELECT message FROM early UNION ALL SELECT message FROM reaction";
        world.sql(ben, all, &[]).len()
    };
    come(&mut world, 0);
    assert_eq!(kept(&mut world), 2);
    delete_chat(&mut world, ben, "anna");
    assert_eq!(kept(&mut world), 0);
    come(&mut world, 1);
    assert_eq!(kept(&mut world), 0);
}
