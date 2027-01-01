//! How the core runs: the store, the relays and the clock around it.
use phantomyard_chat_core::{Change, Command, Input, Message, State};
use serde_json::{json, Value};

use crate::world::{id, World};

fn count(world: &mut World, device: usize, sql: &'static str) -> i64 {
    world.sql(device, sql, &[])[0].integer(0).unwrap()
}

#[test]
fn msg_001_your_own_message_waits_for_nothing() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    world.store_is_stuck(anna, true);
    world.relay_goes_away(0);
    world.send(anna, "ben", "Hello");
    assert_eq!(world.shown(anna, "ben"), ["Hello"]);
}

#[test]
fn msg_002_a_message_is_stored_before_it_is_sent() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    world.store_is_stuck(anna, true);
    world.send(anna, "ben", "Hello");
    world.wait(60_000);
    assert!(world.relays[0].events.is_empty());
    world.store_is_stuck(anna, false);
    world.settle();
    // One envelope for Ben, one for Anna's other devices.
    assert_eq!(world.relays[0].events.len(), 2);
}

/// The message and the note that it must go out are one write.
#[test]
fn msg_002_a_crash_leaves_all_of_a_message_or_nothing() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    world.relay_goes_away(0);
    world.send(anna, "ben", "saved");
    world.settle();
    world.store_is_stuck(anna, true);
    world.send(anna, "ben", "not saved");
    world.restart(anna);
    world.open(anna, "ben");
    world.settle();
    assert_eq!(world.shown(anna, "ben"), ["saved"]);
    assert_eq!(count(&mut world, anna, "SELECT count(*) FROM outgoing"), 2);
}

#[test]
fn msg_007_a_message_that_cannot_be_saved_leaves_no_ghost() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    world.changes(anna);
    world.store_fails(anna, 1);
    world.send(anna, "ben", "Hello");
    world.settle();
    let changes = world.changes(anna);
    let [Change::Message(message), Change::NotSent { id }] = &changes[..] else {
        panic!("{changes:?}");
    };
    assert_eq!(message.id, *id);
    world.restart(anna);
    world.settle();
    assert_eq!(world.changes(anna), [Change::Chats(vec![])]);
    assert!(world.relays[0].events.is_empty());
}

#[test]
fn msg_007_a_chat_that_cannot_be_written_to_gives_an_error() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    for chat in ["no key".to_owned(), id("anna")] {
        world.changes(anna);
        let text = "Hello".into();
        world.give(
            anna,
            Input::Command(Command::Send {
                chat,
                text,
                reply_to: None,
            }),
        );
        world.settle();
        let changes = world.changes(anna);
        assert!(matches!(&changes[..], [Change::Failed(_)]), "{changes:?}");
    }
}

#[test]
fn msg_020_what_was_written_offline_goes_out_after_a_restart() {
    let mut world = World::new();
    let [anna, ben, carl] = ["anna", "ben", "carl"].map(|name| world.device(name));
    world.settle();
    world.relay_goes_away(0);
    world.send(anna, "ben", "Hello Ben");
    world.send(anna, "carl", "Hello Carl");
    world.settle();
    world.restart(anna);
    world.wait(3_600_000);
    world.relay_comes_back(0);
    world.settle();
    assert_eq!(world.shown(ben, "anna"), ["Hello Ben"]);
    assert_eq!(world.shown(carl, "anna"), ["Hello Carl"]);
    assert_eq!(count(&mut world, anna, "SELECT count(*) FROM outgoing"), 0);
}

#[test]
fn msg_020_a_refused_message_is_tried_again_until_a_relay_takes_it() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.relays[0].refuses = true;
    world.send(anna, "ben", "Hello");
    world.wait(9_000);
    let attempts = |world: &World| {
        let sent = |line: &&String| line.contains(" 0 > ") && line.contains("[\"EVENT\"");
        world.log.iter().filter(sent).count()
    };
    assert_eq!(attempts(&world), 2, "one for Ben and one for Anna");
    // The waits grow: after 10, 20, 40, 80, 160, 320 and then 640 seconds.
    world.wait(3_600_000);
    assert_eq!(attempts(&world), 2 * 11);
    world.relays[0].refuses = false;
    world.wait(640_000);
    assert_eq!(world.shown(ben, "anna"), ["Hello"]);
    let before = attempts(&world);
    world.wait(3_600_000);
    assert_eq!(attempts(&world), before, "confirmed, so never sent again");
}

