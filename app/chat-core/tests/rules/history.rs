//! Pages, days, the order of messages and what is refused.
use nostr::nips::nip44;
use phantomyard_chat_core::{Change, Message, Page, Place};
use phantomyard_chat_protocol::crypto::{create_gift_wrap, create_rumor, create_seal};
use serde_json::json;

use crate::ticks::by_hand;
use crate::world::{id, keys, World};

const DAY: u64 = 86_400_000;

fn place(message: &Message) -> Place {
    Place {
        written_at: message.written_at,
        id: message.id.clone(),
    }
}

fn page(world: &mut World, device: usize, chat: &str, page: Page) -> (Vec<Place>, Option<String>) {
    let Change::History { messages, at, .. } = world.page(device, chat, page) else {
        panic!("no page");
    };
    assert!(messages.is_sorted_by_key(place));
    (messages.iter().map(place).collect(), at)
}

/// 1,131 messages with 60 in one second, as apps without milliseconds write them.
fn long_chat(world: &mut World, device: usize) {
    world.sql(
        device,
        "WITH RECURSIVE n (i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 1130)
         INSERT INTO message (id, chat, sender, written_at, position, text)
         SELECT printf('%064x', i * 7 % 1131), ?1, ?1,
             iif(i BETWEEN 500 AND 559, 500, i) * 1000, 0, 'x' FROM n",
        &[&id("ben")],
    );
}

#[test]
fn msg_071_down_again_every_message_is_seen_once() {
    let mut world = World::new();
    let anna = world.device("anna");
    long_chat(&mut world, anna);
    world.settle();
    let mut all: Vec<Place> = Vec::new();
    let mut last = Place {
        written_at: -1,
        id: String::new(),
    };
    loop {
        let (places, at) = page(&mut world, anna, "ben", Page::After(last));
        assert_eq!(at, None);
        let Some(next) = places.last() else { break };
        last = next.clone();
        all.extend(places);
    }
    assert_eq!(all.len(), 1131);
    assert!(all.is_sorted_by(|a, b| a < b));
}

#[test]
fn msg_071_an_unknown_starting_point_gives_the_nearest_messages() {
    let mut world = World::new();
    let anna = world.device("anna");
    long_chat(&mut world, anna);
    world.settle();
    let unknown = Place {
        written_at: 100_500,
        id: "voice note".into(),
    };
    let (before, _) = page(&mut world, anna, "ben", Page::Before(unknown.clone()));
    assert_eq!(before.last().unwrap().written_at, 100_000);
    let (after, _) = page(&mut world, anna, "ben", Page::After(unknown));
    assert_eq!(after[0].written_at, 101_000);
}

/// A quote or a search result is one message, also among 60 of one second.
#[test]
fn src_003_a_chat_opens_at_the_message_that_was_found() {
    let mut world = World::new();
    let anna = world.device("anna");
    long_chat(&mut world, anna);
    world.settle();
    let start = Place {
        written_at: 500_000,
        id: String::new(),
    };
    let (places, _) = page(&mut world, anna, "ben", Page::After(start));
    let from = places[30].clone();
    let until = from.written_at + 1;
    let wanted = from.id.clone();
    let (places, at) = page(&mut world, anna, "ben", Page::Around { from, until });
    assert_eq!(at, Some(wanted));
    assert_eq!(places.len(), 100);
}

