//! When there is a connection with which relay, and that nothing gets lost by it.
use std::collections::{BTreeMap, BTreeSet};

use nostr::secp256k1::rand::{rngs::StdRng, seq::IteratorRandom, Rng, SeedableRng};
use nostr::Event;
use phantomyard_chat_core::*;
use phantomyard_chat_protocol::crypto::{create_rumor, envelope, unwrap_nip17, V2Context};
use serde_json::json;

use crate::world::{id, keys, World};

const MINUTE: u64 = 60_000;
const HOUR: u64 = 60 * MINUTE;

/// How often a device tried to connect to a relay from now on, during `ms`.
fn attempts(world: &mut World, relay: usize, ms: u64) -> usize {
    let before = world.relays[relay].attempts.len();
    world.wait(ms);
    world.relays[relay].attempts.len() - before
}

fn connected(world: &World, device: usize) -> Vec<usize> {
    let relays = 0..world.relays.len();
    relays.filter(|r| world.is_connected(device, *r)).collect()
}

/// What Anna writes to Ben, with this date on the outside.
fn blurred(world: &World, text: &str, seconds_ago: u64) -> Event {
    let (anna, ben) = (keys("anna"), keys("ben"));
    let tags = vec![vec!["p".into(), id("ben")]];
    let rumor = create_rumor(&anna, text, tags, world.now()).unwrap();
    let date = world.now() - seconds_ago * 1_000;
    let mut random = StdRng::seed_from_u64(world.now());
    envelope(&mut random, &rumor, &anna, &ben.public_key(), date).unwrap()
}

/// A message in a group, which waits for a later part.
fn from_group(text: &str, date: u64) -> Event {
    let (anna, ben) = (keys("anna"), keys("ben"));
    let group = format!("{}{:032}", id("anna"), 1);
    let tags = [["p", &id("ben")], ["group", &group]];
    let tags = tags.map(|tag| tag.map(str::to_owned).to_vec()).to_vec();
    let rumor = create_rumor(&anna, text, tags, date).unwrap();
    let mut random = StdRng::seed_from_u64(date);
    envelope(&mut random, &rumor, &anna, &ben.public_key(), date).unwrap()
}

/// Fills a relay with envelopes for Ben of long ago that cannot be read yet.
fn old_events(world: &mut World, number: u64) {
    let start = world.now() - 30 * 24 * HOUR;
    let events = (0..number).map(|n| from_group(&n.to_string(), start + n * 1_000));
    world.relays[0].events.extend(events);
}

/// Of the last message to Ben.
fn state(world: &World, device: usize) -> State {
    world.messages(device, "ben").last().unwrap().state.unwrap()
}

fn publish_list(world: &mut World, device: usize, relays: &[usize]) {
    let urls: Vec<_> = relays.iter().map(|r| &world.relays[*r].url).collect();
    let text = json!({ "relays": urls }).to_string();
    world.give(device, Input::RelayList(text));
    world.wait(2_000);
}

#[test]
fn rel_001_a_running_app_takes_over_a_new_list() {
    let mut world = World::with_relays(3);
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    for device in [anna, ben] {
        publish_list(&mut world, device, &[0, 1]);
        assert_eq!(connected(&world, device), [0, 1]);
    }
    // Relay 0 leaves and has something for Ben, who is not there; relay 2 is new.
    world.relays[1].refuses = true;
    world.relays[0].refuses = true;
    world.send(anna, "ben", "Hello");
    world.wait(1_000);
    for device in [anna, ben] {
        publish_list(&mut world, device, &[1, 2]);
        assert_eq!(connected(&world, device), [1, 2]);
    }
    world.wait(MINUTE);
    assert_eq!(world.shown(ben, "anna"), ["Hello"]);
    // REL-002: the last list is the one to start with.
    let before = world.relays[0].attempts.len();
    world.restart(ben);
    world.wait(MINUTE);
    assert_eq!(connected(&world, ben), [1, 2]);
    assert_eq!(world.relays[0].attempts.len(), before);
}

#[test]
fn rel_002_a_list_that_is_no_good_changes_nothing() {
    let mut world = World::with_relays(2);
    let anna = world.device("anna");
    for text in [
        "",
        "{\"relays\":",
        "[]",
        r#"{"relays":[]}"#,
        r#"{"relays":"wss://relay0.test"}"#,
        r#"{"relays":["ws://relay0.test","https://relay0.test",7,null,"wss://"]}"#,
    ] {
        world.give(anna, Input::RelayList(text.into()));
        world.wait(MINUTE);
        assert_eq!(connected(&world, anna), [0, 1], "{text}");
    }
    // One good address among the bad ones, and the same one twice.
    let text = r#"{"relays":["ws://x.test","wss://relay1.test/","wss://relay1.test"]}"#;
    world.give(anna, Input::RelayList(text.into()));
    world.wait(MINUTE);
    assert_eq!(connected(&world, anna), [1]);
}

#[test]
fn rel_002_the_list_in_an_update_wins_from_an_older_one() {
    let mut world = World::with_relays(2);
    let anna = world.device("anna");
    publish_list(&mut world, anna, &[0]);
    let list = "SELECT count(*) FROM relay_list WHERE shipped LIKE '%relay1%'";
    assert_eq!(world.sql(anna, list, &[])[0].integer(0), Ok(1));
    let sql = "UPDATE relay_list SET shipped = '{\"relays\":[\"wss://relay0.test\"]}'";
    world.sql(anna, sql, &[]);
    world.restart(anna);
    world.wait(MINUTE);
    assert_eq!(connected(&world, anna), [0, 1]);
}

#[test]
fn rel_010_connections_start_one_after_the_other() {
    let mut world = World::with_relays(7);
    let anna = world.device("anna");
    let start = world.relays[0].attempts[0].0;
    let times = world.relays.iter().map(|relay| relay.attempts[0].0 - start);
    let apart: Vec<u64> = (0..7).map(|n| n * 333).collect();
    assert_eq!(times.collect::<Vec<_>>(), apart);
    assert_eq!(connected(&world, anna).len(), 7);
}

#[test]
fn rel_012_what_you_send_while_a_relay_is_connecting_goes_out() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    // At the start, before anything has answered, and right after waking up.
    world.send(anna, "ben", "one");
    world.wait(1_000);
    world.give(anna, Input::Woke);
    world.send(anna, "ben", "two");
    world.wait(1_000);
    assert_eq!(world.shown(ben, "anna"), ["one", "two"]);
}

#[test]
fn rel_013_a_relay_that_always_refuses_us_gets_few_attempts() {
    let mut world = World::with_relays(2);
    let anna = world.device("anna");
    world.wait(MINUTE);
    world.relay_goes_away(1);
    let relay = &mut world.relays[1];
    (relay.away, relay.asks_sign_in, relay.refuses_sign_in) = (false, true, true);
    let tries = attempts(&mut world, 1, 2 * HOUR);
    assert!((10..=17).contains(&tries), "{tries}");
    // It is the only one, and so what is written waits for it, but not for ever.
    world.relay_goes_away(0);
    world.send(anna, "ben", "Hello");
    world.wait(10 * MINUTE);
    assert!(world.relays[1].events.is_empty());
    world.relays[1].refuses_sign_in = false;
    world.wait(MINUTE);
    assert_eq!(world.relays[1].events.len(), 2);
}

// By the copies for the own devices: the others are repeated.
fn write(world: &mut World, device: usize, times: usize) -> Vec<usize> {
    let count = |world: &World| -> Vec<usize> {
        let sent = |url: &str| {
            let start = format!(" {device} > {url} [\"EVENT\"");
            let own = |line: &&String| line.contains(&start) && line.contains(&id("anna"));
            world.log.iter().filter(own).count()
        };
        world.relays.iter().map(|relay| sent(&relay.url)).collect()
    };
    let before = count(world);
    for _ in 0..times {
        world.send(device, "ben", "Hello");
        world.wait(5_000);
    }
    let after = count(world).into_iter().zip(before);
    after.map(|(after, before)| after - before).collect()
}

#[test]
fn rel_014_a_relay_that_throws_messages_away_gets_none() {
    let mut world = World::with_relays(5);
    world.relays[1].forgets = true;
    let anna = world.device("anna");
    assert_eq!(write(&mut world, anna, 5), [5; 5]);
    assert_eq!(write(&mut world, anna, 5), [5, 0, 5, 5, 5]);
    // Reading from it goes on.
    assert!(world.is_connected(anna, 1));
    let text = blurred(&world, "Hello", 0);
    world.publish(1, text);
    // An hour later it gets five more chances, and then two hours pass.
    world.wait(HOUR);
    assert_eq!(write(&mut world, anna, 6), [6, 5, 6, 6, 6]);
    world.wait(HOUR);
    assert_eq!(write(&mut world, anna, 1), [1, 0, 1, 1, 1]);
    world.wait(HOUR);
    // One success ends it.
    world.relays[1].forgets = false;
    assert_eq!(write(&mut world, anna, 20), [20; 5]);
}

