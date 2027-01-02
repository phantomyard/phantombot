//! Whoever names a message by its id changes nothing in another chat than the one they write
//! in. Dora has a direct chat with Ben, and is in a group of Anna and one of Carl.
use nostr::Event;
use phantomyard_chat_core::{Command, State};
use serde_json::{json, Value};

use crate::groups::{control, create, text};
use crate::members::{
    added, handed, hears_between_restarts, history, inner, orders, own_id, removed,
};
use crate::ticks::{by_hand, naming_nobody};
use crate::world::{id, World};

const ALL: [&str; 4] = ["anna", "ben", "carl", "dora"];

/// To Dora, in the group that `admin` made.
fn to(admin: &str, by: &str, content: Value, at: u64) -> Event {
    control(by, "dora", &own_id(admin), content, World::new().now() + at)
}

fn group(admin: &str) -> Event {
    to(admin, admin, create("Harbour", &ALL), 0)
}

fn in_group(admin: &str, words: &str, at: u64) -> Event {
    text(
        "ben",
        "dora",
        &own_id(admin),
        words,
        World::new().now() + at,
    )
}

/// From Ben, in the direct chat.
fn direct(words: &str, tags: &[&[&str]], at: u64) -> Event {
    by_hand("ben", "dora", words, tags, World::new().now() + at)
}

fn edit(target: &str, words: &str) -> Value {
    json!({"type": "group_edit_message", "targetEventId": target, "newText": words})
}

fn delete(target: &str) -> Value {
    json!({"type": "group_delete_message", "eventIds": [target]})
}

/// Goes through every order, with a restart after each event, and looks at Ben's texts.
fn in_every_order(events: &[Event], chat: &str, expected: &[&str]) {
    for order in orders(events) {
        let mut world = World::new();
        let dora = hears_between_restarts(&mut world, "dora", &order);
        assert_eq!(world.stored(dora, chat), expected);
    }
}

#[test]
fn msg_100_an_edit_in_a_group_changes_no_direct_message() {
    let own = direct("hello", &[], 1_000);
    let target = inner(&own);
    let planted = to("anna", "ben", edit(&target, "planted"), 3_000);
    let events = [group("anna"), own, planted];
    in_every_order(&events, &id("ben"), &["hello"]);
    // And keeps out no older one that does count.
    let right = direct("changed", &[&["phantomchat-edit", &target]], 2_000);
    let events = [&events[..], &[right]].concat();
    in_every_order(&events, &id("ben"), &["changed"]);
}

#[test]
fn msg_100_an_edit_from_elsewhere_changes_nothing_in_a_group() {
    let own = in_group("anna", "hello", 3_000);
    let target = inner(&own);
    let chat = own_id("anna");
    for planted in [
        direct("planted", &[&["phantomchat-edit", &target]], 5_000),
        to("carl", "ben", edit(&target, "planted"), 5_000),
    ] {
        let events = [group("anna"), group("carl"), own.clone(), planted];
        in_every_order(&events, &chat, &["hello"]);
        // And keeps out no older one that does count.
        let right = to("anna", "ben", edit(&target, "changed"), 4_000);
        in_every_order(&[&events[..], &[right]].concat(), &chat, &["changed"]);
    }
}

/// Ben was out of the group and is back, so his message goes out of sight and returns.
#[test]
fn msg_100_del_065_an_edit_from_elsewhere_changes_nothing_out_of_sight() {
    let own = in_group("anna", "hello", 3_000);
    let events = [
        group("anna"),
        to("anna", "anna", removed("ben"), 1_000),
        to("anna", "anna", added("ben"), 2_000),
        direct("planted", &[&["phantomchat-edit", &inner(&own)]], 5_000),
        own,
    ];
    in_every_order(&events, &own_id("anna"), &["hello"]);
}

/// Anna sends the message on, and Ben's own copy comes too.
#[test]
fn msg_100_grp_043_an_edit_from_elsewhere_changes_no_copy() {
    let own = in_group("anna", "hello", 1_000);
    let at = World::new().now() + 1_000;
    let items = history("dora", &[(&inner(&own), "ben", at, "hello")]);
    let events = [
        group("anna"),
        to("anna", "anna", items, 2_000),
        direct("planted", &[&["phantomchat-edit", &inner(&own)]], 5_000),
        own,
    ];
    in_every_order(&events[..3], &own_id("anna"), &["hello"]);
    in_every_order(&events, &own_id("anna"), &["hello"]);
}

/// Ben's reaction in the direct chat stays when he takes one off in the group.
#[test]
fn cmp_040_a_reaction_counts_in_its_own_chat() {
    let own = direct("hello", &[], 1_000);
    let react = |kind: &str, on: bool| json!({"type": kind, "targetEventId": inner(&own), "emoji": "👍", "removed": !on});
    let events = [
        group("anna"),
        own.clone(),
        direct(&react("reaction", true).to_string(), &[], 2_000),
        to("anna", "ben", react("group_reaction", false), 3_000),
    ];
    for order in orders(&events) {
        let mut world = World::new();
        let dora = hears_between_restarts(&mut world, "dora", &order);
        let last = world.row(dora, "ben").unwrap().last.clone().unwrap();
        assert_eq!(last.reactions.len(), 1);
    }
}

