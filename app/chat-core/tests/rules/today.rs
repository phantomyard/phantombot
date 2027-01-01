//! What was recorded from today's app comes in as it should.
use nostr::Event;
use phantomyard_chat_core::{Change, Command, Message, State};
use serde_json::Value;

use crate::world::World;

fn recordings() -> [Value; 2] {
    [
        include_str!("../../../chat-protocol/tests/fixtures/phantomchat-recorded.json"),
        include_str!("../../../chat-protocol/tests/fixtures/phantomchat-recorded-sync.json"),
    ]
    .map(|text| serde_json::from_str(text).unwrap())
}

/// A new device of `name` that has the other two as contacts and gets everything
/// that was recorded, in this order or the other way round, except the deletes.
fn device_of(recorded: &Value, name: &str, backwards: bool) -> (World, usize) {
    device_with(recorded, name, backwards, |name| {
        !name.starts_with("delete-")
    })
}

fn device_with(
    recorded: &Value,
    name: &str,
    backwards: bool,
    wanted: fn(&str) -> bool,
) -> (World, usize) {
    let account = |name: &str, field: &str| {
        let account = &recorded["accounts"][name];
        account[field].as_str().unwrap().to_owned()
    };
    let mut world = World::new();
    let me = nostr::Keys::parse(&account(name, "secretKey")).unwrap();
    let others = ["alex", "nova", "mira"].into_iter().filter(|n| *n != name);
    let others: Vec<String> = others.map(|name| account(name, "publicKey")).collect();
    let device = world.device_that_knows(me, &others);
    world.settle();
    let events = recorded["events"].as_array().unwrap().iter();
    let mut events: Vec<Event> = events
        .filter(|entry| wanted(entry["name"].as_str().unwrap()))
        .map(|entry| serde_json::from_value(entry["event"].clone()).unwrap())
        .collect();
    if backwards {
        events.reverse();
    }
    for event in events {
        world.deliver(event);
    }
    world.settle();
    (world, device)
}

fn chat(world: &mut World, device: usize, recorded: &Value, with: &str) -> Vec<Value> {
    let with = recorded["accounts"][with]["publicKey"].as_str().unwrap();
    let rows = world.sql(
        device,
        "SELECT json_object('id', id, 'text', text, 'state', state, 'edited', edited_at,
             'reply', reply_to, 'at', written_at)
         FROM message WHERE chat = ?1 ORDER BY written_at",
        &[with],
    );
    let read = |row: &phantomyard_chat_core::store::Row| row.text(0).unwrap().to_owned();
    let rows = rows.iter().map(read);
    rows.map(|row| serde_json::from_str(&row).unwrap())
        .collect()
}

const EDITED: &str = "Hello Nova. Café at 10? 👋";
const BACK: &str = "Yes, see you there. \"Quotes\" and \\ stay as they are.";

#[test]
fn texts_answers_edits_and_ticks_of_todays_app_are_read() {
    let recorded = &recordings()[0];
    for backwards in [false, true] {
        let (mut world, nova) = device_of(recorded, "nova", backwards);
        let shown = chat(&mut world, nova, recorded, "alex");
        let texts: Vec<_> = shown.iter().map(|m| m["text"].as_str().unwrap()).collect();
        // Her own answer was recorded only as Alex got it.
        assert_eq!(texts, [EDITED, "That suits me."]);
        assert_eq!(shown[0]["at"], 1_798_726_377_892_u64);
        assert!(shown[0]["edited"].is_number() && shown[1]["edited"].is_null());

        let (mut world, alex) = device_of(recorded, "alex", backwards);
        let shown = chat(&mut world, alex, recorded, "nova");
        let texts: Vec<_> = shown.iter().map(|m| m["text"].as_str().unwrap()).collect();
        // The edit was recorded only as Nova got it.
        assert_eq!(texts, ["Hello Nova. Café at 9? 👋\nSecond line.", BACK]);
        // The tick came before the message, or after it.
        assert_eq!(shown[0]["state"], State::Delivered as i64);
        assert!(shown[1]["state"].is_null());
    }
    // The answer names the message that Alex has.
    let (mut world, nova) = device_of(recorded, "nova", false);
    let reply = chat(&mut world, nova, recorded, "alex")[1]["reply"].clone();
    let (mut world, alex) = device_of(recorded, "alex", false);
    assert_eq!(chat(&mut world, alex, recorded, "nova")[1]["id"], reply);
}

