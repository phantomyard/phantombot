//! `contacts.md`: who a person knows, and that nobody else gets in.
use nostr::{EventBuilder, Metadata, Timestamp, ToBech32};
use phantomyard_chat_core::{Change, Command, Mark, Person, Role};
use serde_json::json;

use crate::ticks::by_hand;
use crate::world::{id, keys, World};

fn add(address: &str, name: &str) -> Command {
    Command::AddContact {
        address: address.into(),
        name: name.into(),
        role: None,
        muted: false,
    }
}

fn rename(chat: &str, name: &str) -> Command {
    Command::Rename {
        chat: id(chat),
        name: name.into(),
    }
}

/// What someone says about themselves, in the form a phantom publishes.
pub fn says(world: &mut World, who: &str, name: &str, bot: bool) {
    let content = json!({"name": name, "display_name": name, "bot": bot}).to_string();
    let metadata: Metadata = serde_json::from_str(&content).unwrap();
    let event = EventBuilder::metadata(&metadata)
        .custom_created_at(Timestamp::from(world.now() / 1000))
        .sign_with_keys(&keys(who))
        .unwrap();
    world.publish(0, event);
}

fn person<'a>(world: &'a World, device: usize, who: &str) -> Option<&'a Person> {
    let who = id(who);
    world.people(device).iter().find(|person| person.id == who)
}

pub fn name<'a>(world: &'a World, device: usize, who: &str) -> &'a str {
    &person(world, device, who).unwrap().name
}

#[test]
fn cnt_001_003_every_form_of_an_address_opens_the_chat() {
    let npub = keys("kai").public_key().to_bech32().unwrap();
    for address in [
        id("kai"),
        npub.clone(),
        format!("nostr:{npub}"),
        format!("  {npub}\n"),
    ] {
        let mut world = World::new();
        let anna = world.device("anna");
        world.settle();
        world.changes(anna);
        world.command(anna, add(&address, ""));
        world.settle();
        assert_eq!(world.added(anna), id("kai"));
        for _ in 0..2 {
            assert!(world.row(anna, "kai").unwrap().last.is_none());
            assert!(person(&world, anna, "kai").unwrap().is_contact);
            world.restart(anna);
            world.settle();
        }
        // Ready to write in.
        world.send(anna, "kai", "Hello");
        world.settle();
        assert_eq!(world.shown(anna, "kai"), ["Hello"]);
    }
}

#[test]
fn cnt_003_a_contact_that_cannot_be_saved_is_not_half_there() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    world.changes(anna);
    world.store_fails(anna, 1);
    world.command(anna, add(&id("kai"), "Kai"));
    world.settle();
    assert_eq!(world.failures(anna), ["the disk is full"]);
    assert!(person(&world, anna, "kai").is_none());
    assert!(world.row(anna, "kai").is_none());
    assert!(world.tables_with(anna, &id("kai")).is_empty());
    // And it can be tried again.
    world.command(anna, add(&id("kai"), "Kai"));
    world.settle();
    assert_eq!(world.added(anna), id("kai"));
}

#[test]
fn cnt_004_pressing_twice_adds_once() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    world.changes(anna);
    for name in ["Kai", "Kai 2"] {
        world.command(anna, add(&id("kai"), name));
    }
    world.settle();
    // `added` also says that it was only once.
    assert_eq!(world.added(anna), id("kai"));
    assert_eq!(name(&world, anna, "kai"), "Kai");
}

#[test]
fn cnt_005_a_wrong_address_is_refused_with_its_reason() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    world.changes(anna);
    let npub = keys("kai").public_key().to_bech32().unwrap();
    let wrong = npub.replacen(
        &npub[30..31],
        if &npub[30..31] == "q" { "p" } else { "q" },
        1,
    );
    let mut reasons = Vec::new();
    for address in [&wrong, &npub[..30], &id("anna"), &"0".repeat(64)] {
        let before = world.people(anna).len();
        world.command(anna, add(address, "Kai"));
        world.settle();
        reasons.extend(world.failures(anna));
        assert_eq!(world.people(anna).len(), before);
    }
    assert_eq!(reasons.len(), 4);
    assert!(reasons[0].contains("mistake"), "{reasons:?}");
    assert!(reasons[1].contains("whole"), "{reasons:?}");
    assert!(reasons[2].contains("your own"), "{reasons:?}");
    // No such key can be.
    assert_eq!(reasons[3], reasons[0]);
    assert_eq!(world.sql(anna, "SELECT 1 FROM contact", &[]).len(), 3);
}