#[test]
fn src_023_a_day_opens_at_its_first_message_or_the_nearest() {
    let mut world = World::new();
    let anna = world.device("anna");
    let day = |n: u64| (n * DAY) as i64;
    for (id, at) in [("a", day(1) + 5), ("b", day(1) + 9), ("c", day(5) + 7)] {
        world.sql(
            anna,
            "INSERT INTO message (id, chat, sender, written_at, position, text)
             VALUES (?1, ?2, ?2, CAST(?3 AS INTEGER), 0, 'x')",
            &[id, &crate::world::id("ben"), &at.to_string()],
        );
    }
    world.settle();
    for (n, expected) in [(1, "a"), (0, "a"), (2, "b"), (4, "c"), (5, "c"), (9, "c")] {
        let from = Place {
            written_at: day(n),
            id: String::new(),
        };
        let until = day(n + 1);
        let (_, at) = page(&mut world, anna, "ben", Page::Around { from, until });
        assert_eq!(at.as_deref(), Some(expected), "day {n}");
    }
    let from = Place {
        written_at: 0,
        id: String::new(),
    };
    let (places, at) = page(&mut world, anna, "nobody", Page::Around { from, until: 1 });
    assert_eq!((places.len(), at), (0, None));
}

/// MSG-072 and MSG-075 will ask the relays with it.
#[test]
fn a_page_tells_from_when_to_when_messages_are_stored() {
    let mut world = World::new();
    let anna = world.device("anna");
    long_chat(&mut world, anna);
    world.settle();
    for (chat, expected) in [("ben", Some((0, 1_130_000))), ("nobody", None)] {
        let end = Place {
            written_at: 7_000,
            id: String::new(),
        };
        let page = world.page(anna, chat, Page::Before(end));
        assert!(matches!(page, Change::History { span, .. } if span == expected));
    }
}

#[test]
fn msg_042_045_an_old_or_blurred_date_is_no_reason_to_refuse() {
    let mut world = World::new();
    let anna = world.device("anna");
    let now = world.now();
    let cases = [
        ("a month old", now - 30 * DAY),
        ("two days ahead", now + 2 * DAY),
        ("a year ahead", now + 365 * DAY),
    ];
    for (text, at) in cases {
        world.deliver(by_hand("ben", "anna", text, &[], at));
    }
    world.open(anna, "ben");
    world.settle();
    let accepted = ["a month old", "two days ahead"];
    assert_eq!(world.shown(anna, "ben"), accepted);
    // It does not appear by itself when that year has passed.
    world.sleep(400 * DAY);
    world.wait(60_000);
    world.replay(0);
    world.settle();
    assert_eq!(world.shown(anna, "ben"), accepted);
}

/// Or this clock is wrong. Then it comes at the first start after it was put right.
#[test]
fn msg_045_a_clock_that_is_far_behind_loses_no_message() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.clock_is_off(ben, -4 * DAY as i64);
    world.wait(1_000);
    world.send(anna, "ben", "Hello");
    world.wait(60_000);
    assert!(world.shown(ben, "anna").is_empty());
    let first = "SELECT 1 FROM unread WHERE spare = 1";
    assert!(!world.sql(ben, first, &[]).is_empty());
    world.clock_is_off(ben, 0);
    world.relays[0].events.clear();
    world.restart(ben);
    world.settle();
    assert_eq!(world.shown(ben, "anna"), ["Hello"]);
}

/// SEC-022: other apps put a random date on the outside.
#[test]
fn sec_022_a_random_outside_date_changes_nothing() {
    let mut world = World::new();
    let anna = world.device("anna");
    let (now, reader) = (world.now(), keys("anna").public_key());
    for days in [1, 2] {
        let tags = vec![vec!["p".to_owned(), reader.to_hex()]];
        let rumor = create_rumor(&keys("ben"), format!("{days}"), tags, now + days).unwrap();
        let blurred = now - days * DAY;
        let seal = create_seal(&rumor, &keys("ben"), &reader, blurred).unwrap();
        let event = create_gift_wrap(&seal, &reader, blurred).unwrap();
        world.deliver(event.clone());
        world.deliver(event);
    }
    world.settle();
    assert_eq!(world.shown(anna, "ben"), ["1", "2"]);
    let at = world.messages(anna, "ben")[0].written_at;
    assert_eq!(at, now as i64 + 1);
}

