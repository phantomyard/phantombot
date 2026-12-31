//! A text between two people, from the press on Send to the other screen.
use nostr::Event;
use phantomyard_chat_core::{Change, Place, State};
use serde_json::Value;

use crate::world::{id, keys, World};

#[test]
fn msg_004_one_message_is_one_bubble() {
    let mut world = World::with_relays(3);
    for relay in &mut world.relays {
        relay.doubles = true;
    }
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.send(anna, "ben", "Hello");
    world.settle();
    for (device, chat) in [(anna, "ben"), (ben, "anna")] {
        let new = |change: &Change| matches!(change, Change::Message(_));
        let shown = world.changes(device).into_iter().filter(new).count();
        assert_eq!(shown, 1);
        assert_eq!(world.shown(device, chat), ["Hello"]);
    }
}

#[test]
fn msg_005_a_text_arrives_exactly_as_typed() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    let texts = [r#"{"content":"x"}"#, " é👋\n\n\ttwo  spaces ", "<b>\0"];
    for text in texts {
        world.send(anna, "ben", text);
    }
    world.settle();
    assert_eq!(world.shown(ben, "anna"), texts);
}

#[test]
fn msg_023_a_message_also_reaches_your_other_devices() {
    let mut world = World::new();
    let [phone, laptop, _ben] = ["anna", "anna", "ben"].map(|name| world.device(name));
    world.send(phone, "ben", "Hello");
    world.settle();
    let [message] = world.messages(laptop, "ben")[..] else {
        panic!("not one message");
    };
    assert_eq!(message.sender, id("anna"));
    assert_eq!(message.state, Some(State::Sent));
    assert_eq!(world.shown(phone, "ben"), ["Hello"]);
}

#[test]
fn msg_030_one_tick_means_that_a_relay_has_it() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    let state = |world: &World| world.messages(anna, "ben")[0].state;
    // A yes to the copy for Anna's own devices says nothing about Ben's.
    world.relays[0].refuses_for = Some("ben".into());
    world.send(anna, "ben", "Hello");
    world.wait(3_600_000);
    assert_eq!(world.relays[0].events.len(), 1);
    assert_eq!(state(&world), Some(State::Sending));
    world.restart(anna);
    world.settle();
    assert_eq!(state(&world), Some(State::Sending));

    world.relays[0].refuses_for = None;
    world.changes(anna);
    world.wait(3_600_000);
    assert_eq!(state(&world), Some(State::Sent));
    let id = world.messages(anna, "ben")[0].id.clone();
    let sent = Change::State {
        id,
        state: State::Sent,
    };
    assert_eq!(world.changes(anna), [sent]);
    // MSG-031: the tick stays.
    world.restart(anna);
    world.settle();
    assert_eq!(state(&world), Some(State::Sent));
}

#[test]
fn msg_030_a_late_yes_from_a_relay_takes_no_tick_away() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    world.relays[0].delay_ms = 1_000;
    world.send(anna, "ben", "Hello");
    world.settle();
    // Ben's confirmation came over a direct connection, say.
    world.sql(anna, "UPDATE message SET state = 2", &[]);
    world.changes(anna);
    world.wait(5_000);
    assert_eq!(world.changes(anna), []);
    let state = &world.sql(anna, "SELECT state FROM message", &[])[0];
    assert_eq!(state.integer(0), Ok(2));
    assert!(world.sql(anna, "SELECT 1 FROM outgoing", &[]).is_empty());
}

/// In the time between a yes and the moment it can be saved.
#[test]
fn msg_030_a_yes_that_is_saved_later_changes_nothing_newer() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    world.relays[0].delay_ms = 1_000;
    let yes_but_not_saved = |world: &mut World| {
        world.send(anna, "ben", "Hello");
        world.settle();
        world.store_fails(anna, 4);
        world.wait(1_000);
        assert_eq!(world.fails_left(anna), 0);
        world.changes(anna);
    };
    yes_but_not_saved(&mut world);
    world.sql(anna, "UPDATE message SET state = 3", &[]);
    world.wait(3_600_000);
    assert_eq!(world.changes(anna), []);
    let state = &world.sql(anna, "SELECT state FROM message", &[])[0];
    assert_eq!(state.integer(0), Ok(3));

    yes_but_not_saved(&mut world);
    delete_chat(&mut world, anna, "ben");
    world.wait(3_600_000);
    assert_eq!(world.changes(anna), []);
    assert!(world.sql(anna, "SELECT 1 FROM message", &[]).is_empty());
    assert!(world.sql(anna, "SELECT 1 FROM outgoing", &[]).is_empty());
}