#[test]
fn cnt_006_syn_016_the_name_is_their_own_until_the_person_types_one() {
    let mut world = World::new();
    world.relay_goes_away(0);
    let anna = world.device("anna");
    world.settle();
    world.knows(anna, "ben", None);
    world.command(anna, add(&id("kai"), ""));
    world.settle();
    let short = name(&world, anna, "kai").to_owned();
    let npub = keys("kai").public_key().to_bech32().unwrap();
    let (start, end) = short.split_once('…').unwrap();
    assert!(npub.starts_with(start) && npub.ends_with(end), "{short}");
    assert!((8..20).contains(&short.chars().count()));
    // Online, without opening the chat or starting again.
    says(&mut world, "kai", "Kai the phantom", true);
    says(&mut world, "ben", "Benjamin", false);
    world.relay_comes_back(0);
    world.wait(20_000);
    assert_eq!(name(&world, anna, "kai"), "Kai the phantom");
    assert_eq!(name(&world, anna, "ben"), "ben");
    // They change it. An older one that comes late does not win.
    world.wait(5_000);
    says(&mut world, "kai", "Kai 2", true);
    says(&mut world, "ben", "Benny", false);
    world.settle();
    world.relays[0].events.reverse();
    for _ in 0..2 {
        assert_eq!(name(&world, anna, "kai"), "Kai 2");
        assert_eq!(name(&world, anna, "ben"), "ben");
        world.restart(anna);
        world.settle();
    }
}

#[test]
fn cnt_007_adding_someone_again_changes_nothing_by_accident() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.send(ben, "anna", "Hello");
    world.knows(anna, "ben", Some(Role::Human));
    let mute = Mark::Muted(i64::MAX);
    let chat = id("ben");
    world.command(anna, Command::Mark { chat, mark: mute });
    world.settle();
    let before = world.tables(anna);
    let (row, people) = (world.row(anna, "ben").cloned(), world.people(anna).to_vec());
    world.changes(anna);
    world.wait(10_000);
    world.command(anna, add(&id("ben"), " "));
    world.settle();
    assert_eq!(world.added(anna), id("ben"));
    assert_eq!(world.row(anna, "ben").cloned(), row);
    assert_eq!(world.people(anna), people);
    assert_eq!(world.stored(anna, &id("ben")), ["Hello"]);
    let contact = |tables: &[(String, String)]| {
        let found = tables.iter().find(|(name, _)| name == "contact");
        found.unwrap().1.clone()
    };
    assert_eq!(contact(&before), contact(&world.tables(anna)));
    // With another type and name, but it fails.
    let other = || Command::AddContact {
        address: id("ben"),
        name: "Benny".into(),
        role: Some(Role::Phantom),
        muted: false,
    };
    world.store_fails(anna, 1);
    world.command(anna, other());
    world.settle();
    assert_eq!(world.people(anna), people);
    assert_eq!(contact(&before), contact(&world.tables(anna)));
    world.command(anna, other());
    world.settle();
    assert_eq!(name(&world, anna, "ben"), "Benny");
    assert_eq!(
        person(&world, anna, "ben").unwrap().role,
        Some(Role::Phantom)
    );
}

#[test]
fn cnt_008_a_contact_can_be_added_without_sound() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    world.command(
        anna,
        Command::AddContact {
            address: id("ben"),
            name: String::new(),
            role: None,
            muted: true,
        },
    );
    world.send(ben, "anna", "Hello");
    world.settle();
    for _ in 0..2 {
        let row = world.row(anna, "ben").unwrap();
        assert_eq!((row.unread, row.muted_until), (1, i64::MAX));
        world.restart(anna);
        world.settle();
    }
    world.command(anna, add(&id("carl"), ""));
    world.settle();
    assert_eq!(world.row(anna, "carl").unwrap().muted_until, 0);
}

#[test]
fn cnt_063_grp_012_only_contacts_are_contacts() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    let contacts = |world: &World| {
        let all = world.people(anna).iter().filter(|person| person.is_contact);
        all.map(|person| person.id.clone()).collect::<Vec<_>>()
    };
    let before = contacts(&world);
    world.group(ben, "Harbour", &["anna", "kai"]);
    assert_eq!(contacts(&world), before);
    // But she can be named, and not as "deleted".
    let kai = person(&world, anna, "kai").unwrap();
    assert!(!kai.is_contact && kai.name.starts_with("npub1"));
    says(&mut world, "kai", "Kai", false);
    world.settle();
    assert_eq!(name(&world, anna, "kai"), "Kai");
    world.command(anna, Command::DeleteContact { id: id("carl") });
    world.command(anna, add(&id("kai"), ""));
    world.settle();
    for _ in 0..2 {
        let now = contacts(&world);
        assert_eq!(now.len(), before.len());
        assert!(now.contains(&id("kai")) && !now.contains(&id("carl")));
        assert!(person(&world, anna, "carl").is_none());
        world.restart(anna);
        world.settle();
    }
}

#[test]
fn cnt_071_a_new_name_shows_at_once_or_says_that_it_failed() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    world.changes(anna);
    world.command(anna, rename("ben", "  Benny\n Brown "));
    world.settle();
    assert_eq!(name(&world, anna, "ben"), "Benny Brown");
    world.command(anna, rename("ben", " "));
    world.store_fails(anna, 1);
    world.command(anna, rename("ben", "Other"));
    world.command(anna, rename("kai", "Not there"));
    world.settle();
    assert_eq!(world.failures(anna).len(), 3);
    assert_eq!(name(&world, anna, "ben"), "Benny Brown");
    // Their own name does not take its place.
    says(&mut world, "ben", "Ben", false);
    world.restart(anna);
    world.settle();
    assert_eq!(name(&world, anna, "ben"), "Benny Brown");
}

