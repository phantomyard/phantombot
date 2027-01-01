//! Search in what is stored.
use phantomyard_chat_core::{Change, Command, Kind, Message, Place, Search};

use crate::direct::delete_chat;
use crate::world::{id, World};

pub fn find(world: &mut World, device: usize, search: Search) -> (i64, Vec<Message>) {
    world.changes(device);
    world.command(device, Command::Search(search));
    world.settle();
    let mut changes = world.changes(device);
    let Some(Change::Found { count, messages }) = changes.pop() else {
        panic!("{changes:?}");
    };
    (count, messages)
}

pub fn words(words: &str) -> Search {
    Search {
        words: words.into(),
        ..Search::default()
    }
}

fn texts(found: &(i64, Vec<Message>)) -> Vec<&str> {
    found.1.iter().map(|message| &*message.text).collect()
}

/// A message straight into the store, written by `sender` in `chat`.
fn put(world: &mut World, device: usize, chat: &str, sender: &str, at: i64, text: &str) {
    let group = "INSERT OR IGNORE INTO group_chat (id, entry) VALUES (?1, '{}')";
    world.sql(device, group, &[chat]);
    world.sql(
        device,
        "INSERT INTO message (id, chat, sender, written_at, position, text)
         VALUES (hex(randomblob(32)), ?1, ?2, CAST(?3 AS INTEGER), 0, ?4)",
        &[chat, &id(sender), &at.to_string(), text],
    );
}

#[test]
fn src_003_messages_are_found_in_every_chat_newest_first() {
    let mut world = World::new();
    let [anna, ben, carl] = ["anna", "ben", "carl"].map(|name| world.device(name));
    world.send(ben, "anna", "The harbour is closed");
    world.wait(5);
    world.send(anna, "carl", "Which harbour?");
    world.wait(5);
    world.send(carl, "anna", "Nothing");
    world.settle();
    put(&mut world, anna, "a-group", "ben", 1, "HARBOUR in a group");
    let found = find(&mut world, anna, words("harbour"));
    let expected = [
        "Which harbour?",
        "The harbour is closed",
        "HARBOUR in a group",
    ];
    assert_eq!((found.0, texts(&found)), (3, expected.to_vec()));
}

#[test]
fn src_003_every_language_and_parts_of_words() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    let cases = [
        ("ÄRGER im Büro", "ärger"),
        ("Grüße aus KÖLN", "köln"),
        ("Привет, МИР", "мир"),
        ("明天在北京见面", "北京"),
        ("سلام عليكم", "عليكم"),
        ("Unwetterwarnung", "WETTER"),
        ("100% sure_thing \\ here", "0% s"),
        ("100% sure_thing \\ here", "e_t"),
        ("100% sure_thing \\ here", "\\"),
        ("party 🎉 tonight", "🎉"),
    ];
    for (text, _) in cases {
        world.send(ben, "anna", text);
        world.settle();
    }
    for (text, word) in cases {
        let found = find(&mut world, anna, words(&format!(" {word} ")));
        assert!(
            found.0 >= 1 && texts(&found).iter().all(|t| *t == text),
            "{word}"
        );
    }
    // An edit is found by its new words only.
    world.send(ben, "anna", "Übermorgen");
    world.settle();
    let message = find(&mut world, ben, words("übermorgen")).1.remove(0).id;
    let text = "Östlich".into();
    world.command(ben, Command::Edit { id: message, text });
    world.settle();
    for device in [anna, ben] {
        assert_eq!(find(&mut world, device, words("übermorgen")).0, 0);
        assert_eq!(find(&mut world, device, words("östlich")).0, 1);
    }
}

#[test]
fn src_004_the_number_is_the_real_number_and_all_can_be_reached() {
    let mut world = World::new();
    let anna = world.device("anna");
    // 7 in each moment, so that a page ends within one.
    for n in 0..124 {
        put(&mut world, anna, &id("ben"), "ben", n / 7, "word");
    }
    let mut search = words("word");
    let mut seen = std::collections::BTreeSet::new();
    loop {
        let (count, messages) = find(&mut world, anna, search.clone());
        assert_eq!(count, 124);
        let Some(last) = messages.last() else { break };
        search.before = Some(Place {
            written_at: last.written_at,
            id: last.id.clone(),
        });
        for message in &messages {
            assert!(seen.insert(message.id.clone()), "shown twice");
        }
    }
    assert_eq!(seen.len(), 124);
    let nothing = find(&mut world, anna, words("not there"));
    assert_eq!((nothing.0, nothing.1.len()), (0, 0));
}