#[test]
fn msg_020_a_relay_that_comes_back_gets_what_waits_at_once() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.relays[0].refuses = true;
    world.send(anna, "ben", "Hello");
    world.wait(3_600_000);
    world.relays[0].refuses = false;
    world.relay_goes_away(0);
    world.relay_comes_back(0);
    world.settle();
    assert_eq!(world.shown(ben, "anna"), ["Hello"]);
}

#[test]
fn msg_021_every_attempt_is_a_new_envelope_around_the_same_message() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    // The answer to the first attempt comes after the second one went out.
    world.relays[0].delay_ms = 15_000;
    world.send(anna, "ben", "Hello");
    world.wait(3_600_000);
    // Two attempts for each reader, and one repeat until Ben's confirmation is here.
    assert_eq!(given(&world, anna, 0).len(), 5);
    assert_eq!(world.shown(ben, "anna"), ["Hello"]);
    assert_eq!(count(&mut world, anna, "SELECT count(*) FROM outgoing"), 0);
}

#[test]
fn rel_010_one_working_relay_is_enough() {
    let mut world = World::with_relays(3);
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.relay_goes_away(0);
    world.relays[1].refuses = true;
    world.send(anna, "ben", "Hello");
    world.settle();
    assert_eq!(world.shown(ben, "anna"), ["Hello"]);
}

#[test]
fn rel_013_a_relay_that_asks_who_you_are_gets_an_answer() {
    let mut world = World::new();
    world.relays[0].asks_sign_in = true;
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    for text in ["first", "after a new connection"] {
        world.send(anna, "ben", text);
        world.settle();
        world.relay_goes_away(0);
        world.relay_comes_back(0);
    }
    world.wait(1_000);
    assert_eq!(
        world.shown(ben, "anna"),
        ["first", "after a new connection"]
    );
}

#[test]
fn rel_013_what_was_refused_before_the_sign_in_is_repeated() {
    let mut world = World::new();
    world.relays[0].asks_sign_in = true;
    world.relays[0].delay_ms = 1_000;
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.send(anna, "ben", "Hello");
    // Sooner than the next attempt that would be made anyway.
    world.wait(9_000);
    assert_eq!(world.shown(ben, "anna"), ["Hello"]);
}

/// Every envelope the device gave to this relay, in order.
fn given(world: &World, device: usize, relay: usize) -> Vec<Value> {
    let start = format!(" {device} > {} [\"EVENT\",", world.relays[relay].url);
    let events = world.log.iter().filter_map(|line| line.split_once(&start));
    events
        .map(|(_, rest)| serde_json::from_str(&rest[..rest.len() - 1]).unwrap())
        .collect()
}

/// How many events the device still wants an answer to from this relay: the relay
/// now asks for a sign-in for all it ever got, and sees what is sent again.
fn still_unanswered(world: &mut World, device: usize, relay: usize) -> usize {
    let url = world.relays[relay].url.clone();
    let refused = given(world, device, relay)
        .into_iter()
        .map(|event| json!(["OK", event["id"], false, "auth-required: who are you?"]));
    let texts: Vec<Value> = [json!(["AUTH", "prove it"])]
        .into_iter()
        .chain(refused)
        .collect();
    let before = given(world, device, relay).len();
    for text in texts {
        let (relay, text) = (url.clone(), text.to_string());
        world.give(device, Input::Heard { relay, text });
    }
    world.settle();
    given(world, device, relay).len() - before
}

#[test]
fn a_silent_relay_does_not_fill_the_memory_with_attempts() {
    let mut world = World::new();
    world.relays[0].silent = true;
    let anna = world.device("anna");
    world.send(anna, "ben", "Hello");
    world.wait(24 * 3_600_000);
    // The last attempt for Ben and for Anna's other devices.
    assert_eq!(still_unanswered(&mut world, anna, 0), 2);
}

