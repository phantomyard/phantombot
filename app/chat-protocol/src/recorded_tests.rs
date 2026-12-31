//! Reads everything recorded from the running PhantomChat app
//! (`tests/fixtures/phantomchat-recorded.json` and `-sync.json`; how they were
//! made and what they leave out is in `tests/fixtures/README.md`). What the app put on the wire
//! must open here to exactly what an independent decoder read.
use std::collections::BTreeSet;

use base64::{engine::general_purpose::STANDARD, Engine};
use nostr::{nips::nip44, Event, Keys, SecretKey};
use serde_json::Value;

use super::crypto::{is_v2, unwrap_nip17, Error, Rumor, V2Context};
use super::envelope::{parse_envelope, Envelope, MediaDescriptor, MediaKind};
use super::group_control::{
    addressed_members, classify, group_name, rumor_instant, GroupKind, Membership,
};
use super::numbers::{group_number, message_position, person_number};
use super::p2p_signal::{decode_signal, Signal};
use super::{media, reactions};
#[cfg(target_arch = "wasm32")]
use wasm_bindgen_test::wasm_bindgen_test as test;

struct Recording(Value);

impl Recording {
    fn load() -> Self {
        let text = include_str!("../tests/fixtures/phantomchat-recorded.json");
        Self(serde_json::from_str(text).unwrap())
    }

    /// Folders, old-style groups, and two devices of one account.
    fn load_sync() -> Self {
        let text = include_str!("../tests/fixtures/phantomchat-recorded-sync.json");
        Self(serde_json::from_str(text).unwrap())
    }

    fn events(&self) -> &[Value] {
        self.0["events"].as_array().unwrap()
    }

    fn entry(&self, name: &str) -> &Value {
        let found = self.events().iter().find(|entry| entry["name"] == name);
        found.unwrap_or_else(|| panic!("no recorded {name}"))
    }

    fn event(&self, name: &str) -> Event {
        serde_json::from_value(self.entry(name)["event"].clone()).unwrap()
    }

    fn keys(&self, account: &str) -> Keys {
        let secret = self.0["accounts"][account]["secretKey"].as_str().unwrap();
        Keys::new(SecretKey::from_hex(secret).unwrap())
    }

    fn public(&self, account: &str) -> &str {
        self.0["accounts"][account]["publicKey"].as_str().unwrap()
    }

    /// The message inside, read by the account it was sent to.
    fn open(&self, name: &str) -> Rumor {
        let entry = self.entry(name);
        self.open_as(name, entry["reader"].as_str().unwrap())
            .unwrap()
    }

    fn open_as(&self, name: &str, reader: &str) -> Result<Rumor, Error> {
        let event = self.event(name);
        let keys = self.keys(reader);
        if !is_v2(&event) {
            return unwrap_nip17(&event, &keys);
        }
        let context = V2Context::new(keys);
        for account in ["alex", "nova", "mira"] {
            context.warm(&self.keys(account).public_key()).unwrap();
        }
        context.unwrap(&event)
    }

    fn media(&self, name: &str) -> (MediaDescriptor, String) {
        match parse_envelope(&self.open(name).content) {
            Envelope::Media { media, caption, .. } => (media, caption),
            other => panic!("{name} is {other:?}"),
        }
    }
}

fn hex<const N: usize>(text: &str) -> [u8; N] {
    let byte = |i| u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).unwrap();
    assert_eq!(text.len(), N * 2);
    std::array::from_fn(byte)
}

fn tag<'a>(event: &'a Event, name: &str) -> &'a str {
    let tag = event.tags.iter().find(|tag| tag.as_slice()[0] == name);
    &tag.unwrap().as_slice()[1]
}

#[test]
fn every_recorded_event_opens_to_what_was_recorded() {
    let first = everything_opens(&Recording::load());
    let expected = [0, 5, 7, 1059, 10002, 20001, 21050, 30078];
    assert_eq!(first, BTreeSet::from(expected));
    let sync = everything_opens(&Recording::load_sync());
    assert_eq!(sync, BTreeSet::from([1059, 30078]));
}