/// Three ways to write in another person's name. The signatures around it are
/// right, or a relay would not have passed it on.
#[test]
fn msg_044_only_a_message_that_is_really_from_the_sender_counts() {
    let mut world = World::new();
    let anna = world.device("anna");
    let (now, reader) = (world.now(), keys("anna").public_key());
    let tags = vec![vec!["p".to_owned(), reader.to_hex()]];
    let rumor = create_rumor(&keys("ben"), "I am Ben", tags, now).unwrap();
    let wrapped = |seal: &nostr::Event| create_gift_wrap(seal, &reader, now).unwrap();
    // Ben's words, sealed by Carl.
    let by_carl = create_seal(&rumor, &keys("carl"), &reader, now).unwrap();
    // An id that is not that of the content.
    let mut other = rumor.clone();
    other.content = "Something else".into();
    let wrong_id = create_seal(&other, &keys("ben"), &reader, now).unwrap();
    // A seal with a signature that is not of its content.
    let mut seal = json!(create_seal(&rumor, &keys("ben"), &reader, now).unwrap());
    seal["sig"] = json!("0".repeat(128));
    let throwaway = keys("nobody");
    let version = nip44::Version::V2;
    let content = nip44::encrypt(throwaway.secret_key(), &reader, seal.to_string(), version);
    let wrong_signature = nostr::EventBuilder::new(nostr::Kind::GiftWrap, content.unwrap())
        .tag(nostr::Tag::public_key(reader))
        .custom_created_at(nostr::Timestamp::from(now / 1000))
        .sign_with_keys(&throwaway)
        .unwrap();
    for event in [wrapped(&by_carl), wrapped(&wrong_id), wrong_signature] {
        world.deliver(event);
    }
    world.settle();
    assert!(world.list(anna).is_empty());
    // MSG-043: not looked at again.
    assert_eq!(world.sql(anna, "SELECT 1 FROM handled", &[]).len(), 3);
}

#[test]
fn msg_049_the_open_chat_comes_first_in_a_burst() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    world.open(anna, "ben");
    world.settle();
    let now = world.now();
    let names = ["carl", "dora", "ben"];
    for n in 0..60 {
        let text = n.to_string();
        world.deliver(by_hand(names[n % 3], "anna", &text, &[], now + n as u64));
    }
    world.changes(anna);
    world.settle();
    let order: Vec<(String, i64)> = world
        .changes(anna)
        .iter()
        .filter_map(|change| match change {
            Change::Chat(chat) => chat.last.as_ref(),
            _ => None,
        })
        .map(|last| (last.chat.clone(), last.written_at))
        .collect();
    let others = order.iter().position(|(chat, _)| *chat != id("ben"));
    let last = order.iter().rposition(|(chat, _)| *chat == id("ben"));
    let shown_first = &order[..others.unwrap()];
    assert!(shown_first.len() >= 10, "{order:?}");
    assert!(last.is_some());
    // In order for each chat, and closed chats only change their row.
    for name in names {
        let times = order.iter().filter(|(chat, _)| *chat == id(name));
        assert!(times.is_sorted_by_key(|(_, at)| *at));
        assert_eq!(
            world.row(anna, name).unwrap().last.as_ref().unwrap().text,
            {
                let n = names.iter().position(|n| *n == name).unwrap();
                (57 + n).to_string()
            }
        );
    }
}

/// Every single step is small, so that a key press gets its turn.
#[test]
fn msg_049_a_thousand_messages_in_twenty_chats() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    let now = world.now();
    let names: Vec<String> = (0..20).map(|n| format!("person{n}")).collect();
    for name in &names {
        world.knows(anna, name, None);
    }
    world.changes(anna);
    for n in 0..1_000 {
        let from = &names[n % 20];
        world.deliver(by_hand(from, "anna", &n.to_string(), &[], now + n as u64));
    }
    world.settle();
    assert_eq!(world.list(anna).len(), 20);
    for (n, name) in names.iter().enumerate() {
        let row = world.row(anna, name).unwrap();
        assert_eq!(row.last.as_ref().unwrap().text, (980 + n).to_string());
        assert_eq!(row.unread, 50);
    }
    assert!(world.most_changes(anna) <= 10);
}