#[test]
fn rel_014_three_relays_always_get_the_message() {
    let mut world = World::with_relays(5);
    for relay in &mut world.relays {
        relay.forgets = true;
    }
    let anna = world.device("anna");
    write(&mut world, anna, 5);
    let sent = write(&mut world, anna, 5);
    assert_eq!(sent.iter().filter(|sent| **sent == 5).count(), 3);
    assert_eq!(sent.iter().sum::<usize>(), 15);
}

#[test]
fn rel_014_only_five_failures_in_a_row_count() {
    let mut world = World::with_relays(5);
    let anna = world.device("anna");
    for _ in 0..3 {
        world.relays[1].forgets = true;
        assert_eq!(write(&mut world, anna, 4), [4; 5]);
        world.relays[1].forgets = false;
        assert_eq!(write(&mut world, anna, 1), [1; 5]);
    }
}

/// It may be that good relays are not connected.
#[test]
fn rel_014_a_bad_relay_that_is_the_only_one_gets_the_message() {
    let mut world = World::with_relays(5);
    world.relays[1].forgets = true;
    let anna = world.device("anna");
    write(&mut world, anna, 5);
    for relay in [0, 2] {
        world.relay_goes_away(relay);
    }
    assert_eq!(write(&mut world, anna, 1), [0, 1, 0, 1, 1]);
    for relay in [3, 4] {
        world.relay_goes_away(relay);
    }
    world.send(anna, "ben", "Hello");
    world.settle();
    assert_eq!(world.messages(anna, "ben")[6].state, Some(State::Sent));
}

#[test]
fn rel_020_after_sleep_every_connection_is_replaced() {
    for sleep in [MINUTE, HOUR, 9 * HOUR] {
        let mut world = World::with_relays(4);
        let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
        world.give(ben, Input::Sleep);
        world.settle();
        assert!(connected(&world, ben).is_empty());
        world.wait(MINUTE.min(5_000));
        // Some systems do not say that they go to sleep: these look fine.
        for relay in 0..4 {
            world.cut(relay);
        }
        world.wait(sleep);
        world.send(anna, "ben", "Hello");
        world.settle();
        for input in [Input::Woke, Input::Visible(true)] {
            world.give(ben, input);
        }
        world.wait(2_000);
        assert_eq!(connected(&world, ben), [0, 1, 2, 3]);
        assert_eq!(world.shown(ben, "anna"), ["Hello"]);
    }
}

#[test]
fn rel_021_a_dead_connection_that_looks_alive_is_replaced() {
    let mut world = World::with_relays(2);
    let ben = world.device("ben");
    world.wait(100_000);
    world.cut(1);
    // Less than a minute, but not at the first miss.
    world.wait(15_000);
    assert_eq!(connected(&world, ben), [0]);
    world.wait(35_000);
    assert_eq!(connected(&world, ben), [0, 1]);
}

/// After waking up one miss is enough.
#[test]
fn rel_021_a_new_connection_that_never_answers_is_replaced_sooner() {
    let mut world = World::with_relays(2);
    let ben = world.device("ben");
    world.wait(MINUTE);
    world.relays[1].delay_ms = 1_000;
    world.give(ben, Input::Woke);
    world.wait(333);
    world.cut(1);
    world.wait(17_000);
    assert_eq!(connected(&world, ben), [0, 1]);
}

#[test]
fn rel_021_a_slow_page_is_no_dead_connection() {
    let mut world = World::new();
    old_events(&mut world, 200);
    // Three a second, so more than a minute for all.
    let ben = world.device("ben");
    while world.sql(ben, "SELECT 1 FROM unread", &[]).len() < 200 {
        world.slow_step(330);
    }
    assert_eq!(world.relays[0].attempts.len(), 1);
    // And the relay does not have to begin again.
    let asked = |line: &&String| line.contains(r#"["REQ","look""#);
    assert_eq!(world.log.iter().filter(asked).count(), 1);
}

#[test]
fn rel_022_a_relay_that_ends_the_live_feed_is_asked_again() {
    let mut world = World::new();
    let ben = world.device("ben");
    world.settle();
    let asked = |world: &World| {
        let asks = |line: &&String| line.contains(r#"> wss://relay0.test ["REQ","inbox""#);
        let time = |line: &String| line.split(' ').next().unwrap().parse::<u64>().unwrap();
        world.log.iter().filter(asks).map(time).collect::<Vec<_>>()
    };
    world.relays[0].ends_feed = true;
    let relay = world.relays[0].url.clone();
    let text = json!(["CLOSED", "inbox", "error: shutting down idle feed"]).to_string();
    world.give(ben, Input::Heard { relay, text });
    world.wait(HOUR);
    let times = asked(&world);
    let waits: Vec<_> = times.windows(2).map(|w| (w[1] - w[0]) / 1000).collect();
    assert_eq!(waits[..8], [5, 10, 20, 40, 80, 160, 300, 300]);
    assert_eq!(world.relays[0].attempts.len(), 1);
    // And then it is really there: sooner than the next question what is new.
    world.relays[0].ends_feed = false;
    world.wait(5 * MINUTE);
    let text = blurred(&world, "Hello", 0);
    world.publish(0, text);
    world.settle();
    assert_eq!(world.shown(ben, "anna"), ["Hello"]);
}

#[test]
fn rel_023_a_network_that_comes_and_goes_puts_no_relay_aside() {
    [3, 5].into_iter().for_each(network_comes_and_goes);
}

fn network_comes_and_goes(relays: usize) {
    let mut world = World::with_relays(relays);
    let anna = world.device("anna");
    world.wait(MINUTE);
    for _ in 0..10 {
        // Nobody says that the network is gone or back.
        for relay in 0..relays {
            world.relay_goes_away(relay);
        }
        world.wait(5 * MINUTE);
        for relay in &mut world.relays {
            relay.away = false;
        }
        world.wait(13_000);
        assert_eq!(connected(&world, anna).len(), relays);
        world.wait(MINUTE);
    }
}

#[test]
fn rel_023_a_relay_that_fails_alone_is_put_aside_alone() {
    let mut world = World::with_relays(5);
    let anna = world.device("anna");
    world.wait(MINUTE);
    world.relay_goes_away(2);
    world.wait(HOUR);
    assert!(attempts(&mut world, 2, 14 * MINUTE) <= 1);
    world.relay_goes_away(3);
    world.wait(5_000);
    world.relays[3].away = false;
    world.wait(10_000);
    assert_eq!(connected(&world, anna), [0, 1, 3, 4]);
}

#[test]
fn rel_024_two_hours_with_a_bad_relay_is_about_fifteen_attempts() {
    let mut world = World::with_relays(4);
    world.relays[1].dark = true;
    world.relays[2].hangs_up = true;
    world.device("anna");
    let before = world.relays[2].attempts.len();
    let never = attempts(&mut world, 1, 2 * HOUR);
    let at_once = world.relays[2].attempts.len() - before;
    assert!((13..=17).contains(&never), "{never}");
    assert!((13..=17).contains(&at_once), "{at_once}");
    assert_eq!(world.relays[0].attempts.len(), 1);
}

#[test]
fn rel_024_at_most_three_relays_are_put_aside() {
    let mut world = World::with_relays(6);
    let anna = world.device("anna");
    world.wait(MINUTE);
    for relay in 1..6 {
        world.relay_goes_away(relay);
    }
    world.wait(HOUR);
    let tries: Vec<_> = (0..6).map(|r| world.relays[r].attempts.len()).collect();
    world.wait(10 * MINUTE);
    let tries = (0..6).map(|r| world.relays[r].attempts.len() - tries[r]);
    let often = tries.filter(|tries| *tries >= 55).count();
    assert_eq!(often, 2);
    assert_eq!(connected(&world, anna), [0]);
}

#[test]
fn rel_024_with_all_relays_down_the_first_that_returns_is_used_within_a_minute() {
    for (relays, back) in [(1, 0), (2, 1), (5, 0), (5, 4)] {
        let mut world = World::with_relays(relays);
        let anna = world.device("anna");
        world.wait(MINUTE);
        // One by one, so that some have been put aside for long.
        for relay in 0..relays {
            world.relay_goes_away(relay);
            world.wait(HOUR);
        }
        world.relays[back].away = false;
        world.wait(MINUTE);
        assert_eq!(connected(&world, anna), [back]);
    }
}

#[test]
fn rel_025_without_a_network_there_are_no_attempts() {
    let mut world = World::with_relays(4);
    let anna = world.device("anna");
    world.wait(MINUTE);
    world.give(anna, Input::Network(false));
    for relay in 0..4 {
        world.relay_goes_away(relay);
    }
    assert_eq!(attempts(&mut world, 0, 30 * MINUTE), 0);
    for relay in &mut world.relays {
        relay.away = false;
    }
    let before: Vec<_> = world.relays.iter().map(|r| r.attempts.len()).collect();
    world.give(anna, Input::Network(true));
    world.wait(1_000);
    assert_eq!(connected(&world, anna).len(), 4);
    let after = world.relays.iter().map(|r| r.attempts.len());
    assert!(after.zip(before).all(|(after, before)| after == before + 1));
}

#[test]
fn rel_026_relays_that_come_and_go_do_not_start_everything_again() {
    let mut world = World::with_relays(3);
    old_events(&mut world, 300);
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.wait(MINUTE);
    let before = world.relays[0].fetched;
    for n in 0..30 {
        world.relay_goes_away(n % 3);
        world.wait(5_000);
        world.relays[n % 3].away = false;
        // What you do shows at once, whatever is going on.
        world.changes(anna);
        world.send(anna, "ben", "Hello");
        assert!(matches!(world.changes(anna)[..], [Change::Message(_)]));
        world.wait(5_000);
    }
    // Connections that break so soon are no success, so it may take a minute.
    world.wait(MINUTE);
    assert_eq!(world.shown(ben, "anna").len(), 30);
    // Only the recent messages, never the 300 old ones.
    let again = world.relays[0].fetched - before;
    assert!(again < 1_000, "{again}");
    assert!(!world.log.iter().any(|line| line.len() > 200_000));
}

#[test]
fn rel_028_in_the_background_there_are_only_short_looks() {
    let mut world = World::with_relays(2);
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.wait(MINUTE);
    world.give(ben, Input::Visible(false));
    world.wait(59_000);
    assert_eq!(connected(&world, ben), [0, 1]);
    world.wait(2_000);
    assert!(connected(&world, ben).is_empty());
    // A look after 10 seconds, which ends as soon as it has all, and then after 20.
    let before = world.relays[0].attempts.len();
    world.wait(10_000);
    assert_eq!(world.relays[0].attempts.len(), before + 1);
    assert!(connected(&world, ben).is_empty());
    // Slower and slower, up to every two minutes, and each brings what is new.
    world.wait(HOUR);
    let mut seen = 0;
    for _ in 0..10 {
        world.send(anna, "ben", "Hello");
        world.wait(2 * MINUTE);
        seen += 1;
        assert_eq!(world.shown(ben, "anna").len(), seen);
        assert!(connected(&world, ben).is_empty());
    }
    let looks = attempts(&mut world, 0, HOUR);
    assert!((30..=36).contains(&looks), "{looks}");
}

#[test]
fn rel_028_sending_connects_at_once() {
    let mut world = World::with_relays(2);
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.give(anna, Input::Visible(false));
    world.wait(HOUR);
    world.wait(30_000);
    assert!(connected(&world, anna).is_empty());
    world.send(anna, "ben", "Hello");
    world.wait(400);
    assert_eq!(world.shown(ben, "anna"), ["Hello"]);
    world.wait(20_000);
    assert!(connected(&world, anna).is_empty());
}

/// Nobody confirms it, so it has three repeats (MSG-022), and they can wait.
#[test]
fn rel_028_a_repeat_does_not_keep_the_connections_open() {
    let mut world = World::with_relays(2);
    let anna = world.device("anna");
    world.wait(MINUTE);
    world.give(anna, Input::Sleep);
    world.wait(1_000);
    world.send(anna, "ben", "Hello");
    world.wait(3_000);
    assert_eq!(state(&world, anna), State::Sent);
    assert!(connected(&world, anna).is_empty());
    world.wait(HOUR);
    // Every one comes, at a look.
    let to_ben = |event: &&Event| {
        event
            .tags
            .public_keys()
            .any(|key| key.to_hex() == id("ben"))
    };
    let given = world.relays[0].events.iter().filter(to_ben).count();
    assert_eq!(given, 4);
}

#[test]
fn rel_028_a_message_keeps_the_connections_open_until_a_relay_has_it() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.wait(MINUTE);
    world.relays[0].refuses = true;
    world.send(anna, "ben", "Hello");
    world.give(anna, Input::Visible(false));
    for _ in 0..20 {
        world.wait(MINUTE);
        assert_eq!(connected(&world, anna), [0]);
    }
    // But not when the phone puts the app to sleep.
    world.give(anna, Input::Sleep);
    assert!(connected(&world, anna).is_empty());
    world.relays[0].refuses = false;
    world.wait(12_000);
    assert_eq!(state(&world, anna), State::Sent);
    assert!(connected(&world, anna).is_empty());
}

#[test]
fn rel_028_a_receipt_goes_out_in_a_look_but_does_not_hold_it_up() {
    let mut world = World::new();
    world.relays[0].delay_ms = 100;
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.wait(MINUTE);
    world.give(ben, Input::Sleep);
    world.send(anna, "ben", "Hello");
    world.wait(12_000);
    assert_eq!(state(&world, anna), State::Delivered);
    assert!(connected(&world, ben).is_empty());
    // A relay that never answers to it gets it once in every look.
    world.send(anna, "ben", "Hello again");
    world.wait(1_000);
    world.relays[0].silent = true;
    let mut open = 0;
    for _ in 0..600 {
        world.wait(1_000);
        open += connected(&world, ben).len();
    }
    // About seven looks of ten seconds.
    assert!((30..=90).contains(&open), "{open}");
    world.relays[0].silent = false;
    world.wait(2 * MINUTE);
    assert_eq!(state(&world, anna), State::Delivered);
}

/// The message is stored, and the receipt made, just after the connections closed.
#[test]
fn rel_028_a_receipt_does_not_connect_by_itself() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.wait(MINUTE);
    world.store_is_stuck(ben, true);
    world.send(anna, "ben", "Hello");
    world.wait(1_000);
    world.give(ben, Input::Sleep);
    world.store_is_stuck(ben, false);
    assert_eq!(attempts(&mut world, 0, 9_000), 0);
    assert_eq!(state(&world, anna), State::Sent);
    world.wait(5_000);
    assert_eq!(state(&world, anna), State::Delivered);
}