#[test]
fn msg_041_a_message_that_was_not_saved_comes_again() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    world.store_is_stuck(ben, true);
    world.send(anna, "ben", "Hello");
    world.settle();
    assert!(world.shown(ben, "anna").is_empty());
    world.restart(ben);
    world.settle();
    assert_eq!(world.shown(ben, "anna"), ["Hello"]);
}

#[test]
fn msg_041_a_message_that_could_not_be_saved_needs_no_relay_any_more() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    world.store_fails(ben, 1_000);
    world.send(anna, "ben", "Hello");
    world.settle();
    // However often the relay sends it, it is one write that waits.
    for _ in 0..50 {
        world.replay(0);
    }
    world.settle();
    world.relay_goes_away(0);
    world.wait(3_600_000);
    // The look-up, the write, and after each of the waits the write again.
    assert_eq!(1_000 - world.fails_left(ben), 2 + 10);
    assert!(world.shown(ben, "anna").is_empty());
    world.store_fails(ben, 0);
    world.changes(ben);
    world.wait(640_000);
    assert_eq!(world.shown(ben, "anna"), ["Hello"]);
    assert_eq!(world.changes(ben).len(), 1);
    assert_eq!(world.sql(ben, "SELECT 1 FROM handled", &[]).len(), 1);
}

#[test]
fn msg_041_a_repeated_envelope_does_not_move_the_write_that_waits() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    world.store_fails(ben, 1_000);
    world.send(anna, "ben", "Hello");
    // Written after 0, 10, 30, 70 and 150 seconds, and next after 310.
    world.wait(200_000);
    let (calls, wake) = (world.fails_left(ben), world.next_wake(ben));
    for _ in 0..5 {
        world.replay(0);
        world.wait(1_000);
        assert_eq!(world.fails_left(ben), calls);
        assert_eq!(world.next_wake(ben), wake);
    }
    // A new connection brings everything again too.
    world.relay_goes_away(0);
    world.relay_comes_back(0);
    world.settle();
    assert_eq!(world.fails_left(ben), calls);
    assert_eq!(world.next_wake(ben), wake);
    world.store_fails(ben, 0);
    world.wait(104_999);
    assert!(world.shown(ben, "anna").is_empty());
    world.wait(1);
    assert_eq!(world.shown(ben, "anna"), ["Hello"]);
}

#[test]
fn msg_041_an_envelope_repeated_before_the_store_answers_is_one_write() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    world.store_fails(ben, 1_000);
    world.store_is_stuck(ben, true);
    world.send(anna, "ben", "Hello");
    // First the look-up has no answer yet, then the write.
    for calls in 1..=2 {
        world.settle();
        for _ in 0..5 {
            world.replay(0);
        }
        world.settle();
        world.store_is_stuck(ben, false);
        world.step();
        world.store_is_stuck(ben, true);
        assert_eq!(1_000 - world.fails_left(ben), calls);
    }
    world.store_is_stuck(ben, false);
    world.settle();
    assert_eq!(1_000 - world.fails_left(ben), 2);
}

#[test]
fn msg_041_a_relay_that_keeps_repeating_causes_no_rush() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    world.store_fails(ben, 10_000);
    world.send(anna, "ben", "Hello");
    world.settle();
    world.relays[0].events.truncate(1); // Ben's copy
    for _ in 0..3_600 {
        world.wait(1_000);
        world.replay(0);
    }
    assert_eq!(10_000 - world.fails_left(ben), 2 + 10);
    world.store_fails(ben, 0);
    world.wait(640_000);
    assert_eq!(world.shown(ben, "anna"), ["Hello"]);
}

/// Every attempt of the sender is a new envelope, and each has its own write.
#[test]
fn msg_041_two_envelopes_of_one_unsaved_message_show_it_once() {
    // The first write is saved before, or after, the second one.
    for times in [2, 3, 4, 9] {
        let mut world = World::new();
        let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
        world.settle();
        world.relays[0].delay_ms = 11_000;
        world.changes(ben);
        world.store_fails(ben, times);
        world.send(anna, "ben", "Hello");
        world.wait(3_600_000);
        assert_eq!(world.fails_left(ben), 0);
        assert_eq!(world.changes(ben).len(), 1);
        assert_eq!(world.sql(ben, "SELECT 1 FROM message", &[]).len(), 1);
        assert_eq!(world.sql(ben, "SELECT 1 FROM handled", &[]).len(), 2);
    }
}

#[test]
fn msg_041_a_restart_while_a_write_waits_loses_nothing() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    // The message for one, and the yes for the other.
    world.store_fails(ben, 1_000);
    world.send(anna, "ben", "Hello");
    world.step();
    world.store_fails(anna, 1_000);
    world.wait(100_000);
    for device in [anna, ben] {
        world.restart(device);
    }
    world.wait(20_000);
    assert_eq!(world.shown(ben, "anna"), ["Hello"]);
    assert_eq!(world.messages(anna, "ben")[0].state, Some(State::Sent));
    assert!(world.sql(anna, "SELECT 1 FROM outgoing", &[]).is_empty());
    assert_eq!(world.next_wake(ben), None);
}