/// Anna sends on a message with the id of Ben's direct one, and deletes it for everyone. Ben
/// may have been out of her group then, so that hers goes out of sight.
#[test]
fn del_082_grp_044_a_false_older_message_deletes_nothing_elsewhere() {
    let own = direct("hello", &[], 1_000);
    let target = inner(&own);
    let now = World::new().now();
    for (writer, words) in [("anna", "planted"), ("ben", "hello")] {
        let mut events = vec![
            group("anna"),
            to(
                "anna",
                "anna",
                history("dora", &[(&target, writer, now + 2_500, words)]),
                3_000,
            ),
            to("anna", "anna", delete(&target), 4_000),
            own.clone(),
        ];
        for _ in 0..2 {
            for order in orders(&events) {
                let mut world = World::new();
                let dora = hears_between_restarts(&mut world, "dora", &order);
                assert_eq!(world.stored(dora, &id("ben")), ["hello"]);
                assert_eq!(world.row(dora, "ben").unwrap().unread, 1);
                // Dora can delete the real one, and then it stays away.
                let ids = vec![target.clone()];
                let for_everyone = false;
                world.command(dora, Command::DeleteMessages { ids, for_everyone });
                world.settle();
                world.sql(dora, "DELETE FROM handled", &[]);
                world.deliver(direct("hello", &[], 1_000));
                world.settle();
                assert!(world.stored(dora, &id("ben")).is_empty());
            }
            events.push(to("anna", "anna", removed("ben"), 1_000));
        }
    }
}

/// What came before the real one is still there for it.
#[test]
fn msg_100_cmp_045_del_081_a_false_older_message_takes_nothing_that_waits() {
    let own = direct("hello", &[], 1_000);
    let target = inner(&own);
    let items = [(&*target, "anna", World::new().now() + 2_500, "planted")];
    let react =
        json!({"type": "reaction", "targetEventId": target, "emoji": "👍", "removed": false});
    let gone = json!({"type": "delete-notification", "eventIds": [target]});
    let edit = direct("changed", &[&["phantomchat-edit", &target]], 2_000);
    let react = direct(&react.to_string(), &[], 2_000);
    let gone = direct(&gone.to_string(), &[], 5_000);
    for (waits, expected) in [(vec![edit, react], &["changed"][..]), (vec![gone], &[])] {
        let planted = [
            to("anna", "anna", history("dora", &items), 3_000),
            to("anna", "anna", delete(&target), 4_000),
            own.clone(),
        ];
        for order in orders(&[waits, planted.to_vec()].concat()) {
            let mut world = World::new();
            let order = [vec![group("anna")], order].concat();
            let dora = hears_between_restarts(&mut world, "dora", &order);
            assert_eq!(world.stored(dora, &id("ben")), expected);
            let last = world.row(dora, "ben").and_then(|row| row.last.clone());
            let reactions = last.map_or(0, |last| last.reactions.len());
            assert_eq!(reactions, expected.len());
        }
    }
}

/// The real one is in Carl's group, and out of sight for a while.
#[test]
fn del_065_grp_044_a_false_older_message_takes_no_place_out_of_sight() {
    let own = in_group("carl", "hello", 3_000);
    let target = inner(&own);
    let now = World::new().now();
    let events = [
        to("carl", "carl", removed("ben"), 1_000),
        to(
            "anna",
            "anna",
            history("dora", &[(&target, "anna", now + 2_500, "planted")]),
            3_000,
        ),
        to("anna", "anna", delete(&target), 4_000),
        to("carl", "carl", added("ben"), 2_000),
    ];
    for order in orders(&events) {
        let mut world = World::new();
        let first = [group("anna"), group("carl"), own.clone()];
        let dora = hears_between_restarts(&mut world, "dora", &[&first, &order[..]].concat());
        assert_eq!(world.stored(dora, &own_id("carl")), ["hello"]);
    }
}

/// Ben deletes his message, and names it in the group as well.
#[test]
fn del_081_a_delete_elsewhere_does_not_hide_the_right_one() {
    let own = direct("hello", &[], 1_000);
    let target = inner(&own);
    let right = json!({"type": "delete-notification", "eventIds": [target]}).to_string();
    let planted = to("anna", "ben", delete(&target), 3_000);
    let right = direct(&right, &[], 2_000);
    let events = [group("anna"), own, planted, right];
    in_every_order(&events[..3], &id("ben"), &["hello"]);
    in_every_order(&events, &id("ben"), &[]);
}