#[test]
fn rel_028_who_returns_during_a_look_stays_connected() {
    let mut world = World::new();
    world.relays[0].delay_ms = 1_000;
    let ben = world.device("ben");
    world.wait(MINUTE);
    world.give(ben, Input::Visible(false));
    world.wait(70_500);
    assert_eq!(connected(&world, ben), [0]);
    let before = world.relays[0].attempts.len();
    world.give(ben, Input::Visible(true));
    // A visible app stays connected, however long you do nothing.
    world.wait(9 * HOUR);
    assert_eq!(connected(&world, ben), [0]);
    assert_eq!(world.relays[0].attempts.len(), before);
}

#[test]
fn rel_029_the_log_says_what_happened_once() {
    let mut world = World::with_relays(4);
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.wait(MINUTE);
    let start = world.notes(ben).join("\n");
    assert!(start.contains("relay0.test: attempt 1 works, answer in 0 ms"));
    world.relay_goes_away(1);
    world.wait(HOUR);
    let alone = world.notes(ben);
    assert_eq!(alone.len(), 5, "{alone:#?}");
    let first = "relay1.test: it went away, attempt 1 failed, next in 1 s or less";
    assert_eq!(alone[0], first);
    let last = "relay1.test: it is away, attempt 9 failed, next in 900 s or less";
    assert_eq!(alone[4], last);

    // An hour without a network, whether the device knows it or not.
    for says_so in [true, false] {
        if says_so {
            world.give(ben, Input::Network(false));
        }
        for relay in 0..4 {
            world.relay_goes_away(relay);
        }
        world.wait(HOUR);
        for relay in &mut world.relays {
            relay.away = false;
        }
        if says_so {
            world.give(ben, Input::Network(true));
        }
        world.wait(MINUTE);
        let notes = world.notes(ben);
        assert!((4..=12).contains(&notes.len()), "{notes:#?}");
        assert!(notes.last().unwrap().contains("works"));
    }

    world.relays[0].delay_ms = 70;
    world.give(ben, Input::Woke);
    world.wait(1_000);
    world.send(anna, "ben", "secret text");
    world.wait(2_000);
    let notes = world.notes(ben).join("\n");
    assert!(notes.contains("ms after waking up"), "{notes}");
    assert!(notes.contains("first message"), "{notes}");
    // SEC-024
    let all = [start, alone.join("\n"), notes, world.notes(anna).join("\n")];
    for private in ["secret", &id("anna")[..8], &id("ben")[..8]] {
        assert!(!all.iter().any(|text| text.contains(private)));
    }
}

#[test]
fn rel_040_a_message_the_relay_does_not_announce_still_comes() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.wait(MINUTE);
    world.relays[0].announces_nothing = true;
    world.send(anna, "ben", "Hello");
    world.settle();
    assert!(world.shown(ben, "anna").is_empty());
    world.wait(15_000);
    assert_eq!(world.shown(ben, "anna"), ["Hello"]);
}

/// As many as someone in busy groups may have. They come from the store: a relay may
/// have forgotten them.
#[test]
fn rel_040_what_could_not_be_read_is_opened_again_at_a_start() {
    let mut world = World::new();
    old_events(&mut world, 600);
    let ben = world.device("ben");
    world.wait(MINUTE);
    world.relays[0].events.clear();
    // An earlier version could not read the second.
    let event = blurred(&world, "Hello", 0);
    let (id, json) = (event.id.to_hex(), serde_json::to_string(&event).unwrap());
    for row in [["damaged", "{"], [&id, &json]] {
        let add = "INSERT INTO unread (id, spare, event) VALUES (?1, 0, ?2)";
        world.sql(ben, add, &row);
    }
    world.restart(ben);
    world.settle();
    assert_eq!(world.shown(ben, "anna"), ["Hello"]);
    // The others stay for the next version.
    assert_eq!(world.sql(ben, "SELECT 1 FROM unread", &[]).len(), 601);
    assert_eq!(world.sql(ben, "SELECT 1 FROM handled", &[]).len(), 1);
}

