//! Confirmations: sending and receiving them, and the switch for "read".
use nostr::Event;
use phantomyard_chat_core::{Change, Command, State};
use phantomyard_chat_protocol::crypto::{create_rumor, envelope};

use crate::world::{id, keys, World};

/// Something `from` writes by hand to `to`, dated `now`.
pub fn by_hand(from: &str, to: &str, content: &str, tags: &[&[&str]], now: u64) -> Event {
    let reader = id(to);
    let named = ["p", &*reader];
    let mut all = vec![&named[..]];
    all.extend(tags);
    naming_nobody(from, to, content, &all, now)
}

/// The same, with no other tags than these.
pub fn naming_nobody(from: &str, to: &str, content: &str, tags: &[&[&str]], now: u64) -> Event {
    let to = keys(to).public_key();
    let tags = tags
        .iter()
        .map(|tag| tag.iter().map(|part| part.to_string()).collect());
    let rumor = create_rumor(&keys(from), content, tags.collect(), now).unwrap();
    let mut random = <nostr::secp256k1::rand::rngs::StdRng as nostr::secp256k1::rand::SeedableRng>::seed_from_u64(now);
    envelope(&mut random, &rumor, &keys(from), &to, now).unwrap()
}

fn state(world: &World, device: usize) -> Option<State> {
    world.messages(device, "ben")[0].state
}

#[test]
fn msg_030_the_state_only_moves_forward() {
    let orders = [["delivery", "read"], ["read", "delivery"], ["read", "read"]];
    for order in orders {
        let mut world = World::new();
        world.relays[0].delay_ms = 1_000;
        let anna = world.device("anna");
        world.open(anna, "ben");
        world.settle();
        world.send(anna, "ben", "Hello");
        world.settle();
        assert_eq!(state(&world, anna), Some(State::Sending));
        let message = world.messages(anna, "ben")[0].id.clone();
        for (n, kind) in order.into_iter().enumerate() {
            let tags: [&[&str]; 2] = [&["e", &message], &["receipt-type", kind]];
            // The first is quicker than the relay's own answer.
            world.deliver(by_hand("ben", "anna", "", &tags, world.now() + n as u64));
            world.wait(700);
        }
        world.wait(5_000);
        assert_eq!(state(&world, anna), Some(State::Read), "{order:?}");
        world.restart(anna);
        world.settle();
        assert_eq!(state(&world, anna), Some(State::Read), "{order:?}");
    }
}

#[test]
fn msg_031_ticks_stay_after_an_answer_a_switch_and_a_restart() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.open(anna, "ben");
    world.send(anna, "ben", "Hello");
    world.settle();
    assert_eq!(state(&world, anna), Some(State::Delivered));
    world.send(ben, "anna", "Hello yourself");
    world.settle();
    world.open(anna, "carl");
    world.open(anna, "ben");
    world.settle();
    assert_eq!(state(&world, anna), Some(State::Delivered));
    world.restart(anna);
    world.open(anna, "ben");
    world.settle();
    assert_eq!(state(&world, anna), Some(State::Delivered));
}

/// Offline, for a chat that is not open, after a restart, in a text envelope.
#[test]
fn msg_032_a_confirmation_is_never_missed() {
    for text in ["Hello", r#"{"type":"text","content":"x"}"#] {
        let mut world = World::new();
        let [anna, _ben] = ["anna", "ben"].map(|name| world.device(name));
        world.settle();
        world.relay_goes_away(0);
        world.send(anna, "ben", text);
        world.settle();
        world.restart(anna);
        world.relay_comes_back(0);
        world.wait(1_000);
        assert_eq!(state(&world, anna), Some(State::Delivered));
    }
}

