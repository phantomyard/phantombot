//! Long texts, a second press, secrets, "try again" and restarts.
use phantomyard_chat_core::{Change, Command, Input, Role, State};

use crate::direct::delete_chat;
use crate::world::{id, World};

#[test]
fn msg_003_a_second_press_sends_nothing() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    world.store_is_stuck(anna, true);
    world.send(anna, "ben", "Hello");
    world.send(anna, "ben", "Hello");
    world.send(anna, "ben", "Something else");
    world.store_is_stuck(anna, false);
    world.settle();
    assert_eq!(world.shown(ben, "anna"), ["Hello", "Something else"]);
    // The next one is a new message, also with the same words.
    world.send(anna, "ben", "Hello");
    world.settle();
    let shown = ["Hello", "Something else", "Hello"];
    assert_eq!(world.shown(ben, "anna"), shown);
}

#[test]
fn msg_006_a_long_text_arrives_whole_in_several_messages() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    // Characters of four bytes, and the ones that grow most on the way.
    for sign in ["a", "👋", "\0", "\"", "\\"] {
        let text = sign.repeat(10_000);
        world.send(anna, "ben", &text);
        world.settle();
        let shown = world.shown(ben, "anna");
        let new = &shown[shown.len() - 3..];
        assert_eq!(new.concat(), text);
        assert_eq!(new[0].chars().count(), 4096);
    }
    world.send(anna, "ben", &"b".repeat(4096));
    world.send(anna, "ben", "");
    world.settle();
    assert_eq!(world.shown(ben, "anna").len(), 5 * 3 + 1);
}

/// The delete covers the time of the first part, but not that of the next one.
#[test]
fn msg_006_del_001_a_long_text_is_refused_whole_and_can_be_sent_again() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    let deleted = "INSERT INTO deleted (what, id, at) SELECT 'chat', ?1, CAST(?2 AS INTEGER)";
    let now = world.now().to_string();
    world.sql(anna, deleted, &[&id("ben"), &now]);
    world.changes(anna);
    let text = "a".repeat(10_000);
    world.send(anna, "ben", &text);
    world.settle();
    let (mut sent, mut refused) = (Vec::new(), Vec::new());
    for change in world.changes(anna) {
        match change {
            Change::Message(message) => sent.push(message.id),
            Change::NotSent { id } => refused.push(id),
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(sent.len(), 3);
    assert_eq!(refused, sent);
    for table in ["message", "chat", "outgoing"] {
        let left = format!("SELECT 1 FROM {table}").leak();
        assert!(world.sql(anna, left, &[]).is_empty(), "{table}");
    }
    world.restart(anna);
    world.wait(60_000);
    assert!(world.shown(ben, "anna").is_empty());
    assert!(world.relays[0].events.is_empty());
    // It is still in the box. The next press is later than the delete.
    world.send(anna, "ben", &text);
    world.settle();
    assert_eq!(world.shown(ben, "anna").concat(), text);
}

#[test]
fn msg_007_a_long_text_is_saved_whole_or_not_at_all() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    world.store_fails(anna, 1);
    world.send(anna, "ben", &"a".repeat(10_000));
    world.settle();
    assert!(world.shown(anna, "ben").is_empty());
    assert!(world.shown(ben, "anna").is_empty());
    assert!(world.list(anna).is_empty());
}

#[test]
fn msg_008_sending_works_right_after_a_restart() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.send(ben, "anna", "Hello");
    world.settle();
    world.restart(anna);
    world.send(anna, "ben", "Hello yourself");
    world.settle();
    assert_eq!(world.shown(ben, "anna"), ["Hello", "Hello yourself"]);
}

const SECRET: &str = "correct-horse-battery";

/// What the device showed since this was last asked, and everything it stored.
fn everything(world: &mut World, device: usize) -> String {
    format!("{:?} {:?}", world.changes(device), world.tables(device))
}

