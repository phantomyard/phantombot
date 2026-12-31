//! Unread numbers, the open chat, and the rows of the list.
use phantomyard_chat_core::{Change, Command, State};

use crate::ticks::by_hand;
use crate::world::{id, World};

fn unread(world: &World, device: usize, chat: &str) -> i64 {
    world.row(device, chat).unwrap().unread
}

#[test]
fn msg_080_the_number_is_what_you_have_not_read() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    for n in 0..5 {
        world.send(ben, "anna", &n.to_string());
    }
    world.settle();
    assert_eq!(unread(&world, anna, "ben"), 5);
    // An own message does not count.
    world.send(anna, "ben", "mine");
    world.settle();
    assert_eq!(unread(&world, anna, "ben"), 5);
    world.open(anna, "ben");
    world.settle();
    assert_eq!(unread(&world, anna, "ben"), 0);
    world.restart(anna);
    world.settle();
    assert_eq!(unread(&world, anna, "ben"), 0);
    for n in 5..7 {
        world.send(ben, "anna", &n.to_string());
    }
    world.settle();
    assert_eq!(unread(&world, anna, "ben"), 2);
    world.restart(anna);
    world.settle();
    assert_eq!(unread(&world, anna, "ben"), 2);
}

#[test]
fn msg_081_read_never_goes_backwards() {
    let mut world = World::new();
    let [anna, _ben] = ["anna", "ben"].map(|name| world.device(name));
    let position = |world: &mut World| {
        let rows = world.sql(anna, "SELECT position FROM read_position", &[]);
        rows[0].integer(0).unwrap()
    };
    let now = world.now();
    world.open(anna, "ben");
    world.deliver(by_hand("ben", "anna", "new", &[], now));
    world.settle();
    let first = position(&mut world);
    assert_eq!(first / 1_000_000, now as i64 / 1000);
    world.deliver(by_hand("ben", "anna", "old", &[], now - 3_600_000));
    world.settle();
    assert_eq!(position(&mut world), first);
    // A date ahead must not make other devices take the next two days for read.
    world.deliver(by_hand("ben", "anna", "ahead", &[], now + 2 * 86_400_000));
    world.settle();
    let limit = (now as i64 + 1) * 1000;
    assert!((first..limit).contains(&position(&mut world)));
}

#[test]
fn msg_082_the_open_chat_is_read_at_once() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    for n in 0..30 {
        world.send(ben, "anna", &n.to_string());
    }
    world.settle();
    assert_eq!(unread(&world, anna, "ben"), 30);
    world.store_is_stuck(anna, true);
    world.open(anna, "ben");
    assert_eq!(unread(&world, anna, "ben"), 0);
    world.store_is_stuck(anna, false);
    world.settle();
    world.changes(anna);
    for n in 30..33 {
        world.send(ben, "anna", &n.to_string());
    }
    world.settle();
    let rows: Vec<Change> = world.changes(anna);
    let shows_a_number = |change: &Change| matches!(change, Change::Chat(c) if c.unread > 0);
    assert!(!rows.iter().any(shows_a_number), "{rows:?}");
    let left = world.sql(anna, "SELECT 1 FROM message WHERE unread = 1", &[]);
    assert!(left.is_empty());
}

#[test]
fn msg_083_a_chat_you_cannot_see_is_not_read() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.open(anna, "ben");
    world.settle();
    world.command(anna, Command::Leave);
    world.send(ben, "anna", "one");
    world.send(ben, "anna", "two");
    world.settle();
    assert_eq!(unread(&world, anna, "ben"), 2);
    // Back while the message is being saved: nobody saw it.
    world.open(anna, "ben");
    world.settle();
    world.store_is_stuck(anna, true);
    world.send(ben, "anna", "three");
    world.settle();
    world.command(anna, Command::Leave);
    world.store_is_stuck(anna, false);
    world.settle();
    assert_eq!(unread(&world, anna, "ben"), 1);
    assert_ne!(world.messages(ben, "anna")[2].state, Some(State::Read));
}