/// A phantom confirms a text envelope by the id inside it.
#[test]
fn msg_032_a_phantom_names_the_id_in_the_envelope() {
    use phantomyard_chat_protocol::crypto::unwrap_nip17;
    use phantomyard_chat_protocol::envelope::{parse_envelope, Envelope};
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    world.send(anna, "ben", r#"{"type":"text","content":"x"}"#);
    world.settle();
    let opened = world.relays[0].events.iter();
    let rumor = opened
        .filter_map(|e| unwrap_nip17(e, &keys("ben")).ok())
        .next();
    let Envelope::Text { id: Some(name), .. } = parse_envelope(&rumor.unwrap().content) else {
        panic!("no id");
    };
    for (from, expected) in [("carl", State::Sent), ("ben", State::Delivered)] {
        let tags: [&[&str]; 2] = [&["e", &name], &["receipt-type", "delivery"]];
        world.deliver(by_hand(from, "anna", "", &tags, world.now()));
        world.settle();
        assert_eq!(state(&world, anna), Some(expected), "from {from}");
    }
}

/// The search for the message is the only thing that fails, and the relay does not say
/// it again.
#[test]
fn msg_032_a_confirmation_whose_message_could_not_be_looked_up_is_not_lost() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.wait(1_000);
    world.send(anna, "ben", "Hello");
    world.settle();
    let written_at = world.messages(anna, "ben")[0].written_at.to_string();
    let tags: [&[&str]; 2] = [&["e", &written_at], &["receipt-type", "delivery"]];
    world.store_is_stuck(anna, true);
    world.deliver(by_hand("ben", "anna", "", &tags, world.now()));
    world.settle();
    world.relays[0].events.clear();
    world.step_store(anna);
    world.store_fails(anna, 1);
    world.store_is_stuck(anna, false);
    world.settle();
    assert_eq!(world.fails_left(anna), 0);
    assert_eq!(state(&world, anna), Some(State::Sent));
    world.wait(11_000);
    assert_eq!(state(&world, anna), Some(State::Delivered));
}

/// A relay gives the newest first, so on a second device the ticks come first.
#[test]
fn msg_032_a_confirmation_may_come_before_its_message() {
    let mut world = World::new();
    let [phone, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.send(phone, "ben", "Hello");
    world.settle();
    world.open(ben, "anna");
    world.settle();
    world.relays[0].events.reverse();
    let laptop = world.device("anna");
    world.settle();
    assert_eq!(state(&world, laptop), Some(State::Read));
    assert!(world.sql(laptop, "SELECT 1 FROM early", &[]).is_empty());
}

#[test]
fn msg_032_only_the_person_you_wrote_to_can_confirm() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    world.send(anna, "ben", "Hello");
    world.settle();
    let message = world.messages(anna, "ben")[0].id.clone();
    let tags: [&[&str]; 2] = [&["e", &message], &["receipt-type", "read"]];
    world.deliver(by_hand("carl", "anna", "", &tags, world.now()));
    world.settle();
    assert_eq!(state(&world, anna), Some(State::Sent));
}

#[test]
fn msg_033_confirmations_are_not_confirmed() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    world.open(ben, "anna");
    world.send(anna, "ben", "Hello");
    world.wait(24 * 3_600_000);
    // The message for Ben and for Anna's devices, "delivered" and "read".
    assert_eq!(world.relays[0].events.len(), 4);
    assert!(world.shown(anna, "ben") == ["Hello"] && world.list(anna).len() == 1);
}

#[test]
fn msg_033_a_message_that_comes_again_is_confirmed_again() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.send(anna, "ben", "Hello");
    world.settle();
    let ben = world.device("ben");
    // The confirmation gets lost.
    world.relays[0].refuses_for = Some("anna".into());
    world.settle();
    world.sql(ben, "DELETE FROM outgoing", &[]);
    world.restart(ben);
    world.settle();
    world.relays[0].refuses_for = None;
    assert_eq!(state(&world, anna), Some(State::Sent));
    world.wait(8_000);
    assert_eq!(state(&world, anna), Some(State::Delivered));
}

#[test]
fn msg_042_an_envelope_from_two_relays_at_once_is_confirmed_once() {
    let mut world = World::with_relays(2);
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    // Both copies are here before the store has answered to the first.
    world.store_is_stuck(ben, true);
    world.send(anna, "ben", "Hello");
    world.settle();
    world.store_is_stuck(ben, false);
    world.settle();
    // The message for Ben and for Anna's devices, and "delivered".
    assert_eq!(world.relays[0].events.len(), 3);
}

#[test]
fn msg_034_an_open_chat_is_reported_as_read_at_once() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.open(anna, "ben");
    world.send(anna, "ben", "one");
    world.settle();
    assert_eq!(state(&world, anna), Some(State::Delivered));
    world.open(ben, "anna");
    world.settle();
    assert_eq!(state(&world, anna), Some(State::Read));
    world.send(anna, "ben", "two");
    world.settle();
    assert_eq!(world.messages(anna, "ben")[1].state, Some(State::Read));
}