/// A relay sends the same envelope while the store looks for it.
#[test]
fn rel_040_what_is_opened_again_may_come_in_at_the_same_moment() {
    let mut world = World::new();
    let ben = world.device("ben");
    world.wait(MINUTE);
    let event = blurred(&world, "Hello", 0);
    let row = [&*event.id.to_hex(), &serde_json::to_string(&event).unwrap()];
    let add = "INSERT INTO unread (id, spare, event) VALUES (?1, 0, ?2)";
    world.sql(ben, add, &row);
    world.store_is_stuck(ben, true);
    world.restart(ben);
    world.store_is_stuck(ben, true);
    world.step_store(ben);
    world.wait(1_000);
    world.publish(0, event);
    world.wait(1_000);
    world.store_is_stuck(ben, false);
    world.settle();
    assert_eq!(world.shown(ben, "anna"), ["Hello"]);
}

/// It comes again with every question for two minutes, and opening it is expensive.
#[test]
fn rel_040_what_cannot_be_read_is_opened_only_once() {
    let mut world = World::new();
    let ben = world.device("ben");
    world.wait(MINUTE);
    let event = from_group("Hello", world.now());
    world.publish(0, event);
    world.settle();
    world.store_is_stuck(ben, true);
    world.replay(0);
    world.settle();
    world.step_store(ben);
    world.store_fails(ben, 1);
    world.store_is_stuck(ben, false);
    world.settle();
    assert_eq!(world.fails_left(ben), 1, "the store was asked for more");
}

/// Fills `unread` with this many envelopes of a million bytes.
fn fill(world: &mut World, device: usize, spare: &str, number: usize) {
    let add = "INSERT INTO unread (id, spare, event)
         SELECT hex(randomblob(32)), CAST(?1 AS INTEGER), printf('%.*c', 1000000, 'x')";
    for _ in 0..number {
        world.sql(device, add, &[spare]);
    }
}

/// How many millions of bytes there are, of all and of what no key opens.
fn size(world: &mut World, device: usize) -> [i64; 2] {
    let size = "SELECT sum(length(event)), coalesce(sum(length(event) * spare), 0) FROM unread";
    let row = &world.sql(device, size, &[])[0];
    [0, 1].map(|column| row.integer(column).unwrap() / 1_000_000)
}

/// In the envelope of today's app, which says nothing about who sent it.
fn from_stranger(world: &World) -> Event {
    let context = V2Context::new(keys("stranger"));
    let ben = keys("ben").public_key();
    context.wrap(&ben, "Buy this", None, world.now()).unwrap().0
}

#[test]
fn rel_040_a_flood_from_a_stranger_pushes_out_no_group_message() {
    let mut world = World::new();
    let ben = world.device("ben");
    world.wait(MINUTE);
    let group = from_group("Hello", world.now());
    let kept = group.id.to_hex();
    world.publish(0, group);
    world.settle();
    for _ in 0..3 {
        fill(&mut world, ben, "1", 8);
        let event = from_stranger(&world);
        world.publish(0, event);
        world.wait(1_000);
        // The newest of them stay.
        assert_eq!(size(&mut world, ben), [7, 7]);
    }
    let is_here = "SELECT 1 FROM unread WHERE id = ?1";
    assert_eq!(world.sql(ben, is_here, &[&kept]).len(), 1);
}

/// It is not thrown away with what strangers send once its date can be true.
#[test]
fn rel_040_a_group_message_dated_ahead_is_kept_like_the_others_later() {
    let mut world = World::new();
    let ben = world.device("ben");
    world.clock_is_off(ben, -4 * 24 * HOUR as i64);
    world.wait(1_000);
    let group = from_group("Hello", world.now());
    world.publish(0, group);
    world.settle();
    let spare = |world: &mut World| {
        world.sql(ben, "SELECT spare FROM unread", &[])[0]
            .integer(0)
            .ok()
    };
    assert_eq!(spare(&mut world), Some(1));
    world.clock_is_off(ben, 0);
    world.restart(ben);
    world.settle();
    assert_eq!(spare(&mut world), Some(0));
}

/// Then what no key opens goes first, and after that the oldest.
#[test]
fn rel_040_what_cannot_be_read_yet_has_a_limit() {
    let mut world = World::new();
    let ben = world.device("ben");
    world.wait(MINUTE);
    let mut events = ["first", "last"]
        .map(|text| from_group(text, world.now()))
        .into_iter();
    let mut add = |world: &mut World| {
        let event = events.next().unwrap();
        let id = event.id.to_hex();
        world.publish(0, event);
        world.settle();
        id
    };
    let first = add(&mut world);
    fill(&mut world, ben, "1", 7);
    fill(&mut world, ben, "0", 57);
    let is_here = "SELECT 1 FROM unread WHERE id = ?1";
    assert_eq!(world.sql(ben, is_here, &[&first]).len(), 1);
    let last = add(&mut world);
    assert_eq!(size(&mut world, ben), [57, 0]);
    let here = [&first, &last].map(|id| world.sql(ben, is_here, &[id]).len());
    assert_eq!(here, [1, 1]);
    fill(&mut world, ben, "0", 8);
    let event = from_group("one more", world.now());
    world.publish(0, event);
    world.settle();
    assert_eq!(size(&mut world, ben), [57, 0]);
    let here = [&first, &last].map(|id| world.sql(ben, is_here, &[id]).len());
    assert_eq!(here, [0, 1]);
}

/// Every answer is an envelope too, so a quick talk fills more than one page.
#[test]
fn rel_040_a_busy_minute_causes_no_rush() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    for _ in 0..60 {
        world.send(anna, "ben", "Hello");
        world.wait(1_000);
    }
    let before = world.log.len();
    world.wait(MINUTE);
    let start = format!(" {ben} > ");
    let asks = |line: &&String| line.contains(&start) && line.contains("[\"REQ\",\"look\"");
    let asked = world.log[before..].iter().filter(asks).count();
    assert!((4..=12).contains(&asked), "{asked}");
}

#[test]
fn rel_041_a_new_connection_fetches_only_what_is_missing() {
    let mut world = World::new();
    old_events(&mut world, 1_200);
    let ben = world.device("ben");
    world.wait(MINUTE);
    assert_eq!(world.sql(ben, "SELECT 1 FROM unread", &[]).len(), 1_200);
    let before = world.relays[0].fetched;
    for n in 0..10 {
        let text = blurred(&world, "Hello", 0);
        world.publish(0, text);
        world.relay_goes_away(0);
        world.relay_comes_back(0);
        world.wait(MINUTE);
        assert_eq!(world.shown(ben, "anna").len(), n + 1);
    }
    let again = world.relays[0].fetched - before;
    assert!(again < 200, "{again}");
}

/// Also when a relay gives small pages, and with many in one second.
#[test]
fn rel_041_a_long_catch_up_goes_on_after_a_stop_halfway() {
    let mut world = World::new();
    world.relays[0].page = Some(40);
    old_events(&mut world, 400);
    for event in &mut world.relays[0].events[100..130] {
        *event = from_group(&event.id.to_hex(), world_second() * 1_000);
    }
    let ben = world.device("ben");
    let count = |world: &mut World| world.sql(ben, "SELECT 1 FROM unread", &[]).len();
    while count(&mut world) < 200 {
        assert!(world.step());
    }
    let fetched = world.relays[0].fetched;
    world.restart(ben);
    world.settle();
    // The page that was not finished comes again, and the newest ones are looked at.
    assert_eq!(count(&mut world), 400);
    let rest = world.relays[0].fetched - fetched;
    assert!(rest <= 200 + 2 * 40 + 20, "{rest}");
    // A connection that ends halfway is no reason to begin again either.
    let place = &world.sql(ben, "SELECT complete, look_until FROM relay", &[])[0];
    assert_eq!(place.integer(0), Ok(world.now() as i64 / 1000));
    assert!(place.integer(1).is_err());
}

fn world_second() -> u64 {
    1_798_761_600 - 30 * 86_400 + 115
}

#[test]
fn rel_041_the_moment_waits_for_what_is_not_saved_yet() {
    let mut world = World::new();
    let ben = world.device("ben");
    world.wait(MINUTE);
    world.relays[0].announces_nothing = true;
    let text = blurred(&world, "Hello", 0);
    world.publish(0, text);
    let start = world.now() / 1000;
    // The message is written again after 1,910 seconds, everything else sooner.
    world.store_fails(ben, 100_000);
    world.wait(1_300_000);
    world.store_fails(ben, 0);
    while world.shown(ben, "anna").is_empty() {
        let place = &world.sql(ben, "SELECT complete FROM relay", &[])[0];
        assert!(place.integer(0).unwrap() as u64 <= start);
        world.wait(1_000);
    }
}

/// So many envelopes for Ben of this second, and always another text.
fn crowd(number: usize, second: u64) -> Vec<Event> {
    let text = |n| format!("{second}, {n}");
    (0..number)
        .map(|n| from_group(&text(n), second * 1_000))
        .collect()
}