/// Checks every event and returns the kinds there were.
fn everything_opens(recording: &Recording) -> BTreeSet<u16> {
    let mut names = BTreeSet::new();
    for entry in recording.events() {
        let name = entry["name"].as_str().unwrap();
        assert!(names.insert(name), "{name} is recorded twice");
        let event = recording.event(name);
        event.verify().unwrap_or_else(|e| panic!("{name}: {e}"));
        match entry["format"].as_str().unwrap() {
            format @ ("nip17" | "v2") => {
                assert_eq!(is_v2(&event), format == "v2", "{name}");
                let message = recording.open(name);
                assert_eq!(
                    serde_json::to_value(&message).unwrap(),
                    entry["message"],
                    "{name}"
                );
                let sender = entry["from"].as_str().unwrap();
                assert_eq!(message.pubkey, recording.public(sender), "{name}");
                let stranger = match entry["reader"].as_str().unwrap() {
                    "mira" => "nova",
                    _ => "mira",
                };
                assert!(recording.open_as(name, stranger).is_err(), "{name}");
            }
            // Sync records are written to oneself, signals to the other side.
            "sync" | "signal" => {
                let reader = recording.keys(entry["reader"].as_str().unwrap());
                let text =
                    nip44::decrypt(reader.secret_key(), &event.pubkey, &event.content).unwrap();
                let content: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(content, entry["content"], "{name}");
            }
            "plain" => assert!(entry.get("message").is_none(), "{name}"),
            other => panic!("{name} has the unknown format {other}"),
        }
    }
    assert!(!names.is_empty());
    recording
        .events()
        .iter()
        .map(|entry| entry["event"]["kind"].as_u64().unwrap() as u16)
        .collect()
}

#[test]
fn direct_messages_say_who_wrote_what_and_when() {
    let recording = Recording::load();
    let sent = recording.open("text");
    assert_eq!(sent.content, "Hello Nova. Café at 9? 👋\nSecond line.");
    // One message, one id: on the sender's own devices too.
    assert_eq!(sent.id, recording.open("text-own-copy").id);
    assert_eq!(rumor_instant(&sent) % 1000, 892);
    assert_eq!(
        parse_envelope(&sent.content),
        Envelope::Plain(sent.content.clone())
    );
    let answered = recording.open("text-back");
    let reply = recording.open("reply");
    let quotes = |tag: &Vec<String>| tag[0] == "e" && tag[1] == answered.id && tag[3] == "reply";
    assert!(reply.tags.iter().any(quotes));
    for (name, kind, about) in [
        ("receipt-delivered", "delivery", &sent),
        ("receipt-read", "read", &answered),
    ] {
        let receipt = recording.open(name);
        assert_eq!(receipt.content, "", "{name}");
        assert!(receipt.tags.contains(&vec!["e".into(), about.id.clone()]));
        assert!(receipt
            .tags
            .contains(&vec!["receipt-type".into(), kind.into()]));
    }
    let edit = recording.open("edit");
    assert!(edit
        .tags
        .contains(&vec!["phantomchat-edit".into(), sent.id.clone()]));
    match parse_envelope(&edit.content) {
        Envelope::Text { content, id } => {
            assert_eq!(content, "Hello Nova. Café at 10? 👋");
            assert_eq!(id, Some(sent.id));
        }
        other => panic!("the edit is {other:?}"),
    }
}

#[test]
fn control_traffic_never_reads_as_a_message() {
    let recording = Recording::load();
    for name in [
        "presence-question",
        "presence-answer",
        "secret",
        "sync-nudge",
        "device-digest",
    ] {
        let content = recording.open(name).content;
        assert_eq!(parse_envelope(&content), Envelope::Ignored, "{name}");
    }
}

#[test]
fn deletes_name_the_messages_they_are_about() {
    let recording = Recording::load();
    let sent = recording.open("text").id;
    let ids = |name| match parse_envelope(&recording.open(name).content) {
        Envelope::Delete { message_ids } => message_ids,
        other => panic!("{name} is {other:?}"),
    };
    assert_eq!(ids("delete-message"), std::slice::from_ref(&sent));
    let relays = recording.event("delete-message-relays");
    assert_eq!((relays.kind.as_u16(), tag(&relays, "e")), (5, &*sent));
    let chat = ids("delete-chat");
    for name in ["text", "text-back", "reply", "photo", "file", "voice"] {
        assert!(chat.contains(&recording.open(name).id), "{name}");
    }
    let relays = recording.event("delete-chat-relays");
    let asked: Vec<_> = relays
        .tags
        .iter()
        .map(|t| t.as_slice()[1].clone())
        .collect();
    assert_eq!(asked, chat);
}