#[test]
fn msg_034_rel_075_the_switch_works_both_ways_and_without_a_restart() {
    // Who has it off: Anna, who writes, or Ben, who reads.
    for (anna_shows, ben_shows) in [(true, true), (false, true), (true, false)] {
        let mut world = World::new();
        let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
        world.open(anna, "ben");
        world.command(anna, Command::ShowActivity(anna_shows));
        world.command(ben, Command::ShowActivity(ben_shows));
        world.settle();
        for restarts in [false, true] {
            if restarts {
                world.restart(anna);
                world.restart(ben);
                world.open(anna, "ben");
                world.wait(1);
            }
            world.send(anna, "ben", "Hello");
            world.open(ben, "anna");
            world.settle();
            let both = anna_shows && ben_shows;
            let expected = if both { State::Read } else { State::Delivered };
            let last = world.messages(anna, "ben").pop().unwrap().state;
            assert_eq!(last, Some(expected), "{anna_shows} {ben_shows}");
        }
        // Switched on again, it works at once, also for a message that is there.
        for device in [anna, ben] {
            world.command(device, Command::ShowActivity(true));
        }
        world.send(anna, "ben", "And now?");
        world.settle();
        let last = world.messages(anna, "ben").pop().unwrap().state;
        assert_eq!(last, Some(State::Read));
    }
}

/// The switch goes off while a read receipt is being made, and after each step of
/// the store on its way out. It also goes off when the receipt waits for a relay, or
/// when the store could not save it.
#[test]
fn msg_034_rel_075_nothing_tells_what_you_read_after_the_switch_is_off() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum When {
        Steps(usize),
        Offline,
        NotSaved,
    }
    use When::*;
    for when in [Steps(0), Steps(1), Steps(2), Offline, NotSaved] {
        for restarts in [false, true] {
            let mut world = World::new();
            let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
            world.open(anna, "ben");
            // This text only looks like a receipt.
            let text = r#"["receipt-type","read"]"#;
            world.send(anna, "ben", text);
            world.settle();
            if when == Offline {
                world.relay_goes_away(0);
                world.send(ben, "anna", text);
                world.settle();
            }
            world.store_is_stuck(ben, true);
            world.command(ben, Command::MarkRead { chat: id("anna") });
            match when {
                // The look, and saving it with the receipt.
                Steps(steps) => (0..steps).for_each(|_| world.step_store(ben)),
                Offline => {
                    world.store_is_stuck(ben, false);
                    world.settle();
                }
                NotSaved => {
                    world.step_store(ben);
                    world.store_fails(ben, 1);
                    world.store_is_stuck(ben, false);
                    world.settle();
                }
            }
            world.command(ben, Command::ShowActivity(false));
            world.store_is_stuck(ben, false);
            world.settle();
            world.wait(20_000);
            if restarts {
                world.restart(ben);
            }
            world.relay_goes_away(0);
            world.relay_comes_back(0);
            world.wait(3_600_000);
            let what = format!("{when:?}, restart: {restarts}");
            let state = "SELECT state FROM message WHERE state IS NOT NULL";
            let state = world.sql(anna, state, &[])[0].integer(0).unwrap();
            assert_eq!(state, State::Delivered as i64, "{what}");
            let unread = "SELECT 1 FROM message WHERE unread = 1";
            assert!(world.sql(ben, unread, &[]).is_empty(), "{what}");
            let from_ben = usize::from(when == Offline);
            assert_eq!(world.shown(anna, "ben").len(), 1 + from_ben, "{what}");
        }
    }
}

/// The switch goes off, but the store fails, so after a restart it is on again. The
/// receipt waits for a relay, or is being saved at that moment.
#[test]
fn msg_034_rel_075_a_receipt_stays_withdrawn_when_the_switch_was_not_saved() {
    for is_waiting in [true, false] {
        let mut world = World::new();
        let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
        world.open(anna, "ben");
        world.send(anna, "ben", "Hello");
        world.wait(1_000);
        world.relay_goes_away(0);
        world.store_is_stuck(ben, true);
        world.command(ben, Command::MarkRead { chat: id("anna") });
        world.step_store(ben);
        if is_waiting {
            world.step_store(ben);
        }
        world.command(ben, Command::ShowActivity(false));
        if !is_waiting {
            world.step_store(ben);
        }
        world.store_fails(ben, if is_waiting { 2 } else { 1 });
        world.store_is_stuck(ben, false);
        world.settle();
        assert_eq!(world.fails_left(ben), 0);
        world.wait(11_000);
        world.restart(ben);
        world.relay_comes_back(0);
        world.wait(60_000);
        let on = world.sql(ben, "SELECT shows_activity FROM account", &[]);
        assert_eq!(on[0].integer(0), Ok(1));
        assert_eq!(state(&world, anna), Some(State::Delivered), "{is_waiting}");
    }
}