#[test]
fn msg_050_showing_a_message_never_waits_for_another_device() {
    let mut world = World::new();
    let [anna, laptop, ben] = ["anna", "anna", "ben"].map(|name| world.device(name));
    world.settle();
    world.store_is_stuck(laptop, true);
    world.send(ben, "anna", "Hello");
    world.settle();
    assert_eq!(world.shown(anna, "ben"), ["Hello"]);
}

#[test]
fn msg_060_an_answer_stands_below_its_question() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.clock_is_off(anna, 400);
    world.open(anna, "ben");
    world.open(ben, "anna");
    let mut expected = Vec::new();
    for n in 0..20 {
        let (from, to) = if n % 2 == 0 {
            (anna, "ben")
        } else {
            (ben, "anna")
        };
        world.send(from, to, &n.to_string());
        expected.push(n.to_string());
        world.wait(90);
    }
    for (device, chat) in [(anna, "ben"), (ben, "anna")] {
        assert_eq!(world.shown(device, chat), expected);
        world.restart(device);
        world.open(device, chat);
        world.settle();
        assert_eq!(world.shown(device, chat), expected);
    }
}

#[test]
fn msg_061_the_date_outside_is_the_date_inside() {
    use phantomyard_chat_protocol::crypto::unwrap_nip17;
    let mut world = World::new();
    let anna = world.device("anna");
    for n in 0..100 {
        world.send(anna, "ben", &n.to_string());
        world.wait(37);
    }
    let mut compared = 0;
    for event in &world.relays[0].events {
        if let Ok(rumor) = unwrap_nip17(event, &keys("ben")) {
            let outside = event.created_at.as_secs();
            assert!(outside.abs_diff(rumor.created_at) <= 1);
            compared += 1;
        }
    }
    assert_eq!(compared, 100);
}

/// The id is made from sender, time and text, so another copy cannot differ. What
/// this device adds to a message must not be lost either.
#[test]
fn msg_062_another_copy_changes_nothing() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.send(ben, "anna", "Hello");
    world.open(anna, "ben");
    world.settle();
    let row = "SELECT id || sender || written_at || position || text || unread FROM message";
    let before = world.sql(anna, row, &[]);
    world.sql(anna, "DELETE FROM handled", &[]);
    world.replay(0);
    world.settle();
    assert_eq!(world.sql(anna, row, &[]), before);
}

/// Send, switch, receive in the closed chat, come back and restart, many times.
#[test]
fn msg_073_the_screen_always_equals_the_store() {
    use nostr::secp256k1::rand::{rngs::StdRng, Rng, SeedableRng};
    for seed in 0..5 {
        let mut random = StdRng::seed_from_u64(seed);
        let mut world = World::new();
        let [anna, ben, carl] = ["anna", "ben", "carl"].map(|name| world.device(name));
        let mut open = "ben";
        for n in 0..100 {
            let text = n.to_string();
            match random.gen_range(0..6) {
                0 => world.send(anna, open, &text),
                1 => world.send(ben, "anna", &text),
                2 => world.send(carl, "anna", &text),
                3 => open = if open == "ben" { "carl" } else { "ben" },
                4 => world.wait(random.gen_range(0..20_000)),
                _ => world.restart(anna),
            }
            world.clear_screen(anna);
            world.open(anna, open);
            world.settle();
            let stored = world.sql(
                anna,
                "SELECT text FROM message WHERE chat = ?1 ORDER BY written_at, id",
                &[&id(open)],
            );
            let stored: Vec<_> = stored.iter().map(|row| row.text(0).unwrap()).collect();
            let stored = &stored[stored.len().saturating_sub(50)..];
            assert_eq!(world.shown(anna, open), stored, "seed {seed}, step {n}");
        }
    }
}