#[test]
fn a_reaction_comes_and_goes() {
    let recording = Recording::load();
    let mut tracker = reactions::ReactionTracker::new();
    let mut read = |name| {
        let mut all = reactions::read_reaction(&recording.event(name), &mut tracker);
        assert_eq!(all.len(), 1, "{name}");
        all.remove(0)
    };
    let added = read("reaction");
    assert_eq!(added.emoji, "👍");
    assert_eq!(added.reactor, recording.public("alex"));
    assert_eq!(added.target, recording.open("text-back").id);
    assert!(!added.removed);
    let removed = read("reaction-removed");
    assert_eq!(removed.emoji, "👍");
    assert!(removed.removed);
}

#[test]
fn group_changes_carry_name_class_and_members() {
    let recording = Recording::load();
    let [alex, nova, mira] = ["alex", "nova", "mira"].map(|who| recording.public(who).to_owned());
    let pair = || Some(Membership::Roster(vec![nova.clone(), alex.clone()]));
    let all = || {
        let members = vec![nova.clone(), alex.clone(), mira.clone()];
        Some(Membership::Roster(members))
    };
    let removed = Some(Membership::Removed(mira.clone()));
    let (group, session) = (Some(GroupKind::Group), Some(GroupKind::Session));
    let title = "Plan the trip to Hamburg with me";
    let cases = [
        ("group-create", pair(), Some("Harbour team"), group),
        ("group-info", None, Some("Harbour offers"), None),
        ("group-add-member", all(), Some("Harbour offers"), None),
        (
            "group-create-for-new-member",
            all(),
            Some("Harbour offers"),
            group,
        ),
        ("group-remove-member", removed, None, None),
        ("group-admin", None, None, None),
        ("group-history", None, None, None),
        ("group-edit", None, None, None),
        ("group-reaction", None, None, None),
        ("group-leave", None, None, None),
        ("group-delete", Some(Membership::Deleted), None, None),
        ("session-create", pair(), Some("New session"), session),
        ("session-name", None, Some(title), None),
    ];
    for (name, membership, title, kind) in cases {
        let message = recording.open(name);
        let control = classify(&message, true, false).unwrap();
        assert_eq!(control.membership, membership, "{name}");
        assert_eq!(control.at_ms, rumor_instant(&message), "{name}");
        // A group id starts with the key of whoever made the group.
        assert_eq!(control.group_id.len(), 96, "{name}");
        assert!(control.group_id.starts_with(&alex), "{name}");
        let named = group_name(&message);
        let read = named.as_ref().map(|n| (n.name.as_str(), n.kind));
        assert_eq!(read, title.map(|title| (title, kind)), "{name}");
    }
}

#[test]
fn group_messages_reach_every_member_with_one_id() {
    let recording = Recording::load();
    let sent = recording.open("group-text");
    assert!(classify(&sent, true, false).is_none());
    assert_eq!(sent.id, recording.open("group-text-own-copy").id);
    let members = ["nova", "alex"].map(|who| recording.public(who).to_owned());
    assert_eq!(addressed_members(&sent), members);
    let Envelope::Text { content, id } = parse_envelope(&sent.content) else {
        panic!("not a text message");
    };
    assert_eq!(content, "Welcome both.");
    assert!(id.unwrap().starts_with("grp-"));
    let about = |name, field: &str| {
        let content: Value = serde_json::from_str(&recording.open(name).content).unwrap();
        content[field].as_str().unwrap().to_owned()
    };
    assert_eq!(about("group-reply", "replyToRumorId"), sent.id);
    assert_eq!(about("group-edit", "targetEventId"), sent.id);
    assert_eq!(about("group-reaction", "targetEventId"), sent.id);
    let history: Value = serde_json::from_str(&recording.open("group-history").content).unwrap();
    assert_eq!(history["historyItems"][0]["rumorId"], *sent.id);
}