fn count(world: &mut World, device: usize) -> usize {
    world.sql(device, "SELECT 1 FROM unread", &[]).len()
}

/// The moment up to which everything is in.
fn moment(world: &mut World, device: usize) -> Option<u64> {
    let row = world.sql(device, "SELECT complete FROM relay", &[]);
    Some(row.first()?.integer(0).ok()? as u64)
}

/// Ten older ones, this many in one second, and ten newer ones.
fn relay_with_a_crowd(number: usize) -> (World, u64) {
    let mut world = World::new();
    let second = world.now() / 1_000 - 10 * 3_600;
    let others = |from: u64| (0..10).flat_map(move |n| crowd(1, from + n * 60));
    let events = others(second - 3_600).chain(crowd(number, second));
    world.relays[0].events = events.chain(others(second + 3_600)).collect();
    (world, second)
}

#[test]
fn rel_041_the_moment_does_not_pass_a_second_that_did_not_fit() {
    for answer in [None, Some("no"), Some("nothing")] {
        let (mut world, second) = relay_with_a_crowd(501);
        world.relays[0].page = Some(500);
        world.relays[0].no_more_than_500 = answer;
        let ben = world.device("ben");
        world.wait(HOUR);
        assert_eq!(count(&mut world, ben), 520);
        assert_eq!(moment(&mut world, ben), Some(second));
        assert_ne!(world.networks(ben).last(), Some(&Network::Syncing));
        assert_eq!(world.relays[0].attempts.len(), 1);
    }
}

/// The limit that counts is that of the relay, here 40, and not the 500 we ask for.
#[test]
fn rel_041_fifty_in_one_second_at_a_relay_that_gives_forty() {
    for more_on_request in [false, true] {
        let mut world = World::new();
        world.relays[0].page = Some(40);
        world.relays[0].large_page = more_on_request.then_some(usize::MAX);
        old_events(&mut world, 400);
        for event in &mut world.relays[0].events[100..150] {
            *event = from_group(&event.id.to_hex(), world_second() * 1_000);
        }
        let ben = world.device("ben");
        world.wait(MINUTE);
        let start = world.now() / 1_000 - 60;
        if more_on_request {
            // Everything is in, and the moment is that of the look.
            assert_eq!(count(&mut world, ben), 400);
            assert_eq!(moment(&mut world, ben), Some(start));
        } else {
            // Ten of that second never come. The moment stays there, also later.
            assert_eq!(count(&mut world, ben), 390);
            world.wait(3 * HOUR);
            assert_eq!(moment(&mut world, ben), Some(world_second()));
        }
    }
}

/// 50 in one second with 100 older and 250 newer ones, at a relay that gives 40, and
/// this many when it is asked for more than 500.
fn relay_with_small_large_answers(large_page: usize) -> World {
    let mut world = World::new();
    world.relays[0].page = Some(40);
    world.relays[0].large_page = Some(large_page);
    old_events(&mut world, 400);
    for event in &mut world.relays[0].events[100..150] {
        *event = from_group(&event.id.to_hex(), world_second() * 1_000);
    }
    world
}

fn remembered(world: &mut World, device: usize) -> Vec<u64> {
    let all = "SELECT value FROM relay, json_each(relay.full)";
    let rows = world.sql(device, all, &[]);
    rows.iter()
        .map(|row| row.integer(0).unwrap() as u64)
        .collect()
}

/// It may fall back to a smaller page, or give nothing, when it is asked for so many.
/// Neither says that there is no more.
#[test]
fn rel_041_a_small_answer_to_a_large_question_is_not_the_last_page() {
    for (large_page, stops) in [(10, false), (10, true), (0, false), (0, true)] {
        let mut world = relay_with_small_large_answers(large_page);
        let ben = world.device("ben");
        if stops {
            let until = "SELECT 1 FROM relay WHERE look_until < CAST(?1 AS INTEGER)";
            let second = world_second().to_string();
            let mut steps = 0..100_000;
            while world.sql(ben, until, &[&second]).is_empty() {
                assert!(steps.next().is_some() && world.step(), "{large_page}");
            }
            assert!(count(&mut world, ben) < 390);
            world.restart(ben);
        }
        world.wait(HOUR);
        assert_eq!(count(&mut world, ben), 390, "{large_page}, {stops}");
        assert_eq!(moment(&mut world, ben), Some(world_second()));
        assert_eq!(remembered(&mut world, ben), [world_second()]);
    }
}

/// Five of that second and five older ones: the second is in, and no more than that.
#[test]
fn rel_041_a_small_answer_with_older_ones_in_it_is_not_the_last_page_either() {
    let mut world = relay_with_small_large_answers(10);
    // All that are newer have been left out already: the question ends at the second.
    world.relays[0].large_skips = 45;
    let older = world.relays[0].events[..100].iter();
    let older: Vec<String> = older.map(|event| event.id.to_hex()).collect();
    let ben = world.device("ben");
    world.wait(HOUR);
    let is_here = "SELECT 1 FROM unread WHERE id = ?1";
    let here = older
        .iter()
        .filter(|id| !world.sql(ben, is_here, &[id]).is_empty());
    assert_eq!(here.count(), 100);
    assert!(remembered(&mut world, ben).is_empty());
    assert!(moment(&mut world, ben) > Some(world.now() / 1_000 - 600));
}