/// The person is gone before the store has said what is unread.
#[test]
fn msg_083_a_chat_that_was_left_at_once_is_not_read() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Then {
        Leave,
        OpenAnother,
        LeaveAndOpenAgain,
        LeaveAndMarkRead,
        /// It was on screen when the message came, and not a moment later.
        LeaveAfterAMessage,
    }
    use Then::*;
    for then in [
        Leave,
        OpenAnother,
        LeaveAndOpenAgain,
        LeaveAndMarkRead,
        LeaveAfterAMessage,
    ] {
        let mut world = World::new();
        let [anna, ben, carl] = ["anna", "ben", "carl"].map(|name| world.device(name));
        world.open(ben, "anna");
        world.send(carl, "anna", "Hi");
        if then == LeaveAfterAMessage {
            world.open(anna, "ben");
            world.settle();
            world.store_is_stuck(anna, true);
            world.send(ben, "anna", "one");
            world.settle();
            // The envelope is new, the message is saved.
            world.step_store(anna);
            world.step_store(anna);
        } else {
            world.send(ben, "anna", "one");
            world.settle();
            assert_eq!(unread(&world, anna, "ben"), 1);
            world.store_is_stuck(anna, true);
            world.open(anna, "ben");
        }
        assert_eq!(unread(&world, anna, "ben"), 0, "{then:?}");
        match then {
            OpenAnother => world.open(anna, "carl"),
            _ => world.command(anna, Command::Leave),
        }
        match then {
            LeaveAndOpenAgain => world.open(anna, "ben"),
            LeaveAndMarkRead => world.command(anna, Command::MarkRead { chat: id("ben") }),
            _ => {}
        }
        world.store_is_stuck(anna, false);
        world.settle();
        let read = matches!(then, LeaveAndOpenAgain | LeaveAndMarkRead);
        assert_eq!(unread(&world, anna, "ben"), i64::from(!read), "{then:?}");
        let expected = if read { State::Read } else { State::Delivered };
        let state = world.messages(ben, "anna")[0].state;
        assert_eq!(state, Some(expected), "{then:?}");
        let carls = i64::from(then != OpenAnother);
        assert_eq!(unread(&world, anna, "carl"), carls, "{then:?}");
        // What the screen shows is what is stored.
        world.restart(anna);
        world.settle();
        assert_eq!(unread(&world, anna, "ben"), i64::from(!read), "{then:?}");
    }
}

/// Part 5 will write what other devices report.
#[test]
fn msg_084_read_on_another_device_is_quiet_here() {
    let mut world = World::new();
    let [phone, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.open(phone, "ben");
    for n in 0..10 {
        world.send(ben, "anna", &n.to_string());
        world.wait(10);
    }
    let read = world.sql(phone, "SELECT position FROM read_position", &[]);
    let read = read[0].integer(0).unwrap().to_string();
    let laptop = world.device("anna");
    world.sql(
        laptop,
        "INSERT INTO read_position (chat, position, elsewhere)
         VALUES (?1, CAST(?2 AS INTEGER), CAST(?2 AS INTEGER))",
        &[&id("ben"), &read],
    );
    world.settle();
    assert_eq!(world.shown(laptop, "ben").last(), Some(&"9"));
    assert_eq!(unread(&world, laptop, "ben"), 0);
    world.send(ben, "anna", "new");
    world.settle();
    assert_eq!(unread(&world, laptop, "ben"), 1);
}

#[test]
fn msg_085_mark_as_read_really_does_it() {
    let mut world = World::new();
    let [anna, ben, carl] = ["anna", "ben", "carl"].map(|name| world.device(name));
    world.send(ben, "anna", "one");
    world.send(carl, "anna", "one");
    world.settle();
    world.store_is_stuck(anna, true);
    world.command(anna, Command::MarkRead { chat: id("ben") });
    assert_eq!(unread(&world, anna, "ben"), 0);
    world.send(carl, "anna", "two");
    world.store_is_stuck(anna, false);
    world.settle();
    world.restart(anna);
    world.settle();
    assert_eq!(unread(&world, anna, "ben"), 0);
    assert_eq!(unread(&world, anna, "carl"), 2);
}

#[test]
fn msg_085_a_mark_that_could_not_be_saved_is_saved_later() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.send(ben, "anna", "one");
    world.settle();
    world.command(anna, Command::MarkRead { chat: id("ben") });
    world.step_store(anna);
    world.store_fails(anna, 1);
    world.wait(60_000);
    world.restart(anna);
    world.settle();
    assert_eq!(unread(&world, anna, "ben"), 0);
}

/// Two messages from Ben, and what he sees of them.
fn two_messages(world: &mut World) -> [usize; 2] {
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.open(ben, "anna");
    world.send(ben, "anna", "one");
    world.send(ben, "anna", "two");
    world.settle();
    [anna, ben]
}

fn both_are_read(world: &mut World, anna: usize, ben: usize) -> bool {
    let left = world.sql(anna, "SELECT 1 FROM message WHERE unread = 1", &[]);
    let seen = world.messages(ben, "anna");
    left.is_empty() && seen.iter().all(|m| m.state == Some(State::Read))
}