#[test]
fn files_open_with_the_key_in_the_message() {
    let recording = Recording::load();
    let files = recording.0["files"].as_object().unwrap();
    let mut opened = BTreeSet::new();
    for (name, kind, caption) in [
        ("photo", MediaKind::Image, "The harbour"),
        ("file", MediaKind::File, ""),
        ("voice", MediaKind::Voice, ""),
        ("group-photo", MediaKind::Image, "Both offers"),
    ] {
        let (described, text) = recording.media(name);
        assert_eq!((described.kind, &*text), (kind, caption), "{name}");
        assert!(described.url.ends_with(&described.sha256), "{name}");
        assert_eq!(described.servers.len(), 2, "{name}");
        let file = &files[&described.sha256];
        let stored = STANDARD
            .decode(file["ciphertext"].as_str().unwrap())
            .unwrap();
        let key = hex(&described.key_hex);
        let iv = hex(&described.iv_hex);
        let plain = media::decrypt_file(&stored, &key, &iv, Some(&described.sha256)).unwrap();
        assert_eq!(described.size, Some(plain.len() as f64), "{name}");
        assert_eq!(media::sha256_hex(&plain), file["plaintextSha256"], "{name}");
        // Same key and content give the same bytes as the app stored.
        assert_eq!(media::encrypt(&plain, &key, &iv).unwrap(), stored, "{name}");
        let permission: Event = serde_json::from_value(file["uploadPermission"].clone()).unwrap();
        permission.verify().unwrap();
        assert_eq!(permission.kind.as_u16(), 24242);
        assert_eq!(tag(&permission, "x"), described.sha256);
        assert_eq!(tag(&permission, "t"), "upload");
        opened.insert(described.sha256);
    }
    assert!(files.keys().eq(opened.iter()), "a recorded file is unread");
    assert!(recording.media("voice").0.duration_s.unwrap() > 0.0);
}

#[test]
fn direct_connection_signals_are_read_in_order() {
    let recording = Recording::load();
    let nova = recording.keys("nova");
    let read = |step: &str| {
        let event = recording.event(&format!("direct-connection-{step}"));
        assert!(decode_signal(&recording.keys("mira"), &event).is_none());
        decode_signal(&nova, &event).unwrap()
    };
    assert!(matches!(read("hello"), Signal::Hello));
    assert!(matches!(read("offer"), Signal::Offer { sdp } if sdp == "v=0 recorded example"));
    assert!(matches!(read("answer"), Signal::Answer { sdp } if sdp == "v=0 recorded example"));
    assert!(matches!(
        read("candidate"),
        Signal::Candidate { sdp_mid: Some(mid), sdp_m_line_index: Some(0), .. } if mid == "0"
    ));
    assert!(matches!(read("bye"), Signal::Bye));
}

#[test]
fn plain_events_have_the_shape_the_app_sends() {
    let recording = Recording::load();
    let nova = recording.public("nova");
    for (name, marker) in [
        ("typing", ""),
        ("typing-stop", "stop"),
        ("typing-recording", "recording"),
        ("typing-group", ""),
    ] {
        let event = recording.event(name);
        assert_eq!((&*event.content, tag(&event, "p")), (marker, nova));
    }
    let group = recording.open("group-text");
    assert!(group
        .tags
        .iter()
        .any(|t| t[0] == "group" && t[1] == tag(&recording.event("typing-group"), "group")));
    let profile: Value = serde_json::from_str(&recording.event("profile").content).unwrap();
    assert_eq!(profile["name"], "Alex Green");
    assert!(tag(&recording.event("relay-list"), "r").starts_with("wss://"));
    let login = &recording.0["relaySignIn"];
    let event: Event = serde_json::from_value(login["event"].clone()).unwrap();
    event.verify().unwrap();
    assert_eq!(event.kind.as_u16(), 22242);
    assert_eq!(tag(&event, "challenge"), login["challenge"]);
    let relay = |url: &str| url.trim_end_matches('/').to_owned();
    assert_eq!(
        relay(tag(&event, "relay")),
        relay(login["relay"].as_str().unwrap())
    );
}