#[test]
fn msg_009_a_secret_is_kept_nowhere() {
    let mut world = World::new();
    let [anna, laptop, kai] = ["anna", "anna", "kai"].map(|name| world.device(name));
    world.knows(anna, "kai", Some(Role::Phantom));
    let before = world.relays[0].events.len();
    world.send(anna, "kai", &format!(" /SECRET@kai  TOKEN {SECRET}\n"));
    world.wait(100_000);
    // It went out, to the phantom only and once.
    assert_eq!(world.relays[0].events.len() - before, 1);
    assert_eq!(world.shown(anna, "kai"), ["/secret TOKEN ••••••"]);
    let state = world.messages(anna, "kai")[0].state;
    assert_eq!(state, Some(State::Sent));
    for device in [anna, laptop, kai] {
        assert!(!everything(&mut world, device).contains(SECRET));
    }
}

/// As a phantom reads it (`engine/src/channels/vault_secret.rs`).
#[test]
fn msg_009_a_phantom_gets_name_and_value() {
    use phantomyard_chat_protocol::crypto::unwrap_nip17;
    let mut world = World::new();
    let anna = world.device("anna");
    world.knows(anna, "kai", Some(Role::Phantom));
    world.send(anna, "kai", &format!("/secret TOKEN  {SECRET} and more "));
    world.settle();
    let event = world.relays[0].events.last().unwrap();
    let rumor = unwrap_nip17(event, &crate::world::keys("kai")).unwrap();
    let content: serde_json::Value = serde_json::from_str(&rumor.content).unwrap();
    assert_eq!(content["type"], "vault-secret");
    let inside: serde_json::Value =
        serde_json::from_str(content["content"].as_str().unwrap()).unwrap();
    let expected = serde_json::json!({"name": "TOKEN", "value": format!("{SECRET} and more")});
    assert_eq!(inside, expected);
    // Else a short value could be found from the id, which is stored.
    assert_eq!(content["id"].as_str().unwrap().len(), 32);
}

#[test]
fn msg_009_a_secret_never_waits() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.knows(anna, "kai", Some(Role::Phantom));
    let text = format!("/secret TOKEN {SECRET}");
    // Without a connection nothing is even shown.
    world.relay_goes_away(0);
    world.changes(anna);
    world.send(anna, "kai", &text);
    world.settle();
    let changes = world.changes(anna);
    assert!(matches!(&changes[..], [Change::Failed(_)]), "{changes:?}");
    world.relay_comes_back(0);
    world.wait(1_000);
    // A relay that does not take it: the person hears of it, and it is not repeated.
    world.relays[0].refuses = true;
    world.send(anna, "kai", &text);
    world.wait(20_000);
    let message = world.messages(anna, "kai")[0].clone();
    assert_eq!(message.state, Some(State::Failed));
    // It is gone, so there is nothing to try again with.
    world.changes(anna);
    world.relays[0].refuses = false;
    world.command(anna, Command::Retry { id: message.id });
    world.wait(3_600_000);
    let changes = world.changes(anna);
    assert!(matches!(&changes[..], [Change::Failed(_)]), "{changes:?}");
    assert!(world.relays[0].events.is_empty());
    assert!(!everything(&mut world, anna).contains(SECRET));
}

#[test]
fn msg_009_a_secret_does_not_go_out_when_the_connection_was_lost_meanwhile() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.knows(anna, "kai", Some(Role::Phantom));
    world.store_is_stuck(anna, true);
    world.send(anna, "kai", &format!("/secret TOKEN {SECRET}"));
    world.relay_goes_away(0);
    world.store_is_stuck(anna, false);
    world.settle();
    world.relay_comes_back(0);
    world.wait(60_000);
    assert!(world.relays[0].events.is_empty());
    let state = world.messages(anna, "kai")[0].state;
    assert_eq!(state, Some(State::Failed));
}