/// Three seconds are remembered, and at every start one of them is tried again.
#[test]
fn rel_041_trying_a_second_again_forgets_no_other() {
    let mut world = World::new();
    world.relays[0].page = Some(40);
    let first = world.now() / 1_000 - 100 * 3_600;
    let seconds = [first, first + 60, first + 120];
    world.relays[0].events = seconds.iter().flat_map(|s| crowd(50, *s)).collect();
    let ben = world.device("ben");
    world.wait(MINUTE);
    assert_eq!(remembered(&mut world, ben), seconds);
    for large_page in [10, 0] {
        world.relays[0].large_page = Some(large_page);
        for _ in 0..3 {
            // Another second of the clock, so another one's turn.
            world.wait(61_000);
            let before = world.log.len();
            world.restart(ben);
            world.wait(MINUTE);
            let large = |line: &&String| line.contains(r#""limit":2000"#);
            assert_eq!(world.log[before..].iter().filter(large).count(), 1);
            assert_eq!(remembered(&mut world, ben), seconds, "{large_page}");
            assert_eq!(moment(&mut world, ben), Some(first));
        }
    }
    // Five of the newest and five of the one before: only the newest is in.
    world.relays[0].large_page = Some(10);
    world.relays[0].large_skips = 45;
    for _ in 0..3 {
        world.wait(61_000);
        world.restart(ben);
        world.wait(MINUTE);
        assert_eq!(moment(&mut world, ben), Some(first));
    }
    assert_eq!(remembered(&mut world, ben), [first]);
}

/// A large answer on the way may bring what was to be tried again.
#[test]
fn rel_041_what_has_come_on_the_way_is_not_tried_again() {
    let mut world = World::new();
    world.relays[0].page = Some(40);
    let second = world.now() / 1_000 - 10 * 3_600;
    world.relays[0].events = crowd(1, second - 60);
    world.relays[0].events.extend(crowd(50, second));
    let ben = world.device("ben");
    world.wait(MINUTE);
    assert_eq!(remembered(&mut world, ben), [second]);
    world.relays[0].events.extend(crowd(30, second + 60));
    world.relays[0].large_page = Some(usize::MAX);
    let before = world.log.len();
    world.restart(ben);
    world.wait(MINUTE);
    assert!(remembered(&mut world, ben).is_empty());
    let large = |line: &&String| line.contains(r#""limit":2000"#);
    assert_eq!(world.log[before..].iter().filter(large).count(), 1);
}

#[test]
fn rel_041_a_stop_does_not_forget_the_second_that_did_not_fit() {
    let (mut world, second) = relay_with_a_crowd(501);
    world.relays[0].page = Some(500);
    let ben = world.device("ben");
    let until = "SELECT 1 FROM relay WHERE look_until < CAST(?1 AS INTEGER)";
    while world.sql(ben, until, &[&second.to_string()]).is_empty() {
        assert!(world.step());
    }
    assert!(count(&mut world, ben) < 520);
    world.restart(ben);
    world.wait(HOUR);
    assert_eq!(count(&mut world, ben), 520);
    assert_eq!(moment(&mut world, ben), Some(second));
}

/// A relay may hang up at the large question instead of refusing it.
#[test]
fn rel_041_a_connection_that_ends_at_the_large_question_holds_up_nothing() {
    let (mut world, second) = relay_with_a_crowd(501);
    world.relays[0].page = Some(500);
    let ben = world.device("ben");
    world.wait_for(&["> wss", r#""limit":2000"#]);
    world.relay_goes_away(0);
    let before = world.log.len();
    world.relay_comes_back(0);
    world.wait(MINUTE);
    assert_eq!(count(&mut world, ben), 520);
    assert_eq!(moment(&mut world, ben), Some(second));
    let large = |line: &String| line.contains(r#""limit":2000"#);
    assert!(!world.log[before..].iter().any(large));
}

#[test]
fn rel_041_a_relay_that_gives_more_when_asked_gives_all_of_the_second() {
    for number in [500, 501, 1_999] {
        let (mut world, second) = relay_with_a_crowd(number);
        let ben = world.device("ben");
        world.wait(10 * MINUTE);
        assert_eq!(count(&mut world, ben), number + 20);
        assert!(moment(&mut world, ben) > Some(second + 10 * 3_600));
    }
}

/// Nothing tells such a second from one with more in it.
#[test]
fn rel_041_exactly_a_full_page_in_one_second_stays_in_doubt() {
    let (mut world, second) = relay_with_a_crowd(500);
    world.relays[0].page = Some(500);
    let ben = world.device("ben");
    world.wait(10 * MINUTE);
    assert_eq!(count(&mut world, ben), 520);
    assert_eq!(moment(&mut world, ben), Some(second));
    // It costs nothing at the questions every 15 seconds.
    let fetched = world.relays[0].fetched;
    world.wait(HOUR);
    assert_eq!(world.relays[0].fetched, fetched);
    // At a start it is tried again. Beside it come the others, once, and the live feed.
    world.restart(ben);
    world.wait(10 * MINUTE);
    assert_eq!(world.relays[0].fetched - fetched, 500 + 20 + 1);
    // And when the relay has become more generous:
    world.relays[0].page = None;
    world.restart(ben);
    world.wait(10 * MINUTE);
    assert!(moment(&mut world, ben) > Some(second + 10 * 3_600));
}

/// Also when it is so old that no look for blurred dates comes there.
#[test]
fn rel_041_an_old_second_that_did_not_fit_is_tried_again() {
    let (mut world, second) = relay_with_a_crowd(501);
    world.relays[0].page = Some(500);
    let ben = world.device("ben");
    world.wait(100 * HOUR);
    assert_eq!(count(&mut world, ben), 520);
    world.relays[0].page = None;
    world.relay_goes_away(0);
    world.relay_comes_back(0);
    world.wait(HOUR);
    assert_eq!(count(&mut world, ben), 521);
    assert!(moment(&mut world, ben) > Some(second + 90 * 3_600));
}

/// Twenty are enough to ask whether there were more, and that stays cheap.
#[test]
fn rel_041_a_few_in_one_second_do_not_bring_back_the_past() {
    let mut world = World::new();
    old_events(&mut world, 1_000);
    let ben = world.device("ben");
    world.wait(HOUR);
    let fetched = world.relays[0].fetched;
    for event in crowd(25, world.now() / 1_000) {
        world.publish(0, event);
    }
    world.wait(10 * MINUTE);
    // About nine looks: twice these, and four times as many to get past them.
    let fetched = world.relays[0].fetched - fetched;
    assert!(fetched <= 9 * 6 * 25, "{fetched}");
    assert!(moment(&mut world, ben) > Some(world.now() / 1_000 - 600));
}

/// For three hours a stranger sends 60 with one date every five minutes, and the
/// connection ends every ten. The relay gives 50 at once.
#[test]
fn rel_041_a_flood_in_single_seconds_costs_a_fixed_number_of_times_its_size() {
    let mut world = World::new();
    world.relays[0].page = Some(50);
    let ben = world.device("ben");
    world.wait(MINUTE);
    let (fetched, start) = (world.relays[0].fetched, world.log.len());
    for n in 0..36 {
        for event in crowd(60, world.now() / 1_000) {
            world.publish(0, event);
        }
        world.wait(5 * MINUTE);
        if n % 2 == 1 {
            world.relay_goes_away(0);
            world.relay_comes_back(0);
            world.wait(1_000);
        }
        assert_ne!(world.networks(ben).last(), Some(&Network::Syncing));
    }
    assert_eq!(count(&mut world, ben), 36 * 60);
    let fetched = world.relays[0].fetched - fetched;
    let asks = |line: &&String| line.contains(r#"> wss://relay0.test ["REQ","#);
    let asked = world.log[start..].iter().filter(asks).count();
    // Three pages when it is new, and when it is tried again.
    assert!(fetched < 36 * 150 + 4 * 50 + 100, "{fetched}");
    assert!(asked < 1_500, "{asked}");
    let fetched = world.relays[0].fetched;
    world.wait(HOUR);
    assert!(world.relays[0].fetched - fetched <= 50);
}

/// What is remembered of them has a limit, and the moment stays where it was.
#[test]
fn rel_041_more_full_seconds_than_are_remembered_do_not_move_the_moment() {
    let mut world = World::new();
    world.relays[0].page = Some(20);
    let first = world.now() / 1_000 - 10 * 3_600;
    let crowds = (0..110).flat_map(|n| crowd(21, first + n * 60));
    world.relays[0].events = crowds.collect();
    let ben = world.device("ben");
    world.wait(MINUTE);
    assert_eq!(count(&mut world, ben), 110 * 20);
    let remembered = "SELECT 1 FROM relay, json_each(relay.full)";
    assert_eq!(world.sql(ben, remembered, &[]).len(), 100);
    assert_eq!(moment(&mut world, ben), Some(first));
    // Also when the rest has come in the meantime.
    world.relays[0].page = None;
    world.restart(ben);
    for _ in 0..3 {
        world.wait(HOUR);
        world.restart(ben);
    }
    assert_eq!(moment(&mut world, ben), Some(first));
    assert_ne!(world.networks(ben).last(), Some(&Network::Syncing));
}

/// A new envelope with an old date says nothing about how far back the page came.
#[test]
fn rel_041_a_blurred_date_while_the_store_is_busy_skips_nothing() {
    let mut world = World::new();
    world.relays[0].page = Some(40);
    old_events(&mut world, 200);
    let ben = world.device("ben");
    while world.relays[0].fetched < 41 {
        assert!(world.step());
    }
    world.store_is_stuck(ben, true);
    world.settle();
    let older = world.now() - 31 * 24 * HOUR;
    world.publish(0, from_group("older", older));
    world.settle();
    world.store_is_stuck(ben, false);
    world.settle();
    assert_eq!(count(&mut world, ben), 201);
}

/// A question is repeated while the store is busy. The second answer may come when
/// the next question is out, and must not count for that one.
#[test]
fn rel_041_an_answer_counts_only_for_its_own_question() {
    let mut world = World::new();
    world.relays[0].page = Some(40);
    old_events(&mut world, 200);
    let ben = world.device("ben");
    while world.relays[0].fetched < 41 {
        assert!(world.step());
    }
    world.relays[0].delay_ms = 2_000;
    world.store_is_stuck(ben, true);
    world.wait(16_000);
    world.store_is_stuck(ben, false);
    world.wait(MINUTE);
    assert_eq!(count(&mut world, ben), 200);
    assert!(moment(&mut world, ben) > Some(world.now() / 1_000 - 600));
}

/// An envelope with a date in the past, as other apps make them.
/// It came by the live feed, and its date is too old for any look but one from before
/// it was here.
#[test]
fn rel_041_the_moment_waits_for_what_came_by_itself() {
    let mut world = World::new();
    let ben = world.device("ben");
    world.wait(MINUTE);
    let refuse = "CREATE TRIGGER no BEFORE INSERT ON message BEGIN SELECT raise(ABORT, 'no'); END";
    world.sql(ben, refuse, &[]);
    let event = blurred(&world, "Hello", 47 * 3_600);
    world.publish(0, event);
    world.wait(4 * HOUR);
    // The live feed always starts with the newest one.
    let newer = from_group("newer", world.now());
    world.publish(0, newer);
    world.wait(MINUTE);
    world.sql(ben, "DROP TRIGGER no", &[]);
    world.restart(ben);
    world.settle();
    assert_eq!(world.shown(ben, "anna"), ["Hello"]);
}

/// The connection stays, so nothing else tells that something was missed.
#[test]
fn sec_022_a_blurred_date_is_not_lost_while_the_live_feed_is_away() {
    // A feed that comes back starts with the newest one, so there is always another.
    let mut world = World::new();
    let ben = world.device("ben");
    world.open(ben, "anna");
    world.wait(2 * HOUR);
    world.end_feeds(0);
    world.wait(1_000);
    let event = blurred(&world, "Hello", 86_400);
    world.publish(0, event);
    let newer = from_group("newer", world.now());
    world.publish(0, newer);
    world.wait(MINUTE);
    assert_eq!(world.shown(ben, "anna"), ["Hello"]);
    // Once an hour is enough, so the next one may take that long.
    world.end_feeds(0);
    world.wait(1_000);
    let event = blurred(&world, "Hello again", 86_400);
    world.publish(0, event);
    let newer = from_group("newer", world.now());
    world.publish(0, newer);
    world.wait(HOUR);
    assert_eq!(world.shown(ben, "anna"), ["Hello", "Hello again"]);
    assert_eq!(world.relays[0].attempts.len(), 1);
}

/// Then the feed is asked for again at once, and not after a while.
#[test]
fn sec_022_a_blurred_date_is_not_lost_when_a_sign_in_brings_the_live_feed_back() {
    let mut world = World::new();
    let ben = world.device("ben");
    world.open(ben, "anna");
    world.wait(2 * HOUR);
    world.end_feeds(0);
    world.wait(1_000);
    let event = blurred(&world, "Hello", 86_400);
    world.publish(0, event);
    let newer = from_group("newer", world.now());
    world.publish(0, newer);
    world.asks_for_sign_in(0);
    world.wait(HOUR);
    assert_eq!(world.shown(ben, "anna"), ["Hello"]);
}

/// The questions go back two days once an hour and no more.
#[test]
fn sec_022_a_relay_that_keeps_ending_the_live_feed_is_not_asked_for_everything() {
    let mut world = World::new();
    world.relays[0].ends_feed = true;
    let ben = world.device("ben");
    world.wait(MINUTE);
    let before = world.log.len();
    world.wait(6 * HOUR);
    let far_back = |line: &&String| {
        let Some((_, filter)) = line.split_once(r#"["REQ","look","#) else {
            return false;
        };
        let filter: serde_json::Value = serde_json::from_str(&filter[..filter.len() - 1]).unwrap();
        let time: u64 = line.split(' ').next().unwrap().parse().unwrap();
        filter["since"].as_u64().unwrap() + 86_400 < time / 1_000
    };
    let looks = world.log[before..].iter().filter(far_back).count();
    assert!((4..=6).contains(&looks), "{looks}");
    assert!(world.is_connected(ben, 0));
}

#[test]
fn sec_022_a_blurred_date_loses_no_message() {
    let two_days = 2 * 86_400;
    let mut world = World::new();
    let ben = world.device("ben");
    world.wait(MINUTE);
    // The newest one always comes along, so that is another one.
    let text = blurred(&world, "real date", 0);
    world.publish(0, text);
    world.wait(1);
    // While connected, at once.
    let text = blurred(&world, "live", two_days);
    world.publish(0, text);
    world.settle();
    assert_eq!(world.shown(ben, "anna"), ["real date", "live"]);
    world.wait(1);
    // During a short interruption: within an hour.
    world.relay_goes_away(0);
    let text = blurred(&world, "away", two_days);
    world.publish(0, text);
    world.relay_comes_back(0);
    let start = world.now();
    while world.shown(ben, "anna").len() < 3 {
        world.wait(5_000);
        assert!(world.now() - start < HOUR);
    }
    // And when the app is closed for a week within that hour: at the next start.
    world.relay_goes_away(0);
    let text = blurred(&world, "closed", two_days);
    world.publish(0, text);
    world.relay_comes_back(0);
    world.wait(50 * MINUTE);
    assert_eq!(world.shown(ben, "anna").len(), 3);
    world.relays[0].away = true;
    world.restart(ben);
    world.wait(7 * 24 * HOUR);
    world.relays[0].away = false;
    world.restart(ben);
    world.wait(1_000);
    let all = "SELECT text FROM message ORDER BY written_at";
    let last = world.sql(ben, all, &[]).pop().unwrap();
    assert_eq!(last.text(0), Ok("closed"));
}

#[test]
fn rel_042_a_device_asks_only_for_its_own_account() {
    let mut world = World::new();
    world.device("anna");
    world.wait(HOUR);
    // What people say about themselves is there for everyone.
    let asks = |l: &&String| l.contains("\"REQ\"") && !l.contains("\"REQ\",\"people\"");
    let asked: Vec<_> = world.log.iter().filter(asks).collect();
    assert!(asked.len() > 200);
    let only = format!("\"#p\":[\"{}\"]", id("anna"));
    assert!(asked.iter().all(|line| line.contains(&only)));
}

#[test]
fn rel_050_the_search_box_tells_how_the_connection_is() {
    let mut world = World::with_relays(3);
    let ben = world.device("ben");
    world.wait(MINUTE);
    assert_eq!(world.networks(ben), []);
    // Nothing changes until the last one, and a short dropout is not shown.
    for relay in 0..2 {
        world.relay_goes_away(relay);
        world.wait(MINUTE);
    }
    world.relay_goes_away(2);
    world.relays[2].away = false;
    world.wait(MINUTE);
    assert_eq!(world.networks(ben), []);
    world.relay_goes_away(2);
    world.wait(2_999);
    assert_eq!(world.networks(ben), []);
    world.wait(1);
    assert_eq!(world.networks(ben), [Network::Reconnecting]);
    world.give(ben, Input::Network(false));
    assert_eq!(world.networks(ben), [Network::Waiting]);
    // With one that works again, the text is gone at once.
    world.relays[2].away = false;
    world.wait(MINUTE);
    world.give(ben, Input::Network(true));
    world.wait(700);
    assert_eq!(world.networks(ben).last(), Some(&Network::Fine));
}

#[test]
fn rel_050_syncing_is_shown_until_one_relay_has_given_all() {
    let mut world = World::new();
    let ben = world.device("ben");
    world.wait(MINUTE);
    world.give(ben, Input::Visible(false));
    world.wait(HOUR);
    world.relays[0].delay_ms = 5_000;
    world.wait(23_000);
    assert_eq!(world.networks(ben), []);
    while world.is_connected(ben, 0) {
        world.wait(1_000);
    }
    world.give(ben, Input::Visible(true));
    world.wait(4_000);
    assert_eq!(world.networks(ben), [Network::Syncing]);
    world.wait(2_000);
    assert_eq!(world.networks(ben), [Network::Fine]);
}

#[test]
fn rel_051_every_relay_with_its_state_and_speed() {
    let mut world = World::with_relays(3);
    world.relays[0].delay_ms = 80;
    let ben = world.device("ben");
    world.wait(MINUTE);
    let rows = |world: &mut World| {
        world.changes(ben);
        world.give(ben, Input::Command(Command::Relays));
        let Some(Change::Relays(rows)) = world.changes(ben).pop() else {
            panic!("no relays");
        };
        let row = |row: RelayRow| (row.url, row.state, row.answer_ms);
        rows.into_iter().map(row).collect::<Vec<_>>()
    };
    let url = |n| format!("wss://relay{n}.test");
    let good = |n, ms| (url(n), RelayState::Connected, Some(ms));
    assert_eq!(rows(&mut world), [good(0, 80), good(1, 0), good(2, 0)]);
    world.relays[0].delay_ms = 200;
    world.relay_goes_away(1);
    world.wait(20_000);
    let gone = (url(1), RelayState::NotConnected, None);
    assert_eq!(rows(&mut world), [good(0, 200), gone, good(2, 0)]);
    world.relays[1].dark = true;
    world.relays[1].away = false;
    world.wait(11_000);
    assert_eq!(rows(&mut world)[1].1, RelayState::Connecting);
}

/// Two waits of up to 640 seconds, and the clock goes back by an hour.
#[test]
fn a_clock_that_is_set_back_makes_nothing_wait_longer() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    world.relays[0].refuses_for = Some("ben".into());
    world.send(anna, "ben", "waits for a relay");
    world.settle();
    world.store_fails(ben, 1_000);
    let text = blurred(&world, "waits for the store", 0);
    world.publish(0, text);
    world.wait(HOUR);
    world.store_fails(ben, 0);
    world.relays[0].refuses_for = None;
    world.open(ben, "anna");
    world.set_clock_back(HOUR);
    world.settle();
    let mut shown = world.shown(ben, "anna");
    shown.sort();
    assert_eq!(shown, ["waits for a relay", "waits for the store"]);
}

#[test]
fn a_clock_that_is_set_back_causes_no_rush() {
    let mut world = World::with_relays(2);
    world.relays[1].away = true;
    world.relays[0].refuses = true;
    let anna = world.device("anna");
    world.send(anna, "ben", "Hello");
    world.wait(2 * HOUR);
    let count = |world: &World| {
        world
            .log
            .iter()
            .filter(|l| l.contains("[\"EVENT\""))
            .count()
    };
    let (sent, tries) = (count(&world), world.relays[1].attempts.len());
    world.set_clock_back(2 * HOUR);
    world.wait(HOUR);
    // One attempt at once, and then again every 640 seconds, for two readers.
    assert_eq!(count(&world) - sent, 2 * 6);
    assert!(world.relays[1].attempts.len() - tries <= 5);
    // A clock that is put right a little all the time is not worth anything.
    let sent = count(&world);
    for _ in 0..100 {
        world.wait(1_000);
        world.give(anna, Input::Wake);
        world.set_clock_back(100);
    }
    assert!(count(&world) - sent <= 2);
}

#[test]
fn a_clock_that_is_set_back_does_not_hide_a_dead_connection() {
    let mut world = World::new();
    let ben = world.device("ben");
    world.wait(MINUTE);
    world.set_clock_back(HOUR);
    world.cut(0);
    world.wait(MINUTE);
    assert_eq!(connected(&world, ben), [0]);
}

/// Everything is in up to a moment that the clock has not reached again.
#[test]
fn a_clock_that_is_set_back_hides_no_message() {
    let mut world = World::new();
    let ben = world.device("ben");
    // Less than an hour, or a look goes back two days anyway.
    world.wait(40 * MINUTE);
    world.set_clock_back(10 * MINUTE);
    world.relay_goes_away(0);
    for text in ["one", "two"] {
        // By the clock that is right now.
        let text = blurred(&world, text, 600);
        world.publish(0, text);
        world.wait(1_000);
    }
    world.wait(5 * MINUTE);
    world.open(ben, "anna");
    world.relay_comes_back(0);
    world.wait(1_000);
    assert_eq!(world.shown(ben, "anna"), ["one", "two"]);
}

fn is_for(event: &Event, reader: &str) -> bool {
    event.tags.public_keys().any(|key| key.to_hex() == reader)
}

/// The events that devices sent since this line of the log, with time and device.
fn sent(world: &World, from: usize) -> impl Iterator<Item = (u64, usize, Event)> + '_ {
    world.log[from..].iter().filter_map(|line| {
        let (start, text) = line.split_once(r#" ["EVENT",{"#)?;
        let mut start = start.split(' ');
        let (time, device) = (start.next()?.parse().ok()?, start.next()?.parse().ok()?);
        let event = format!("{{{}", text.strip_suffix(']')?);
        (start.next()? == ">").then(|| (time, device, serde_json::from_str(&event).unwrap()))
    })
}

/// REL-075: nobody who hides it told since the last time that something was read.
fn tells_no_read(world: &World, seen: &mut usize, hides: &[bool]) {
    let from = std::mem::replace(seen, world.log.len());
    for (_, _, event) in sent(world, from).filter(|(_, device, _)| hides[*device]) {
        let reader = ["anna", "ben", "carl"]
            .iter()
            .find(|name| is_for(&event, &id(name)));
        let Some(reader) = reader else { continue };
        let rumor = unwrap_nip17(&event, &keys(reader)).unwrap();
        assert!(!rumor
            .tags
            .contains(&vec!["receipt-type".into(), "read".into()]));
    }
}

/// Everything that can go wrong with connections and stores, in any order.
fn storm(seed: u64) {
    let mut random = StdRng::seed_from_u64(seed);
    let mut world = World::with_relays(4);
    let people = ["anna", "ben", "carl", "anna"];
    let devices = people.map(|name| world.device(name));
    let (mut secrets, mut hides) = (Vec::new(), [false; 4]);
    let (mut ever_hid, mut seen) = (hides, 0);
    for device in devices {
        // Kai gets secrets and is never there.
        world.knows(device, "kai", Some(Role::Phantom));
        world.clock_is_off(device, random.gen_range(-30_000..30_000));
    }
    world.wait(MINUTE);
    for n in 0..120 {
        let device = random.gen_range(0..devices.len());
        let relay = random.gen_range(0..4);
        let others = people.iter().filter(|name| **name != people[device]);
        let other = *others.choose(&mut random).unwrap();
        // A change to a secret would be an ordinary text.
        let any = "SELECT id FROM message WHERE chat != ?1 ORDER BY random()";
        let own = "SELECT id FROM message WHERE chat != ?1 AND state IS NOT NULL ORDER BY random()";
        let mut one = |sql| {
            Some(
                world
                    .sql(device, sql, &[&id("kai")])
                    .first()?
                    .text(0)
                    .ok()?
                    .to_owned(),
            )
        };
        let (any, own) = (one(any), one(own));
        match (random.gen_range(0..32), any, own) {
            (0..=5, ..) => world.send(device, other, &format!("text {n}")),
            (6 | 7, _, Some(id)) => {
                let text = format!("changed {n}");
                world.command(device, Command::Edit { id, text });
            }
            (8 | 9, Some(id), _) => {
                let emoji = ["👍", "❤️"][random.gen_range(0..2)].into();
                let on = random.gen_range(0..3) > 0;
                world.command(device, Command::React { id, emoji, on });
            }
            (10 | 11, ..) => world.open(device, other),
            (12, ..) => world.command(device, Command::Leave),
            (13 | 14, ..) => world.relay_goes_away(relay),
            (15 | 16, ..) => world.relays[relay].away = false,
            (17, ..) => world.cut(relay),
            (18, ..) => world.relays[relay].dark ^= true,
            (19, ..) => world.give(device, Input::Network(random.gen())),
            (20, ..) => world.give(device, Input::Visible(random.gen())),
            (21, ..) => {
                let input = if random.gen() {
                    Input::Sleep
                } else {
                    Input::Woke
                };
                world.give(device, input);
            }
            (22 | 23, ..) => world.store_fails(device, random.gen_range(1..6)),
            (24, ..) => world.set_clock_back(random.gen_range(0..600_000)),
            (25 | 26, ..) => {
                world.send(device, "kai", &format!("/secret N{n} value"));
                secrets.push((device, world.now()));
            }
            (27, ..) => {
                world.open(device, other);
                for _ in 0..random.gen_range(0..4) {
                    world.step();
                }
                world.command(device, Command::Leave);
            }
            (28..=30, ..) => {
                tells_no_read(&world, &mut seen, &hides);
                hides[device] = random.gen();
                ever_hid[device] |= hides[device];
                world.command(device, Command::ShowActivity(!hides[device]));
            }
            _ => {}
        }
        // The app may stop at any moment, also before this is stored.
        for _ in 0..random.gen_range(0..40) {
            world.step();
        }
        if random.gen_range(0..12) == 0 {
            tells_no_read(&world, &mut seen, &hides);
            world.restart(device);
            // The switch may not have been saved.
            let on = world.sql(device, "SELECT shows_activity FROM account", &[]);
            hides[device] = on[0].integer(0) == Ok(0);
        }
        let wait = [10, 1_000, 20_000, 200_000][random.gen_range(0..4)];
        world.wait(random.gen_range(0..wait));
    }
    for relay in &mut world.relays {
        (relay.away, relay.dark) = (false, false);
    }
    for device in devices {
        world.store_fails(device, 0);
        world.give(device, Input::Start);
        world.give(device, Input::Network(true));
        world.give(device, Input::Visible(true));
    }
    // Longer than the longest wait of a packet.
    world.wait(20 * MINUTE);
    tells_no_read(&world, &mut seen, &hides);
    // Every secret was sent at once or never.
    let kai = id("kai");
    let mut events = BTreeSet::new();
    for (time, device, event) in sent(&world, 0).filter(|(_, _, event)| is_for(event, &kai)) {
        let of_then = |(d, t): &(usize, u64)| *d == device && (*t..*t + 10_000).contains(&time);
        assert!(secrets.iter().any(of_then), "seed {seed}");
        events.insert(event.id);
    }
    assert!(events.len() <= secrets.len(), "seed {seed}");
    let mut lists = Vec::new();
    for device in devices {
        assert_eq!(connected(&world, device).len(), 4, "seed {seed}");
        let waits = "SELECT id FROM outgoing UNION ALL SELECT id FROM unread
             UNION ALL SELECT message FROM early";
        assert_eq!(world.sql(device, waits, &[]).len(), 0, "seed {seed}");
        let all = "SELECT id, json_array(sender, written_at, text, edited_at, (
                 SELECT json_group_array(json_array(emoji, sender)) FROM (
                     SELECT emoji, r.sender FROM reaction r
                     WHERE r.message = message.id AND r.removed = 0 ORDER BY emoji, r.sender))),
             chat, state, unread FROM message";
        let row = |row: &store::Row| {
            let text = |n| row.text(n).unwrap().to_owned();
            (
                text(0),
                (text(1), text(2), row.integer(3).ok(), row.integer(4)),
            )
        };
        let rows = world.sql(device, all, &[]);
        let list: BTreeMap<_, _> = rows.iter().map(row).collect();
        assert_eq!(list.len(), rows.len());
        lists.push(list);
    }
    let messages: usize = lists.iter().map(BTreeMap::len).sum();
    assert!(messages > 20, "seed {seed}");
    let named = |name| {
        let devices = people.iter().enumerate();
        devices.filter(move |(_, n)| **n == name).map(|(d, _)| d)
    };
    for (device, list) in lists.iter().enumerate() {
        for (message, (content, chat, state, _)) in list {
            let Some(state) = state else {
                continue;
            };
            if *chat == kai {
                let done = [State::Sent, State::Failed].map(|state| state as i64);
                assert!(done.contains(state), "seed {seed}");
                continue;
            }
            let reader = people.iter().find(|name| id(name) == *chat).unwrap();
            let same = |device: usize| lists[device].get(message).expect("a lost message");
            for device in named(people[device]).chain(named(reader)) {
                assert_eq!(same(device).0, *content, "seed {seed}");
            }
            let read = named(reader).any(|device| same(device).3 == Ok(0));
            let expected = if read { State::Read } else { State::Delivered };
            let hid = named(reader).any(|device| ever_hid[device]);
            let untold = hid && *state == State::Delivered as i64;
            assert!(untold || *state == expected as i64, "seed {seed}");
        }
    }
}

/// In parts, so that they run beside each other.
macro_rules! storms {
    ($($name:ident $seeds:expr;)*) => {$(
        #[test]
        fn $name() {
            $seeds.for_each(storm);
        }
    )*};
}
storms! {
    rel_012_every_message_arrives_once_in_storms_1 (0..3);
    rel_012_every_message_arrives_once_in_storms_2 (3..6);
    rel_012_every_message_arrives_once_in_storms_3 (6..9);
    rel_012_every_message_arrives_once_in_storms_4 (9..12);
    rel_012_every_message_arrives_once_in_storms_5 (12..15);
    rel_012_every_message_arrives_once_in_storms_6 (15..18);
    rel_012_every_message_arrives_once_in_storms_7 (18..21);
    rel_012_every_message_arrives_once_in_storms_8 (21..24);
}