/// Anna names Dora's message to Ben in an answer and a receipt.
#[test]
fn msg_030_ticks_and_answers_say_nothing_about_another_chat() {
    let mut world = World::new();
    let dora = world.device("dora");
    world.settle();
    world.deliver(group("anna"));
    world.settle();
    world.relays[0].refuses = true;
    world.send(dora, "ben", "private");
    world.settle();
    let target = world.sql(dora, "SELECT id FROM message", &[])[0].clone();
    let target = target.text(0).unwrap();
    let now = world.now();
    let answer = json!({"type": "text", "content": "answer", "replyToRumorId": target});
    let chat = own_id("anna");
    let tags: [&[&str]; 1] = [&["group", &chat]];
    world.deliver(by_hand("anna", "dora", &answer.to_string(), &tags, now));
    let tags: [&[&str]; 2] = [&["e", target], &["receipt-type", "read"]];
    world.deliver(by_hand("anna", "dora", "", &tags, now));
    world.settle();
    let last = world.chat(dora, &chat).unwrap().last.clone().unwrap();
    assert_eq!((&*last.text, last.quote), ("answer", None));
    let last = world.row(dora, "ben").unwrap().last.clone().unwrap();
    assert_eq!(last.state, Some(State::Sending));
}

/// Carl deletes it as the admin, and Dora hears later that he was.
#[test]
fn del_080_del_082_a_delete_that_counts_later_is_kept_for_its_chat() {
    let own = in_group("anna", "hello", 1_000);
    let hands_over = handed("anna", "carl", &own_id("anna"), World::new().now() + 2_000);
    let events = [
        group("anna"),
        own.clone(),
        to("anna", "carl", delete(&inner(&own)), 3_000),
        to("anna", "anna", hands_over, 2_000),
    ];
    let mut world = World::new();
    let dora = hears_between_restarts(&mut world, "dora", &events);
    let of_it = "SELECT 1 FROM deleted WHERE what = 'message' AND chat = ?1";
    assert_eq!(world.sql(dora, of_it, &[&own_id("anna")]).len(), 1);
    // It waits, in case he turns out not to have been.
    assert_eq!(world.sql(dora, "SELECT 1 FROM early", &[]).len(), 1);
    world.sql(dora, "DELETE FROM handled", &[]);
    world.deliver(own);
    world.settle();
    assert!(world.stored(dora, &own_id("anna")).is_empty());
}

/// A tick for Dora's message to Ben comes before the message itself, from her other device. Ben
/// is not in Anna's group, in which Anna sends on a false one with its id and deletes that.
#[test]
fn msg_030_grp_044_a_false_older_message_takes_no_tick() {
    let now = World::new().now();
    let own = naming_nobody("dora", "dora", "hello", &[&["p", &id("ben")]], now + 1_000);
    let target = inner(&own);
    let group = own_id("anna");
    let to_dora = |what: Value, at: u64| control("anna", "dora", &group, what, now + at);
    let tags: [&[&str]; 2] = [&["e", &target], &["receipt-type", "delivery"]];
    let events = [
        to_dora(
            history("dora", &[(&target, "anna", now - 2_500, "planted")]),
            3_000,
        ),
        to_dora(delete(&target), 4_000),
        by_hand("ben", "dora", "", &tags, now + 2_000),
        own,
    ];
    let first = to_dora(create("Harbour", &["anna", "carl", "dora"]), 0);
    for order in orders(&events) {
        let mut world = World::new();
        let order = [std::slice::from_ref(&first), &order[..]].concat();
        let dora = hears_between_restarts(&mut world, "dora", &order);
        let state = world.sql(
            dora,
            "SELECT state FROM message WHERE chat = ?1",
            &[&id("ben")],
        );
        assert_eq!(state[0].integer(0), Ok(State::Delivered as i64));
    }
}

/// Dora came to both groups after the message. Anna sends one on with its id, and says that it was
/// changed: nothing of that is kept once the real one is there.
#[test]
fn msg_100_grp_043_044_a_false_changed_message_leaves_no_words() {
    let own = in_group("carl", "hello", 3_000);
    let target = inner(&own);
    let now = World::new().now();
    for writer in ["anna", "ben"] {
        let mut planted = history("dora", &[(&target, writer, now + 3_000, "")]);
        let words = json!({"type": "text", "content": "planted", "timestamp": now + 3_000,
            "editedAt": now + 4_000});
        planted["historyItems"][0]["payload"] = words.to_string().into();
        let events = [
            to("carl", "carl", create("Harbour", &ALL), 5_000),
            to("anna", "anna", create("Harbour", &ALL), 5_000),
            to("anna", "anna", planted, 6_000),
            own.clone(),
        ];
        for order in orders(&events) {
            let mut world = World::new();
            let dora = hears_between_restarts(&mut world, "dora", &order);
            world.wait(5_000);
            assert_eq!(world.stored(dora, &own_id("carl")), ["hello"]);
            assert!(world.tables_with(dora, "planted").is_empty(), "{writer}");
        }
    }
}