#[test]
fn a_silent_relay_does_not_fill_the_memory_with_what_another_confirmed() {
    let mut world = World::with_relays(2);
    world.relays[1].silent = true;
    let anna = world.device("anna");
    for _ in 0..50 {
        world.send(anna, "ben", "Hello");
        world.wait(60_000);
    }
    // With three repeats each, because no Ben confirms.
    assert_eq!(world.relays[0].events.len(), 250);
    assert_eq!(still_unanswered(&mut world, anna, 1), 0);
    // And then the app rests again.
    let before = given(&world, anna, 1).len();
    world.wait(24 * 3_600_000);
    assert_eq!(given(&world, anna, 1).len(), before);
}

fn state(world: &World, device: usize) -> State {
    world.messages(device, "ben")[0].state.unwrap()
}

/// The relay takes these envelopes, whatever it was given.
fn say_yes(world: &mut World, device: usize, relay: usize, envelopes: &[Value]) {
    for envelope in envelopes {
        let relay = world.relays[relay].url.clone();
        let text = json!(["OK", envelope["id"], true, ""]).to_string();
        world.give(device, Input::Heard { relay, text });
    }
    world.settle();
}

/// The second attempt goes out after 10 seconds; the longest wait is 640.
#[test]
fn msg_030_a_yes_that_comes_after_the_next_attempt_counts() {
    for delay_ms in [11_000, 700_000] {
        let mut world = World::new();
        let anna = world.device("anna");
        world.settle();
        world.relays[0].slow_yes_ms = delay_ms;
        world.send(anna, "ben", "Hello");
        world.wait(delay_ms - 1);
        assert_eq!(state(&world, anna), State::Sending);
        world.wait(1);
        assert_eq!(state(&world, anna), State::Sent);
        world.wait(60_000);
        assert_eq!(count(&mut world, anna, "SELECT count(*) FROM outgoing"), 0);
        let before = given(&world, anna, 0).len();
        world.wait(24 * 3_600_000);
        assert_eq!(given(&world, anna, 0).len(), before);
    }
}

#[test]
fn msg_030_a_late_yes_counts_when_another_relay_got_the_message_too() {
    let mut world = World::with_relays(2);
    let anna = world.device("anna");
    world.settle();
    world.relays[0].slow_yes_ms = 9_000;
    world.relays[1].refuses = true;
    world.relay_goes_away(1);
    world.wait(2_000);
    world.send(anna, "ben", "Hello");
    world.settle();
    // Now both get a new attempt.
    world.relays[1].away = false;
    world.wait(9_000);
    assert_eq!(given(&world, anna, 1).len(), 2);
    assert_eq!(state(&world, anna), State::Sent);
}

#[test]
fn msg_030_a_yes_to_an_envelope_the_relay_never_got_does_not_count() {
    let mut world = World::with_relays(2);
    for relay in &mut world.relays {
        relay.silent = true;
    }
    let anna = world.device("anna");
    world.settle();
    world.relay_goes_away(1);
    world.send(anna, "ben", "Hello");
    world.settle();
    let first = given(&world, anna, 0);
    world.relays[1].away = false;
    world.wait(1_000);
    assert!(!given(&world, anna, 1).is_empty());
    say_yes(&mut world, anna, 1, &first);
    assert_eq!(state(&world, anna), State::Sending);
    say_yes(&mut world, anna, 0, &first);
    assert_eq!(state(&world, anna), State::Sent);
}

#[test]
fn msg_030_a_late_yes_counts_after_a_no_to_a_newer_envelope() {
    let mut world = World::new();
    world.relays[0].silent = true;
    let anna = world.device("anna");
    world.send(anna, "ben", "Hello");
    world.wait(10_000);
    let all = given(&world, anna, 0);
    let relay = world.relays[0].url.clone();
    let text = json!(["OK", all[2]["id"], false, "blocked: no"]).to_string();
    world.give(anna, Input::Heard { relay, text });
    say_yes(&mut world, anna, 0, &all[..1]);
    assert_eq!(state(&world, anna), State::Sent);
}