/// The last connection goes away, and perhaps comes back at once.
#[test]
fn msg_009_a_secret_is_sent_at_once_or_never() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Lost {
        BeforeTheAnswer,
        RightAfterTheAnswer,
        BeforeTheYes,
    }
    use Lost::*;
    for lost in [BeforeTheAnswer, RightAfterTheAnswer, BeforeTheYes] {
        for back_at_once in [true, false] {
            let what = format!("{lost:?}, back at once: {back_at_once}");
            let mut world = World::new();
            let anna = world.device("anna");
            world.knows(anna, "kai", Some(Role::Phantom));
            world.settle();
            world.relays[0].silent = true;
            world.store_is_stuck(anna, true);
            world.send(anna, "kai", &format!("/secret TOKEN {SECRET}"));
            if lost != BeforeTheAnswer {
                world.step_store(anna);
            }
            if lost == BeforeTheYes {
                world.settle();
                world.wait(1_000);
            }
            world.relay_goes_away(0);
            if back_at_once {
                world.relay_comes_back(0);
            }
            world.store_is_stuck(anna, false);
            world.settle();
            let state = |world: &World| world.messages(anna, "kai")[0].state;
            // Once it was sent it may have arrived, so that is not known at once.
            let sent = lost != BeforeTheAnswer;
            let first = if sent { State::Sending } else { State::Failed };
            assert_eq!(state(&world), Some(first), "{what}");
            // Without a connection too.
            world.wait(10_000);
            assert_eq!(state(&world), Some(State::Failed), "{what}");
            world.relays[0].silent = false;
            world.relay_goes_away(0);
            world.relay_comes_back(0);
            world.wait(3_600_000);
            assert_eq!(state(&world), Some(State::Failed), "{what}");
            assert!(world.relays[0].events.is_empty(), "{what}");
            let publications = world.log.iter().filter(|l| l.contains(r#" ["EVENT",{"#));
            assert_eq!(publications.count(), usize::from(sent), "{what}");
        }
    }
}

#[test]
fn msg_009_a_secret_does_not_wait_for_a_slow_store_or_behind_other_messages() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.knows(anna, "kai", Some(Role::Phantom));
    world.settle();
    let text = format!("/secret TOKEN {SECRET}");
    world.store_is_stuck(anna, true);
    world.send(anna, "kai", &text);
    world.wait(10_000);
    world.store_is_stuck(anna, false);
    world.wait(3_600_000);
    assert_eq!(world.messages(anna, "kai")[0].state, Some(State::Failed));
    assert!(world.relays[0].events.is_empty());
    // Twenty messages are to be sent, ten at a time, and the secret comes last.
    world.store_is_stuck(anna, true);
    for n in 0..20 {
        world.send(anna, "ben", &n.to_string());
    }
    world.send(anna, "kai", &text);
    for _ in 0..21 {
        world.step_store(anna);
    }
    let kai = id("kai");
    let sent = world.log.iter().filter(|l| l.contains(r#" ["EVENT",{"#));
    assert_eq!(sent.filter(|l| l.contains(&kai)).count(), 1);
}

/// The time of a secret is over, and then the relay accepts the sign-in that it
/// wanted first. The wake-up may come before that or after it.
#[test]
fn msg_009_a_late_sign_in_does_not_send_a_secret_again() {
    for given_up_before in [true, false] {
        let mut world = World::new();
        let anna = world.device("anna");
        world.knows(anna, "kai", Some(Role::Phantom));
        world.settle();
        world.relay_goes_away(0);
        world.relays[0].asks_sign_in = true;
        world.relay_comes_back(0);
        // Connected, and the relay's question has not arrived.
        world.wait_for(&["> ", r#"["REQ""#]);
        world.store_is_stuck(anna, true);
        world.send(anna, "kai", &format!("/secret TOKEN {SECRET}"));
        world.step_store(anna);
        world.store_is_stuck(anna, false);
        let has = |world: &World, texts: [&str; 2]| {
            let line = |l: &String| texts.iter().all(|text| l.contains(text));
            world.log.iter().filter(|l| line(l)).count()
        };
        while has(&world, ["< ", r#"["OK""#]) == 0 {
            assert!(world.step());
        }
        // The secret was refused, and the sign-in is on its way.
        assert_eq!(has(&world, ["> ", r#"["AUTH",{"#]), 1);
        assert_eq!(has(&world, ["< ", r#"false,"auth-required"#]), 1);
        world.clock_is_off(anna, 10_000);
        if given_up_before {
            world.give(anna, Input::Wake);
        }
        world.settle();
        world.wait(60_000);
        let what = format!("given up before: {given_up_before}");
        assert_eq!(has(&world, ["> ", r#"["EVENT",{"#]), 1, "{what}");
        assert!(world.relays[0].events.is_empty(), "{what}");
        let state = world.messages(anna, "kai")[0].state;
        assert_eq!(state, Some(State::Failed), "{what}");
    }
}

/// A relay that refuses the sign-in ends its connection, as when it goes away.
#[test]
fn msg_009_a_refused_sign_in_is_a_lost_connection() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.knows(anna, "kai", Some(Role::Phantom));
    world.settle();
    world.relay_goes_away(0);
    world.relays[0].asks_sign_in = true;
    world.relays[0].refuses_sign_in = true;
    world.relay_comes_back(0);
    world.wait_for(&["> ", r#"["REQ""#]);
    world.store_is_stuck(anna, true);
    world.send(anna, "kai", &format!("/secret TOKEN {SECRET}"));
    world.settle();
    // The next connection is a good one, and still too late.
    world.relays[0].refuses_sign_in = false;
    world.relay_goes_away(0);
    world.relay_comes_back(0);
    world.store_is_stuck(anna, false);
    world.wait(60_000);
    assert_eq!(world.messages(anna, "kai")[0].state, Some(State::Failed));
    assert!(world.relays[0].events.is_empty());
}

/// While the store is busy, the last connection ends in every way there is, and the
/// next one is a good one.
#[test]
fn msg_009_whatever_ends_the_connection_ends_the_secret() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum End {
        Nothing,
        Silence,
        Sleep,
        Woke,
        AnotherNetwork,
        Background,
        AnotherList,
    }
    use End::*;
    for end in [
        Nothing,
        Silence,
        Sleep,
        Woke,
        AnotherNetwork,
        Background,
        AnotherList,
    ] {
        let mut world = World::with_relays(2);
        let list =
            |relay: usize| Input::RelayList(format!(r#"{{"relays":["wss://relay{relay}.test"]}}"#));
        let anna = world.device("anna");
        world.knows(anna, "kai", Some(Role::Phantom));
        world.give(anna, list(0));
        world.wait(5_000);
        let connections =
            |world: &World| world.relays.iter().map(|r| r.attempts.len()).sum::<usize>();
        let before = connections(&world);
        match end {
            Silence => {
                // Two questions stay without an answer, and just before the end:
                world.cut(0);
                world.wait(35_000);
            }
            Background => {
                world.give(anna, Input::Visible(false));
                world.wait(58_000);
            }
            _ => {}
        }
        assert_eq!(connections(&world), before, "{end:?}");
        world.store_is_stuck(anna, true);
        world.send(anna, "kai", &format!("/secret TOKEN {SECRET}"));
        match end {
            Nothing | Silence => {}
            Sleep => world.give(anna, Input::Sleep),
            Woke => world.give(anna, Input::Woke),
            AnotherNetwork => world.give(anna, Input::Network(true)),
            Background => world.wait(3_000),
            AnotherList => world.give(anna, list(1)),
        }
        world.give(anna, Input::Visible(true));
        world.wait(if end == Silence { 9_500 } else { 1_000 });
        assert_eq!(connections(&world) > before, end != Nothing, "{end:?}");
        assert!((0..2).any(|relay| world.is_connected(anna, relay)));
        world.store_is_stuck(anna, false);
        world.wait(60_000);
        let sent = world.log.iter().filter(|l| l.contains(r#" ["EVENT",{"#));
        assert_eq!(sent.count(), usize::from(end == Nothing), "{end:?}");
        let expected = if end == Nothing {
            State::Sent
        } else {
            State::Failed
        };
        let state = world.messages(anna, "kai")[0].state;
        assert_eq!(state, Some(expected), "{end:?}");
    }
}

/// A connection may end before the app has had any reason to wake up. What counts is
/// whether there was a moment without one.
#[test]
fn msg_009_a_loss_before_the_first_wake_up_ends_the_secret() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Other {
        None,
        Opening,
        Open,
    }
    for other in [Other::None, Other::Opening, Other::Open] {
        let mut world = World::with_relays(if other == Other::None { 1 } else { 2 });
        if other == Other::Opening {
            world.relays[1].slow_connect_ms = 1_000;
        }
        let anna = world.device("anna");
        world.knows(anna, "kai", Some(Role::Phantom));
        world.settle();
        world.store_is_stuck(anna, true);
        world.send(anna, "kai", &format!("/secret TOKEN {SECRET}"));
        world.relay_goes_away(0);
        let asks = r#"["REQ","look""#;
        match other {
            Other::None => {
                world.relay_comes_back(0);
                world.wait_for(&["> wss://relay0.test", asks]);
            }
            Other::Opening => world.wait_for(&["> wss://relay1.test", asks]),
            Other::Open => assert!(world.is_connected(anna, 1)),
        }
        world.store_is_stuck(anna, false);
        world.wait(60_000);
        let sent = world.log.iter().filter(|l| l.contains(r#" ["EVENT",{"#));
        // With the other one open there was a connection all the time.
        let (number, state) = match other {
            Other::Open => (1, State::Sent),
            _ => (0, State::Failed),
        };
        assert_eq!(sent.count(), number, "{other:?}");
        let now = world.messages(anna, "kai")[0].state;
        assert_eq!(now, Some(state), "{other:?}");
    }
}

/// REL-014: one that throws messages away gets no secret either.
#[test]
fn msg_009_a_secret_goes_only_to_relays_that_get_messages() {
    let mut world = World::with_relays(4);
    world.relays[1].forgets = true;
    let anna = world.device("anna");
    world.knows(anna, "kai", Some(Role::Phantom));
    world.wait(5_000);
    for _ in 0..5 {
        world.send(anna, "ben", "Hello");
        world.wait(5_000);
    }
    let before = world.log.len();
    world.send(anna, "kai", &format!("/secret TOKEN {SECRET}"));
    world.settle();
    let kai = id("kai");
    let sent = world.log[before..].iter();
    let sent = sent.filter(|l| l.contains(r#" ["EVENT",{"#) && l.contains(&kai));
    let sent: Vec<&String> = sent.collect();
    assert_eq!(sent.len(), 3);
    assert!(!sent.iter().any(|line| line.contains(&world.relays[1].url)));
}

#[test]
fn msg_009_a_secret_that_a_stop_cut_off_has_failed() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.knows(anna, "kai", Some(Role::Phantom));
    world.relays[0].silent = true;
    world.send(anna, "kai", &format!("/secret TOKEN {SECRET}"));
    world.settle();
    world.restart(anna);
    world.settle();
    let state = world.messages(anna, "kai")[0].state;
    assert_eq!(state, Some(State::Failed));
}

#[test]
fn msg_009_to_a_person_it_is_an_ordinary_text() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.knows(anna, "ben", Some(Role::Human));
    let text = format!("/secret TOKEN {SECRET}");
    world.send(anna, "ben", &text);
    world.settle();
    assert_eq!(world.shown(ben, "anna"), [&*text]);
    // While it is not known what the contact is, it goes neither way.
    let carl = world.device("carl");
    world.changes(anna);
    world.send(anna, "carl", &text);
    world.settle();
    let changes = world.changes(anna);
    assert!(matches!(&changes[..], [Change::Failed(_)]), "{changes:?}");
    assert!(world.shown(carl, "anna").is_empty());
}

#[test]
fn msg_009_a_phantoms_secret_cannot_come_in_through_a_change_or_without_a_value() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.knows(anna, "kai", Some(Role::Phantom));
    world.send(anna, "kai", "Hello");
    world.settle();
    let id = world.messages(anna, "kai")[0].id.clone();
    let text = format!("/secret TOKEN {SECRET}");
    world.command(anna, Command::Edit { id, text });
    // Forgot the name.
    world.send(anna, "kai", &format!("/secret {SECRET}"));
    world.settle();
    assert_eq!(world.shown(anna, "kai"), ["Hello"]);
    assert!(!everything(&mut world, anna).contains(SECRET));
}

#[test]
fn msg_020_a_message_that_fails_for_good_says_so_and_can_be_tried_again() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.relays[0].refuses = true;
    world.send(anna, "ben", "Hello");
    world.wait(23 * 3_600_000);
    let state = |world: &World| world.messages(anna, "ben")[0].state;
    assert_eq!(state(&world), Some(State::Sending));
    world.wait(2 * 3_600_000);
    assert_eq!(state(&world), Some(State::Failed));
    // It does not go out by itself any more, also after a restart.
    world.relays[0].refuses = false;
    world.restart(anna);
    world.wait(3_600_000);
    assert_eq!(state(&world), Some(State::Failed));
    assert!(world.shown(ben, "anna").is_empty());

    let id = world.messages(anna, "ben")[0].id.clone();
    for _ in 0..2 {
        world.command(anna, Command::Retry { id: id.clone() });
    }
    world.changes(anna);
    world.settle();
    let failed = |change: &Change| matches!(change, Change::Failed(_));
    assert!(!world.changes(anna).iter().any(failed));
    assert_eq!(world.shown(ben, "anna"), ["Hello"]);
    assert_eq!(state(&world), Some(State::Delivered));
}

/// A weekend without a connection is no reason to give up.
#[test]
fn msg_020_being_offline_is_not_failing() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    world.relay_goes_away(0);
    world.send(anna, "ben", "Hello");
    world.wait(100 * 3_600_000);
    world.relays[0].refuses = true;
    world.relay_comes_back(0);
    world.wait(60_000);
    let state = world.messages(anna, "ben")[0].state;
    assert_eq!(state, Some(State::Sending));
    world.relays[0].refuses = false;
    world.wait(100_000);
    assert_eq!(world.shown(ben, "anna"), ["Hello"]);
}

const DAY: u64 = 24 * 3_600_000;

/// One relay stays connected and refuses, the other cuts every wait short.
#[test]
fn msg_020_a_relay_that_comes_and_goes_beside_another_does_not_use_up_the_attempts() {
    let mut world = World::with_relays(2);
    let anna = world.device("anna");
    world.wait(1_000);
    world.relay_goes_away(0);
    world.relay_goes_away(1);
    world.send(anna, "ben", "Hello");
    world.sleep(3 * DAY);
    for relay in &mut world.relays {
        relay.refuses = true;
    }
    world.relay_comes_back(0);
    world.relay_comes_back(1);
    for _ in 0..20 {
        world.wait(40_000);
        assert!(world.is_connected(anna, 0) && world.is_connected(anna, 1));
        world.relay_goes_away(0);
        world.relays[0].away = false;
    }
    let state = world.messages(anna, "ben")[0].state;
    assert_eq!(state, Some(State::Sending));
}

/// Every sleep closes the connections, so no ten attempts with the whole wait come
/// together.
#[test]
fn msg_020_the_time_in_the_background_is_no_attempt() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.wait(1_000);
    world.relays[0].refuses = true;
    world.send(anna, "ben", "Hello");
    for _ in 0..52 {
        world.wait(30 * 60_000);
        world.give(anna, Input::Sleep);
        world.wait(1_000);
        world.give(anna, Input::Woke);
        world.give(anna, Input::Visible(true));
    }
    let state = world.messages(anna, "ben")[0].state;
    assert_eq!(state, Some(State::Sending));
}

/// A day is counted from the date of the message, by the clock that wrote it.
#[test]
fn msg_020_a_clock_that_is_set_back_lets_no_message_fail_early() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.wait(1_000);
    world.relays[0].refuses = true;
    world.send(anna, "ben", "Hello");
    world.wait(3_600_000);
    world.set_clock_back(20 * 3_600_000);
    world.wait(30 * 3_600_000);
    let state = |world: &World| world.messages(anna, "ben")[0].state;
    assert_eq!(state(&world), Some(State::Sending));
    world.wait(15 * 3_600_000);
    assert_eq!(state(&world), Some(State::Failed));
}

#[test]
fn msg_022_a_clock_that_is_set_back_does_not_hold_up_the_repeats() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.wait(1_000);
    world.send(anna, "ben", "Hello");
    world.settle();
    world.set_clock_back(3_600_000);
    world.wait(7_000);
    assert_eq!(world.relays[0].events.len(), 2);
    world.wait(40_000);
    assert_eq!(world.relays[0].events.len(), 5);
}

/// A relay that has not answered yet is not a connection.
#[test]
fn msg_009_a_secret_does_not_wait_for_a_relay_that_is_connecting() {
    let mut world = World::new();
    world.relays[0].dark = true;
    let anna = world.device("anna");
    world.knows(anna, "kai", Some(Role::Phantom));
    world.changes(anna);
    world.send(anna, "kai", &format!("/secret TOKEN {SECRET}"));
    world.settle();
    let changes = world.changes(anna);
    assert!(matches!(&changes[..], [Change::Failed(_)]), "{changes:?}");
}

/// Whatever came before: nothing, a restart, or two hours of refusals.
#[test]
fn msg_020_an_old_message_goes_out_when_the_connection_is_back_after_three_days() {
    for before in ["nothing", "a restart", "refusals"] {
        let mut world = World::new();
        let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
        world.settle();
        if before == "refusals" {
            world.relays[0].refuses = true;
            world.send(anna, "ben", "Hello");
            world.wait(2 * 3_600_000);
        }
        world.relay_goes_away(0);
        world.relays[0].refuses = false;
        if before != "refusals" {
            world.send(anna, "ben", "Hello");
            world.settle();
        }
        if before == "a restart" {
            world.restart(anna);
        }
        world.wait(3 * DAY);
        // Something else wakes it up, still without a connection.
        world.give(anna, Input::Wake);
        world.settle();
        let failed = |change: &Change| {
            matches!(change, Change::Chat(c)
            if c.last.as_ref().unwrap().state == Some(State::Failed))
        };
        assert!(!world.changes(anna).iter().any(failed), "{before}");
        world.relay_comes_back(0);
        world.settle();
        assert_eq!(world.shown(ben, "anna"), ["Hello"], "{before}");
        assert!(!world.changes(anna).iter().any(failed), "{before}");
        let state = world.sql(anna, "SELECT state FROM message", &[])[0].integer(0);
        assert_eq!(state.unwrap(), State::Delivered as i64, "{before}");
    }
}

#[test]
fn msg_020_an_old_message_has_failed_after_53_minutes_with_a_connection() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    world.relay_goes_away(0);
    world.send(anna, "ben", "Hello");
    world.wait(3 * DAY);
    world.relays[0].refuses = true;
    world.relay_comes_back(0);
    // Ten attempts, with waits of 10, 20, 40, 80, 160, 320 and four times 640 seconds.
    world.wait(3_189_999);
    assert_eq!(world.messages(anna, "ben")[0].state, Some(State::Sending));
    world.wait(1);
    assert_eq!(world.messages(anna, "ben")[0].state, Some(State::Failed));
}

/// An attempt that was cut short does not count, with or without another relay.
#[test]
fn msg_020_a_connection_that_comes_and_goes_does_not_use_up_the_attempts() {
    for relays in [1, 2] {
        let mut world = World::with_relays(relays);
        let anna = world.device("anna");
        for relay in &mut world.relays {
            relay.refuses = true;
        }
        world.send(anna, "ben", "Hello");
        world.wait(DAY + 1);
        for _ in 0..20 {
            world.relay_goes_away(0);
            world.relay_comes_back(0);
            world.wait(5_000);
        }
        for relay in &mut world.relays {
            relay.refuses = false;
        }
        assert_eq!(world.messages(anna, "ben")[0].state, Some(State::Sending));
        world.relay_goes_away(0);
        world.relay_comes_back(0);
        world.settle();
        assert_eq!(world.messages(anna, "ben")[0].state, Some(State::Sent));
    }
}

#[test]
fn del_001_a_failed_message_of_a_deleted_chat_cannot_be_tried_again() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.relays[0].refuses = true;
    world.send(anna, "ben", "Hello");
    world.wait(25 * 3_600_000);
    let retry = Command::Retry {
        id: world.messages(anna, "ben")[0].id.clone(),
    };
    delete_chat(&mut world, anna, "ben");
    world.relays[0].refuses = false;
    world.command(anna, retry);
    world.wait(60_000);
    assert!(world.relays[0].events.is_empty());
    assert!(world.sql(anna, "SELECT 1 FROM message", &[]).is_empty());
}

#[test]
fn msg_022_no_confirmation_means_three_more_attempts() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    world.send(anna, "ben", "Hello");
    world.settle();
    let mut to_ben = Vec::new();
    for second in 0..120 {
        let reader = id("ben");
        let sent = |e: &&nostr::Event| e.tags.public_keys().any(|key| key.to_hex() == reader);
        to_ben.push(world.relays[0].events.iter().filter(sent).count());
        world.wait(if second == 119 { 24 * 3_600_000 } else { 1_000 });
    }
    let more = |n: usize| to_ben.iter().position(|count| *count > n).unwrap();
    assert_eq!([more(1), more(2), more(3)], [8, 20, 45]);
    assert_eq!(to_ben.last(), Some(&4));
    // One copy for the own devices is enough.
    assert_eq!(world.relays[0].events.len(), 5);
}

/// The repeats that fell into a time without a connection are not made up for.
#[test]
fn msg_022_a_new_connection_gets_one_repeat_at_a_time() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.send(anna, "ben", "Hello");
    world.settle();
    world.relay_goes_away(0);
    world.wait(3_600_000);
    world.relay_comes_back(0);
    world.settle();
    assert_eq!(world.relays[0].events.len(), 3);
    world.wait(3_600_000);
    assert_eq!(world.relays[0].events.len(), 5);
}

#[test]
fn msg_022_a_connection_that_comes_and_goes_does_not_hurry_a_repeat() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.send(anna, "ben", "Hello");
    world.settle();
    for _ in 0..5 {
        world.wait(1_000);
        world.relay_goes_away(0);
        world.relay_comes_back(0);
        world.settle();
    }
    assert_eq!(world.relays[0].events.len(), 2);
}

#[test]
fn msg_022_the_first_confirmation_ends_it() {
    for shows_activity in [true, false] {
        let mut world = World::new();
        let anna = world.device("anna");
        world.command(anna, Command::ShowActivity(shows_activity));
        world.send(anna, "ben", "Hello");
        world.wait(10_000);
        let before = world.relays[0].events.len();
        assert_eq!(before, 3);
        let ben = world.device("ben");
        world.wait(3_600_000);
        assert_eq!(world.shown(ben, "anna"), ["Hello"]);
        // Two envelopes had come in, and Ben confirms each.
        assert_eq!(world.relays[0].events.len(), before + 2);
    }
}

/// The app stops before the other device has confirmed it, also while no relay answers. It
/// goes on at the next start, and that ends too.
#[test]
fn msg_022_a_restart_does_not_end_the_repeats() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    world.send(anna, "ben", "Hello");
    world.settle();
    // Nothing that a relay did not take, and nothing of a group, comes twice.
    let waits = "SELECT 1 FROM outgoing";
    assert_eq!(world.sql(anna, waits, &[]).len(), 1);
    world.wait(10_000);
    assert_eq!(world.relays[0].events.len(), 3);
    world.restart(anna);
    world.wait(7_000);
    assert_eq!(world.relays[0].events.len(), 3);
    world.wait(3_600_000);
    assert_eq!(world.relays[0].events.len(), 6);
    assert!(world.sql(anna, waits, &[]).is_empty());
    world.restart(anna);
    world.wait(3_600_000);
    assert_eq!(world.relays[0].events.len(), 6);
    // The same without a connection: these are not made up for.
    world.send(anna, "ben", "Again");
    world.settle();
    world.relay_goes_away(0);
    world.restart(anna);
    world.wait(3_600_000);
    world.relay_comes_back(0);
    world.wait(3_600_000);
    assert!(world.sql(anna, waits, &[]).is_empty());
    // And a confirmation ends it.
    world.send(anna, "ben", "Once more");
    world.settle();
    world.restart(anna);
    let ben = world.device("ben");
    world.wait(5_000);
    assert_eq!(world.stored(ben, &id("anna")).len(), 3);
    assert!(world.sql(anna, waits, &[]).is_empty());
}