#[test]
fn del_001_a_message_deleted_before_it_could_be_saved_stays_away() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    world.store_fails(ben, 2);
    world.send(anna, "ben", "Hello");
    world.settle();
    world.changes(ben);
    delete_chat(&mut world, ben, "anna");
    world.relay_goes_away(0);
    world.wait(3_600_000);
    assert_eq!(world.changes(ben), []);
    assert_eq!(world.sql(ben, "SELECT 1 FROM handled", &[]).len(), 1);
}

#[test]
fn msg_042_old_messages_sent_again_change_nothing() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    for text in ["one", "two", "three"] {
        world.send(anna, "ben", text);
    }
    world.settle();
    world.restart(ben);
    world.settle();
    world.changes(ben);
    world.replay(0);
    world.settle();
    assert_eq!(world.changes(ben), []);
    world.open(ben, "anna", None);
    world.settle();
    assert_eq!(world.shown(ben, "anna"), ["one", "two", "three"]);
}

/// Known envelopes are not even opened, so a message that is gone from the store
/// without a delete record does not come back in the same envelope.
#[test]
fn msg_042_a_known_envelope_is_not_opened_again() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.send(anna, "ben", "Hello");
    world.settle();
    world.sql(ben, "DELETE FROM message", &[]);
    world.replay(0);
    world.settle();
    assert!(world.sql(ben, "SELECT 1 FROM message", &[]).is_empty());
}

#[test]
fn msg_047_a_failed_check_does_not_lose_a_message() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    // The first thing the store is asked is whether the envelope is known.
    world.store_fails(ben, 1);
    world.send(anna, "ben", "Hello");
    world.settle();
    assert_eq!(world.shown(ben, "anna"), ["Hello"]);
}

#[test]
fn msg_048_nothing_of_the_recorded_control_traffic_shows_as_a_message() {
    let recorded = [
        include_str!("../../../chat-protocol/tests/fixtures/phantomchat-recorded.json"),
        include_str!("../../../chat-protocol/tests/fixtures/phantomchat-recorded-sync.json"),
    ];
    let mut given = 0;
    for recorded in recorded {
        let recorded: Value = serde_json::from_str(recorded).unwrap();
        for name in ["alex", "nova", "mira"] {
            let secret = recorded["accounts"][name]["secretKey"].as_str().unwrap();
            let me = nostr::Keys::parse(secret).unwrap();
            let mut world = World::new();
            let device = world.device_with(me);
            for entry in recorded["events"].as_array().unwrap() {
                let event: Event = serde_json::from_value(entry["event"].clone()).unwrap();
                given += usize::from(entry["format"] == "nip17" && entry["reader"] == *name);
                world.relays[0].events.push(event);
            }
            world.replay(0);
            world.settle();
            assert_eq!(world.changes(device), [Change::Chats(vec![])], "{name}");
            // Later parts will read it, so it must not count as handled.
            assert!(world.sql(device, "SELECT 1 FROM handled", &[]).is_empty());
        }
    }
    assert!(
        given > 25,
        "only {given} recorded events were for these accounts"
    );
}

#[test]
fn msg_060_messages_of_one_millisecond_keep_their_order() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    let texts: Vec<String> = (0..10).map(|n| n.to_string()).collect();
    for text in &texts {
        world.send(anna, "ben", text);
    }
    world.settle();
    assert_eq!(world.shown(anna, "ben"), texts);
    assert_eq!(world.shown(ben, "anna"), texts);
}

#[test]
fn msg_071_going_back_through_history_shows_every_message_once() {
    let mut world = World::new();
    let ben = world.device("ben");
    // 130 messages, 7 in each moment, so that pages end within a moment.
    let anna = id("anna");
    world.sql(
        ben,
        "WITH RECURSIVE n (i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 129)
         INSERT INTO message (id, chat, sender, written_at, position, text)
         SELECT printf('%03d', i * 7 % 130), ?1, ?1, i / 7, 0, 'x' FROM n",
        &[&anna],
    );
    world.settle();
    let (mut before, mut pages) = (None, Vec::new());
    loop {
        world.changes(ben);
        world.open(ben, "anna", before);
        world.settle();
        let Some(Change::History { messages, .. }) = world.changes(ben).pop() else {
            panic!("no page");
        };
        let Some(first) = messages.first() else {
            break;
        };
        let place = |m: &phantomyard_chat_core::Message| Place {
            written_at: m.written_at,
            id: m.id.clone(),
        };
        before = Some(place(first));
        pages.splice(0..0, messages.iter().map(place));
    }
    assert_eq!(pages.len(), 130);
    assert!(pages.is_sorted_by(|a, b| a < b));
}