#[test]
fn a_silent_relay_does_not_fill_the_memory_with_ids() {
    let mut world = World::new();
    world.relays[0].silent = true;
    let anna = world.device("anna");
    world.send(anna, "ben", "Hello");
    world.wait(24 * 3_600_000);
    let all = given(&world, anna, 0);
    // Eight attempts, each for Ben and for Anna's other devices.
    let (old, last) = all.split_at(all.len() - 16);
    say_yes(&mut world, anna, 0, old);
    assert_eq!(state(&world, anna), State::Sending);
    say_yes(&mut world, anna, 0, &last[..2]);
    assert_eq!(state(&world, anna), State::Sent);
}

/// What a relay has said once needs no relay any more.
#[test]
fn msg_030_a_yes_is_not_lost_when_it_cannot_be_saved() {
    for (messages, times, goes_away) in [
        (1, 1, true),
        (1, 2, true),
        (1, 7, true),
        (1, 7, false),
        (30, 1, true),
        (30, 200, true),
    ] {
        let mut world = World::new();
        world.relays[0].silent = true;
        let anna = world.device("anna");
        world.open(anna, "ben");
        for n in 0..messages {
            world.send(anna, "ben", &format!("Hello {n}"));
        }
        world.settle();
        let first = given(&world, anna, 0);
        assert_eq!(first.len(), 2 * messages);
        world.store_fails(anna, times);
        say_yes(&mut world, anna, 0, &first);
        let sending = |m: &&Message| m.state == Some(State::Sending);
        assert!(world.messages(anna, "ben").iter().any(sending));
        if goes_away {
            world.relay_goes_away(0);
        }
        world.wait(3_600_000);
        assert!(!world.messages(anna, "ben").iter().any(sending));
        // Only the three repeats for Ben came after it, and those need a relay.
        let waits = if goes_away { messages } else { 0 };
        let rows = count(&mut world, anna, "SELECT count(*) FROM outgoing");
        assert_eq!(rows, waits as i64);
        let repeats = if goes_away { 0 } else { 3 * messages };
        assert_eq!(given(&world, anna, 0).len(), first.len() + repeats);
    }
}

/// The next attempt for an older message may be ten minutes away.
#[test]
fn msg_030_saving_a_yes_does_not_wait_for_another_message() {
    let mut world = World::new();
    world.relays[0].silent = true;
    let anna = world.device("anna");
    world.send(anna, "ben", "older");
    world.wait(3_600_000);
    let before = given(&world, anna, 0).len();
    world.send(anna, "ben", "newer");
    world.settle();
    let newer = given(&world, anna, 0).split_off(before);
    world.store_fails(anna, 2);
    say_yes(&mut world, anna, 0, &newer);
    world.wait(10_000);
    let states = world.messages(anna, "ben").into_iter().map(|m| m.state);
    let expected = [State::Sending, State::Sent].map(Some);
    assert_eq!(states.collect::<Vec<_>>(), expected);
}

#[test]
fn msg_030_a_store_that_keeps_failing_causes_no_rush() {
    let mut world = World::new();
    world.relays[0].silent = true;
    let anna = world.device("anna");
    world.send(anna, "ben", "Hello");
    world.settle();
    let first = given(&world, anna, 0);
    world.store_fails(anna, 1_000);
    say_yes(&mut world, anna, 0, &first);
    world.wait(3_600_000);
    // After 10, 20, 40, 80, 160, 320 and then 640 seconds, for two readers and for
    // how far the relay is in.
    assert_eq!(world.fails_left(anna), 1_000 - 3 * 11);
}

/// Someone may listen at the slower relay only.
#[test]
fn rel_013_a_yes_from_one_relay_does_not_end_the_sign_in_at_another() {
    let mut world = World::with_relays(2);
    world.relays[1].asks_sign_in = true;
    world.relays[1].delay_ms = 1_000;
    let anna = world.device("anna");
    world.send(anna, "ben", "Hello");
    world.settle();
    let envelopes = |world: &World| [0, 1].map(|relay| world.relays[relay].events.len());
    assert_eq!(envelopes(&world), [2, 0]);
    world.wait(7_000);
    assert_eq!(envelopes(&world), [2, 2]);
}