#[test]
fn cnt_073_a_message_never_changes_a_contact() {
    let mut world = World::new();
    let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
    world.settle();
    world.knows(anna, "ben", Some(Role::Phantom));
    let contact = |world: &mut World| world.sql(anna, "SELECT * FROM contact", &[]);
    let (people, before) = (world.people(anna).to_vec(), contact(&mut world));
    for n in 0..10 {
        world.send(ben, "anna", &n.to_string());
        world.wait(1_000);
    }
    assert_eq!(contact(&mut world), before);
    world.restart(anna);
    world.settle();
    assert_eq!(world.people(anna), people);
    assert_eq!(contact(&mut world), before);
}

#[test]
fn cnt_002_074_the_chosen_type_counts_and_else_their_profile() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    for who in ["ben", "carl", "dora"] {
        says(&mut world, who, who, who != "dora");
    }
    world.knows(anna, "carl", Some(Role::Human));
    world.knows(anna, "kai", Some(Role::Provider));
    for _ in 0..2 {
        let role = |who: &str| person(&world, anna, who).unwrap().role;
        assert_eq!(role("ben"), Some(Role::Phantom));
        assert_eq!(role("carl"), Some(Role::Human));
        assert_eq!(role("kai"), Some(Role::Provider));
        // Only that someone is no phantom does not make them a person.
        assert_eq!(role("dora"), None);
        world.restart(anna);
        world.settle();
    }
}

/// Every kind of thing that someone can send, from `who` to Anna.
pub fn attempts(world: &World, who: &str, group: &str) -> Vec<nostr::Event> {
    let now = world.now();
    let in_group: &[&[&str]] = &[&["group", group]];
    let control: &[&[&str]] = &[&["control", "true"], &["group", group]];
    let request: &[&[&str]] = &[&["phantomchat-group-request", "1"], &["control", "true"]];
    let create = json!({"type": "group_create", "groupId": group, "groupName": "Mine",
        "memberPubkeys": [id(who), id("anna")], "adminPubkey": id(who)});
    let ask = json!({"type": "phantomchat-group-request", "t": "request", "requestId": "1",
        "groupId": group, "action": "rename", "name": "Mine", "asked": true});
    let call = json!({"type": "react", "targetEventId": "x"});
    [
        ("Hello from nobody".to_owned(), &[][..]),
        ("Hello in the group".to_owned(), in_group),
        (create.to_string(), control),
        (ask.to_string(), request),
        (call.to_string(), &[]),
    ]
    .iter()
    .map(|(content, tags)| by_hand(who, "anna", content, tags, now))
    .collect()
}

#[test]
fn msg_046_nothing_of_a_stranger_is_stored_or_shown() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    world.changes(anna);
    let people = world.people(anna).to_vec();
    let own = format!("{}{:032x}", id("kai"), 7);
    for event in attempts(&world, "kai", &own) {
        world.deliver(event);
    }
    world.settle();
    assert_eq!(world.changes(anna), []);
    assert_eq!(world.people(anna), people);
    for table in ["message", "chat", "group_chat", "outgoing", "handled"] {
        let select = format!("SELECT * FROM {table}").leak();
        assert_eq!(world.sql(anna, select, &[]), [], "{table}");
    }
    // It waits as what anybody could have sent, in case she becomes a contact.
    let spare = world.sql(anna, "SELECT 1 FROM unread WHERE spare = 1", &[]);
    let all = world.sql(anna, "SELECT 1 FROM unread", &[]);
    assert_eq!((spare.len(), all.len()), (5, 5));
    world.changes(anna);
    world.command(anna, add(&id("kai"), "Kai"));
    world.settle();
    assert_eq!(world.stored(anna, &id("kai")), ["Hello from nobody"]);
    assert_eq!(world.stored(anna, &own), ["Hello in the group"]);
}

/// The message and the press cross each other, in every order the store can have.
#[test]
fn msg_046_del_020_what_is_being_saved_when_the_contact_goes_does_not_stay() {
    for steps in 0..8 {
        let mut world = World::new();
        let [anna, ben] = ["anna", "ben"].map(|name| world.device(name));
        world.settle();
        world.store_is_stuck(anna, true);
        world.send(ben, "anna", "private");
        world.settle();
        for _ in 0..steps {
            if world.is_storing(anna) {
                world.step_store(anna);
            }
        }
        world.command(anna, Command::DeleteContact { id: id("ben") });
        world.send(anna, "ben", "private too");
        world.send(ben, "anna", "private as well");
        world.store_is_stuck(anna, false);
        world.wait(60_000);
        assert!(world.tables_with(anna, "private").is_empty(), "{steps}");
        assert!(world.row(anna, "ben").is_none());
        assert!(world.sql(anna, "SELECT 1 FROM outgoing", &[]).is_empty());
        let sent_late = |change: &Change| matches!(change, Change::Failed(_));
        assert!(world.changes(anna).iter().any(sent_late), "{steps}");
    }
}