#[test]
fn msg_076_one_damaged_message_does_not_hide_a_chat() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    for text in ["one", "two", "three"] {
        world.send(anna, "ben", text);
    }
    world.settle();
    // SQLite itself refuses a wrong type, so a column is what can be missing.
    world.sql(ben, "PRAGMA writable_schema = ON", &[]);
    world.sql(
        ben,
        "UPDATE sqlite_schema SET sql = replace(sql, 'text TEXT NOT NULL', 'text TEXT')",
        &[],
    );
    world.restart(ben);
    world.sql(
        ben,
        "UPDATE message SET text = NULL WHERE text = 'two'",
        &[],
    );
    world.open(ben, "anna", None);
    world.settle();
    assert_eq!(world.shown(ben, "anna"), ["one", "three"]);
}

#[test]
fn del_001_a_deleted_chat_does_not_come_back() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.send(anna, "ben", "old");
    world.settle();
    delete_chat(&mut world, ben, "anna");
    // New envelopes around the old message, as after a restart of the sender.
    world.sql(ben, "DELETE FROM handled", &[]);
    world.replay(0);
    world.settle();
    world.restart(ben);
    world.settle();
    assert_eq!(world.changes(ben), [Change::Chats(vec![])]);

    // DEL-002: a really new one starts a fresh chat.
    world.wait(1);
    world.send(anna, "ben", "new");
    world.settle();
    world.open(ben, "anna", None);
    world.settle();
    assert_eq!(world.shown(ben, "anna"), ["new"]);
}

#[test]
fn del_003_a_deleted_message_is_known_by_its_id_whatever_its_date() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    world.send(anna, "ben", "from a clock that runs ahead");
    world.settle();
    delete_chat(&mut world, ben, "anna");
    world.sql(ben, "UPDATE deleted SET at = 0", &[]);
    world.sql(ben, "DELETE FROM handled", &[]);
    world.replay(0);
    world.settle();
    assert!(world.sql(ben, "SELECT 1 FROM message", &[]).is_empty());
}

/// The delete comes between receiving and saving.
#[test]
fn del_005_a_save_that_races_a_delete_loses() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    world.store_is_stuck(ben, true);
    world.send(anna, "ben", "old");
    world.settle();
    delete_chat(&mut world, ben, "anna");
    world.store_is_stuck(ben, false);
    world.changes(ben);
    world.settle();
    assert_eq!(world.changes(ben), []);
    assert!(world.sql(ben, "SELECT 1 FROM chat", &[]).is_empty());
}

#[test]
fn msg_007_what_a_later_delete_record_refuses_is_not_sent_either() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    delete_chat(&mut world, anna, "ben");
    // The clock was wrong when the chat was deleted.
    world.sql(anna, "UPDATE deleted SET at = at + 86400000", &[]);
    world.changes(anna);
    world.send(anna, "ben", "Hello");
    world.settle();
    let changes = world.changes(anna);
    let refused =
        matches!(&changes[..], [Change::Message(m), Change::NotSent { id }] if m.id == *id);
    assert!(refused, "{changes:?}");
    // Not after a restart either.
    world.restart(anna);
    world.wait(3_600_000);
    assert!(world.relays[0].events.is_empty());
    assert!(world.shown(ben, "anna").is_empty());
}

/// What part 4 will do in one batch, as another window would.
fn delete_chat(world: &mut World, device: usize, chat: &str) {
    let chat = id(chat);
    for sql in [
        "INSERT INTO deleted SELECT 'chat', ?1, 1798761600000",
        "INSERT INTO deleted SELECT 'message', id, written_at FROM message WHERE chat = ?1",
        "DELETE FROM message WHERE chat = ?1",
        "DELETE FROM chat WHERE id = ?1",
    ] {
        world.sql(device, sql, &[&chat]);
    }
}

#[test]
fn sec_020_a_relay_sees_no_text_and_no_sender() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    let subscribed = world.log.len();
    world.send(anna, "ben", "Hello");
    world.settle();
    let sent: Vec<_> = world.log[subscribed..]
        .iter()
        .filter(|l| l.contains(" > "))
        .collect();
    assert_eq!(sent.len(), 2);
    let sender = keys("anna").public_key().to_hex();
    let to_ben = sent.iter().find(|line| line.contains(&id("ben"))).unwrap();
    assert!(!to_ben.contains("Hello") && !to_ben.contains(&sender));
}