/// MSG-043, CNT-003: a contact that is added later brings in what is here already, at
/// once and after the relay has forgotten it.
#[test]
fn an_envelope_from_someone_who_is_a_contact_later_is_not_lost() {
    let recorded = &recordings()[0];
    let account = |name: &str, field: &str| recorded["accounts"][name][field].as_str().unwrap();
    let mut world = World::new();
    let me = nostr::Keys::parse(account("nova", "secretKey")).unwrap();
    let nova = world.device_that_knows(me, &[]);
    world.settle();
    for entry in recorded["events"].as_array().unwrap() {
        if !entry["name"].as_str().unwrap().starts_with("delete-") {
            world.deliver(serde_json::from_value(entry["event"].clone()).unwrap());
        }
    }
    world.settle();
    assert!(chat(&mut world, nova, recorded, "alex").is_empty());
    assert!(world.sql(nova, "SELECT 1 FROM group_chat", &[]).is_empty());
    world.relays[0].events.clear();
    world.changes(nova);
    let add = Command::AddContact {
        address: account("alex", "publicKey").into(),
        name: String::new(),
        role: None,
        muted: false,
    };
    world.command(nova, add);
    world.settle();
    assert_eq!(chat(&mut world, nova, recorded, "alex").len(), 2);
    // And the groups he had put her in.
    assert_eq!(world.sql(nova, "SELECT 1 FROM group_chat", &[]).len(), 2);
}

/// DEL-081: also when it comes before what it deletes.
#[test]
fn a_delete_of_todays_app_deletes() {
    let recorded = &recordings()[0];
    for backwards in [false, true] {
        let one = |name: &str| name != "delete-chat";
        let (mut world, nova) = device_with(recorded, "nova", backwards, one);
        let left = chat(&mut world, nova, recorded, "alex");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0]["text"], "That suits me.");
        let (mut world, nova) = device_with(recorded, "nova", backwards, |_| true);
        assert!(chat(&mut world, nova, recorded, "alex").is_empty());
    }
}

#[test]
fn msg_048_nothing_of_the_recorded_control_traffic_shows() {
    let allowed = [EDITED, "That suits me.", BACK];
    for recorded in &recordings() {
        for name in ["alex", "nova", "mira"] {
            let (mut world, device) = device_with(recorded, name, false, |_| true);
            let mut shown = 0;
            for change in world.changes(device) {
                if let Change::Chat(chat) = change {
                    shown += i32::from(chat.group.is_none());
                    let Some(Message { text, .. }) = chat.last else {
                        continue;
                    };
                    let known = allowed.contains(&&*text) || text.starts_with("Hello Nova.");
                    assert!(known || chat.group.is_some(), "{text}");
                    assert!(!text.contains('{'), "{text}");
                }
            }
            let is_first = recorded["files"].is_object();
            assert_eq!(shown > 0, is_first && name != "mira", "{name}");
            // What this version cannot read is not lost for a later one, and no change
            // to a group is left over.
            let handled = world.sql(device, "SELECT 1 FROM handled", &[]).len();
            let waiting = "SELECT 1 FROM unread WHERE control_by IS NOT NULL";
            // How Alex made his groups was recorded only as the others got it.
            let left = world.sql(device, waiting, &[]).len();
            assert_eq!(left > 0, is_first && name == "alex", "{name}");
            let unread = world.sql(device, "SELECT 1 FROM unread", &[]).len();
            let me = &recorded["accounts"][name]["publicKey"];
            let events = recorded["events"].as_array().unwrap().iter();
            let envelopes = events.filter(|entry| entry["event"]["kind"] == 1059);
            let for_me = envelopes.filter(|entry| {
                let tags = entry["event"]["tags"].as_array().unwrap();
                tags.iter().any(|tag| tag[0] == "p" && tag[1] == *me)
            });
            assert_eq!(handled + unread, for_me.count(), "{name}");
        }
    }
}