#[test]
fn sync_records_keep_a_delete_as_a_fact() {
    let recording = Recording::load();
    let [alex, nova] = ["alex", "nova"].map(|who| recording.public(who));
    let record = |name: &str, address: &str, version: u64| {
        let event = recording.event(name);
        assert!(tag(&event, "d").starts_with(address), "{name}");
        assert_eq!(event.pubkey.to_hex(), alex, "{name}");
        let content = &recording.entry(name)["content"];
        assert_eq!(content["version"], version, "{name}");
        &content["items"]
    };
    let contacts = "phantomchat.chat/contacts";
    let added = &record("sync-contacts", contacts, 2)[nova];
    assert_eq!(added["data"]["pubkey"], nova);
    let deleted = &record("sync-contacts-deleted", contacts, 2)[nova];
    assert_eq!(deleted["deleted"], true);
    assert!(deleted.get("data").is_none());
    assert!(deleted["updatedAt"].as_u64() > added["updatedAt"].as_u64());

    let read = record("sync-read-state", "phantomchat.chat/read-state", 1);
    let position = &read[format!("{nova}:{alex}")]["data"]["lastReadMid"];
    assert!(position.as_u64().unwrap() > 0);

    let session = recording.open("session-create");
    let session = classify(&session, true, false).unwrap().group_id;
    let groups = record("sync-groups", "phantomchat.chat/groups", 2);
    assert_eq!(groups[session]["data"]["kind"], "session");
    assert!(groups[session]["data"]["archivedAt"].as_u64().is_some());
    let after = record("sync-groups-deleted", "phantomchat.chat/groups", 2);
    let gone = recording.open("group-delete");
    let gone = classify(&gone, true, false).unwrap().group_id;
    assert_eq!(after[gone]["deleted"], true);

    let catalog = record("sync-catalog", "phantomchat.chat/catalog-v1/", 1);
    let archived = &catalog[format!("archive:{session}")];
    assert_eq!(archived["value"]["groupId"], session);
    assert!(archived["revision"]["counter"].as_u64().unwrap() > 0);
}

/// Every object somewhere inside `value`.
fn objects(value: &Value) -> Vec<&Value> {
    let inside: Vec<&Value> = match value {
        Value::Array(all) => all.iter().collect(),
        Value::Object(all) => all.values().collect(),
        _ => Vec::new(),
    };
    let below = inside.into_iter().flat_map(objects);
    value
        .is_object()
        .then_some(value)
        .into_iter()
        .chain(below)
        .collect()
}

#[test]
fn numbers_of_people_groups_and_tasks_are_the_recorded_ones() {
    let mut checked = BTreeSet::new();
    for recording in [Recording::load(), Recording::load_sync()] {
        let everything = objects(&recording.0);
        let mut known: BTreeSet<i64> = ["alex", "nova", "mira"]
            .map(|who| person_number(recording.public(who)).unwrap())
            .into();
        for group in &everything {
            let (Some(id), Some(number)) = (group["groupId"].as_str(), group["peerId"].as_i64())
            else {
                continue;
            };
            let task = group["kind"] == "session";
            assert_eq!(group_number(id, task), Some(number), "{id}");
            checked.insert((id.len(), task));
            known.insert(number);
        }
        // A chat in a folder is only named by its number.
        for member in everything.iter().filter(|o| o["bucket"].is_string()) {
            let number = member["peerId"].as_i64().unwrap();
            assert!(known.contains(&number), "nobody has the number {number}");
            checked.insert((usize::from(number > 0), false));
        }
    }
    let group_and_task = [(96, false), (96, true)];
    let old_group = [(32, false)];
    let in_folders = [(0, false), (1, false)];
    let all = group_and_task
        .into_iter()
        .chain(old_group)
        .chain(in_folders);
    assert_eq!(checked, all.collect());
}

/// The recordings hold one read position, and it is that of the mark for
/// "contact added". None is of a message.
#[test]
fn the_recorded_read_position_is_that_of_the_added_contact() {
    let recording = Recording::load();
    let nova = recording.public("nova");
    let items = |name| &recording.entry(name)["content"]["items"];
    let added = items("sync-contacts")[nova]["updatedAt"].as_u64().unwrap();
    let mark = message_position(added, None, &format!("contact-init-{nova}"));
    let positions = |recording: &Recording| -> Vec<i64> {
        let all = objects(&recording.0).into_iter();
        all.filter_map(|o| o["lastReadMid"].as_i64()).collect()
    };
    assert_eq!(positions(&recording), [mark]);
    assert!(positions(&Recording::load_sync()).is_empty());
}