/// Three things were sent before the sign-in was complete, and the relay wants them
/// again after it. In between the switch goes off. With two relays the first one
/// has taken all three by then.
#[test]
fn rel_013_rel_075_a_sign_in_does_not_bring_back_a_read_receipt() {
    use phantomyard_chat_protocol::crypto::unwrap_nip17;
    for (relays, off) in [(1, true), (2, true), (1, false), (2, false)] {
        let mut world = World::with_relays(relays);
        let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
        for relay in &mut world.relays {
            relay.refuses_for = Some("anna".into());
        }
        world.send(anna, "ben", "Hello");
        world.settle();
        world.open(ben, "anna");
        world.send(ben, "anna", "Hi");
        world.settle();
        for n in 0..relays {
            world.relay_goes_away(n);
            world.relays[n].refuses_for = None;
        }
        let last = relays - 1;
        world.relays[last].asks_sign_in = true;
        world.relays[last].delay_ms = 100;
        if relays == 2 {
            // Else it has everything before the other one is connected.
            world.relays[0].slow_yes_ms = 400;
        }
        for n in 0..relays {
            world.relay_comes_back(n);
        }
        // All of it is refused at one moment, and the sign-in takes 100 ms more.
        let url = world.relays[last].url.clone();
        world.wait_for(&[&format!("{ben} < {url}"), r#"false,"auth-required"#]);
        world.settle();
        let from_ben = |world: &World, relay: usize| {
            let events = world.relays[relay].events.iter();
            let events = events.filter_map(|e| unwrap_nip17(e, &keys("anna")).ok());
            let mut kinds = Vec::new();
            for event in events.filter(|event| event.pubkey == id("ben")) {
                let kind = event.tags.iter().find(|tag| tag[0] == "receipt-type");
                kinds.push(kind.map_or("message".into(), |tag| tag[1].clone()));
            }
            kinds.sort();
            kinds.dedup();
            kinds
        };
        let all = ["delivery", "message", "read"];
        assert!(from_ben(&world, last).is_empty());
        if relays == 2 {
            assert_eq!(from_ben(&world, 0), all);
        }
        world.command(ben, Command::ShowActivity(!off));
        // Long before the next attempt is due.
        world.wait(1_000);
        let expected = if off { &all[..2] } else { &all[..] };
        assert_eq!(from_ben(&world, last), expected, "{relays} relays");
        world.wait(3_600_000);
        assert_eq!(from_ben(&world, last), expected, "{relays} relays");
    }
}

/// Off counts from the press, also when the answer to an earlier "on" comes later.
#[test]
fn msg_034_rel_075_the_last_press_of_the_switch_counts() {
    for on_last in [false, true] {
        let mut world = World::new();
        let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
        world.open(anna, "ben");
        world.send(anna, "ben", "Hello");
        world.settle();
        world.store_is_stuck(ben, true);
        world.command(ben, Command::MarkRead { chat: id("anna") });
        world.command(ben, Command::ShowActivity(true));
        // The look is done. Saving the receipt comes after "on" and before "off".
        world.step_store(ben);
        world.command(ben, Command::ShowActivity(false));
        if on_last {
            world.command(ben, Command::ShowActivity(true));
        }
        world.store_is_stuck(ben, false);
        world.settle();
        assert_eq!(state(&world, anna), Some(State::Delivered));
        world.send(anna, "ben", "And now?");
        world.settle();
        world.open(ben, "anna");
        world.settle();
        let expected = if on_last {
            State::Read
        } else {
            State::Delivered
        };
        let last = world.messages(anna, "ben")[1].state;
        assert_eq!(last, Some(expected), "on: {on_last}");
    }
}

#[test]
fn msg_034_a_switch_that_cannot_be_saved_says_so() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    world.changes(anna);
    world.store_fails(anna, 1);
    world.command(anna, Command::ShowActivity(false));
    world.settle();
    let changes = world.changes(anna);
    assert!(matches!(&changes[..], [Change::Failed(_)]), "{changes:?}");
}

#[test]
fn a_receipt_has_the_form_that_was_recorded() {
    use phantomyard_chat_protocol::crypto::unwrap_nip17;
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.open(ben, "anna");
    world.send(anna, "ben", "Hello");
    world.settle();
    let message = world.messages(anna, "ben")[0].id.clone();
    let events = world.relays[0].events.iter();
    let to_anna = events.filter_map(|e| unwrap_nip17(e, &keys("anna")).ok());
    let mut kinds = Vec::new();
    for receipt in to_anna.filter(|rumor| rumor.pubkey == id("ben")) {
        assert_eq!((receipt.kind, &*receipt.content), (14, ""));
        let has = |name: &str, value: &str| {
            let tag = vec![name.to_owned(), value.to_owned()];
            receipt.tags.contains(&tag)
        };
        assert!(has("e", &message) && has("p", &id("anna")));
        let kind = receipt.tags.iter().find(|tag| tag[0] == "receipt-type");
        kinds.push(kind.unwrap()[1].clone());
    }
    assert_eq!(kinds, ["delivery", "read"]);
}
