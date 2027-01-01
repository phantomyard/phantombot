//! The stored form: sync records keep every field, and queries stay quick.
use phantomyard_chat_core::records::{CatalogEntry, Contact, Entry, Group};
use phantomyard_chat_core::store::Statement;
use phantomyard_chat_core::{Command, Mark};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};

use crate::groups::text;
use crate::ticks::by_hand;
use crate::world::{id, World};

/// Reads an entry into its type and back.
fn there_and_back<T: DeserializeOwned + Serialize>(entry: &Value) -> Value {
    let read: T = serde_json::from_value(entry.clone()).unwrap_or_else(|e| panic!("{e}: {entry}"));
    serde_json::to_value(read).unwrap()
}

#[test]
fn every_recorded_sync_entry_survives_with_all_its_fields() {
    let recorded = [
        include_str!("../../../chat-protocol/tests/fixtures/phantomchat-recorded.json"),
        include_str!("../../../chat-protocol/tests/fixtures/phantomchat-recorded-sync.json"),
    ];
    let mut world = World::new();
    let anna = world.device("anna");
    let [mut contacts, mut groups, mut catalog] = [0; 3];
    for recorded in recorded {
        let recorded: Value = serde_json::from_str(recorded).unwrap();
        for event in recorded["events"].as_array().unwrap() {
            let address = event["event"]["tags"][0][1].as_str().unwrap_or_default();
            let Some(record) = address.strip_prefix("phantomchat.chat/") else {
                continue;
            };
            for (key, entry) in event["content"]["items"].as_object().unwrap() {
                let (count, back, save) = match record {
                    "contacts" => (
                        &mut contacts,
                        there_and_back::<Entry<Contact>>(entry),
                        "INSERT OR REPLACE INTO contact (id, entry) VALUES (?1, ?2) RETURNING entry",
                    ),
                    "groups" => (
                        &mut groups,
                        there_and_back::<Entry<Group>>(entry),
                        "INSERT OR REPLACE INTO group_chat (id, entry) VALUES (?1, ?2) RETURNING entry",
                    ),
                    "read-state" => continue,
                    _ => (
                        &mut catalog,
                        there_and_back::<CatalogEntry>(entry),
                        "INSERT OR REPLACE INTO catalog (key, entry) VALUES (?1, ?2) RETURNING entry",
                    ),
                };
                let stored = &world.sql(anna, save, &[key, &back.to_string()])[0];
                let stored: Value = serde_json::from_str(stored.text(0).unwrap()).unwrap();
                assert_eq!(stored, *entry, "{key}");
                *count += 1;
            }
        }
    }
    assert!(contacts >= 4 && groups >= 10 && catalog >= 40);
}

#[test]
fn fields_of_a_later_version_survive_at_every_level() {
    let entry = json!({
        "id": "x", "updatedAt": 1, "later": [1.5],
        "data": {"pubkey": "x", "addedAt": 2, "later": {"a": null}},
    });
    assert_eq!(there_and_back::<Entry<Contact>>(&entry), entry);
    let entry = json!({
        "revision": {"counter": 1, "device": "d"}, "later": 1,
        "value": {"_": "dialogFilter", "later": 2},
    });
    assert_eq!(there_and_back::<CatalogEntry>(&entry), entry);
}