/// MSG-070 and SRC-005: opening and searching stay well under a second.
#[test]
fn src_005_search_and_opening_are_quick_with_100_000_messages() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    world.sql(
        anna,
        "WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100000)
         INSERT INTO message (id, chat, sender, written_at, position, text, unread)
         SELECT printf('%064x', i), ?1, ?1, i * 1000, i * 1000000,
             iif(i = 1, 'A Xylophone', printf('%0120d and some more words', i)), 0 FROM n",
        &[&id("ben")],
    );
    let quick = |world: &mut World, what: &str, run: &mut dyn FnMut(&mut World)| {
        let start = std::time::Instant::now();
        run(world);
        let took = start.elapsed();
        println!("{what}: {took:?}");
        // This is a build for tests, and the computer may be busy.
        assert!(took.as_millis() < 1_000, "{what} took {took:?}");
    };
    quick(&mut world, "open", &mut |world| {
        world.open(anna, "ben");
        world.settle();
    });
    assert_eq!(world.shown(anna, "ben").len(), 50);
    quick(&mut world, "a rare word", &mut |world| {
        assert_eq!(find(world, anna, words("xylo")).0, 1);
    });
    quick(&mut world, "a word in every message", &mut |world| {
        assert_eq!(find(world, anna, words("words")).0, 99_999);
    });
    let first = Place {
        written_at: 2_000,
        id: String::new(),
    };
    quick(&mut world, "the first page", &mut |world| {
        world.page(
            anna,
            "ben",
            phantomyard_chat_core::Page::Before(first.clone()),
        );
    });
}

#[test]
fn src_006_only_the_last_search_gives_an_answer() {
    let mut world = World::new();
    let anna = world.device("anna");
    put(&mut world, anna, &id("ben"), "ben", 1, "harbour");
    world.settle();
    world.changes(anna);
    world.store_is_stuck(anna, true);
    for typed in ["h", "ha", "har"] {
        world.command(anna, Command::Search(words(typed)));
    }
    world.store_is_stuck(anna, false);
    world.settle();
    let changes = world.changes(anna);
    assert!(
        matches!(&changes[..], [Change::Found { count: 1, .. }]),
        "{changes:?}"
    );
    // The box is emptied while the store is slow.
    world.command(anna, Command::Search(words("harb")));
    world.command(anna, Command::Search(words(" ")));
    world.settle();
    let nothing = Change::Found {
        count: 0,
        messages: vec![],
    };
    assert_eq!(world.changes(anna), [nothing]);
}

#[test]
fn src_009_only_messages_from_a_day_or_month() {
    let mut world = World::new();
    let anna = world.device("anna");
    for (at, text) in [
        (10, "harbour"),
        (20, "harbour"),
        (25, "boat"),
        (30, "harbour"),
    ] {
        put(&mut world, anna, &id("ben"), "ben", at, text);
    }
    let time = Some((20, 30));
    let with_word = Search {
        time,
        ..words("harbour")
    };
    assert_eq!(find(&mut world, anna, with_word).0, 1);
    let without = Search { time, ..words("") };
    let found = find(&mut world, anna, without);
    assert_eq!(texts(&found), ["boat", "harbour"]);
}

#[test]
fn src_020_021_in_one_chat_and_of_one_member() {
    let mut world = World::new();
    let anna = world.device("anna");
    put(&mut world, anna, "group", "ben", 1, "harbour");
    put(&mut world, anna, "group", "carl", 2, "harbour");
    put(&mut world, anna, "group", "carl", 3, "boat");
    put(&mut world, anna, "other", "carl", 4, "harbour");
    let chat = Some("group".to_owned());
    let sender = Some(id("carl"));
    let in_chat = Search {
        chat: chat.clone(),
        ..words("harbour")
    };
    assert_eq!(find(&mut world, anna, in_chat).0, 2);
    let of_carl = Search {
        chat: chat.clone(),
        sender: sender.clone(),
        ..words("harbour")
    };
    assert_eq!(find(&mut world, anna, of_carl).0, 1);
    let all_of_carl = Search {
        chat,
        sender,
        ..words("")
    };
    let found = find(&mut world, anna, all_of_carl);
    assert_eq!(texts(&found), ["boat", "harbour"]);
}

#[test]
fn src_022_photos_files_voice_and_links_have_their_own_list() {
    let mut world = World::new();
    let anna = world.device("anna");
    for (at, text) in [
        (1, "plain"),
        (2, "see https://example.com"),
        (3, "image"),
        (4, "file"),
        (5, "voice"),
        (6, "sticker"),
    ] {
        put(&mut world, anna, "chat", "ben", at, text);
    }
    world.sql(
        anna,
        "UPDATE message SET file = json_object('mediaType', text) WHERE written_at > 2",
        &[],
    );
    let expected = [
        (Kind::Photo, vec!["image"]),
        (Kind::File, vec!["sticker", "file"]),
        (Kind::Voice, vec!["voice"]),
        (Kind::Link, vec!["see https://example.com"]),
    ];
    for (kind, list) in expected {
        let search = Search {
            chat: Some("chat".into()),
            kind: Some(kind),
            ..words("")
        };
        assert_eq!(texts(&find(&mut world, anna, search)), list);
    }
}

#[test]
fn del_001_a_deleted_message_is_not_found() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.send(ben, "anna", "harbour");
    world.settle();
    delete_chat(&mut world, anna, "ben");
    assert_eq!(find(&mut world, anna, words("harbour")).0, 0);
}