#[test]
fn msg_085_a_second_mark_joins_the_one_that_waits() {
    let mut world = World::new();
    let [anna, ben] = two_messages(&mut world);
    // "two" was not here at the first mark.
    world.sql(
        anna,
        "UPDATE message SET unread = 0 WHERE text = 'two'",
        &[],
    );
    world.command(anna, Command::MarkRead { chat: id("ben") });
    world.step_store(anna);
    world.store_fails(anna, 1);
    world.settle();
    let wake = world.next_wake(anna);
    assert_eq!(wake, Some(world.now() + 10_000));
    world.wait(4_000);
    world.sql(
        anna,
        "UPDATE message SET unread = 1 WHERE text = 'two'",
        &[],
    );
    let before = world.relays[0].events.len();
    for _ in 0..3 {
        world.command(anna, Command::MarkRead { chat: id("ben") });
        world.settle();
        assert_eq!(world.next_wake(anna), wake);
    }
    world.wait(5_999);
    assert!(!both_are_read(&mut world, anna, ben));
    world.wait(1);
    assert!(both_are_read(&mut world, anna, ben));
    // One "read" for each message.
    assert_eq!(world.relays[0].events.len(), before + 2);
}

#[test]
fn msg_085_a_second_mark_while_the_first_is_saved_is_not_lost() {
    for the_first_fails in [false, true] {
        let mut world = World::new();
        let [anna, ben] = two_messages(&mut world);
        world.sql(
            anna,
            "UPDATE message SET unread = 0 WHERE text = 'two'",
            &[],
        );
        for _ in 0..2 {
            world.command(anna, Command::MarkRead { chat: id("ben") });
        }
        // Both marks have looked what is unread before either is saved, and "two"
        // came in between.
        world.step_store(anna);
        world.sql(
            anna,
            "UPDATE message SET unread = 1 WHERE text = 'two'",
            &[],
        );
        world.step_store(anna);
        world.store_fails(anna, the_first_fails.into());
        world.settle();
        assert_eq!(both_are_read(&mut world, anna, ben), !the_first_fails);
        world.wait(10_000);
        assert!(both_are_read(&mut world, anna, ben));
        assert_eq!(world.next_wake(anna), None);
    }
}

#[test]
fn msg_085_a_mark_that_did_not_work_says_so() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.send(ben, "anna", "one");
    world.settle();
    world.changes(anna);
    world.store_fails(anna, 1);
    world.command(anna, Command::MarkRead { chat: id("ben") });
    world.settle();
    let changes = world.changes(anna);
    assert!(
        matches!(changes.last(), Some(Change::Failed(_))),
        "{changes:?}"
    );
}

#[test]
fn msg_086_a_slow_clock_does_not_hide_a_message() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.send(ben, "anna", "read");
    world.open(anna, "ben");
    world.settle();
    world.command(anna, Command::Leave);
    let old = world.now() - 3_600_000;
    world.deliver(by_hand("ben", "anna", "from a slow clock", &[], old));
    world.settle();
    assert_eq!(unread(&world, anna, "ben"), 1);
    // The one that was read comes in once more.
    world.sql(anna, "DELETE FROM handled", &[]);
    world.replay(0);
    world.settle();
    assert_eq!(unread(&world, anna, "ben"), 1);
}

#[test]
fn msg_090_the_row_shows_the_newest_message() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    let last = |world: &World| {
        let row = world.row(anna, "ben").unwrap();
        row.last.as_ref().unwrap().text.clone()
    };
    world.send(ben, "anna", "received");
    world.settle();
    assert_eq!(last(&world), "received");
    world.send(anna, "ben", "sent");
    world.settle();
    assert_eq!(last(&world), "sent");
    world.restart(anna);
    world.settle();
    assert_eq!(last(&world), "sent");
}

#[test]
fn msg_091_a_new_message_moves_the_chat_up_and_an_old_one_does_not() {
    let mut world = World::new();
    let anna = world.device("anna");
    let now = world.now();
    world.deliver(by_hand("ben", "anna", "ben", &[], now - 2_000));
    world.deliver(by_hand("carl", "anna", "carl", &[], now - 1_000));
    world.settle();
    assert_eq!(world.list(anna), [id("carl"), id("ben")]);
    world.deliver(by_hand("ben", "anna", "old", &[], now - 9_000));
    world.settle();
    assert_eq!(world.list(anna), [id("carl"), id("ben")]);
    let row = world.row(anna, "ben").unwrap();
    assert_eq!(row.last.as_ref().unwrap().text, "ben");
    world.deliver(by_hand("ben", "anna", "new", &[], now));
    world.settle();
    assert_eq!(world.list(anna), [id("ben"), id("carl")]);
    world.send(anna, "carl", "sent");
    world.settle();
    assert_eq!(world.list(anna), [id("carl"), id("ben")]);
}