/// MSG-070, MSG-080: with any number of messages, no question reads them all.
#[test]
fn msg_070_every_query_uses_an_index() {
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    world.sql(
        anna,
        "WITH RECURSIVE n (i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 19)
         INSERT INTO contact (id, entry) SELECT printf('%064d', i), '{}' FROM n",
        &[],
    );
    world.sql(
        anna,
        "WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 50000)
         INSERT INTO message (id, chat, sender, written_at, position, text)
         SELECT printf('%064d', i), printf('%064d', i % 20), 'x', i, i * 1000, 'text' FROM n",
        &[],
    );
    world.sql(
        anna,
        "INSERT INTO chat (id) SELECT DISTINCT chat FROM message",
        &[],
    );
    world.ran.clear();
    world.restart(anna);
    world.settle();
    world.open(anna, "ben");
    world.send(anna, "ben", "Hello");
    world.settle();
    // Everything that can come in or be done with a message.
    let message = world.messages(anna, "ben")[0].id.clone();
    let now = world.now();
    let reaction = json!({"type": "reaction", "targetEventId": message, "emoji": "👍",
        "removed": false});
    let tags: [&[&[&str]]; 4] = [
        &[&["e", &message, "", "reply"]],
        &[&["e", &message], &["receipt-type", "read"]],
        &[&["phantomchat-edit", &message]],
        &[],
    ];
    for (tags, content) in tags.into_iter().zip(["Hi", "", "x", &reaction.to_string()]) {
        world.deliver(by_hand("ben", "anna", content, tags, now));
    }
    world.settle();
    let commands = [
        Command::Edit {
            id: message.clone(),
            text: "Goodbye".into(),
        },
        Command::Retry {
            id: message.clone(),
        },
        Command::ShowActivity(true),
    ];
    for command in commands {
        world.command(anna, command);
    }
    world.settle();
    everything_with_people(&mut world, anna, message);
    let unread = "SELECT count(*) FROM message WHERE chat = '' AND unread = 1 AND position > 0";
    let mut queries = std::mem::take(&mut world.ran);
    assert!(queries.len() > 60);
    queries.push(Statement::new(unread, []));
    let mut steps = Vec::new();
    for Statement { sql, values } in queries {
        let explain = format!("EXPLAIN QUERY PLAN {sql}").leak();
        for step in world.run_sql(anna, Statement::new(explain, values)) {
            let step = step.text(3).unwrap();
            let all = ["message", "m", "q", "handled", "early", "reaction"]
                .map(|table| format!("SCAN {table}"));
            // One holds only what is being sent. The others have what waits, and are read once at
            // a start or when somebody comes or goes.
            let may = ["message_sending", "early_chat", "early_ticks", "early_kept"]
                .map(|index| step.ends_with(index));
            let reads_all = all.iter().any(|scan| step.starts_with(scan)) && !may.contains(&true);
            assert!(!reads_all, "{step} in {sql}");
            steps.push(step.to_owned());
        }
    }
    // The number on a row must not cost more in a chat with a long history.
    assert!(
        steps.last().unwrap().contains("message_unread"),
        "{steps:?}"
    );
    let chats = world.sql(anna, "SELECT count(*) FROM chat", &[]);
    // The group and the chat with Ben are gone again.
    assert_eq!(chats[0].integer(0), Ok(20));
}

/// A group from its beginning to its end, and what goes away.
fn everything_with_people(world: &mut World, anna: usize, message: String) {
    let group = world.group(anna, "Harbour", &["ben", "carl"]);
    world.write(anna, &group, "Hello");
    world.settle();
    let hello = world.chat(anna, &group).unwrap().last.clone().unwrap().id;
    let tags: [&[&str]; 2] = [&["e", &hello], &["receipt-type", "delivery"]];
    world.deliver(by_hand("ben", "anna", "", &tags, world.now()));
    world.deliver(text("ben", "anna", &group, "Hi", world.now()));
    world.deliver(text(
        "dora",
        "anna",
        &group,
        "Too early",
        world.now() + 5_000,
    ));
    world.settle();
    let (to, who) = (|| group.clone(), |name| id(name));
    let muted = Mark::Muted(1);
    let marks = [
        Mark::Pinned(true),
        Mark::Unread(true),
        muted,
        Mark::Archived(true),
    ];
    let marks = marks.map(|mark| Command::Mark { chat: to(), mark });
    let (one, both) = (vec![message], vec![hello.clone()]);
    for command in marks.into_iter().chain([
        Command::Mark {
            chat: to(),
            mark: Mark::Archived(false),
        },
        Command::Edit {
            id: hello,
            text: "Hello all".into(),
        },
        Command::AddMembers {
            group: to(),
            members: vec![who("dora")],
        },
        Command::RemoveMember {
            group: to(),
            member: who("carl"),
        },
        Command::DeleteMessages {
            ids: one,
            for_everyone: false,
        },
        Command::DeleteMessages {
            ids: both,
            for_everyone: true,
        },
        Command::DeleteGroup { group: to() },
        Command::DeleteChat { chat: who("ben") },
        Command::DeleteContact { id: who("ben") },
    ]) {
        world.command(anna, command);
        world.settle();
    }
    assert_eq!(world.failures(anna), [""; 0]);
}