#[test]
fn rel_013_a_next_message_does_not_end_the_sign_in_either() {
    let mut world = World::with_relays(2);
    world.relays[1].asks_sign_in = true;
    world.relays[1].delay_ms = 1_000;
    let anna = world.device("anna");
    for _ in 0..2 {
        world.send(anna, "ben", "Hello");
        world.wait(600);
    }
    world.wait(6_000);
    assert_eq!(world.relays[1].events.len(), 4);
}

#[test]
fn lst_025_the_list_is_there_without_any_relay() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.send(ben, "anna", "older");
    world.wait(1);
    world.send(ben, "anna", "newest");
    world.settle();
    world.relay_goes_away(0);
    world.restart(anna);
    world.settle();
    let changes = world.changes(anna);
    let [Change::Chats(chats)] = &changes[..] else {
        panic!("{changes:?}");
    };
    assert_eq!(chats.len(), 1);
    assert_eq!(chats[0].id, id("ben"));
    assert_eq!(chats[0].last.as_ref().unwrap().text, "newest");
}

#[test]
fn what_arrives_before_the_store_has_answered_is_kept() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    world.restart(ben);
    world.store_is_stuck(ben, true);
    world.send(anna, "ben", "Hello");
    world.settle();
    world.store_is_stuck(ben, false);
    world.settle();
    assert_eq!(world.shown(ben, "anna"), ["Hello"]);
}

#[test]
fn sgn_023_a_start_that_fails_can_be_tried_again() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.store_fails(anna, 1);
    world.settle();
    let failed = Change::Failed("the disk is full".into());
    assert_eq!(world.changes(anna), [failed]);
    for _ in 0..2 {
        world.give(anna, Input::Start);
    }
    world.settle();
    assert_eq!(world.changes(anna), [Change::Chats(vec![])]);
}

#[test]
fn syn_048_the_file_of_another_account_is_not_used() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    let other = id("carl");
    world.sql(ben, "UPDATE account SET pubkey = ?1", &[&other]);
    world.restart(ben);
    world.send(anna, "ben", "Hello");
    world.settle();
    let changes = world.changes(ben);
    assert!(matches!(&changes[..], [Change::Failed(_)]), "{changes:?}");
    assert_eq!(count(&mut world, ben, "SELECT count(*) FROM message"), 0);
}

#[test]
fn when_nothing_waits_there_is_only_the_question_what_is_new() {
    let mut world = World::new();
    let [anna, _ben] = ["anna", "ben"].map(|name| world.device(name));
    world.send(anna, "ben", "Hello");
    world.wait(60_000);
    let before = world.log.len();
    world.wait(24 * 3_600_000);
    let sent = world.log[before..]
        .iter()
        .filter(|line| line.contains(" 0 > "));
    let sent: Vec<_> = sent.collect();
    assert_eq!(sent.len(), 24 * 60 * 4);
    assert!(sent.iter().all(|line| line.contains(r#"["REQ","look","#)));
}

/// Many waiting messages do not hold up the next key press.
#[test]
fn msg_049_much_work_is_done_in_small_steps() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    world.relay_goes_away(0);
    for n in 0..50 {
        world.send(anna, "ben", &format!("Hello {n}"));
    }
    world.settle();
    // So long that the next connection may start at once.
    world.wait(400);
    world.relay_comes_back(0);
    while given(&world, anna, 0).is_empty() {
        assert!(world.step());
    }
    assert_eq!(given(&world, anna, 0).len(), 10);
    world.settle();
    assert_eq!(world.relays[0].events.len(), 100);
}

#[test]
fn the_same_test_does_the_same_thing_every_time() {
    let run = || {
        let mut world = World::with_relays(2);
        world.relays[1].delay_ms = 700;
        let [anna, ben, _] = ["anna", "ben", "ben"].map(|name| world.device(name));
        world.send(anna, "ben", "Hello");
        world.wait(5_000);
        world.restart(ben);
        world.send(ben, "anna", "Hello yourself");
        world.wait(5_000);
        world.log
    };
    let log = run();
    assert!(log.len() > 20);
    assert_eq!(log, run());
}
