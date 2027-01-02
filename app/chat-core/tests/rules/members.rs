//! `groups.md`, GRP-040 to GRP-050: who is in a group, who is its admin, and what it is
//! called; and `deletes.md`, DEL-060 to DEL-082: how it goes away.
use std::collections::{BTreeMap, BTreeSet};

use nostr::secp256k1::rand::{rngs::StdRng, seq::SliceRandom, SeedableRng};
use nostr::Event;
use phantomyard_chat_core::{Change, Command, Input, Page, Place, State};
use phantomyard_chat_protocol::crypto::{create_rumor, envelope, hand_over, leaving, unwrap_nip17};
use serde_json::{json, Value};

use crate::groups::{control, create, face, faced, ids, members, text};
use crate::search::{find, words};
use crate::ticks::{by_hand, naming_nobody};
use crate::world::{id, keys, World};

fn add(group: &str, who: &[&str]) -> Command {
    let members = who.iter().map(|who| id(who)).collect();
    Command::AddMembers {
        group: group.into(),
        members,
    }
}

fn remove(group: &str, who: &str) -> Command {
    Command::RemoveMember {
        group: group.into(),
        member: id(who),
    }
}

fn rename(group: &str, name: &str) -> Command {
    Command::Rename {
        chat: group.into(),
        name: name.into(),
    }
}

fn admin(group: &str, who: &str) -> Command {
    Command::MakeAdmin {
        group: group.into(),
        member: id(who),
    }
}

fn leave(group: &str) -> Command {
    Command::LeaveGroup {
        group: group.into(),
    }
}

fn delete(group: &str) -> Command {
    Command::DeleteGroup {
        group: group.into(),
    }
}

pub fn own_id(who: &str) -> String {
    format!("{}{:032x}", id(who), 7)
}

pub fn added(who: &str) -> Value {
    json!({"type": "group_add_member", "targetPubkey": id(who)})
}

pub fn removed(who: &str) -> Value {
    json!({"type": "group_remove_member", "targetPubkey": id(who)})
}

fn named(name: &str) -> Value {
    json!({"type": "group_info_update", "groupName": name})
}

/// The first hand-over of a group.
pub fn handed(from: &str, to: &str, group: &str, at: u64) -> Value {
    handed_on(&json!(null), from, to, group, at)
}

/// The hand-over that comes after this leaving or hand-over.
pub fn handed_on(before: &Value, from: &str, to: &str, group: &str, at: u64) -> Value {
    let mut random = StdRng::seed_from_u64(at);
    let to = keys(to).public_key();
    let after = before["proof"]["id"].as_str().unwrap_or_default();
    let proof = hand_over(&mut random, &keys(from), group, &to, after, at).unwrap();
    json!({"type": "group_admin_transfer", "adminPubkey": to.to_hex(), "proof": proof})
}

/// Somebody leaves, and signs who is next if they were admin.
pub fn left(who: &str, next: &str, group: &str, at: u64) -> Value {
    left_after(&json!(null), who, next, group, at)
}

/// The same, by somebody who knows this hand-over.
fn left_after(before: &Value, who: &str, next: &str, group: &str, at: u64) -> Value {
    let mut random = StdRng::seed_from_u64(at);
    let next = keys(next).public_key();
    let after = before["proof"]["id"].as_str().unwrap_or_default();
    let proof = leaving(&mut random, &keys(who), group, &next, after, at).unwrap();
    json!({"type": "group_leave", "proof": proof})
}

/// Older messages for a new member, each with its id, its writer, a time and a text.
pub fn history(reader: &str, items: &[(&str, &str, u64, &str)]) -> Value {
    let item = |(id, writer, at, text): &(&str, &str, u64, &str)| {
        let payload = json!({"type": "text", "content": text, "timestamp": at});
        json!({"rumorId": id, "senderPubkey": crate::world::id(writer), "createdAt": at / 1000,
            "payload": payload.to_string()})
    };
    let items: Vec<Value> = items.iter().map(item).collect();
    json!({"type": "group_history_backfill", "historyTargetPubkey": id(reader),
        "historyItems": items})
}

/// Gives these to a new device of `name` in this order, and returns it.
fn hears(world: &mut World, name: &str, events: &[Event]) -> usize {
    let device = world.device(name);
    world.settle();
    for event in events {
        world.deliver(event.clone());
        world.settle();
    }
    device
}

/// The same with a stop of the app after each of them.
pub fn hears_between_restarts(world: &mut World, name: &str, events: &[Event]) -> usize {
    let device = hears(world, name, &[]);
    for event in events {
        world.deliver(event.clone());
        world.settle();
        world.restart(device);
        world.settle();
    }
    device
}

/// Every order of these, up to the 120 of five. Of more, as many different ones.
pub fn orders(events: &[Event]) -> Vec<Vec<Event>> {
    let mut random = StdRng::seed_from_u64(1);
    let count = (1..=events.len()).product::<usize>().min(120);
    let (mut all, mut seen) = (Vec::new(), BTreeSet::new());
    while all.len() < count {
        let mut order = events.to_vec();
        order.shuffle(&mut random);
        if seen.insert(order.iter().map(|event| event.id).collect::<Vec<_>>()) {
            all.push(order);
        }
    }
    all
}

/// Some of the orders of these.
fn some_orders<T: Clone>(events: &[T]) -> Vec<Vec<T>> {
    let mut random = StdRng::seed_from_u64(2);
    let mut order = events.to_vec();
    let shuffled = (0..40).map(|_| {
        order.shuffle(&mut random);
        order.clone()
    });
    [events.to_vec()].into_iter().chain(shuffled).collect()
}

/// A name, the admin and the members.
type Face = Option<(String, String, Vec<String>)>;

#[test]
fn grp_040_adding_several_people_quickly_keeps_them_all() {
    let everyone = ["anna", "ben", "carl", "dora", "emil", "fay", "gus"];
    let mut world = World::new();
    let all = members(&mut world);
    world.settle();
    let group = world.group(all[0], "Harbour", &["ben"]);
    world.store_is_stuck(all[0], true);
    for who in &everyone[2..] {
        world.command(all[0], add(&group, &[who]));
        world.sleep(300);
    }
    world.store_is_stuck(all[0], false);
    world.settle();
    let expected = faced("Harbour", "anna", &everyone);
    for device in all {
        assert_eq!(face(&world, device, &group), expected);
    }
    // In the other order, and for someone who comes in the middle of it.
    let mut events = world.relays[0].events.clone();
    events.reverse();
    for who in ["ben", "emil"] {
        let mut world = World::new();
        let device = hears(&mut world, who, &events);
        assert_eq!(face(&world, device, &group), expected);
    }
}

#[test]
fn grp_041_del_062_only_the_admins_changes_count() {
    let mut world = World::new();
    let all = members(&mut world);
    world.settle();
    let group = world.group(all[0], "Harbour", &["ben", "carl"]);
    world.wait(2_000);
    world.command(all[0], admin(&group, "ben"));
    world.settle();
    world.wait(2_000);
    // Carl is a member, Anna was the admin, and Kai is nobody.
    for who in ["carl", "anna", "kai"] {
        for to in ["anna", "ben", "carl"] {
            let now = world.now();
            for (n, change) in [
                named("Mine"),
                added("kai"),
                removed("ben"),
                handed(who, who, &group, now),
                create("Mine", &[who, to]),
                json!({"type": "group_delete"}),
            ]
            .into_iter()
            .enumerate()
            {
                let event = control(who, to, &group, change, now + n as u64);
                world.deliver(event);
                world.settle();
            }
        }
    }
    let expected = faced("Harbour", "ben", &["anna", "ben", "carl"]);
    for _ in 0..2 {
        for device in all {
            assert_eq!(face(&world, device, &group), expected);
            world.restart(device);
            world.settle();
        }
    }
    // Nor does this app let them try.
    for command in [
        rename(&group, "Mine"),
        add(&group, &["dora"]),
        remove(&group, "ben"),
        admin(&group, "anna"),
        delete(&group),
    ] {
        world.changes(all[0]);
        world.command(all[0], command);
        world.settle();
        assert_eq!(world.failures(all[0]).len(), 1);
    }
    for device in all {
        assert_eq!(face(&world, device, &group), expected);
    }
}

/// Somebody invites Gus to a group with Anna's key in its id, in which they say they are
/// admin: a group of their own, and no more than that. They also send on false messages,
/// delete and end it. When Anna invites him, all of that counts for nothing.
#[test]
fn grp_041_047_del_062_a_false_group_keeps_the_real_one_out_in_no_order() {
    let (group, now) = (own_id("anna"), World::new().now());
    let to = |by: &str, what: Value, at: u64| control(by, "gus", &group, what, now + at);
    let real = create_rumor(&keys("ben"), "{}", Vec::new(), now - 50_000).unwrap();
    let past = |text| history("gus", &[(&real.id, "ben", now - 50_000, text)]);
    for false_proof in [None, Some("carl"), Some("ben")] {
        let mut mine = create("Mine", &["carl", "dora", "gus"]);
        if let Some(by) = false_proof {
            mine["adminProofs"] = json!([handed(by, "carl", &group, now)["proof"]]);
        }
        let deletes = json!({"type": "group_delete_message", "eventIds": [real.id]});
        let events = [
            to("carl", mine, 1_000),
            to("carl", past("false"), 1_500),
            to("carl", deletes, 1_700),
            to("anna", create("Harbour", &["anna", "ben", "gus"]), 2_500),
            to("anna", past("real"), 2_600),
            text("ben", "gus", &group, "Hi", now + 2_700),
            to("carl", json!({"type": "group_delete"}), 4_000),
        ];
        for order in orders(&events).into_iter().take(60) {
            let mut world = World::new();
            world.sleep(10_000);
            let gus = hears_between_restarts(&mut world, "gus", &order);
            let expected = faced("Harbour", "anna", &["anna", "ben", "gus"]);
            assert_eq!(face(&world, gus, &group), expected);
            assert_eq!(world.stored(gus, &group), ["real", "Hi"]);
        }
        // Without Anna he had that group until it ended, and it does not come back.
        let mut world = World::new();
        world.sleep(10_000);
        let gus = hears(&mut world, "gus", &events[..1]);
        let expected = faced("Mine", "carl", &["carl", "dora", "gus"]);
        assert_eq!(face(&world, gus, &group), expected);
        world.deliver(events[6].clone());
        let mut again = create("Mine", &["carl", "dora", "gus"]);
        again["groupNameAt"] = 1.into();
        world.deliver(to("carl", again, 1_100));
        world.settle();
        assert!(world.chat(gus, &group).is_none());
    }
}

/// Carl was admin and is not any more: he handed over, or left. He still invites Gus.
#[test]
fn grp_046_047_a_later_signature_wins_in_every_order() {
    let (group, now) = (own_id("anna"), World::new().now());
    let to = |by: &str, what: Value, at: u64| control(by, "gus", &group, what, now + at);
    let hands_over = handed("anna", "carl", &group, now + 1_000);
    let first = hands_over["proof"].clone();
    let all = ["ben", "dora", "gus"];
    let left = left("carl", "ben", &group, now + 3_000);
    let on = handed_on(&hands_over, "carl", "ben", &group, now + 3_000);
    for last in [on, left] {
        let mut mine = create("Mine", &["anna", "carl", "gus"]);
        mine["adminProofs"] = json!([first]);
        let mut real = create("Harbour", &all);
        real["adminProofs"] = json!([first, last["proof"]]);
        let events = [
            to("carl", mine.clone(), 4_000),
            to("ben", real, 5_000),
            to("carl", mine, 6_000),
            to("carl", removed("gus"), 7_000),
            to("anna", create("Old", &["anna", "gus"]), 500),
        ];
        for order in orders(&events) {
            let mut world = World::new();
            world.sleep(10_000);
            let gus = hears_between_restarts(&mut world, "gus", &order);
            assert_eq!(face(&world, gus, &group), faced("Harbour", "ben", &all));
        }
    }
}

/// Anna handed over to Ben. Afterwards she signs another hand-over with an older date, and says
/// so herself, or whom she named does in an invitation. She also sends each other change with a
/// date from before. Everybody, also her own other device, stays with Ben.
#[test]
fn grp_041_046_who_handed_over_takes_nothing_back_with_an_old_date() {
    let (group, now) = (own_id("anna"), World::new().now());
    let all = ["anna", "ben", "carl", "dora"];
    for reader in ["ben", "carl", "anna"] {
        let to = |by: &str, what: Value, at: u64| control(by, reader, &group, what, now + at);
        let real = handed("anna", "ben", &group, now + 8_000);
        let mut false_ones = Vec::new();
        for heir in ["anna", "carl"] {
            let second = handed("anna", heir, &group, now + 4_000);
            let mut whole = create("Mine", &["anna", "ben", "carl"]);
            whole["adminProofs"] = json!([second["proof"]]);
            false_ones.push(vec![
                to("anna", second.clone(), 4_000),
                to(heir, whole, 9_500),
            ]);
        }
        for what in [
            removed("ben"),
            json!({"type": "group_delete"}),
            json!({"type": "group_leave"}),
            left("anna", "carl", &group, now + 7_000),
        ] {
            false_ones.push(vec![to("anna", what, 7_000)]);
        }
        for false_ones in false_ones {
            let known = [
                to("anna", create("Harbour", &all), 1_000),
                to("anna", real.clone(), 8_000),
            ];
            let later = [&[to("ben", named("Pier"), 9_000)], &*false_ones].concat();
            for order in orders(&later) {
                let mut world = World::new();
                world.sleep(20_000);
                let order = [&known[..], &order].concat();
                let device = hears_between_restarts(&mut world, reader, &order);
                let expected = faced("Pier", "ben", &all);
                assert_eq!(face(&world, device, &group), expected, "{reader}");
                world.write(device, &group, "here");
                world.settle();
                world.restart(device);
                world.settle();
                assert_eq!(face(&world, device, &group), expected, "{reader}");
                assert_eq!(world.stored(device, &group), ["here"]);
            }
        }
    }
}

/// A hand-over names the one before it, so it does not matter which comes first. Who is admin
/// again after another one is not mixed up with who takes it back.
#[test]
fn grp_046_hand_overs_make_a_chain_in_every_order() {
    let (group, now) = (own_id("anna"), World::new().now());
    let to = |by: &str, what: Value, at: u64| control(by, "dora", &group, what, now + at);
    let all = ["anna", "ben", "carl", "dora"];
    let first = handed("anna", "ben", &group, now + 2_000);
    let second = handed_on(&first, "ben", "anna", &group, now + 4_000);
    let third = handed_on(&second, "anna", "carl", &group, now + 6_000);
    let events = [
        to("anna", create("Harbour", &all), 1_000),
        to("anna", first, 2_000),
        to("ben", second, 4_000),
        to("anna", third, 6_000),
        to("carl", named("Pier"), 7_000),
    ];
    for order in orders(&events) {
        let mut world = World::new();
        world.sleep(20_000);
        let dora = hears_between_restarts(&mut world, "dora", &order);
        assert_eq!(face(&world, dora, &group), faced("Pier", "carl", &all));
    }
}

/// Anna hands over to Carl and leaves. Who hears the leaving first has Ben as admin for a
/// while, and then the hand-over still counts.
#[test]
fn grp_046_047_who_hands_over_and_leaves_has_the_same_heir_in_every_order() {
    let (group, now) = (own_id("anna"), World::new().now());
    let all = ["anna", "ben", "carl", "dora"];
    let hands_over = handed("anna", "carl", &group, now + 3_000);
    let signed = left_after(&hands_over, "anna", "ben", &group, now + 4_000);
    for leaves in [signed, json!({"type": "group_leave"})] {
        for reader in ["ben", "carl", "dora"] {
            let to = |by: &str, what: Value, at: u64| control(by, reader, &group, what, now + at);
            let events = [
                to("anna", create("Harbour", &all), 1_000),
                to("anna", hands_over.clone(), 3_000),
                to("anna", leaves.clone(), 4_000),
                to("carl", named("Pier"), 9_000),
            ];
            for order in orders(&events) {
                let mut world = World::new();
                world.sleep(20_000);
                let device = hears_between_restarts(&mut world, reader, &order);
                assert_eq!(
                    face(&world, device, &group),
                    faced("Pier", "carl", &all[1..])
                );
            }
        }
    }
}

/// Anna removes Carl, and her other device does not know it: there she hands over to Ben and
/// leaves. Her leaving names Carl, if she had been admin. She was not, so that says nothing of him.
/// It was seed 12473 of the storm.
#[test]
fn grp_046_047_who_handed_over_and_leaves_brings_nobody_back() {
    let (group, now) = (own_id("anna"), World::new().now());
    let to = |what: Value, at: u64| control("anna", "ben", &group, what, now + at);
    let give = handed("anna", "ben", &group, now + 20_000);
    let events = [
        to(create("Harbour", &["anna", "ben", "carl"]), 0),
        to(removed("carl"), 10_000),
        to(give.clone(), 20_000),
        to(
            left_after(&give, "anna", "carl", &group, now + 30_000),
            30_000,
        ),
    ];
    for order in orders(&events) {
        let mut world = World::new();
        world.sleep(60_000);
        let ben = hears(&mut world, "ben", &order);
        let (_, admin, members) = face(&world, ben, &group).unwrap();
        assert_eq!((admin, members), (id("ben"), vec![id("ben")]));
    }
}

/// Carl is made admin and leaves before he hears of it. What he signed still says who is next.
#[test]
fn grp_047_who_leaves_without_knowing_that_they_are_admin_names_the_next_one() {
    let (group, now) = (own_id("anna"), World::new().now());
    let all = ["anna", "ben", "carl", "dora"];
    let hands_over = handed("anna", "carl", &group, now + 3_000);
    let leaves = left("carl", "ben", &group, now + 4_000);
    let on = handed_on(&leaves, "ben", "dora", &group, now + 5_000);
    let proofs = [&hands_over, &leaves, &on].map(|what| what["proof"].clone());
    let to = |by: &str, what: Value, at: u64| control(by, "gus", &group, what, now + at);
    let mut real = create("Harbour", &["anna", "ben", "dora", "gus"]);
    real["adminProofs"] = json!(proofs);
    // Ben hides who came after him. What goes on further wins.
    let mut mine = create("Mine", &["ben", "gus"]);
    mine["adminProofs"] = json!(proofs[..2]);
    for order in orders(&[to("dora", real, 6_000), to("ben", mine, 7_000)]) {
        let mut world = World::new();
        world.sleep(20_000);
        let gus = hears_between_restarts(&mut world, "gus", &order);
        let expected = faced("Harbour", "dora", &["anna", "ben", "dora", "gus"]);
        assert_eq!(face(&world, gus, &group), expected);
    }
    let to = |by: &str, what: Value, at: u64| control(by, "anna", &group, what, now + at);
    let events = [
        to("anna", create("Harbour", &all), 1_000),
        to("anna", hands_over, 3_000),
        to("carl", leaves, 4_000),
        to("ben", on, 5_000),
    ];
    for order in orders(&events) {
        let mut world = World::new();
        world.sleep(20_000);
        let anna = hears_between_restarts(&mut world, "anna", &order);
        let expected = faced("Harbour", "dora", &["anna", "ben", "dora"]);
        assert_eq!(face(&world, anna, &group), expected);
    }
}

/// Dora is invited again, and hears later of a removal from before that. The admin passes it on
/// with a later date, for today's app too. She came in at that moment, whoever passes it on.
#[test]
fn grp_045_046_who_is_invited_again_is_not_out_by_older_news() {
    let (group, now) = (own_id("anna"), World::new().now());
    let all = ["anna", "ben", "carl", "dora"];
    let to = |by: &str, what: Value, at: u64| control(by, "dora", &group, what, now + at);
    let mut out = removed("dora");
    out["asOf"] = (now + 3_000).into();
    let mut whole = create("Harbour", &all);
    whole["groupNameAt"] = (now + 1_000).into();
    let events = [
        to("anna", whole.clone(), 1_000),
        to("anna", removed("dora"), 3_000),
        to("anna", whole.clone(), 5_000),
        to("anna", out, 8_000),
        text("dora", "dora", &group, "here", now + 9_000),
    ];
    for order in orders(&events) {
        let mut world = World::new();
        world.sleep(20_000);
        let dora = hears_between_restarts(&mut world, "dora", &order);
        assert_eq!(face(&world, dora, &group), faced("Harbour", "anna", &all));
        assert_eq!(world.stored(dora, &group), ["here"]);
    }
    // Who is only in the list of an invitation may have left before it.
    let mut gone = removed("carl");
    gone["asOf"] = (now + 3_000).into();
    for order in orders(&[to("anna", whole, 5_000), to("anna", gone, 8_000)]) {
        let mut world = World::new();
        world.sleep(20_000);
        let dora = hears_between_restarts(&mut world, "dora", &order);
        let expected = faced("Harbour", "anna", &["anna", "ben", "dora"]);
        assert_eq!(face(&world, dora, &group), expected);
    }
}

/// Gives each device its events in turns, in this order, with restarts if wanted, and lets time
/// pass. Everybody gets the same group then, the same texts, and after that nothing is sent.
fn told_by_each_other(
    group: &str,
    news: &[(&str, Event)],
    restarts: bool,
    expected: Face,
    texts: &[&str],
    what: &str,
) {
    let mut world = World::new();
    world.sleep(40_000);
    let mut devices: BTreeMap<&str, usize> = BTreeMap::new();
    for (reader, _) in news {
        devices
            .entry(reader)
            .or_insert_with(|| world.device(reader));
    }
    world.settle();
    for (reader, event) in news {
        world.deliver(event.clone());
        world.settle();
        if restarts {
            world.restart(devices[reader]);
            world.settle();
        }
    }
    world.wait(60_000);
    for (reader, device) in &devices {
        assert_eq!(face(&world, *device, group), expected, "{what}: {reader}");
        assert_eq!(world.stored(*device, group), texts, "{what}: {reader}");
    }
    // Each was told once.
    let sent = world.relays[0].events.len();
    for device in devices.values() {
        world.restart(*device);
    }
    world.replay(0);
    world.wait(60_000);
    assert_eq!(world.relays[0].events.len(), sent, "{what}");
}

/// Ben leaves, and does not know that Dora is the admin now. He tells Gus. Anna, who handed
/// over, does not hear it or is not there any more.
#[test]
fn grp_040_046_a_signed_leaving_gets_to_an_admin_whom_nobody_could_tell() {
    let (group, now) = (own_id("anna"), World::new().now());
    let all = ["anna", "ben", "carl", "dora", "gus"];
    let hands_over = handed("anna", "dora", &group, now + 4_000);
    let leaves = left("ben", "anna", &group, now + 6_000);
    let to = |by: &str, reader: &'static str, what: Value, at: u64| {
        (reader, control(by, reader, &group, what, now + at))
    };
    let to_gus = names("ben", "gus", &group, leaves, &["anna", "carl"], now + 6_000);
    let mut events = vec![("gus", to_gus)];
    for reader in ["dora", "gus"] {
        events.push(to("anna", reader, create("Harbour", &all), 1_000));
        events.push(to("anna", reader, hands_over.clone(), 4_000));
        for (words, at) in [("before", 5_000), ("after", 7_000)] {
            events.push((reader, text("ben", reader, &group, words, now + at)));
        }
    }
    for (n, order) in some_orders(&events).iter().enumerate() {
        let expected = faced("Harbour", "dora", &["anna", "carl", "dora", "gus"]);
        told_by_each_other(
            &group,
            order,
            n % 2 == 0,
            expected,
            &["before"],
            &format!("{n}"),
        );
    }
}

/// Dora leaves, and who is admin is not told. In the first case one who was told becomes the
/// admin after that, and tells the others, also if nothing is signed (storm seed 1693). In the
/// second the admin had taken her out and added her again just before, so the word of the
/// earlier admin is no proof to them, and the signature is (1169).
#[test]
fn grp_040_046_who_left_without_telling_the_admin_is_out_for_everybody() {
    let (group, now) = (own_id("anna"), World::new().now());
    let all = ["anna", "ben", "carl", "dora", "gus"];
    let to = |by: &str, reader: &'static str, what: Value, at: u64| {
        (reader, names(by, reader, &group, what, &all, now + at))
    };
    let hand_over = |at| handed("anna", "ben", &group, now + at);
    for (signed, again) in [(false, false), (true, false), (true, true)] {
        let mut events = Vec::new();
        for reader in ["anna", "ben", "gus"] {
            events.push(to("anna", reader, create("Harbour", &all), 1_000));
            let at = if again { 4_000 } else { 12_000 };
            events.push(to("anna", reader, hand_over(at), at));
            if again {
                events.push(to("ben", reader, removed("dora"), 6_000));
                events.push(to("ben", reader, added("dora"), 8_000));
            }
        }
        let what = match signed {
            true => left("dora", "anna", &group, now + 10_000),
            false => json!({"type": "group_leave"}),
        };
        // Ben is the admin in the end. In the first case he was told.
        let (told, others): (&[&'static str], &[&str]) = match again {
            true => (&["anna", "gus"], &["anna", "carl", "gus"]),
            false => (&["ben"], &["ben", "carl"]),
        };
        for reader in told {
            let event = names("dora", reader, &group, what.clone(), others, now + 10_000);
            events.push((reader, event));
        }
        for (n, order) in some_orders(&events).iter().enumerate() {
            let expected = faced("Harbour", "ben", &["anna", "ben", "carl", "gus"]);
            let what = format!("{signed} {again} {n}");
            told_by_each_other(&group, order, n % 2 == 0, expected, &[], &what);
        }
    }
}

/// Anna takes out Gus and adds him again, and he hears that and the earlier conversation in any
/// order. He had all of it, which may not make him miss what came with the invitation (storm
/// seed 55). The same if it is Ben who does it, to whom she handed over.
#[test]
fn grp_043_045_who_had_the_conversation_has_it_again_in_every_order() {
    let (group, now) = (own_id("anna"), World::new().now());
    let all = ["anna", "ben", "gus"];
    for by in ["anna", "ben"] {
        let to = |by: &str, what: Value, at: u64| control(by, "gus", &group, what, now + at);
        let said = text("anna", "gus", &group, "hello", now + 2_000);
        let (mut whole, rumor) = (
            create("Harbour", &all),
            unwrap_nip17(&said, &keys("gus")).unwrap(),
        );
        whole["groupNameAt"] = now.into();
        let mut events = vec![
            to("anna", create("Harbour", &all), 0),
            said,
            to(by, removed("gus"), 5_000),
        ];
        if by == "ben" {
            let hand_over = handed("anna", "ben", &group, now + 4_000);
            whole["adminProofs"] = json!([hand_over["proof"]]);
            events.push(to("anna", hand_over, 4_000));
        }
        events.push(to(by, whole, 7_000));
        let older = history("gus", &[(&rumor.id, "anna", now + 2_000, "hello")]);
        events.push(to(by, older, 8_000));
        // In the same second as the removal, and after it (seed 82).
        events.push(text("anna", "gus", &group, "you too", now + 5_002));
        for order in orders(&events) {
            for restarts in [false, true] {
                let mut world = World::new();
                world.sleep(20_000);
                let gus = match restarts {
                    false => hears(&mut world, "gus", &order),
                    true => hears_between_restarts(&mut world, "gus", &order),
                };
                assert_eq!(face(&world, gus, &group), faced("Harbour", by, &all));
                let expected = ["hello", "you too"];
                assert_eq!(world.stored(gus, &group), expected, "{by} {restarts}");
            }
        }
    }
}

/// Dora handed over to Ben, who takes her out and adds her again. Carl does not know that Ben is
/// the admin, and tells only her that he leaves. She was not there when she handed over, as far
/// as her invitation says, but it has her signature: so she knows that it is for her to tell.
#[test]
fn grp_040_046_who_was_admin_knows_it_after_they_are_invited_again() {
    let (group, now) = (own_id("dora"), World::new().now());
    let all = ["anna", "ben", "carl", "dora"];
    let hand_over = handed("dora", "ben", &group, now + 4_000);
    let mut whole = create("Harbour", &all);
    (whole["groupNameAt"], whole["adminProofs"]) =
        ((now + 1_000).into(), json!([hand_over["proof"]]));
    for signed in [false, true] {
        let leaves = match signed {
            true => left("carl", "anna", &group, now + 10_000),
            false => json!({"type": "group_leave"}),
        };
        let mut events = Vec::new();
        for reader in ["ben", "dora"] {
            let to = |by: &str, what: &Value, at: u64| {
                let event = names(by, reader, &group, what.clone(), &all, now + at);
                (reader, event)
            };
            events.push(to("dora", &create("Harbour", &all), 1_000));
            events.push(to("dora", &hand_over, 4_000));
            events.push(to("ben", &removed("dora"), 6_000));
            events.push(to("ben", &added("dora"), 8_000));
        }
        let to_dora = |by: &str, what: Value, others: &[&str], at| {
            names(by, "dora", &group, what, others, at)
        };
        events.push(("dora", to_dora("ben", whole.clone(), &all, now + 8_000)));
        let others = ["anna", "dora"];
        events.push(("dora", to_dora("carl", leaves, &others, now + 10_000)));
        for (n, order) in some_orders(&events).iter().enumerate() {
            let expected = faced("Harbour", "ben", &["anna", "ben", "dora"]);
            let what = format!("{signed} {n}");
            told_by_each_other(&group, order, n % 2 == 0, expected, &[], &what);
        }
    }
}

/// Ben leaves and only Dora hears of it, who has added him again since. So nobody may take him
/// out, but what he wrote in between goes, also for who was not told of his leaving.
#[test]
fn del_065_grp_045_046_who_is_back_was_still_out_in_between() {
    let (group, now) = (own_id("dora"), World::new().now());
    let all = ["ben", "carl", "dora", "gus"];
    let to = |by: &str, reader: &'static str, what: Value, at: u64| {
        (reader, control(by, reader, &group, what, now + at))
    };
    let leaves = |at| left("ben", "carl", &group, now + at);
    for (again, out) in [(false, false), (true, false), (false, true)] {
        let mut events = Vec::new();
        let mut says = vec![("one", 4_000), ("two", 7_000), ("three", 12_000)];
        if again {
            says.extend([("four", 16_000), ("five", 19_000)]);
        }
        for reader in ["dora", "gus"] {
            events.push(to("dora", reader, create("Harbour", &all), 1_000));
            events.push(to("dora", reader, added("ben"), 10_000));
            for (words, at) in &says {
                events.push((reader, text("ben", reader, &group, words, now + at)));
            }
            if again {
                events.push(to("dora", reader, added("ben"), 18_000));
            }
            if out {
                events.push(to("dora", reader, removed("ben"), 20_000));
            }
        }
        let only = |at| names("ben", "dora", &group, leaves(at), &["carl"], now + at);
        events.push(("dora", only(5_000)));
        if again {
            events.push(("dora", only(15_000)));
        }
        let (members, texts): (&[&str], &[&str]) = match (again, out) {
            (true, _) => (&all, &["one", "three", "five"]),
            (_, true) => (&["carl", "dora", "gus"], &["one", "three"]),
            _ => (&all, &["one", "three"]),
        };
        for (n, order) in some_orders(&events).iter().enumerate() {
            let what = format!("{again} {out} {n}");
            let expected = faced("Harbour", "dora", members);
            told_by_each_other(&group, order, n % 2 == 0, expected, texts, &what);
        }
    }
}

/// Carl was admin for a while, changed something without knowing Gus, and left. Dora is the
/// admin now, and hears only later that Gus is there.
#[test]
fn grp_046_048_the_admin_tells_what_somebody_changed_who_is_gone() {
    let (group, now) = (own_id("anna"), World::new().now());
    let all = ["anna", "ben", "carl", "dora"];
    let first = handed("anna", "carl", &group, now + 4_000);
    let second = handed_on(&first, "carl", "dora", &group, now + 9_000);
    let leaves = left_after(&second, "carl", "anna", &group, now + 10_000);
    let to = |by: &str, reader: &'static str, what: Value, at: u64| {
        let others: Vec<&str> = all.into_iter().filter(|who| *who != by).collect();
        (reader, names(by, reader, &group, what, &others, now + at))
    };
    let with_gus = ["anna", "ben", "carl", "dora", "gus"];
    let events = [
        (
            "gus",
            control(
                "anna",
                "gus",
                &group,
                create("Harbour", &with_gus),
                now + 3_000,
            ),
        ),
        (
            "gus",
            control("anna", "gus", &group, first.clone(), now + 4_000),
        ),
        to("anna", "dora", create("Harbour", &all), 1_000),
        to("anna", "dora", added("gus"), 3_000),
        to("anna", "dora", first, 4_000),
        to("carl", "dora", named("Pier"), 5_000),
        to("carl", "dora", removed("ben"), 6_000),
        to("carl", "dora", added("kai"), 7_000),
        to("carl", "dora", second, 9_000),
        to("carl", "dora", leaves, 10_000),
    ];
    for (n, order) in some_orders(&events).iter().enumerate() {
        let expected = faced("Pier", "dora", &["anna", "dora", "gus", "kai"]);
        told_by_each_other(&group, order, n % 2 == 0, expected, &[], &format!("{n}"));
    }
}

/// Who was taken out, or left, and is added again gets the earlier conversation as any new member.
#[test]
fn grp_043_045_who_is_added_again_gets_the_conversation() {
    for leaves in [false, true] {
        for restarts in [false, true] {
            let mut world = World::new();
            let all = members(&mut world);
            let dora = world.device("dora");
            world.knows(all[0], "dora", None);
            world.settle();
            let group = world.group(all[0], "Harbour", &["ben", "carl"]);
            for (n, words) in ["of anna", "of ben", "of carl", "hidden by ben"]
                .iter()
                .enumerate()
            {
                world.sleep(2_000);
                world.write(all[if n == 3 { 2 } else { n }], &group, words);
                world.settle();
            }
            let rows = world.sql(
                all[1],
                "SELECT id FROM message WHERE text = 'hidden by ben'",
                &[],
            );
            let ids = vec![rows[0].text(0).unwrap().to_owned()];
            world.command(
                all[1],
                Command::DeleteMessages {
                    ids,
                    for_everyone: false,
                },
            );
            world.settle();
            world.sleep(5_000);
            if leaves {
                world.command(all[1], leave(&group));
            } else {
                world.command(all[0], remove(&group, "ben"));
            }
            world.settle();
            assert!(world.chat(all[1], &group).is_none());
            if restarts {
                world.restart(all[1]);
                world.settle();
            }
            world.sleep(5_000);
            world.command(all[0], add(&group, &["ben", "dora"]));
            world.settle();
            world.wait(60_000);
            for device in [all[1], dora] {
                let stored = world.stored(device, &group);
                let mut expected = vec!["of anna", "of ben", "of carl"];
                if device == dora {
                    expected.push("hidden by ben");
                }
                assert_eq!(stored, expected, "{leaves} {restarts}");
            }
        }
    }
}

/// The same in every order, once and twice, and also if it was no removal but a false end. Only
/// what the admin sends on since the last invitation comes, and nothing that was deleted.
#[test]
fn grp_043_045_del_060_what_comes_to_who_is_added_again_in_every_order() {
    let (group, now) = (own_id("anna"), World::new().now());
    let all = ["anna", "ben", "carl"];
    let ids: Vec<String> = ["one", "mine", "gone", "stale"]
        .iter()
        .map(|words| {
            create_rumor(&keys("carl"), *words, Vec::new(), now)
                .unwrap()
                .id
        })
        .collect();
    let to = |by: &str, what: Value, at: u64| control(by, "ben", &group, what, now + at);
    let item = |n: usize, by, words| (&*ids[n], by, now + 2_000, words);
    let again = [
        item(0, "carl", "one"),
        item(1, "ben", "mine"),
        item(2, "carl", "gone"),
    ];
    for twice in [false, true] {
        let mut events = vec![
            to("anna", create("Harbour", &all), 1_000),
            to("anna", history("ben", &[item(3, "carl", "stale")]), 3_000),
            to("anna", removed("ben"), 4_000),
            to("anna", create("Harbour", &all), 6_000),
            to("anna", history("ben", &again), 6_500),
        ];
        if twice {
            events.push(to("anna", removed("ben"), 8_000));
            events.push(to("anna", create("Harbour", &all), 10_000));
            events.push(to("anna", history("ben", &again), 10_500));
        }
        let deletes = json!({"type": "group_delete_message", "eventIds": [ids[2]]});
        events.push(to("carl", deletes, 12_000));
        for order in some_orders(&events) {
            let mut world = World::new();
            world.sleep(20_000);
            let ben = hears(&mut world, "ben", &[]);
            let mut was_out = false;
            for event in &order {
                let was_in = world.chat(ben, &group).is_some();
                world.deliver(event.clone());
                world.settle();
                was_out |= was_in && world.chat(ben, &group).is_none();
                world.restart(ben);
                world.settle();
            }
            assert_eq!(face(&world, ben, &group), faced("Harbour", "anna", &all));
            let mut stored = world.stored(ben, &group);
            stored.sort();
            // Who hears of the removal after the invitation was never out.
            stored.retain(|words| was_out || words != "stale");
            assert_eq!(stored, ["mine", "one"]);
        }
    }
}

/// Somebody was admin once. What they send now with a date from then takes the group from
/// nobody, and no right from who is admin now.
fn sends_an_old(
    known: &[(&str, Value, u64)],
    old: &[(&str, Value, u64)],
    expected: Option<(String, String, Vec<String>)>,
) {
    let (group, now) = (own_id("anna"), World::new().now());
    for reader in ["anna", "ben", "carl", "dora"] {
        if !expected.as_ref().unwrap().2.contains(&id(reader)) {
            continue;
        }
        let to = |(by, what, at): &(&str, Value, u64)| {
            control(by, reader, &group, what.clone(), now + at)
        };
        let known: Vec<Event> = known.iter().map(to).collect();
        let (name, known) = known.split_last().unwrap();
        for old in old {
            for late in orders(&[to(old), name.clone()]) {
                let mut world = World::new();
                world.sleep(20_000);
                let order = [known, &late].concat();
                let device = hears_between_restarts(&mut world, reader, &order);
                let says = format!("{old:?} at {reader}");
                assert_eq!(face(&world, device, &group), expected, "{says}");
            }
        }
    }
}

#[test]
fn grp_041_046_an_earlier_admin_takes_nothing_from_the_one_of_now() {
    let (group, now) = (own_id("anna"), World::new().now());
    let all = ["anna", "ben", "carl", "dora"];
    let end = || json!({"type": "group_delete"});
    let first = handed("anna", "ben", &group, now + 4_000);
    let second = handed_on(&first, "ben", "dora", &group, now + 8_000);
    let mut left_then = removed("dora");
    left_then["asOf"] = (now + 2_000).into();
    let known = [
        ("anna", create("Harbour", &all), 1_000),
        ("anna", first, 4_000),
        ("ben", second, 8_000),
        ("dora", named("Pier"), 9_000),
    ];
    let old = [
        ("anna", removed("dora"), 3_000),
        ("anna", removed("ben"), 3_000),
        ("anna", left_then, 3_000),
        ("anna", end(), 3_000),
        ("anna", json!({"type": "group_leave"}), 3_000),
        ("ben", removed("dora"), 7_000),
        ("ben", end(), 7_000),
        ("ben", json!({"type": "group_leave"}), 7_000),
    ];
    sends_an_old(&known, &old, faced("Pier", "dora", &all));
}

#[test]
fn grp_041_047_an_admin_who_left_takes_nothing_from_the_next_one() {
    let (group, now) = (own_id("anna"), World::new().now());
    let all = ["anna", "ben", "carl", "dora"];
    let signed = left("anna", "ben", &group, now + 4_000);
    let end = ("anna", json!({"type": "group_delete"}), 3_000);
    let hands_over = handed("anna", "carl", &group, now + 3_000);
    let old = [
        end.clone(),
        ("anna", removed("ben"), 3_000),
        ("anna", hands_over, 3_000),
    ];
    // Without a signature the other two cannot be told from real news that is late.
    for (leaves, old) in [(signed, &old[..]), (json!({"type": "group_leave"}), &[end])] {
        let known = [
            ("anna", create("Harbour", &all), 1_000),
            ("anna", leaves, 4_000),
            ("ben", named("Pier"), 9_000),
        ];
        sends_an_old(&known, old, faced("Pier", "ben", &all[1..]));
    }
}

/// Who went signs a hand-over with a later date, to somebody else or to themselves.
#[test]
fn grp_041_046_who_went_hands_over_nothing() {
    let (group, now) = (own_id("anna"), World::new().now());
    let all = ["anna", "ben", "carl", "dora"];
    for goes in [
        json!({"type": "group_leave"}),
        left("anna", "ben", &group, now + 4_000),
        removed("anna"),
    ] {
        let known = [
            ("anna", create("Harbour", &all), 1_000),
            ("anna", goes, 4_000),
            ("ben", named("Pier"), 9_000),
        ];
        let old = ["anna", "dora", "ben"]
            .map(|heir| ("anna", handed("anna", heir, &group, now + 6_000), 6_000));
        sends_an_old(&known, &old, faced("Pier", "ben", &all[1..]));
    }
    let first = handed("anna", "ben", &group, now + 2_000);
    let second = handed_on(&first, "ben", "dora", &group, now + 4_000);
    let mut old = Vec::new();
    for before in [&json!(null), &first, &second] {
        for heir in ["ben", "carl", "dora"] {
            let hands_over = handed_on(before, "ben", heir, &group, now + 7_000);
            old.push(("ben", hands_over, 7_000));
        }
    }
    let known = [
        ("anna", create("Harbour", &all), 1_000),
        ("anna", first, 2_000),
        ("ben", second, 4_000),
        ("dora", removed("ben"), 6_000),
        ("dora", named("Pier"), 9_000),
    ];
    let expected = faced("Pier", "dora", &["anna", "carl", "dora"]);
    sends_an_old(&known, &old, expected);
}

/// Who was admin, went, was added again and is admin again can hand over.
#[test]
fn grp_046_who_is_back_as_admin_hands_over_in_every_order() {
    let (group, now) = (own_id("anna"), World::new().now());
    let all = ["anna", "ben", "carl", "dora"];
    let leaves = left("anna", "ben", &group, now + 2_000);
    let back = handed_on(&leaves, "ben", "anna", &group, now + 5_000);
    let on = handed_on(&back, "anna", "carl", &group, now + 7_000);
    let events = [
        ("anna", create("Harbour", &all), 1_000),
        ("anna", leaves, 2_000),
        ("ben", added("anna"), 4_000),
        ("ben", back, 5_000),
        ("anna", on, 7_000),
    ]
    .map(|(by, what, at)| control(by, "dora", &group, what, now + at));
    for order in orders(&events) {
        let mut world = World::new();
        world.sleep(20_000);
        let dora = hears_between_restarts(&mut world, "dora", &order);
        assert_eq!(face(&world, dora, &group), faced("Harbour", "carl", &all));
    }
}

/// What has the same date has an order too, and that is not the one in which it arrives.
#[test]
fn grp_046_048_changes_of_one_moment_count_in_one_order() {
    let (group, now) = (own_id("anna"), World::new().now());
    let all = ["anna", "ben", "carl", "dora"];
    let to = |by: &str, what: Value, at: u64| control(by, "carl", &group, what, now + at);
    for (what, name, who) in [
        (removed("dora"), "Harbour", &all[..]),
        (
            added("gus"),
            "Harbour",
            &["anna", "ben", "carl", "dora", "gus"],
        ),
        (named("Pier"), "Harbour", &all),
    ] {
        let moment = [
            to("anna", handed("anna", "ben", &group, now + 4_000), 4_000),
            to("anna", what, 4_000),
        ];
        for order in orders(&moment) {
            let mut world = World::new();
            world.sleep(20_000);
            let order = [&[to("anna", create("Harbour", &all), 1_000)], &*order].concat();
            let carl = hears_between_restarts(&mut world, "carl", &order);
            assert_eq!(face(&world, carl, &group), faced(name, "ben", who));
        }
    }
}

/// What is dated ahead waits. When its time comes, what counts is who is admin then.
#[test]
fn grp_046_049_what_waited_for_its_date_needs_the_right_at_that_date() {
    let (group, now) = (own_id("anna"), World::new().now());
    let to = |by: &str, what: Value, at: u64| control(by, "carl", &group, what, now + at);
    let all = ["anna", "ben", "carl", "dora"];
    let hands_over = to("anna", handed("anna", "ben", &group, now + 2_000), 2_000);
    for what in [json!({"type": "group_delete"}), removed("ben")] {
        let ahead = to("anna", what, 600_000);
        for order in orders(&[hands_over.clone(), ahead]) {
            let mut world = World::new();
            world.sleep(5_000);
            let carl = hears(
                &mut world,
                "carl",
                &[to("anna", create("Harbour", &all), 1_000)],
            );
            for event in order {
                world.deliver(event);
                world.settle();
                world.restart(carl);
                world.settle();
            }
            world.wait(700_000);
            for _ in 0..2 {
                world.restart(carl);
                world.settle();
                assert_eq!(face(&world, carl, &group), faced("Harbour", "ben", &all));
            }
        }
    }
}

/// A hand-over without a signature that fits changes nothing. A proper one does, whatever
/// came before it, and so does the invitation by the new admin.
#[test]
fn grp_041_046_a_hand_over_needs_its_proof() {
    let (group, now) = (own_id("anna"), World::new().now());
    let all = ["anna", "ben", "carl", "dora"];
    let real = handed("anna", "ben", &group, now + 5_000);
    let without = |change: fn(&mut Value)| {
        let mut bad = handed("anna", "carl", &group, now + 3_000);
        change(&mut bad);
        bad
    };
    let bad = [
        without(|bad| bad["proof"] = json!(null)),
        without(|bad| bad["proof"]["sig"] = json!("00".repeat(64))),
        without(|bad| bad["proof"]["content"] = json!("another")),
        without(|bad| bad["adminPubkey"] = json!(id("dora"))),
        handed("anna", "carl", &own_id("ben"), now + 3_000),
        handed("dora", "carl", &group, now + 3_000),
        handed_on(&real, "anna", "carl", &group, now + 3_000),
    ];
    for bad in bad {
        let to =
            |by: &str, what: &Value, at: u64| control(by, "carl", &group, what.clone(), now + at);
        let start = to("anna", &create("Harbour", &all), 1_000);
        let mut world = World::new();
        world.sleep(20_000);
        let carl = hears(
            &mut world,
            "carl",
            &[start.clone(), to("anna", &bad, 3_000)],
        );
        assert_eq!(face(&world, carl, &group), faced("Harbour", "anna", &all));
        for order in orders(&[start, to("anna", &bad, 3_000), to("anna", &real, 5_000)]) {
            let mut world = World::new();
            world.sleep(20_000);
            let carl = hears_between_restarts(&mut world, "carl", &order);
            assert_eq!(face(&world, carl, &group), faced("Harbour", "ben", &all));
        }
        // Also in an invitation. Gus believes Ben then, and the real one counts the same.
        for proofs in [json!([bad["proof"]]), json!([real["proof"]])] {
            let mut whole = create("Harbour", &["anna", "ben", "gus"]);
            whole["adminProofs"] = proofs;
            let mut world = World::new();
            world.sleep(20_000);
            let whole = control("ben", "gus", &group, whole, now + 6_000);
            let gus = hears_between_restarts(&mut world, "gus", &[whole]);
            let expected = faced("Harbour", "ben", &["anna", "ben", "gus"]);
            assert_eq!(face(&world, gus, &group), expected);
        }
    }
}

/// Gus is removed and invited again around a hand-over, and hears of it in any order. So his
/// group may go while the later invitation waits, because its sender was not admin for him.
#[test]
fn grp_045_del_061_an_invitation_that_waits_survives_the_end_of_the_group() {
    let (group, now) = (own_id("anna"), World::new().now());
    let to = |by: &str, what: Value, at: u64| control(by, "gus", &group, what, now + at);
    let hands_over = handed("anna", "ben", &group, now + 2_000);
    let whole = create("Harbour", &["anna", "ben", "gus"]);
    let mut again = whole.clone();
    again["adminProofs"] = json!([hands_over["proof"]]);
    for (by, at) in [("anna", 1_500), ("ben", 2_500)] {
        let events = [
            to("anna", whole.clone(), 0),
            text("ben", "gus", &group, "first", now + 1_000),
            to("anna", hands_over.clone(), 2_000),
            to(by, removed("gus"), at),
            to("ben", again.clone(), 4_000),
            text("anna", "gus", &group, "again", now + 5_000),
        ];
        for order in orders(&events) {
            let mut world = World::new();
            world.sleep(10_000);
            let gus = hears_between_restarts(&mut world, "gus", &order);
            let expected = faced("Harbour", "ben", &["anna", "ben", "gus"]);
            assert_eq!(face(&world, gus, &group), expected);
            assert!(world.stored(gus, &group).contains(&"again".into()));
        }
    }
}

/// Gus was in the group and was removed. Then Anna left, in today's app, and he is invited by
/// who is admin after her. He may have heard that she left, or not.
#[test]
fn grp_045_047_who_was_in_it_is_invited_by_the_next_admin_in_every_order() {
    let (group, now) = (own_id("anna"), World::new().now());
    let to = |by: &str, what: Value, at: u64| control(by, "gus", &group, what, now + at);
    let everyone = ["ben", "carl", "dora"];
    let next = *everyone.iter().min_by_key(|who| id(who)).unwrap();
    for hears_it in [false, true] {
        let whole = create("Harbour", &["anna", "ben", "carl", "dora", "gus"]);
        let leave = json!({"type": "group_leave"});
        let events = if hears_it {
            vec![to("anna", leave, 2_000), to(next, removed("gus"), 3_000)]
        } else {
            vec![to("anna", removed("gus"), 1_500)]
        };
        let all = [&everyone[..], &["gus"]].concat();
        let last = [
            to("anna", whole, 0),
            to(next, create("Pier", &all), 4_000),
            text("dora", "gus", &group, "Hi", now + 5_000),
        ];
        let events = [events, last.to_vec()].concat();
        for order in orders(&events) {
            let mut world = World::new();
            world.sleep(10_000);
            let gus = hears_between_restarts(&mut world, "gus", &order);
            assert_eq!(face(&world, gus, &group), faced("Pier", next, &all));
            assert_eq!(world.stored(gus, &group), ["Hi"]);
        }
    }
}

/// Kai was never in the group, Emil was removed, and Dora left. Each invites a member and
/// somebody from outside. In the group nobody notices, also not who was invited.
#[test]
fn grp_041_047_who_is_not_admin_can_invite_to_a_group_of_their_own_only() {
    let mut world = World::new();
    let all = members(&mut world);
    let gus = world.device("gus");
    for device in all.into_iter().chain([gus]) {
        for who in ["kai", "emil", "gus"] {
            world.knows(device, who, None);
        }
    }
    world.settle();
    let group = world.group(all[0], "Harbour", &["ben", "carl", "dora", "emil"]);
    world.wait(2_000);
    world.command(all[0], remove(&group, "emil"));
    let (leave, now) = (json!({"type": "group_leave"}), world.now());
    for to in ["anna", "ben", "carl"] {
        world.deliver(control("dora", to, &group, leave.clone(), now));
    }
    world.wait(2_000);
    let expected = faced("Harbour", "anna", &["anna", "ben", "carl"]);
    let mut last = None;
    for who in ["kai", "emil", "dora"] {
        let whole = create("Mine", &["anna", "ben", "carl", "gus", who]);
        let now = world.now();
        for to in ["anna", "ben", "carl", "gus"] {
            world.deliver(control(who, to, &group, whole.clone(), now));
        }
        world.wait(2_000);
        for device in all {
            assert_eq!(face(&world, device, &group), expected);
        }
        // He is out, so he has the first of these groups. What he does there, they do not see.
        last = last.or(face(&world, gus, &group));
        assert_eq!(face(&world, gus, &group), last);
        world.write(gus, &group, "who is there?");
        world.wait(2_000);
        for device in all {
            assert!(world.stored(device, &group).is_empty());
            world.restart(device);
        }
        world.wait(2_000);
    }
    assert_eq!(last.unwrap().1, id("kai"));
    world.command(all[0], add(&group, &["gus"]));
    world.wait(2_000);
    let expected = faced("Harbour", "anna", &["anna", "ben", "carl", "gus"]);
    for device in all.into_iter().chain([gus]) {
        assert_eq!(face(&world, device, &group), expected);
    }
}

#[test]
fn grp_042_048_a_new_member_gets_the_same_group_whatever_comes_first() {
    let group = own_id("anna");
    let now = World::new().now();
    let old = crate::groups::text("ben", "dora", &group, "from before", now - 50_000);
    let old = phantomyard_chat_protocol::crypto::unwrap_nip17(&old, &keys("dora")).unwrap();
    let item = json!({
        "rumorId": old.id, "senderPubkey": id("ben"), "createdAt": old.created_at,
        "payload": old.content,
    });
    let history = json!({"type": "group_history_backfill", "historyTargetPubkey": id("dora"),
        "historyItems": [item]});
    let to = |who: &str, content: Value, at: u64| control(who, "dora", &group, content, now + at);
    let events = [
        to("anna", create("Harbour", &["anna", "ben", "dora"]), 0),
        to("anna", history, 1),
        to("anna", named("Lighthouse"), 2_000),
        to("anna", added("carl"), 3_000),
        text("carl", "dora", &group, "from carl", now + 4_000),
        to("anna", removed("ben"), 5_000),
        to("anna", named("Pier"), 6_000),
    ];
    for order in orders(&events) {
        let mut world = World::new();
        let dora = hears(&mut world, "dora", &order);
        for _ in 0..2 {
            let expected = faced("Pier", "anna", &["anna", "carl", "dora"]);
            assert_eq!(face(&world, dora, &group), expected);
            let stored = world.stored(dora, &group);
            assert_eq!(stored, ["from before", "from carl"]);
            assert!(world
                .sql(dora, "SELECT 1 FROM unread WHERE control_by IS NULL", &[])
                .is_empty());
            world.restart(dora);
            world.settle();
        }
    }
}

#[test]
fn grp_043_a_new_member_sees_the_last_part() {
    let mut world = World::new();
    let all = members(&mut world);
    let dora = world.device("dora");
    world.settle();
    let group = world.group(all[0], "Harbour", &["ben", "carl"]);
    for n in 0..500 {
        let writer = if n == 499 { all[2] } else { all[n % 3] };
        world.write(writer, &group, &format!("text {n}"));
        world.settle();
        world.sleep(1_000);
    }
    world.command(all[0], remove(&group, "carl"));
    world.settle();
    world.changes(dora);
    world.command(all[0], add(&group, &["dora"]));
    world.settle();
    let of = |n: &usize| n % 3 != 2 && *n != 499;
    let mut expected: Vec<String> = (0..500).filter(of).map(|n| format!("text {n}")).collect();
    assert!(expected.len() < 400);
    for _ in 0..2 {
        assert_eq!(world.stored(dora, &group), expected);
        let row = world.chat(dora, &group).unwrap();
        assert_eq!((row.unread, row.is_marked), (0, false));
        let rows = "SELECT sender, count(*) FROM message GROUP BY sender ORDER BY sender";
        let writers = world.sql(dora, rows, &[]);
        let writers: Vec<_> = writers
            .iter()
            .map(|row| row.text(0).unwrap().to_owned())
            .collect();
        assert_eq!(writers, ids(&["anna", "ben"]));
        world.restart(dora);
        world.settle();
    }
    // A long conversation is cut at the old end.
    world.write(all[1], &group, &"ä".repeat(4_000));
    for _ in 0..4 {
        world.sleep(1_000);
        world.write(all[1], &group, &"\"\n".repeat(2_000));
        world.settle();
    }
    world.settle();
    world.knows(all[0], "kai", None);
    let kai = world.device_that_knows(keys("kai"), &[id("anna")]);
    world.command(all[0], add(&group, &["kai"]));
    world.settle();
    let bytes: usize = world.stored(kai, &group).iter().map(String::len).sum();
    assert!((25_000..=32 * 1024).contains(&bytes), "{bytes}");
    expected = world.stored(all[0], &group);
    let here = world.stored(kai, &group);
    assert!(expected.ends_with(&here) || here.iter().all(|text| expected.contains(text)));
    assert_eq!(here.last(), expected.last());
}

#[test]
fn grp_044_nobody_can_plant_old_messages() {
    let mut world = World::new();
    let [_, ben, carl] = members(&mut world);
    world.settle();
    let group = world.group(0, "Harbour", &["ben", "carl"]);
    let now = world.now();
    let item = |writer: &str, n: u64, at: u64, text: &str| {
        let payload = json!({"type": "text", "content": text, "timestamp": at});
        json!({"rumorId": format!("{n:064x}"), "senderPubkey": id(writer),
            "createdAt": at / 1000, "payload": payload.to_string()})
    };
    let packet = |for_: &str, items: Vec<Value>| {
        json!({"type": "group_history_backfill", "historyTargetPubkey": id(for_),
            "historyItems": items})
    };
    let good = || item("anna", 1, now - 5_000, "planted");
    let long = "x".repeat(33 * 1024);
    for (from, to, content) in [
        ("carl", "ben", packet("ben", vec![good()])),
        ("kai", "ben", packet("ben", vec![good()])),
        ("anna", "ben", packet("carl", vec![good()])),
        (
            "anna",
            "ben",
            packet("ben", vec![item("dora", 2, now - 5_000, "planted")]),
        ),
        (
            "anna",
            "ben",
            packet("ben", vec![item("carl", 3, now + 90_000, "planted")]),
        ),
        (
            "anna",
            "ben",
            packet("ben", vec![item("carl", 4, now - 5_000, &long)]),
        ),
        (
            "anna",
            "ben",
            packet("ben", vec![json!("x"), json!({}), json!(null)]),
        ),
    ] {
        world.deliver(control(from, to, &group, content, now));
        world.settle();
        assert!(world.tables_with(ben, "planted").is_empty());
        assert!(world.stored(ben, &group).is_empty());
    }
    // More than it ever sends.
    for part in 0..6 {
        let some = (0..100).map(|n| {
            let n = part * 100 + n;
            item("carl", 100 + n, now - 1_000_000 + n * 1_000, "old")
        });
        let content = packet("ben", some.collect());
        world.deliver(control("anna", "ben", &group, content, now + part));
        world.settle();
    }
    assert_eq!(world.stored(ben, &group).len(), 400);
    assert!(world.stored(carl, &group).is_empty());
}

/// What counts is whether they were in the group when they wrote it, also if they have
/// left since, and whatever comes first.
#[test]
fn grp_044_del_065_old_messages_are_from_who_was_a_member_then() {
    let group = own_id("anna");
    let now = World::new().now();
    let to = |content: Value, at: u64| control("anna", "dora", &group, content, now + at);
    let item = |writer, at, text: &'static str| (id(text), writer, now + at, text);
    let items = [
        item("ben", 1_000, "as a member"),
        item("ben", 3_000, "after that"),
        item("ben", 5_000, "back again"),
        item("kai", 1_000, "never a member"),
    ];
    let items = items
        .each_ref()
        .map(|(id, writer, at, text)| (&**id, *writer, *at, *text));
    let history = history("dora", &items);
    let events = [
        to(create("Harbour", &["anna", "ben", "dora"]), 0),
        to(removed("ben"), 2_000),
        to(history, 9_000),
        to(added("ben"), 4_000),
    ];
    for (events, expected) in [
        (&events[..3], &["as a member"][..]),
        (&events[..], &["as a member", "back again"]),
    ] {
        for order in orders(events) {
            let mut world = World::new();
            let dora = hears_between_restarts(&mut world, "dora", &order);
            assert_eq!(world.stored(dora, &group), expected);
            // They count as read.
            assert_eq!(world.chat(dora, &group).unwrap().unread, 0);
        }
    }
}

/// Anna invites Dora, sends her the older messages and hands the group over to Ben. What
/// counts is who was admin when they sent them, whatever Dora hears first.
#[test]
fn grp_042_044_046_older_messages_are_from_who_was_admin_then() {
    let group = own_id("anna");
    let now = World::new().now();
    let to = |who: &str, content: Value, at: u64| control(who, "dora", &group, content, now + at);
    let sends = |who: &str, at: u64, words: &str| {
        let items = [(&*id(words), "ben", now - 50_000 + at, words)];
        to(who, history("dora", &items), at)
    };
    let events = [
        // A clock may be a bit behind.
        to("anna", create("Harbour", &["anna", "ben", "dora"]), 1_200),
        sends("anna", 1_000, "from the admin"),
        to("anna", handed("anna", "ben", &group, now + 2_000), 2_000),
        sends("ben", 1_500, "not admin yet"),
        sends("anna", 3_000, "not admin any more"),
        sends("ben", 4_000, "from the new admin"),
    ];
    let alone = |n: usize| [0, 2, n].map(|n| events[n].clone()).to_vec();
    for (events, expected) in [
        (alone(1), &["from the admin"][..]),
        (alone(3), &[]),
        (alone(4), &[]),
        (alone(5), &["from the new admin"]),
        (events.to_vec(), &["from the admin", "from the new admin"]),
    ] {
        for order in orders(&events) {
            let mut world = World::new();
            let dora = hears_between_restarts(&mut world, "dora", &order);
            assert_eq!(world.stored(dora, &group), expected);
            let row = world.chat(dora, &group).unwrap();
            assert_eq!(row.unread, 0);
            let last = row.last.as_ref().map(|last| &*last.text);
            assert_eq!(last, expected.last().copied());
        }
    }
}

/// Dora does not know yet that Carl has joined.
#[test]
fn grp_042_older_messages_wait_for_the_news_about_their_writers() {
    let group = own_id("anna");
    let now = World::new().now();
    let to = |content: Value, at: u64| control("anna", "dora", &group, content, now + at);
    let (ben, carl) = (id("first"), id("second"));
    let items = [
        (&*ben, "ben", now + 1_500, "from Ben"),
        (&*carl, "carl", now + 1_600, "from Carl"),
    ];
    let events = [
        to(create("Harbour", &["anna", "ben", "dora"]), 0),
        to(added("carl"), 1_000),
        to(history("dora", &items), 2_000),
    ];
    for order in orders(&events) {
        let mut world = World::new();
        let dora = hears_between_restarts(&mut world, "dora", &order);
        assert_eq!(world.stored(dora, &group), ["from Ben", "from Carl"]);
        assert!(world.sql(dora, "SELECT 1 FROM unread", &[]).is_empty());
    }
}

/// Anna is not admin any more, and sends a false one in the place of a message that Dora
/// gets from Carl himself.
#[test]
fn grp_044_a_false_older_message_takes_the_place_of_none() {
    let group = own_id("anna");
    let now = World::new().now();
    let to = |who: &str, content: Value, at: u64| control(who, "dora", &group, content, now + at);
    let own = text("carl", "dora", &group, "from Carl", now + 4_000);
    let message = phantomyard_chat_protocol::crypto::unwrap_nip17(&own, &keys("dora")).unwrap();
    let items = [(&*message.id, "carl", now + 4_000, "planted")];
    let events = [
        to(
            "anna",
            create("Harbour", &["anna", "ben", "carl", "dora"]),
            0,
        ),
        to("anna", handed("anna", "ben", &group, now + 2_000), 2_000),
        to("anna", history("dora", &items), 3_000),
        own,
    ];
    for order in orders(&events) {
        let mut world = World::new();
        let dora = hears_between_restarts(&mut world, "dora", &order);
        assert_eq!(world.stored(dora, &group), ["from Carl"]);
        // Nobody has read this text, also if hers was there before.
        assert_eq!(world.chat(dora, &group).unwrap().unread, 1);
        // What is kept of hers goes with her.
        world.command(dora, Command::DeleteContact { id: id("anna") });
        world.settle();
        assert!(world.tables_with(dora, "planted").is_empty());
    }
}

/// The id of what is in this envelope for Dora.
pub fn inner(event: &Event) -> String {
    let rumor = phantomyard_chat_protocol::crypto::unwrap_nip17(event, &keys("dora"));
    rumor.unwrap().id
}

/// Anna sends Dora an older message of Carl. His own copy comes too, and he has changed it.
/// Dora reads just before his own copy comes.
#[test]
fn grp_043_044_what_happened_to_an_older_message_survives_the_own_copy() {
    let group = own_id("anna");
    let now = World::new().now();
    let to = |who: &str, content: Value, at: u64| control(who, "dora", &group, content, now + at);
    let own = text("carl", "dora", &group, "first text", now + 1_000);
    let id = inner(&own);
    let old = history("dora", &[(&id, "carl", now + 1_000, "first text")]);
    let edit = json!({"type": "group_edit_message", "targetEventId": id, "newText": "Ärger"});
    let reply = json!({"type": "text", "content": "answer", "replyToRumorId": id});
    let react = json!({"type": "group_reaction", "targetEventId": id, "emoji": "👍"});
    let events = [
        to(
            "anna",
            create("Harbour", &["anna", "ben", "carl", "dora"]),
            0,
        ),
        to("anna", old, 2_000),
        own.clone(),
        to("carl", edit, 3_000),
        to("ben", react, 3_500),
        by_hand(
            "ben",
            "dora",
            &reply.to_string(),
            &[&["group", &group]],
            now + 500,
        ),
    ];
    let has_own = |event: &Event| event.id == own.id;
    let given = events[1].id;
    for (count, reads) in [(4, false), (4, true), (6, false), (6, true)] {
        for order in orders(&events[..count]) {
            let mut world = World::new();
            let dora = hears(&mut world, "dora", &[]);
            for event in &order {
                if reads && has_own(event) && world.chat(dora, &group).is_some() {
                    let chat = group.clone();
                    world.command(dora, Command::MarkRead { chat });
                    world.settle();
                }
                world.deliver(event.clone());
                world.settle();
                world.restart(dora);
                world.settle();
            }
            let all = ["answer", "Ärger"];
            assert_eq!(world.stored(dora, &group), all[usize::from(count == 4)..]);
            let row = world.chat(dora, &group).unwrap();
            let last = row.last.as_ref().unwrap();
            assert_eq!(
                (&*last.text, last.edited_at),
                ("Ärger", Some(now as i64 + 3_000))
            );
            assert_eq!(last.reactions.len(), usize::from(count == 6));
            // What the admin sends on counts as read, and stays so.
            let place = |id| order.iter().position(|event| event.id == id);
            if count == 4 {
                let unread = i64::from(place(own.id) < place(given));
                assert_eq!(row.unread, unread);
            }
            let (found, _) = find(&mut world, dora, words("ärg"));
            assert_eq!(found, 1);
            let (found, _) = find(&mut world, dora, words("first"));
            assert_eq!(found, 0);
            if count == 6 {
                let (_, answers) = find(&mut world, dora, words("answer"));
                assert_eq!(answers[0].quote.as_ref().unwrap().text, "Ärger");
            }
            let left = "SELECT 1 FROM early UNION ALL SELECT 1 FROM outside";
            assert!(world.sql(dora, left, &[]).is_empty());
        }
    }
}

/// Anna is not admin any more, and sends on a false text with a real id. Carl changes the
/// real one: that is what Dora has in the end. Nobody else can change it.
#[test]
fn grp_044_an_edit_by_the_writer_wins_from_a_false_older_message() {
    let group = own_id("anna");
    let now = World::new().now();
    let to = |who: &str, content: Value, at: u64| control(who, "dora", &group, content, now + at);
    let own = text("carl", "dora", &group, "from Carl", now + 4_000);
    let id = inner(&own);
    let edit =
        |words: &str| json!({"type": "group_edit_message", "targetEventId": id, "newText": words});
    // Also in the name of somebody else, who changes it, or so old that no edit counts.
    for (writer, at, editor, expected) in [
        ("carl", now + 4_000, "carl", "changed"),
        ("ben", now + 4_000, "carl", "changed"),
        ("carl", now - 200_000_000, "carl", "changed"),
        ("ben", now + 4_000, "ben", "from Carl"),
    ] {
        let events = [
            to(
                "anna",
                create("Harbour", &["anna", "ben", "carl", "dora"]),
                0,
            ),
            to("anna", handed("anna", "ben", &group, now + 2_000), 2_000),
            to(
                "anna",
                history("dora", &[(&id, writer, at, "planted")]),
                3_000,
            ),
            own.clone(),
            to(editor, edit("changed"), 5_000),
        ];
        for order in orders(&events) {
            let mut world = World::new();
            let dora = hears_between_restarts(&mut world, "dora", &order);
            assert_eq!(world.stored(dora, &group), [expected]);
            assert!(world.tables_with(dora, "planted").is_empty());
            world.restart(dora);
            world.settle();
            assert_eq!(world.stored(dora, &group), [expected]);
        }
    }
}

/// Dora wrote it herself, on another device, and the others have confirmed it.
#[test]
fn grp_009_044_an_own_older_message_has_its_ticks() {
    let group = own_id("anna");
    let now = World::new().now();
    let to = |content: Value, at: u64| control("anna", "dora", &group, content, now + at);
    let content = json!({"type": "text", "content": "mine"}).to_string();
    let readers = ["anna", "ben"].map(id);
    let tags = [["group", &group], ["p", &readers[0]], ["p", &readers[1]]];
    let tags = tags.map(|tag| tag.map(str::to_owned).to_vec()).to_vec();
    let (me, mut random) = (keys("dora"), StdRng::seed_from_u64(1));
    let own = create_rumor(&me, &content, tags, now + 1_000).unwrap();
    let own = envelope(&mut random, &own, &me, &me.public_key(), now + 1_000).unwrap();
    let id = inner(&own);
    let tags: [&[&str]; 2] = [&["e", &id], &["receipt-type", "delivery"]];
    let events = [
        to(create("Harbour", &["anna", "ben", "dora"]), 0),
        to(
            history("dora", &[(&id, "dora", now + 1_000, "mine")]),
            2_000,
        ),
        own,
        by_hand("anna", "dora", "", &tags, now + 3_000),
        by_hand("ben", "dora", "", &tags, now + 3_000),
    ];
    for order in orders(&events) {
        let mut world = World::new();
        let dora = hears_between_restarts(&mut world, "dora", &order);
        let last = world.chat(dora, &group).unwrap().last.clone().unwrap();
        assert_eq!(last.state, Some(State::Delivered));
    }
}

/// The store fails at Carl's own copy, and does it when both are kept out of sight: Carl
/// had been removed. He comes back, and who sent his message on was not admin any more.
#[test]
fn grp_044_del_065_the_own_copy_takes_the_place_out_of_sight_too() {
    let mut world = World::new();
    let dora = world.device("dora");
    world.settle();
    let (group, now) = (own_id("anna"), world.now());
    let to = |content: Value, at: u64| control("anna", "dora", &group, content, now + at);
    let own = text("carl", "dora", &group, "from Carl", now + 3_000);
    let id = inner(&own);
    world.deliver(to(create("Harbour", &["anna", "ben", "carl", "dora"]), 0));
    world.deliver(to(
        history("dora", &[(&id, "carl", now + 3_000, "planted")]),
        3_500,
    ));
    world.settle();
    world.store_is_stuck(dora, true);
    world.deliver(own);
    world.settle();
    world.step_store(dora);
    world.settle();
    while world.is_storing(dora) {
        world.fail_store(dora);
    }
    world.store_is_stuck(dora, false);
    world.deliver(to(removed("carl"), 1_000));
    world.wait(600_000);
    assert_eq!(world.tables_with(dora, "from Carl"), ["outside"]);
    world.deliver(to(added("carl"), 2_500));
    world.deliver(to(handed("anna", "ben", &group, now + 3_200), 3_200));
    world.settle();
    assert_eq!(world.stored(dora, &group), ["from Carl"]);
}

/// She sends so many, in the name of Carl, that there would be no room for the real ones
/// from Ben, and for what Carl wrote while he was away.
#[test]
fn grp_044_many_false_older_messages_take_no_room_from_others() {
    let mut world = World::new();
    let dora = world.device("dora");
    world.settle();
    let (group, now) = (own_id("anna"), world.now());
    let to = |who: &str, content: Value, at: u64| control(who, "dora", &group, content, now + at);
    world.deliver(to(
        "anna",
        create("Harbour", &["anna", "ben", "carl", "dora"]),
        0,
    ));
    world.deliver(text("carl", "dora", &group, "from Carl", now + 4_000));
    world.settle();
    let long = "planted".repeat(4_000);
    for part in 0..45 {
        let ids: Vec<String> = (0..100).map(|n| id(&format!("{part} {n}"))).collect();
        let old = |id| (id, "carl", now - 1_000, "planted");
        let mut items: Vec<_> = ids.iter().map(|id| old(&**id)).collect();
        if part >= 5 {
            items.truncate(1);
            (items[0].2, items[0].3) = (now + 4_500, &long);
        }
        world.deliver(to("anna", history("dora", &items), 3_000 + part));
        world.settle();
    }
    assert_eq!(world.stored(dora, &group).len(), 441);
    let items = [(&*id("old"), "carl", now - 50_000, "from Ben")];
    world.deliver(to("ben", history("dora", &items), 2_400));
    world.deliver(to("anna", removed("carl"), 2_300));
    world.deliver(to(
        "anna",
        handed("anna", "ben", &group, now + 2_350),
        2_350,
    ));
    world.settle();
    assert_eq!(world.stored(dora, &group), ["from Ben"]);
    world.deliver(to("ben", added("carl"), 3_500));
    world.settle();
    assert_eq!(world.stored(dora, &group), ["from Ben", "from Carl"]);
}

/// The store of Dora fails at what Anna sends, and does it when Anna is not admin any more
/// and Dora has deleted her.
#[test]
fn grp_044_del_020_a_repeated_write_keeps_nothing_of_who_was_deleted() {
    let mut world = World::new();
    let dora = world.device("dora");
    world.settle();
    let (group, now) = (own_id("anna"), world.now());
    let to = |content: Value, at: u64| control("anna", "dora", &group, content, now + at);
    world.deliver(to(create("Harbour", &["anna", "ben", "dora"]), 0));
    world.settle();
    world.store_is_stuck(dora, true);
    let items = [(&*id("old"), "ben", now - 50_000, "planted")];
    world.deliver(to(history("dora", &items), 3_000));
    world.settle();
    world.step_store(dora);
    world.settle();
    while world.is_storing(dora) {
        world.fail_store(dora);
    }
    world.store_is_stuck(dora, false);
    world.deliver(to(handed("anna", "ben", &group, now + 2_000), 2_000));
    world.settle();
    world.command(dora, Command::DeleteContact { id: id("anna") });
    world.wait(600_000);
    assert!(world.tables_with(dora, "planted").is_empty());
}

/// Dora sees the message of Carl, and the delete by Ben waits until she knows that he is
/// the admin.
#[test]
fn del_082_grp_046_a_delete_that_waited_takes_the_message_off_the_screen() {
    let mut world = World::new();
    let dora = world.device("dora");
    world.settle();
    let (group, now) = (own_id("anna"), world.now());
    let to = |who: &str, content: Value, at: u64| control(who, "dora", &group, content, now + at);
    world.deliver(to(
        "anna",
        create("Harbour", &["anna", "ben", "carl", "dora"]),
        0,
    ));
    world.deliver(text("carl", "dora", &group, "private", now + 500));
    world.settle();
    let rows = world.sql(dora, "SELECT id FROM message", &[]);
    let message = rows[0].text(0).unwrap();
    let delete = json!({"type": "group_delete_message", "eventIds": [message]});
    // No date gives a right that nobody had.
    world.deliver(control("ben", "dora", &group, delete.clone(), 1));
    world.deliver(to("ben", delete, 3_000));
    world.settle();
    assert_eq!(world.chat(dora, &group).unwrap().unread, 1);
    world.changes(dora);
    world.deliver(to(
        "anna",
        handed("anna", "ben", &group, now + 2_000),
        2_000,
    ));
    world.settle();
    let gone = |change: &Change| matches!(change, Change::Deleted { ids } if *ids == [message]);
    assert!(world.changes(dora).iter().any(gone));
    let row = world.chat(dora, &group).unwrap();
    assert!(row.unread == 0 && row.last.is_none());
}

/// The admin of that time deletes what Carl wrote, for everyone.
#[test]
fn del_082_grp_046_a_delete_counts_if_it_is_from_who_was_admin_then() {
    let group = own_id("anna");
    let now = World::new().now();
    let to = |who: &str, content: Value, at: u64| control(who, "dora", &group, content, now + at);
    let words = text("carl", "dora", &group, "private", now + 500);
    let message = phantomyard_chat_protocol::crypto::unwrap_nip17(&words, &keys("dora")).unwrap();
    for (who, at, counts) in [
        ("anna", 1_000, true),
        ("ben", 3_000, true),
        ("ben", 1_500, false),
        ("carl", 3_000, true),
        ("emil", 3_000, false),
    ] {
        let delete = json!({"type": "group_delete_message", "eventIds": [message.id]});
        let events = [
            to(
                "anna",
                create("Harbour", &["anna", "ben", "carl", "dora", "emil"]),
                0,
            ),
            to("anna", handed("anna", "ben", &group, now + 2_000), 2_000),
            words.clone(),
            to(who, delete, at),
        ];
        for order in orders(&events) {
            let mut world = World::new();
            let dora = hears_between_restarts(&mut world, "dora", &order);
            let expected: &[&str] = if counts { &[] } else { &["private"] };
            assert_eq!(world.stored(dora, &group), expected, "{who} {at}");
            assert!(!counts || world.tables_with(dora, "private").is_empty());
            // Nothing brings it back.
            world.sql(dora, "DELETE FROM handled", &[]);
            world.deliver(words.clone());
            world.settle();
            assert_eq!(world.stored(dora, &group), expected, "{who} {at}");
        }
    }
}

/// Ben goes and comes back. What he wrote counts by its date, whatever Dora hears first.
#[test]
fn del_065_grp_045_who_comes_back_has_all_they_wrote_as_a_member_in_every_order() {
    let group = own_id("anna");
    let now = World::new().now();
    let news = |content: Value, at: u64| control("anna", "dora", &group, content, now + at);
    let says = |words: &str, at: u64| text("ben", "dora", &group, words, now + at);
    let events = [
        news(create("Harbour", &["anna", "ben", "dora"]), 0),
        news(removed("ben"), 2_000),
        says("before", 1_000),
        says("between", 3_000),
        says("back", 5_000),
        news(added("ben"), 4_000),
    ];
    let alone = |n: usize| [0, 1, n, 5].map(|n| events[n].clone()).to_vec();
    for (events, expected) in [
        (alone(2), &["before"][..]),
        (alone(3), &[]),
        (alone(4), &["back"]),
        (events[..5].to_vec(), &["before"]),
        (events.to_vec(), &["before", "back"]),
    ] {
        for order in orders(&events) {
            let mut world = World::new();
            let dora = hears_between_restarts(&mut world, "dora", &order);
            assert_eq!(world.stored(dora, &group), expected);
            let row = world.chat(dora, &group).unwrap();
            assert_eq!(row.unread, expected.len() as i64);
            let last = row.last.as_ref().map(|last| &*last.text);
            assert_eq!(last, expected.last().copied());
            // Nothing is left of it when the group goes.
            let over = json!({"type": "group_delete"});
            world.deliver(control("anna", "dora", &group, over, now + 20_000));
            world.settle();
            for words in ["before", "between", "back", "Harbour"] {
                assert!(world.tables_with(dora, words).is_empty(), "{words}");
            }
        }
    }
}

/// Dora has read and answered with a reaction, and Ben has changed it, before she hears
/// that he had been removed and was back.
#[test]
fn del_065_a_message_that_comes_back_is_as_it_was() {
    for (restarts, on_screen) in [(false, false), (true, false), (false, true)] {
        let mut world = World::new();
        let [dora, _] = ["dora", "ben"].map(|name| world.device(name));
        world.settle();
        let (group, now) = (own_id("anna"), world.now());
        let to = |who: &str, content: Value, at| control(who, "dora", &group, content, now + at);
        world.deliver(to("anna", create("Harbour", &["anna", "ben", "dora"]), 0));
        for (words, at) in [("read", 5_000), ("deleted", 5_500), ("unread", 6_000)] {
            if words == "unread" {
                world.command(
                    dora,
                    Command::MarkRead {
                        chat: group.clone(),
                    },
                );
                world.settle();
            }
            world.deliver(text("ben", "dora", &group, words, now + at));
            world.settle();
        }
        let of = |world: &mut World, words: &str| {
            let rows = world.sql(dora, "SELECT id FROM message WHERE text = ?1", &[words]);
            rows[0].text(0).unwrap().to_owned()
        };
        let [read, deleted] = ["read", "deleted"].map(|words| of(&mut world, words));
        let (ids, for_everyone) = (vec![deleted], false);
        world.command(dora, Command::DeleteMessages { ids, for_everyone });
        let (emoji, id) = ("👍".to_owned(), read.clone());
        world.command(
            dora,
            Command::React {
                id,
                emoji,
                on: true,
            },
        );
        let edit = json!({"type": "group_edit_message", "targetEventId": read,
            "newText": "read and changed"});
        world.deliver(to("ben", edit, 6_500));
        world.settle();
        if on_screen {
            world.command(
                dora,
                Command::Open {
                    chat: group.clone(),
                },
            );
            world.settle();
        }
        let unread = i64::from(!on_screen);
        assert_eq!(world.chat(dora, &group).unwrap().unread, unread);
        world.changes(dora);
        world.deliver(to("anna", removed("ben"), 2_000));
        world.settle();
        assert!(world.stored(dora, &group).is_empty());
        let row = world.chat(dora, &group).unwrap();
        assert!(row.unread == 0 && row.last.is_none());
        let gone = |change: &Change| matches!(change, Change::Deleted { ids } if ids.len() == 2);
        assert!(world.changes(dora).iter().any(gone));
        if restarts {
            world.restart(dora);
            world.settle();
        }
        world.deliver(to("anna", added("ben"), 4_000));
        world.settle();
        let came = world.changes(dora);
        let shown = |change: &Change| matches!(change, Change::History { messages, .. } if messages.len() == 2);
        assert_eq!(came.iter().any(shown), on_screen);
        for _ in 0..2 {
            assert_eq!(world.stored(dora, &group), ["read and changed", "unread"]);
            assert_eq!(world.chat(dora, &group).unwrap().unread, unread);
            world.command(
                dora,
                Command::History {
                    chat: group.clone(),
                    page: Page::Before(Place {
                        written_at: i64::MAX,
                        id: String::new(),
                    }),
                },
            );
            world.settle();
            let shown = world
                .changes(dora)
                .into_iter()
                .rev()
                .find_map(|change| match change {
                    Change::History { messages, .. } => Some(messages),
                    _ => None,
                });
            let first = &shown.unwrap()[0];
            assert!(first.edited_at.is_some() && first.reactions.len() == 1);
            assert!(world.sql(dora, "SELECT 1 FROM outside", &[]).is_empty());
            world.restart(dora);
            world.settle();
        }
    }
}

/// A reaction counts by its date too.
#[test]
fn grp_013_del_065_a_reaction_from_outside_the_group_does_not_show() {
    let group = own_id("anna");
    let now = World::new().now();
    let to = |who: &str, content: Value, at| control(who, "dora", &group, content, now + at);
    let words = text("anna", "dora", &group, "Hello", now + 500);
    let message = phantomyard_chat_protocol::crypto::unwrap_nip17(&words, &keys("dora")).unwrap();
    let react = |emoji: &str| json!({"type": "group_reaction", "targetEventId": message.id, "emoji": emoji});
    let events = [
        to("anna", create("Harbour", &["anna", "ben", "dora"]), 0),
        words,
        to("anna", removed("ben"), 2_000),
        to("ben", react("👍"), 1_000),
        to("ben", react("👎"), 3_000),
        to("ben", react("🎉"), 5_000),
        to("anna", added("ben"), 4_000),
    ];
    for (events, expected) in [(&events[..6], vec!["👍"]), (&events[..], vec!["👍", "🎉"])] {
        for order in orders(events) {
            let mut world = World::new();
            let dora = hears_between_restarts(&mut world, "dora", &order);
            let last = world.chat(dora, &group).unwrap().last.clone().unwrap();
            let shown: Vec<&str> = last.reactions.iter().map(|r| &*r.emoji).collect();
            assert_eq!(shown, expected);
        }
    }
}

/// What is kept of somebody who was removed has a limit, and goes after 30 days, with the
/// contact and with a delete for everyone.
#[test]
fn del_065_del_020_what_was_written_outside_is_not_kept_for_ever() {
    for end in 0..3 {
        let mut world = World::new();
        let dora = world.device("dora");
        world.settle();
        let (group, now) = (own_id("anna"), world.now());
        let to = |who: &str, content: Value, at| control(who, "dora", &group, content, now + at);
        world.deliver(to("anna", create("Harbour", &["anna", "ben", "dora"]), 0));
        world.settle();
        for n in 0..40 {
            let words = format!("{n} {}", "private".repeat(4_000));
            world.deliver(text("ben", "dora", &group, &words, now + 3_000 + n));
            world.settle();
        }
        assert_eq!(world.stored(dora, &group).len(), 40);
        world.deliver(to("anna", removed("ben"), 2_000));
        world.settle();
        let count = |world: &mut World| world.sql(dora, "SELECT id FROM outside", &[]).len();
        assert_eq!(count(&mut world), 35);
        match end {
            0 => {
                world.restart(dora);
                world.wait(29 * 24 * 3_600_000);
                world.restart(dora);
                world.settle();
                assert_eq!(count(&mut world), 35);
                world.wait(2 * 24 * 3_600_000);
                world.restart(dora);
            }
            1 => world.command(dora, Command::DeleteContact { id: id("ben") }),
            _ => {
                let ids = world.sql(dora, "SELECT id FROM outside", &[]);
                let ids: Vec<&str> = ids.iter().map(|row| row.text(0).unwrap()).collect();
                let delete = json!({"type": "group_delete_message", "eventIds": ids});
                world.deliver(to("anna", delete, 8_000));
            }
        }
        world.settle();
        assert_eq!(count(&mut world), 0, "{end}");
        world.deliver(to("anna", added("ben"), 2_500));
        world.settle();
        assert!(world.tables_with(dora, "private").is_empty(), "{end}");
    }
}

/// After that they only take the room that is there for anybody, also if they are a contact.
#[test]
fn del_065_who_was_removed_does_not_take_the_room_of_others() {
    let mut world = World::new();
    let dora = world.device("dora");
    world.settle();
    let (group, now) = (own_id("anna"), world.now());
    let to = |content: Value, at| control("anna", "dora", &group, content, now + at);
    world.deliver(to(create("Harbour", &["anna", "ben", "dora"]), 0));
    world.deliver(to(removed("ben"), 2_000));
    world.settle();
    world.deliver(text("ben", "dora", &group, "still here", now + 3_000));
    world.settle();
    let waits = world.sql(dora, "SELECT spare FROM unread", &[]);
    assert_eq!((waits.len(), waits[0].integer(0)), (1, Ok(1)));
}

#[test]
fn grp_045_del_061_065_what_counts_is_when_it_was_sent() {
    let group = own_id("anna");
    let now = World::new().now();
    let to = |content: Value, at: u64| control("anna", "ben", &group, content, now + at);
    let whole = || create("Harbour", &["anna", "ben", "carl"]);
    let gone_in_between = [
        to(whole(), 0),
        to(removed("ben"), 2_000),
        to(whole(), 4_000),
        to(removed("carl"), 5_000),
        // The same second, and a list that is older.
        to(added("carl"), 5_500),
        to(whole(), 4_500),
    ];
    for order in orders(&gone_in_between) {
        let mut world = World::new();
        let ben = hears(&mut world, "ben", &order);
        let expected = faced("Harbour", "anna", &["anna", "ben"]);
        assert_eq!(face(&world, ben, &group), expected);
        world.deliver(to(added("carl"), 9_000));
        world.settle();
        world.restart(ben);
        world.settle();
        let expected = faced("Harbour", "anna", &["anna", "ben", "carl"]);
        assert_eq!(face(&world, ben, &group), expected);
    }
    // And a removal that is the last, or in the same second.
    for at in [4_000, 4_300, 4_999, 6_000] {
        let events = [to(whole(), 0), to(whole(), 4_300), to(removed("ben"), at)];
        for order in orders(&events) {
            let mut world = World::new();
            let ben = hears(&mut world, "ben", &order);
            assert!(world.chat(ben, &group).is_none(), "{at}");
        }
    }
}

/// Passed on with a new date, an old change would undo a later one.
#[test]
fn grp_045_048_a_device_that_was_offline_undoes_nothing() {
    let group = own_id("anna");
    let now = World::new().now();
    let to = |who: &str, content: Value, at: u64| control("anna", who, &group, content, now + at);
    let own = [
        to("anna", create("Harbour", &["anna", "ben"]), 0),
        to("anna", named("Pier"), 1_000),
        to("anna", added("dora"), 2_000),
        to("anna", removed("dora"), 4_000),
        to("anna", added("carl"), 5_000),
        to("anna", named("Lighthouse"), 7_000),
    ];
    let as_new_admin = [
        to("ben", create("Harbour", &["anna", "ben", "carl"]), 0),
        to("ben", added("dora"), 2_000),
        to("ben", named("Pier"), 2_500),
        to("ben", removed("dora"), 4_000),
        to("ben", named("Lighthouse"), 4_500),
        to("ben", handed("anna", "ben", &group, now + 6_000), 6_000),
    ];
    let own_end = faced("Lighthouse", "anna", &["anna", "ben", "carl"]);
    let admin_end = faced("Lighthouse", "ben", &["anna", "ben", "carl"]);
    for (who, events, end) in [
        ("anna", &own[..], own_end),
        ("ben", &as_new_admin[..], admin_end),
    ] {
        for order in orders(events) {
            let mut world = World::new();
            // Carl has it from Anna that Ben is the admin, and the rest from Ben.
            let whole = to("carl", create("Harbour", &["anna", "ben", "carl"]), 0);
            let hands_over = handed("anna", "ben", &group, now + 6_000);
            let carl = hears(&mut world, "carl", &[whole, to("carl", hands_over, 6_000)]);
            let device = hears(&mut world, who, &order);
            world.wait(60_000);
            assert_eq!(face(&world, device, &group), end);
            if who == "ben" {
                let (name, _, members) = face(&world, carl, &group).unwrap();
                assert_eq!(members, end.as_ref().unwrap().2);
                assert_ne!(name, "Pier");
            }
        }
    }
}

#[test]
fn grp_045_050_who_is_removed_hears_it_and_can_come_back() {
    for offline in [false, true] {
        let mut world = World::new();
        let all = members(&mut world);
        world.settle();
        let group = world.group(all[0], "Harbour", &["ben", "carl"]);
        world.write(all[1], &group, "private");
        world.settle();
        world.store_is_stuck(all[1], offline);
        world.changes(all[1]);
        world.command(all[0], remove(&group, "ben"));
        if offline {
            world.settle();
            world.store_is_stuck(all[1], false);
        }
        world.settle();
        let gone = Change::Gone {
            chat: group.clone(),
            by_admin: true,
        };
        assert!(world.changes(all[1]).contains(&gone));
        for _ in 0..2 {
            assert!(world.chat(all[1], &group).is_none());
            for private in ["private", "Harbour", &id("carl")] {
                let mut left = world.tables_with(all[1], private);
                left.retain(|table| table != "contact");
                assert!(left.is_empty(), "{private} {left:?}");
            }
            world.replay(0);
            world.restart(all[1]);
            world.settle();
        }
        world.command(all[0], add(&group, &["ben"]));
        world.settle();
        let everyone = ["anna", "ben", "carl"];
        assert_eq!(
            face(&world, all[1], &group),
            faced("Harbour", "anna", &everyone)
        );
        world.write(all[1], &group, "back");
        world.write(all[2], &group, "welcome");
        world.settle();
        for device in all {
            assert_eq!(
                face(&world, device, &group),
                faced("Harbour", "anna", &everyone)
            );
            let mut stored = world.stored(device, &group);
            stored.sort();
            assert!(stored.ends_with(&["welcome".into()]) && stored.contains(&"back".into()));
        }
    }
}

#[test]
fn grp_046_the_admin_can_hand_over() {
    let mut world = World::new();
    let all = members(&mut world);
    let dora = world.device("dora");
    world.settle();
    let group = world.group(all[0], "Harbour", &["ben", "carl"]);
    world.command(all[0], admin(&group, "ben"));
    world.settle();
    world.wait(2_000);
    world.command(all[1], rename(&group, "Pier"));
    world.command(all[1], add(&group, &["dora"]));
    world.command(all[1], remove(&group, "carl"));
    world.settle();
    let expected = faced("Pier", "ben", &["anna", "ben", "dora"]);
    for device in [all[0], all[1], dora] {
        assert_eq!(face(&world, device, &group), expected);
    }
    assert!(world.chat(all[2], &group).is_none());
    // Once more, by way of who was added after it.
    world.command(all[1], admin(&group, "dora"));
    world.settle();
    world.wait(2_000);
    world.command(dora, add(&group, &["carl"]));
    world.settle();
    let everyone = ["anna", "ben", "carl", "dora"];
    for device in [all[0], all[1], all[2], dora] {
        world.restart(device);
        world.settle();
        assert_eq!(
            face(&world, device, &group),
            faced("Pier", "dora", &everyone)
        );
    }
    world.command(dora, delete(&group));
    world.settle();
    for device in [all[0], all[1], all[2], dora] {
        assert!(world.chat(device, &group).is_none());
    }
}

/// Only an older app leaves as the admin.
#[test]
fn grp_047_everyone_finds_the_same_new_admin() {
    let mut world = World::new();
    let all = ["ben", "carl", "dora"].map(|name| world.device(name));
    world.settle();
    let (group, now) = (own_id("anna"), world.now());
    for to in ["ben", "carl", "dora"] {
        let everyone = create("Harbour", &["anna", "ben", "carl", "dora"]);
        world.deliver(control("anna", to, &group, everyone, now));
        world.settle();
        let goes = json!({"type": "group_leave"});
        world.deliver(control("anna", to, &group, goes, now + 2_000));
        world.settle();
    }
    let first = ids(&["ben", "carl", "dora"])[0].clone();
    for device in all {
        let (_, admin, members) = face(&world, device, &group).unwrap();
        assert_eq!(
            (admin, members),
            (first.clone(), ids(&["ben", "carl", "dora"]))
        );
    }
    // And that one can do everything.
    let names = ["ben", "carl", "dora"];
    let new = names.iter().position(|name| id(name) == first).unwrap();
    world.wait(5_000);
    world.command(all[new], rename(&group, "Pier"));
    world.settle();
    for device in all {
        assert_eq!(
            face(&world, device, &group),
            faced("Pier", names[new], &names)
        );
    }
}

/// The one who leaves does not know the new member, who is admin by now.
#[test]
fn grp_040_046_a_new_admin_hears_who_left_in_the_same_moment() {
    let mut world = World::new();
    let [anna, ben, carl] = members(&mut world);
    let dora = world.device("dora");
    world.settle();
    let group = world.group(anna, "Harbour", &["ben", "carl"]);
    world.relays[0].announces_nothing = true;
    world.command(anna, add(&group, &["dora"]));
    world.settle();
    world.sleep(2_000);
    world.command(ben, leave(&group));
    world.settle();
    world.sleep(2_000);
    world.command(anna, admin(&group, "dora"));
    world.settle();
    world.relays[0].announces_nothing = false;
    world.replay(0);
    world.wait(60_000);
    let expected = faced("Harbour", "dora", &["anna", "carl", "dora"]);
    for device in [anna, carl, dora] {
        assert_eq!(face(&world, device, &group), expected);
    }
    assert!(world.chat(ben, &group).is_none());
}

/// The new admin had invited someone with a list that was too old.
#[test]
fn grp_040_046_who_is_invited_hears_who_had_left_before() {
    let mut world = World::new();
    let [ben, dora] = ["ben", "dora"].map(|name| world.device(name));
    world.settle();
    let (group, now) = (own_id("anna"), world.now());
    let to_ben = |from: &str, content: Value, at: u64| control(from, "ben", &group, content, at);
    let whole = create("Harbour", &["anna", "ben", "carl"]);
    world.deliver(to_ben("anna", whole, now));
    let hands_over = handed("anna", "ben", &group, now + 4_000);
    world.deliver(to_ben("anna", hands_over, now + 4_000));
    world.wait(10_000);
    world.command(ben, add(&group, &["dora"]));
    world.settle();
    world.deliver(to_ben("carl", json!({"type": "group_leave"}), now + 2_000));
    world.settle();
    for device in [ben, dora] {
        let expected = faced("Harbour", "ben", &["anna", "ben", "dora"]);
        assert_eq!(face(&world, device, &group), expected);
    }
}

/// Carl leaves and tells Dora too. But she had just been removed, and is invited again by an
/// admin who has not heard of it yet, and perhaps makes Carl the admin. Then it takes what he
/// signed.
#[test]
fn grp_040_045_who_is_invited_again_hears_who_left_meanwhile() {
    for (hands_over, is_signed) in [(false, false), (false, true), (true, true)] {
        let mut world = World::new();
        let [anna, dora] = ["anna", "dora"].map(|name| world.device(name));
        world.settle();
        let group = world.group(anna, "Harbour", &["carl", "dora"]);
        world.wait(3_000);
        world.command(anna, remove(&group, "dora"));
        world.settle();
        let at = world.now();
        world.wait(3_000);
        world.command(anna, add(&group, &["dora"]));
        world.settle();
        if hands_over {
            world.command(anna, admin(&group, "carl"));
            world.settle();
        }
        let leave = match is_signed {
            true => left("carl", "anna", &group, at),
            false => json!({"type": "group_leave"}),
        };
        for who in ["anna", "dora"] {
            let leave = names("carl", who, &group, leave.clone(), &["anna", "dora"], at);
            world.deliver(leave);
        }
        world.settle();
        for device in [anna, dora] {
            let expected = faced("Harbour", "anna", &["anna", "dora"]);
            assert_eq!(face(&world, device, &group), expected);
        }
    }
}

/// The same, but Anna invited her, and only Ben, who is the admin now, hears that Carl left.
#[test]
fn grp_040_046_the_new_admin_puts_an_older_invitation_right() {
    let mut world = World::new();
    let [ben, dora] = ["ben", "dora"].map(|name| world.device(name));
    world.settle();
    let (group, now) = (own_id("anna"), world.now());
    for reader in ["ben", "dora"] {
        let whole = || create("Harbour", &["anna", "ben", "carl", "dora"]);
        let hands_over = handed("anna", "ben", &group, now + 6_000);
        let again = if reader == "dora" {
            whole()
        } else {
            added("dora")
        };
        let news = [
            (whole(), 0),
            (removed("dora"), 1_000),
            (again, 4_000),
            (hands_over, 6_000),
        ];
        for (content, at) in news {
            world.deliver(control("anna", reader, &group, content, now + at));
            world.settle();
        }
    }
    let leave = json!({"type": "group_leave", "groupId": group}).to_string();
    let tags: [&[&str]; 4] = [
        &["control", "true"],
        &["group", &group],
        &["named", "all"],
        &["p", &id("dora")],
    ];
    world.wait(10_000);
    world.deliver(by_hand("carl", "ben", &leave, &tags, now + 2_000));
    world.settle();
    for device in [ben, dora] {
        let expected = faced("Harbour", "ben", &["anna", "ben", "dora"]);
        assert_eq!(face(&world, device, &group), expected);
    }
}

/// The envelopes for this reader that the relays have.
fn sent_to(world: &World, reader: &str) -> usize {
    let all = world.relays.iter().flat_map(|relay| &relay.events);
    let mine = |event: &&Event| {
        event
            .tags
            .iter()
            .any(|tag| tag.as_slice() == ["p", &id(reader)])
    };
    all.filter(mine).count()
}

/// A change as its writer sends it, which says who else gets it.
pub fn names(
    by: &str,
    to: &str,
    group: &str,
    mut content: Value,
    others: &[&str],
    at: u64,
) -> Event {
    content["groupId"] = group.into();
    let others = ids(others);
    let mut tags = vec![
        vec!["control", "true"],
        vec!["group", group],
        vec!["named", "all"],
    ];
    tags.extend(others.iter().map(|who| vec!["p", &**who]));
    let tags: Vec<&[&str]> = tags.iter().map(|tag| &**tag).collect();
    by_hand(by, to, &content.to_string(), &tags, at)
}

/// Dora hears from Carl that he invited her, and that Anna is the admin now.
fn dora_is_invited(world: &mut World, group: &str, now: u64) -> usize {
    let whole = create("Harbour", &["anna", "ben", "carl", "dora"]);
    let hands_over = handed("carl", "anna", group, now + 6_000);
    let news = [(whole, 1_000), (hands_over, 6_000)];
    hears(
        world,
        "dora",
        &news.map(|(content, at)| control("carl", "dora", group, content, now + at)),
    )
}

/// Ben leaves and does not know Dora. Anna may hear that before she hears that she is the
/// admin, or that Dora is there. It was seed 524 of the storm.
#[test]
fn grp_046_050_nobody_writes_to_who_left_around_a_hand_over() {
    let group = own_id("carl");
    let now = World::new().now();
    let to = |by: &str, others: &[&str], content: Value, at: u64| {
        names(by, "anna", &group, content, others, now + at)
    };
    let hands_over = handed("carl", "anna", &group, now + 6_000);
    let events = [
        to(
            "carl",
            &["ben"],
            create("Harbour", &["anna", "ben", "carl"]),
            0,
        ),
        to("carl", &["ben", "dora"], added("dora"), 1_000),
        to("carl", &["ben", "dora"], hands_over, 6_000),
        to("ben", &["carl"], json!({"type": "group_leave"}), 8_000),
    ];
    for order in orders(&events) {
        let mut world = World::new();
        let dora = dora_is_invited(&mut world, &group, now);
        let before = ["dora", "ben", "carl"].map(|who| sent_to(&world, who));
        let anna = hears_between_restarts(&mut world, "anna", &order);
        for device in [anna, dora] {
            let expected = faced("Harbour", "anna", &["anna", "carl", "dora"]);
            assert_eq!(face(&world, device, &group), expected);
        }
        // Only Dora may have missed it, and is told once.
        let after = ["dora", "ben", "carl"].map(|who| sent_to(&world, who));
        assert_eq!(after, [before[0] + 1, before[1], before[2]]);
        for _ in 0..2 {
            world.sql(anna, "DELETE FROM handled", &[]);
            world.restart(anna);
            world.replay(0);
            world.settle();
        }
        assert_eq!(sent_to(&world, "dora"), after[0]);
        // And a later change is all that she gets for it.
        world.command(anna, rename(&group, "Pier"));
        world.settle();
        assert_eq!(sent_to(&world, "dora"), after[0] + 1);
        world.write(dora, &group, "Hello");
        world.settle();
        assert_eq!(sent_to(&world, "ben"), before[1]);
    }
}

/// Anna adds Dora and makes her admin, and Ben leaves before he has heard of her. He tells
/// Anna and Carl, and Dora is the one who would have to pass it on. It was seed 1243 of the
/// storm. All of them may be offline for a day after it.
#[test]
fn grp_046_050_the_new_admin_hears_who_left_without_knowing_them() {
    for offline in [0, 86_400_000] {
        let mut world = World::new();
        let [anna, ben, carl] = members(&mut world);
        let dora = world.device("dora");
        world.settle();
        let group = world.group(anna, "Harbour", &["ben", "carl"]);
        world.relays[0].announces_nothing = true;
        for (device, command) in [
            (anna, add(&group, &["dora"])),
            (anna, admin(&group, "dora")),
            (ben, leave(&group)),
        ] {
            world.command(device, command);
            world.settle();
            world.sleep(2_000);
        }
        world.sleep(offline);
        let before = ["dora", "carl"].map(|who| sent_to(&world, who));
        world.relays[0].announces_nothing = false;
        world.replay(0);
        world.wait(60_000);
        let expected = faced("Harbour", "dora", &["anna", "carl", "dora"]);
        for device in [anna, carl, dora] {
            assert_eq!(face(&world, device, &group), expected);
        }
        // Ben did not tell the admin. So whoever knows it does, once, and nobody else is told: Anna,
        // Carl, who has a copy of what he sends, and Ben, who hears of her only now.
        let after = ["dora", "carl"].map(|who| sent_to(&world, who));
        assert_eq!(after, [before[0] + 3, before[1] + 1]);
        let to_ben = sent_to(&world, "ben");
        world.write(dora, &group, "Hello");
        world.settle();
        assert_eq!(world.stored(carl, &group), ["Hello"]);
        assert_eq!(sent_to(&world, "ben"), to_ben);
    }
}

/// The same for Anna in every order, as on her other device. Ben may have told Dora
/// himself. What he wrote before he left stays.
#[test]
fn grp_046_who_handed_over_tells_it_in_every_order() {
    let group = own_id("anna");
    let now = World::new().now();
    let hands_over = || handed("anna", "dora", &group, now + 4_000);
    for told in [&["anna", "carl"][..], &["anna", "carl", "dora"]] {
        let to = |by: &str, who: &str, others: &[&str], content: Value, at: u64| {
            names(by, who, &group, content, others, now + at)
        };
        let leave = json!({"type": "group_leave"});
        let all = ["ben", "carl", "dora"];
        let start = create("Harbour", &["anna", "ben", "carl"]);
        let whole = create("Harbour", &["anna", "ben", "carl", "dora"]);
        let events = [
            to("anna", "anna", &all[..2], start, 0),
            to("anna", "anna", &all, added("dora"), 1_000),
            to("anna", "anna", &all, hands_over(), 4_000),
            to("ben", "anna", told, leave.clone(), 6_000),
        ];
        for order in orders(&events) {
            let mut world = World::new();
            let mut news = vec![
                to("anna", "dora", &[], whole.clone(), 1_000),
                to("anna", "dora", &all, hands_over(), 4_000),
            ];
            if told.contains(&"dora") {
                news.push(to("ben", "dora", told, leave.clone(), 6_000));
            }
            let dora = hears(&mut world, "dora", &news);
            let before = ["dora", "carl"].map(|who| sent_to(&world, who));
            let anna = hears_between_restarts(&mut world, "anna", &order);
            world.deliver(text("ben", "anna", &group, "Bye", now + 5_000));
            world.settle();
            for device in [anna, dora] {
                let expected = faced("Harbour", "dora", &["anna", "carl", "dora"]);
                assert_eq!(face(&world, device, &group), expected);
            }
            assert_eq!(world.stored(anna, &group), ["Bye"]);
            let after = ["dora", "carl"].map(|who| sent_to(&world, who));
            let times = after[0] - before[0];
            // In another order Anna first tells her as the admin, or the hand-over once more.
            assert!(times <= 3);
            if order == events {
                let missed = usize::from(!told.contains(&"dora"));
                assert_eq!((times, after[1]), (missed, before[1]));
            }
            for _ in 0..2 {
                for device in [anna, dora] {
                    world.sql(device, "DELETE FROM handled", &[]);
                    world.restart(device);
                }
                world.replay(0);
                world.settle();
            }
            assert_eq!(["dora", "carl"].map(|who| sent_to(&world, who)), after);
        }
    }
}

/// Anna hands over to Dora and Dora at once to Carl. Ben leaves and knows neither of them,
/// or only Carl. He may be added again after it, and then he stays.
#[test]
fn grp_045_046_two_hand_overs_and_who_left_knows_neither() {
    let group = own_id("anna");
    let now = World::new().now();
    for (knows_carl, again) in [(false, false), (true, false), (false, true), (true, true)] {
        let all = ["ben", "carl", "dora"];
        let to = |by: &str, who: &str, others: &[&str], content: Value, at: u64| {
            names(by, who, &group, content, others, now + at)
        };
        let first = handed("anna", "dora", &group, now + 4_000);
        let hands_over = |who: &str| {
            let news = [
                to("anna", who, &all, first.clone(), 4_000),
                to(
                    "dora",
                    who,
                    &all,
                    handed_on(&first, "dora", "carl", &group, now + 5_000),
                    5_000,
                ),
            ];
            news.to_vec()
        };
        let told: &[&str] = if knows_carl {
            &["anna", "carl"]
        } else {
            &["anna"]
        };
        let left = |who: &str| to("ben", who, told, json!({"type": "group_leave"}), 6_000);
        let back = |who: &str| to("carl", who, &all, added("ben"), 9_000);
        let whole = create("Harbour", &["anna", "ben", "carl", "dora"]);
        let mut late = hands_over("anna");
        late.push(left("anna"));
        if again {
            late.push(back("anna"));
        }
        for order in orders(&late) {
            let mut world = World::new();
            let start = |who: &str| to("anna", who, &all, whole.clone(), 0);
            let [dora, carl] = ["dora", "carl"].map(|who| {
                let mut news = vec![start(who)];
                news.extend(hands_over(who));
                if knows_carl && who == "carl" {
                    news.push(left(who));
                }
                if again {
                    news.push(back(who));
                }
                hears(&mut world, who, &news)
            });
            let mut news = vec![start("anna")];
            news.extend(order);
            let anna = hears_between_restarts(&mut world, "anna", &news);
            let members: &[&str] = match again {
                true => &["anna", "ben", "carl", "dora"],
                false => &["anna", "carl", "dora"],
            };
            for device in [anna, carl, dora] {
                let expected = faced("Harbour", "carl", members);
                assert_eq!(face(&world, device, &group), expected);
            }
        }
    }
}

/// Anna handed over to Carl. What Carl was told he passes on, and what he changed he tells
/// himself. So Anna says nothing.
#[test]
fn grp_046_only_the_last_admin_who_knows_it_tells_it() {
    let (group, now) = (own_id("anna"), World::new().now());
    let all = ["anna", "ben", "carl", "dora"];
    let from = |by: &str, content: Value, others: &[&str], at: u64| {
        names(by, "anna", &group, content, others, now + at)
    };
    let start = [
        from("anna", create("Harbour", &all), &all, 0),
        from(
            "anna",
            handed("anna", "carl", &group, now + 2_000),
            &all,
            2_000,
        ),
    ];
    let hands_on = handed_on(
        &handed("anna", "carl", &group, now + 2_000),
        "carl",
        "dora",
        &group,
        now + 4_000,
    );
    for news in [
        vec![
            from("carl", hands_on, &all, 4_000),
            from("ben", json!({"type": "group_leave"}), &all[..3], 6_000),
        ],
        vec![from("carl", named("Pier"), &all[..2], 4_000)],
    ] {
        let mut world = World::new();
        let anna = hears(&mut world, "anna", &start);
        let before = sent_to(&world, "dora");
        for event in news {
            world.deliver(event);
            world.settle();
        }
        let (name, _, members) = face(&world, anna, &group).unwrap();
        assert!(name == "Pier" || members.len() == 3);
        assert_eq!(sent_to(&world, "dora"), before);
    }
}

/// Dora invites Emil before she hears it, so his list has Ben as well.
#[test]
fn grp_046_who_the_new_admin_invited_hears_it_too() {
    let mut world = World::new();
    let [anna, dora, emil] = ["anna", "dora", "emil"].map(|who| world.device(who));
    world.settle();
    let group = world.group(anna, "Harbour", &["ben", "dora"]);
    world.command(anna, admin(&group, "dora"));
    world.settle();
    world.wait(5_000);
    let left = world.now();
    world.wait(5_000);
    world.command(dora, add(&group, &["emil"]));
    world.settle();
    let leave = json!({"type": "group_leave"});
    world.deliver(names("ben", "anna", &group, leave, &["anna"], left));
    world.settle();
    for device in [anna, dora, emil] {
        let expected = faced("Harbour", "dora", &["anna", "dora", "emil"]);
        assert_eq!(face(&world, device, &group), expected);
    }
}

/// Who was admin can say what was so in their time, and nothing about the time after it.
#[test]
fn grp_041_046_who_handed_over_undoes_nothing_that_came_after() {
    let (group, now) = (own_id("anna"), World::new().now());
    let to = |by: &str, content: Value, at: u64| control(by, "dora", &group, content, now + at);
    let whole = create("Harbour", &["anna", "ben", "carl", "dora"]);
    let mut false_date = removed("ben");
    false_date["asOf"] = (now + 9_000).into();
    let events = [
        to("anna", whole, 1_000),
        to("anna", handed("anna", "dora", &group, now + 4_000), 4_000),
        to("dora", removed("ben"), 5_000),
        to("dora", added("ben"), 7_000),
        to("anna", false_date, 3_999),
        to("anna", removed("carl"), 4_000),
    ];
    for order in orders(&events) {
        let mut world = World::new();
        let dora = hears(&mut world, "dora", &order);
        world.restart(dora);
        world.settle();
        let expected = faced("Harbour", "dora", &["anna", "ben", "carl", "dora"]);
        assert_eq!(face(&world, dora, &group), expected);
    }
}

/// Anna changes the group on her laptop, which has not heard yet that she added Dora on the
/// phone. Then she makes Dora admin on the phone, which has not heard of these changes.
#[test]
fn grp_046_048_the_new_admin_hears_what_was_changed_without_knowing_them() {
    for turned in 0..6 {
        let mut world = World::new();
        let [phone, laptop, ben] = ["anna", "anna", "ben"].map(|who| world.device(who));
        let others = ["carl", "dora", "emil"].map(|who| world.device(who));
        world.settle();
        let group = world.group(phone, "Harbour", &["ben", "carl"]);
        world.relays[0].announces_nothing = true;
        for (device, command) in [
            (phone, add(&group, &["dora"])),
            (laptop, rename(&group, "Pier")),
            (laptop, add(&group, &["emil"])),
            (laptop, remove(&group, "ben")),
            (phone, admin(&group, "dora")),
        ] {
            world.command(device, command);
            world.settle();
            world.sleep(2_000);
        }
        world.relays[0].announces_nothing = false;
        let count = world.relays[0].events.len();
        world.relays[0].events.rotate_left(count * turned / 6);
        world.replay(0);
        world.wait(60_000);
        for device in [phone, laptop].into_iter().chain(others) {
            let expected = faced("Pier", "dora", &["anna", "carl", "dora", "emil"]);
            assert_eq!(face(&world, device, &group), expected, "{turned}");
        }
        assert!(world.chat(ben, &group).is_none());
    }
}

/// Ben's laptop is behind: it knows neither Dora nor Emil, and leaves. His phone knows both
/// and has written to them, and to Gus whom Dora invited. That stays.
#[test]
fn del_065_grp_046_what_was_written_before_a_leaving_stays_for_who_is_told_later() {
    let mut world = World::new();
    let [anna, ben, carl] = members(&mut world);
    let [dora, emil, gus] = ["dora", "emil", "gus"].map(|who| world.device(who));
    world.settle();
    let group = world.group(anna, "Harbour", &["ben", "carl"]);
    for (device, command) in [
        (anna, add(&group, &["dora", "emil"])),
        (anna, admin(&group, "dora")),
        (dora, add(&group, &["gus"])),
    ] {
        world.command(device, command);
        world.wait(3_000);
    }
    world.write(ben, &group, "Before");
    world.wait(3_000);
    let left = world.now();
    world.wait(3_000);
    world.write(ben, &group, "After");
    world.settle();
    for who in ["anna", "carl"] {
        let leave = json!({"type": "group_leave"});
        world.deliver(names("ben", who, &group, leave, &["anna", "carl"], left));
    }
    world.wait(3_000);
    let to_ben = sent_to(&world, "ben");
    world.write(dora, &group, "Hello");
    world.settle();
    assert_eq!(sent_to(&world, "ben"), to_ben);
    for device in [anna, carl, dora, emil, gus] {
        world.restart(device);
        world.settle();
        let everyone = ["anna", "carl", "dora", "emil", "gus"];
        let expected = faced("Harbour", "dora", &everyone);
        assert_eq!(face(&world, device, &group), expected);
        assert_eq!(world.stored(device, &group), ["Before", "Hello"]);
    }
}

/// Anna was admin until the fourth second. She says then that Ben left at `left`.
fn left_later(group: &str, now: u64, left: u64) -> Event {
    let mut content = removed("ben");
    content["asOf"] = (now + left).into();
    control("anna", "dora", group, content, now + 3_999)
}

/// Gives Dora a group that Anna handed over to her, and these, in every order. Ben writes
/// at each of these times, and only what he wrote at the `counting` ones may be there.
fn dora_hears(news: &[(&str, Value, u64)], left: u64, writes: &[u64], counting: &[u64]) {
    let (group, now) = (own_id("anna"), World::new().now());
    let to = |by: &str, content: Value, at: u64| control(by, "dora", &group, content, now + at);
    let whole = create("Harbour", &["anna", "ben", "carl", "dora"]);
    let mut events = vec![
        to("anna", whole, 1_000),
        to("anna", handed("anna", "dora", &group, now + 4_000), 4_000),
        left_later(&group, now, left),
    ];
    events.extend(news.iter().map(|(by, what, at)| to(by, what.clone(), *at)));
    let say = |at: &u64| text("ben", "dora", &group, &at.to_string(), now + at);
    events.extend(writes.iter().map(say));
    let stays = news.iter().any(|(_, what, _)| *what == added("ben"));
    let members: &[&str] = match stays {
        true => &["anna", "ben", "carl", "dora"],
        false => &["anna", "carl", "dora"],
    };
    in_every_order("dora", &events, ("dora", members), counting, counting.len());
}

/// Gives these to a new device of `who`, in every order. Then the group has this admin and
/// these members, and of Ben's texts, each named by its time, only the `counting` ones are
/// there, so many of them unread.
fn in_every_order(
    who: &str,
    events: &[Event],
    (admin, members): (&str, &[&str]),
    counting: &[u64],
    unread: usize,
) {
    let group = own_id("anna");
    let counting: Vec<String> = counting.iter().map(u64::to_string).collect();
    let check = |(n, order): (usize, &Vec<Event>)| {
        let mut world = World::new();
        world.sleep(40_000);
        let device = match n % 2 {
            0 => hears(&mut world, who, order),
            _ => hears_between_restarts(&mut world, who, order),
        };
        for _ in 0..2 {
            let expected = faced("Harbour", admin, members);
            assert_eq!(face(&world, device, &group), expected);
            assert_eq!(world.stored(device, &group), counting);
            let row = world.chat(device, &group).unwrap();
            assert_eq!(row.unread, unread as i64);
            let last = row.last.as_ref().map(|last| last.text.clone());
            assert_eq!(last.as_ref(), counting.last());
            world.restart(device);
            world.settle();
        }
        let to_ben = sent_to(&world, "ben");
        world.write(device, &group, "Hello");
        world.settle();
        assert_eq!(sent_to(&world, "ben") > to_ben, members.contains(&"ben"));
    };
    let orders = orders(events);
    std::thread::scope(|scope| {
        for first in 0..4 {
            let some = orders.iter().enumerate().skip(first).step_by(4);
            scope.spawn(move || some.for_each(check));
        }
    });
}

/// What Gus hears of Anna's group: changes, each with who wrote it and when, and Ben's texts.
fn to_gus(news: &[(&str, Value, u64)], writes: &[u64]) -> Vec<Event> {
    let (group, now) = (own_id("anna"), World::new().now());
    let news = news.iter().map(|(by, what, at)| {
        let what = what.clone();
        control(by, "gus", &group, what, now + at)
    });
    let writes = writes
        .iter()
        .map(|at| text("ben", "gus", &group, &at.to_string(), now + at));
    news.chain(writes).collect()
}

/// A change that really was at `as_of`.
fn as_of(mut what: Value, as_of: u64) -> Value {
    what["asOf"] = (World::new().now() + as_of).into();
    what
}

const WITH_BEN: [&str; 4] = ["anna", "ben", "dora", "gus"];
const WITHOUT: [&str; 3] = ["anna", "dora", "gus"];

/// Gus hears only from Anna, or only from Dora whom Anna told, that Ben left. Ben himself may
/// tell him too.
#[test]
fn del_065_grp_045_what_was_written_after_a_leaving_goes_also_for_who_is_told_later() {
    let whole = ("anna", create("Harbour", &WITH_BEN), 1_000);
    let hands_over = handed("anna", "dora", &own_id("anna"), World::new().now() + 4_000);
    let hands_over = ("anna", hands_over, 4_000);
    let mut twice = as_of(removed("ben"), 6_000);
    twice["saidAt"] = (World::new().now() + 3_999).into();
    let writes = [3_000, 5_000, 7_000, 13_000];
    let told = ("anna", as_of(removed("ben"), 6_000), 12_000);
    let counting = [3_000, 5_000];
    let events = to_gus(&[whole.clone(), told.clone()], &writes);
    in_every_order("gus", &events, ("anna", &WITHOUT), &counting, 2);
    let leave = ("ben", json!({"type": "group_leave"}), 6_000);
    let events = to_gus(&[whole.clone(), told, leave], &writes);
    in_every_order("gus", &events, ("anna", &WITHOUT), &counting, 2);
    let events = to_gus(&[whole, hands_over, ("dora", twice, 12_000)], &writes);
    in_every_order("gus", &events, ("dora", &WITHOUT), &counting, 2);
}

/// Ben left, was added, and perhaps removed and added once more. Then older news comes, with
/// a later date.
#[test]
fn del_065_grp_045_older_news_changes_nothing_about_a_later_stay() {
    let whole = ("anna", create("Harbour", &WITH_BEN), 1_000);
    let leave = ("ben", json!({"type": "group_leave"}), 5_000);
    let adds = |at| ("anna", added("ben"), at);
    let removes = ("anna", removed("ben"), 20_000);
    let left = ("anna", as_of(removed("ben"), 5_000), 30_000);
    let writes = [3_000, 6_000, 12_000, 21_000];
    let counting = [3_000, 12_000];
    for news in [
        vec![
            whole.clone(),
            leave.clone(),
            adds(10_000),
            removes.clone(),
            left.clone(),
        ],
        vec![whole.clone(), adds(10_000), removes.clone(), left.clone()],
    ] {
        let events = to_gus(&news, &writes);
        in_every_order("gus", &events, ("anna", &WITHOUT), &counting, 2);
    }
    let events = to_gus(&[whole.clone(), adds(10_000), left], &writes[..3]);
    in_every_order("gus", &events, ("anna", &WITH_BEN), &counting, 2);
    // An addition counts from when it was, too.
    let late = ("anna", as_of(added("ben"), 10_000), 30_000);
    let events = to_gus(&[whole.clone(), leave.clone(), late.clone()], &writes[..3]);
    in_every_order("gus", &events, ("anna", &WITH_BEN), &counting, 2);
    let news = [whole, leave, removes, adds(25_000), late];
    let events = to_gus(&news, &[3_000, 12_000, 21_000, 26_000]);
    let counting = [3_000, 12_000, 26_000];
    in_every_order("gus", &events, ("anna", &WITH_BEN), &counting, 3);
}

/// An older addition comes late. It says that Ben was there from then, and takes back neither
/// a later addition nor a later removal.
#[test]
fn del_065_grp_045_an_older_addition_takes_back_nothing_later() {
    let whole = ("anna", create("Harbour", &WITH_BEN), 1_000);
    let adds = ("anna", added("ben"), 25_000);
    let older = ("anna", as_of(added("ben"), 10_000), 30_000);
    let writes = [12_000, 21_000, 26_000];
    let out = |at, date| ("anna", as_of(removed("ben"), at), date);
    let news = [
        whole.clone(),
        adds.clone(),
        older.clone(),
        out(20_000, 31_000),
    ];
    let events = to_gus(&news, &writes);
    in_every_order("gus", &events, ("anna", &WITH_BEN), &[12_000, 26_000], 2);
    // This one is later than the last addition.
    let news = [whole.clone(), adds, older.clone(), out(25_500, 31_000)];
    let events = to_gus(&news, &writes);
    in_every_order("gus", &events, ("anna", &WITHOUT), &writes[..2], 2);
    // He left, was added and removed. Gus hears of the addition last.
    let leave = ("ben", json!({"type": "group_leave"}), 5_000);
    let news = [whole, leave, ("anna", removed("ben"), 20_000), older];
    let events = to_gus(&news, &[6_000, 12_000, 21_000]);
    in_every_order("gus", &events, ("anna", &WITHOUT), &[12_000], 1);
}

/// Ben was removed and added again, and after that the removal was passed on once more. In
/// whatever order Anna's device hears it, it does not tell Ben that he is out.
#[test]
fn grp_045_046_who_is_a_member_after_all_does_not_hear_of_an_older_removal() {
    let (group, now) = (own_id("anna"), World::new().now());
    let whole = create("Harbour", &WITH_BEN);
    let own = [
        (whole.clone(), 0),
        (removed("ben"), 5_000),
        (added("ben"), 8_000),
        (as_of(removed("ben"), 5_000), 12_000),
    ];
    let own = own.map(|(what, at)| control("anna", "anna", &group, what, now + at));
    for order in orders(&own) {
        let mut world = World::new();
        world.sleep(40_000);
        let news = [
            (whole.clone(), 0),
            (removed("ben"), 5_000),
            (whole.clone(), 8_000),
        ];
        let news = news.map(|(what, at)| control("anna", "ben", &group, what, now + at));
        let ben = hears(&mut world, "ben", &news);
        let anna = hears_between_restarts(&mut world, "anna", &order);
        world.wait(5_000);
        for device in [anna, ben] {
            assert_eq!(
                face(&world, device, &group),
                faced("Harbour", "anna", &WITH_BEN)
            );
        }
    }
}

/// The chosen name is older than the automatic one, and comes late.
#[test]
fn grp_023_048_an_older_chosen_name_wins_from_an_automatic_one() {
    let mut task = create("New session", &WITH_BEN);
    task["groupKind"] = json!("session");
    let mut auto = named("First words");
    auto["auto"] = json!(true);
    let chosen = ("anna", as_of(named("Pier"), 3_000), 9_000);
    let events = to_gus(&[("anna", task, 1_000), ("anna", auto, 5_000), chosen], &[]);
    for order in orders(&events) {
        let mut world = World::new();
        world.sleep(40_000);
        let gus = hears_between_restarts(&mut world, "gus", &order);
        assert_eq!(face(&world, gus, &own_id("anna")).unwrap().0, "Pier");
    }
}

/// Anna was admin. Whatever date she gives, it does not count for later than she said it,
/// also when Dora passes it on. Nor does the date of a name in a list.
#[test]
fn grp_046_049_a_false_date_wins_nothing_when_it_is_passed_on() {
    let mut world = World::new();
    let [dora, gus] = ["dora", "gus"].map(|who| world.device(who));
    world.sleep(40_000);
    let (group, now) = (own_id("anna"), World::new().now());
    let mut whole = create("Harbour", &WITH_BEN);
    whole["groupNameAt"] = (now + 90_000_000).into();
    let hands_over = handed("anna", "dora", &group, now + 4_000);
    for who in ["dora", "gus"] {
        for (content, at) in [(&whole, 1_000), (&hands_over, 4_000)] {
            world.deliver(control("anna", who, &group, content.clone(), now + at));
        }
    }
    // Dora's other device gave it a name. Here she has not heard of that yet.
    let newer = |who| control("dora", who, &group, named("Newer"), now + 10_000);
    world.deliver(newer("gus"));
    let older = as_of(named("Older"), 80_000_000);
    world.deliver(names("anna", "dora", &group, older, &["dora"], now + 3_000));
    world.wait(5_000);
    assert_eq!(face(&world, dora, &group).unwrap().0, "Older");
    world.deliver(newer("dora"));
    world.wait(5_000);
    for device in [dora, gus] {
        assert_eq!(face(&world, device, &group).unwrap().0, "Newer");
    }
}

/// Anna invites Gus and does not know that Ben has left. He gets the earlier conversation.
#[test]
fn del_065_grp_043_who_is_invited_after_a_leaving_keeps_what_was_before_it() {
    let (group, now) = (own_id("anna"), World::new().now());
    let given: Vec<String> = [3_000, 6_000].map(|at| format!("{at:064x}")).to_vec();
    let items = [
        (&*given[0], "ben", now + 3_000, "3000"),
        (&*given[1], "ben", now + 6_000, "6000"),
    ];
    let gives = history("gus", &items);
    let gives = control("anna", "gus", &group, gives, now + 10_001);
    let whole = ("anna", create("Harbour", &WITH_BEN), 10_000);
    let left = ("anna", as_of(removed("ben"), 5_000), 12_000);
    let mut events = to_gus(&[whole.clone(), left.clone()], &[11_000]);
    events.push(gives.clone());
    in_every_order("gus", &events, ("anna", &WITHOUT), &[3_000], 0);
    // Ben is added once more.
    let back = ("anna", added("ben"), 14_000);
    let mut events = to_gus(&[whole, left, back], &[11_000, 15_000]);
    events.push(gives);
    in_every_order("gus", &events, ("anna", &WITH_BEN), &[3_000, 15_000], 1);
}

/// A date that cannot be one hides nothing that was there.
#[test]
fn del_065_grp_049_a_damaged_date_of_a_leaving_hides_nothing_older() {
    let whole = |at| ("anna", create("Harbour", &WITH_BEN), at);
    let writes = [3_000, 6_000, 13_000];
    let seconds = World::new().now() / 1000;
    for (damaged, is_out) in [
        (json!(0), true),
        (json!(seconds), true),
        (json!(-5), false),
        (json!("yesterday"), false),
    ] {
        let mut left = removed("ben");
        left["asOf"] = damaged;
        let events = to_gus(&[whole(1_000), ("anna", left, 12_000)], &writes);
        match is_out {
            true => in_every_order("gus", &events, ("anna", &WITHOUT), &writes[..2], 2),
            // It cannot be read at all, as any damaged change (GRP-003).
            false => in_every_order("gus", &events, ("anna", &WITH_BEN), &writes, 3),
        }
    }
    // Before the group was made, and before Ben was added to it.
    let now = World::new().now();
    let mut made = create("Harbour", &WITH_BEN);
    made["groupNameAt"] = (now + 2_000).into();
    let left = ("anna", as_of(removed("ben"), 1_000), 12_000);
    let events = to_gus(&[("anna", made, 2_000), left.clone()], &writes);
    in_every_order("gus", &events, ("anna", &WITHOUT), &writes[..2], 2);
    let made = ("anna", create("Harbour", &WITHOUT), 500);
    let events = to_gus(&[made, ("anna", added("ben"), 2_000), left], &writes);
    in_every_order("gus", &events, ("anna", &WITH_BEN), &writes, 3);
}

/// Carl was admin and added Ben. Anna was admin after him and says that Ben left before that.
#[test]
fn grp_041_045_a_later_admin_ends_no_later_stay() {
    let now = World::new().now();
    let all = ["anna", "ben", "carl", "dora", "gus"];
    let group = own_id("anna");
    let first = handed("anna", "carl", &group, now + 2_000);
    let news = [
        ("anna", create("Harbour", &all), 1_000),
        ("anna", first.clone(), 2_000),
        ("carl", added("ben"), 4_000),
        (
            "carl",
            handed_on(&first, "carl", "anna", &group, now + 5_000),
            5_000,
        ),
        ("anna", as_of(removed("ben"), 3_000), 6_000),
    ];
    let events = to_gus(&news, &[2_500, 3_500, 7_000]);
    in_every_order("gus", &events, ("anna", &all), &[2_500, 7_000], 2);
}

/// News about Gus himself takes the group from him as of its own date, as before.
#[test]
fn del_060_grp_045_the_own_group_goes_as_of_the_date_of_the_news() {
    let whole = |at| ("anna", create("Harbour", &WITH_BEN), at);
    let out = ("anna", as_of(removed("gus"), 5_000), 12_000);
    for order in orders(&to_gus(&[whole(1_000), whole(4_000), out.clone()], &[])) {
        let mut world = World::new();
        world.sleep(40_000);
        let gus = hears(&mut world, "gus", &order);
        assert!(world.chat(gus, &own_id("anna")).is_none());
        // Nothing of it stays. What waits is an envelope that cannot be read.
        assert!(world.tables_with(gus, "Harbour").is_empty());
    }
    let news = [whole(1_000), ("anna", added("gus"), 8_000), out];
    let mut world = World::new();
    world.sleep(40_000);
    let gus = hears(&mut world, "gus", &to_gus(&news, &[]));
    assert!(world.chat(gus, &own_id("anna")).is_some());
}

/// Anna removes Ben, and hears only then that he had left before. He did not tell Gus.
#[test]
fn del_065_grp_046_who_was_removed_after_they_had_left_was_out_from_then() {
    let mut world = World::new();
    let [anna, carl, gus] = ["anna", "carl", "gus"].map(|who| world.device(who));
    world.settle();
    let group = world.group(anna, "Harbour", &["ben", "carl", "gus"]);
    world.wait(3_000);
    let left = world.now();
    for who in ["anna", "carl", "gus"] {
        for (words, at) in [("Before", left - 1_000), ("After", left + 1_000)] {
            world.deliver(text("ben", who, &group, words, at));
        }
    }
    world.wait(5_000);
    world.command(anna, remove(&group, "ben"));
    world.wait(5_000);
    assert_eq!(world.stored(gus, &group), ["Before", "After"]);
    let before = ["gus", "carl"].map(|who| sent_to(&world, who));
    for who in ["anna", "carl"] {
        let leave = json!({"type": "group_leave"});
        world.deliver(names("ben", who, &group, leave, &["anna", "carl"], left));
    }
    world.wait(5_000);
    for _ in 0..2 {
        // The one that Carl got is from Ben.
        let after = ["gus", "carl"].map(|who| sent_to(&world, who));
        assert_eq!(after, [before[0] + 1, before[1] + 1]);
        for device in [anna, carl, gus] {
            assert_eq!(world.stored(device, &group), ["Before"]);
            world.sql(device, "DELETE FROM handled", &[]);
            world.restart(device);
        }
        world.replay(0);
        world.wait(5_000);
    }
}

/// What hangs on a message that goes, goes with it, and comes back with it once.
#[test]
fn del_065_what_hangs_on_a_message_from_after_a_leaving_goes_too() {
    for restarts in [false, true] {
        let mut world = World::new();
        world.sleep(40_000);
        let group = own_id("anna");
        let whole = ("anna", create("Harbour", &WITH_BEN), 1_000);
        let gus = hears(&mut world, "gus", &to_gus(&[whole], &[3_000, 12_000]));
        let after = world.sql(gus, "SELECT id FROM message WHERE text = '12000'", &[]);
        let after = after[0].text(0).unwrap().to_owned();
        let react = json!({"type": "group_reaction", "targetEventId": after, "emoji": "👍"});
        world.deliver(to_gus(&[("dora", react, 12_500)], &[]).remove(0));
        let answer = Command::Send {
            chat: group.clone(),
            text: "An answer".into(),
            reply_to: Some(after.clone()),
        };
        world.command(gus, answer);
        world.settle();
        world.command(
            gus,
            Command::MarkRead {
                chat: group.clone(),
            },
        );
        world.deliver(text(
            "ben",
            "gus",
            &group,
            "13000",
            World::new().now() + 13_000,
        ));
        world.settle();
        assert_eq!(world.chat(gus, &group).unwrap().unread, 1);
        world.changes(gus);
        let left = ("anna", as_of(removed("ben"), 5_000), 15_000);
        world.deliver(to_gus(&[left], &[]).remove(0));
        world.settle();
        let gone = |change: &Change| matches!(change, Change::Deleted { ids } if ids.len() == 2 && ids.contains(&after));
        assert!(world.changes(gus).iter().any(gone));
        let row = world.chat(gus, &group).unwrap();
        assert!(row.unread == 0 && row.last.as_ref().unwrap().text == "An answer");
        assert_eq!(find(&mut world, gus, words("12000")).0, 0);
        assert_eq!(find(&mut world, gus, words("3000")).0, 1);
        if restarts {
            world.restart(gus);
            world.settle();
        }
        // He had been added again before he wrote them.
        world.deliver(to_gus(&[("anna", added("ben"), 10_000)], &[]).remove(0));
        world.settle();
        for _ in 0..2 {
            let mut stored = world.stored(gus, &group);
            stored.sort();
            assert_eq!(stored, ["12000", "13000", "3000", "An answer"]);
            assert_eq!(world.chat(gus, &group).unwrap().unread, 1);
            let (count, found) = find(&mut world, gus, words("12000"));
            assert!(count == 1 && found[0].reactions.len() == 1);
            world.restart(gus);
            world.settle();
        }
    }
}

/// Gus is the admin and adds Emil, but no relay takes the earlier conversation. Then Anna,
/// who was admin, tells when Ben left.
#[test]
fn del_065_grp_043_what_waits_for_a_new_member_goes_out_as_it_counts_then() {
    let mut world = World::new();
    let emil = world.device("emil");
    world.knows(emil, "gus", None);
    world.sleep(40_000);
    let (group, now) = (own_id("anna"), World::new().now());
    let news = [
        ("anna", create("Harbour", &WITH_BEN), 1_000),
        ("anna", handed("anna", "gus", &group, now + 8_000), 8_000),
    ];
    let gus = hears(&mut world, "gus", &to_gus(&news, &[3_000, 6_000]));
    world.relays[0].refuses_for = Some("emil".into());
    world.command(gus, add(&group, &["emil"]));
    world.settle();
    let left = ("anna", as_of(removed("ben"), 5_000), 7_000);
    world.deliver(to_gus(&[left], &[]).remove(0));
    world.settle();
    world.relays[0].refuses_for = None;
    world.wait(600_000);
    assert_eq!(world.stored(gus, &group), ["3000"]);
    assert_eq!(world.stored(emil, &group), ["3000"]);
    let expected = faced("Harbour", "gus", &["anna", "dora", "emil", "gus"]);
    for device in [gus, emil] {
        assert_eq!(face(&world, device, &group), expected);
    }
}

#[test]
fn del_065_grp_046_a_leaving_that_is_passed_on_counts_from_when_it_was() {
    dora_hears(&[], 6_000, &[5_000, 7_000], &[5_000]);
    // Ben told it himself as well, and that is earlier.
    let leave = json!({"type": "group_leave"});
    dora_hears(&[("ben", leave, 6_000)], 7_000, &[5_000, 6_500], &[5_000]);
}

/// Dora added Ben again, before or after the time at which he is said to have left.
#[test]
fn grp_045_046_who_is_added_again_before_they_are_said_to_have_left_stays() {
    let writes = [5_000, 6_500, 9_000];
    dora_hears(&[("dora", added("ben"), 6_000)], 8_000, &writes, &writes);
    let back = [("dora", added("ben"), 10_000)];
    dora_hears(&back, 8_000, &[5_000, 9_000, 10_500], &[5_000, 10_500]);
}

/// Dora removed Ben herself, and perhaps added him again, before that time.
#[test]
fn grp_041_046_who_handed_over_keeps_nobody_for_longer_than_the_admin() {
    let goes = ("dora", removed("ben"), 5_500);
    dora_hears(
        std::slice::from_ref(&goes),
        8_000,
        &[5_000, 6_000, 9_000],
        &[5_000],
    );
    let back = ("dora", added("ben"), 7_000);
    let news = [goes.clone(), back];
    dora_hears(&news, 8_000, &[5_000, 6_000, 7_500], &[5_000, 7_500]);
    // An addition from before her removal, which she only passes on, does not count either.
    let mut older = added("ben");
    older["asOf"] = (World::new().now() + 5_000).into();
    let news = [goes, ("dora", older, 25_000)];
    dora_hears(&news, 8_000, &[5_000, 6_000], &[5_000]);
}

/// Ben himself hears that he is out, and that Dora invited him again before that time.
#[test]
fn grp_045_046_who_was_invited_again_before_that_time_comes_back() {
    let (group, now) = (own_id("anna"), World::new().now());
    let hands_over = handed("anna", "dora", &group, now + 4_000);
    let everyone = ["anna", "ben", "carl", "dora"];
    let mut invites = create("Harbour", &everyone);
    invites["adminProofs"] = json!([hands_over["proof"]]);
    let mut notice = removed("ben");
    notice["asOf"] = (now + 8_000).into();
    let to = |by: &str, content: Value, at: u64| control(by, "ben", &group, content, now + at);
    let start = [
        to("anna", create("Harbour", &everyone), 1_000),
        to("anna", hands_over, 4_000),
    ];
    let events = [
        to("anna", notice, 3_999),
        to("dora", added("ben"), 6_000),
        to("dora", invites, 6_000),
    ];
    for order in orders(&events) {
        let mut world = World::new();
        world.sleep(20_000);
        let ben = hears(&mut world, "ben", &[&start[..], &order].concat());
        world.restart(ben);
        world.settle();
        let expected = faced("Harbour", "dora", &everyone);
        assert_eq!(face(&world, ben, &group), expected);
    }
}

/// Nobody can tell that somebody leaves before they do. Then only the date of the news
/// counts, also if it gets here after that time.
#[test]
fn grp_049_a_leaving_that_is_told_before_it_does_not_count_for_later() {
    let (group, now) = (own_id("anna"), World::new().now());
    for left in [4_000 + 62_000, 365 * 24 * 3_600_000] {
        dora_hears(&[], left, &[3_000, 5_000, 9_000], &[3_000]);
        let mut world = World::new();
        world.sleep(3_600_000);
        let whole = create("Harbour", &["anna", "ben", "carl", "dora"]);
        let news = [
            control("anna", "dora", &group, whole, now + 1_000),
            left_later(&group, now, left),
            text("ben", "dora", &group, "late", now + 9_000),
        ];
        let dora = hears(&mut world, "dora", &news);
        assert!(world.stored(dora, &group).is_empty());
    }
}

/// Anna tells it as it happens, and Dora's clock is behind. By half a minute it makes no
/// difference. By more, the news waits as every change from the future does.
#[test]
fn grp_046_049_a_leaving_is_heard_with_a_clock_that_is_behind() {
    for behind in [30_000, 120_000] {
        let mut world = World::new();
        let (group, now) = (own_id("anna"), world.now());
        let whole = create("Harbour", &["anna", "ben", "carl", "dora"]);
        let news = [
            control("anna", "dora", &group, whole, now),
            control(
                "anna",
                "dora",
                &group,
                handed("anna", "dora", &group, now + 4_000),
                now + 4_000,
            ),
        ];
        let dora = hears(&mut world, "dora", &news);
        world.wait(600_000);
        world.clock_is_off(dora, -behind);
        world.deliver(text("ben", "dora", &group, "Before", world.now() - 1_000));
        let mut content = removed("ben");
        (content["asOf"], content["groupId"]) = (world.now().into(), (&*group).into());
        let tags = [["control", "true"], ["group", &group]];
        let tags = tags.map(|tag| tag.map(str::to_owned).to_vec()).to_vec();
        let by = keys("anna");
        let rumor = create_rumor(&by, content.to_string(), tags, now + 3_999).unwrap();
        let mut random = StdRng::seed_from_u64(1);
        let to = keys("dora").public_key();
        world.deliver(envelope(&mut random, &rumor, &by, &to, world.now()).unwrap());
        world.settle();
        let (_, _, members) = face(&world, dora, &group).unwrap();
        assert_eq!(members.len(), if behind < 60_000 { 3 } else { 4 });
        world.wait(200_000);
        world.restart(dora);
        world.settle();
        let expected = faced("Harbour", "dora", &["anna", "carl", "dora"]);
        assert_eq!(face(&world, dora, &group), expected);
        assert_eq!(world.stored(dora, &group), ["Before"]);
    }
}

/// Ben leaves and does not know Dora, but has been added again since: by Anna on another device, or by Carl
/// while he was still the admin.
#[test]
fn grp_045_046_who_was_added_again_since_stays() {
    let group = own_id("carl");
    let now = World::new().now();
    for (by, left, again) in [("anna", 8_000, 10_000), ("carl", 2_000, 4_000)] {
        let to =
            |who: &str, by: &str, content: Value, at| control(by, who, &group, content, now + at);
        let events = [
            to(
                "anna",
                "carl",
                create("Harbour", &["anna", "ben", "carl"]),
                0,
            ),
            to("anna", "carl", added("dora"), 1_000),
            to(
                "anna",
                "carl",
                handed("carl", "anna", &group, now + 6_000),
                6_000,
            ),
            to("anna", "ben", json!({"type": "group_leave"}), left),
            to("anna", by, added("ben"), again),
        ];
        for order in orders(&events) {
            let mut world = World::new();
            let dora = dora_is_invited(&mut world, &group, now);
            world.wait(20_000);
            world.deliver(to("dora", by, added("ben"), again));
            world.settle();
            let before = sent_to(&world, "dora");
            let anna = hears_between_restarts(&mut world, "anna", &order);
            for device in [anna, dora] {
                let expected = faced("Harbour", "anna", &["anna", "ben", "carl", "dora"]);
                assert_eq!(face(&world, device, &group), expected);
            }
            assert!(sent_to(&world, "dora") <= before + 3);
        }
    }
}

/// Anna changes the group before she hears that Carl had invited Dora, and may have handed
/// it over as well.
#[test]
fn grp_040_046_048_who_was_not_known_hears_all_that_was_changed() {
    for hands_over in [false, true] {
        let mut world = World::new();
        let (group, now) = (own_id("carl"), world.now());
        let to = |content: Value, at: u64| control("carl", "anna", &group, content, now + at);
        let dora = dora_is_invited(&mut world, &group, now);
        let whole = to(create("Harbour", &["anna", "ben", "carl"]), 0);
        let hands_over_to_anna = handed("carl", "anna", &group, now + 6_000);
        let others = ["anna", "ben", "dora"];
        let admin_now = names(
            "carl",
            "anna",
            &group,
            hands_over_to_anna,
            &others,
            now + 6_000,
        );
        let anna = hears(&mut world, "anna", &[whole, admin_now]);
        let emil = world.device("emil");
        world.wait(10_000);
        for command in [
            rename(&group, "Pier"),
            add(&group, &["emil"]),
            remove(&group, "ben"),
        ] {
            world.command(anna, command);
            world.settle();
        }
        if hands_over {
            world.command(anna, admin(&group, "emil"));
            world.settle();
        }
        let before = sent_to(&world, "dora");
        world.deliver(to(added("dora"), 1_000));
        world.settle();
        world.restart(anna);
        world.settle();
        let who = if hands_over { "emil" } else { "anna" };
        for device in [anna, dora, emil] {
            let expected = faced("Pier", who, &["anna", "carl", "dora", "emil"]);
            assert_eq!(face(&world, device, &group), expected);
        }
        let told = sent_to(&world, "dora") - before;
        // Emil tells her too that Anna handed over: he can, because that is signed.
        assert_eq!(told, 3 + 2 * usize::from(hands_over));
    }
}

/// Anna removes Ben on one device and adds Dora on the other, which do not know it of each
/// other yet.
#[test]
fn grp_040_two_devices_of_the_admin_leave_nobody_with_an_older_list() {
    for removes_here in [false, true] {
        let mut world = World::new();
        let [anna, dora] = ["anna", "dora"].map(|name| world.device(name));
        world.settle();
        let group = world.group(anna, "Harbour", &["ben", "carl"]);
        world.wait(5_000);
        let there = world.now();
        world.wait(5_000);
        let there = |to: &str, content: Value| control("anna", to, &group, content, there);
        if removes_here {
            let whole = create("Harbour", &["anna", "ben", "carl", "dora"]);
            world.deliver(there("dora", whole));
            world.command(anna, remove(&group, "ben"));
            world.settle();
            world.deliver(there("anna", added("dora")));
        } else {
            world.command(anna, add(&group, &["dora"]));
            world.settle();
            world.deliver(there("anna", removed("ben")));
        }
        world.settle();
        for device in [anna, dora] {
            let expected = faced("Harbour", "anna", &["anna", "carl", "dora"]);
            assert_eq!(face(&world, device, &group), expected);
        }
    }
}

#[test]
fn grp_047_this_app_does_not_let_the_admin_leave() {
    let mut world = World::new();
    let [anna, ben, _] = members(&mut world);
    world.settle();
    let group = world.group(anna, "Harbour", &["ben"]);
    world.command(anna, leave(&group));
    world.command(anna, remove(&group, "anna"));
    world.settle();
    assert_eq!(world.failures(anna).len(), 2);
    world.command(anna, admin(&group, "ben"));
    world.command(anna, leave(&group));
    world.settle();
    assert!(world.chat(anna, &group).is_none());
    assert_eq!(face(&world, ben, &group), faced("Harbour", "ben", &["ben"]));
}

#[test]
fn grp_048_the_last_name_wins_in_any_order() {
    let mut world = World::new();
    let all = members(&mut world);
    world.settle();
    let group = world.group(all[0], "Harbour", &["ben", "carl"]);
    world.relays[0].announces_nothing = true;
    for name in ["Pier", "Lighthouse"] {
        world.command(all[0], rename(&group, name));
        world.settle();
    }
    world.relays[0].events.reverse();
    world.relays[0].announces_nothing = false;
    world.replay(0);
    world.settle();
    for _ in 0..2 {
        for device in all {
            assert_eq!(face(&world, device, &group).unwrap().0, "Lighthouse");
            world.restart(device);
            world.settle();
        }
    }
}

#[test]
fn grp_049_a_wrong_date_cannot_freeze_a_group() {
    let mut world = World::new();
    let all = members(&mut world);
    world.settle();
    let group = world.group(all[0], "Harbour", &["ben", "carl"]);
    let (now, year) = (world.now(), 365 * 24 * 3_600_000);
    for ahead in [61_000, 24 * 3_600_000, year] {
        for (n, content) in [removed("carl"), added("dora"), named("Ahead")]
            .into_iter()
            .enumerate()
        {
            let at = now + ahead + n as u64;
            world.deliver(control("anna", "ben", &group, content, at));
        }
    }
    world.settle();
    let everyone = ["anna", "ben", "carl"];
    assert_eq!(
        face(&world, all[1], &group),
        faced("Harbour", "anna", &everyone)
    );
    world.command(all[0], rename(&group, "Pier"));
    world.command(all[0], remove(&group, "carl"));
    world.settle();
    let expected = faced("Pier", "anna", &["anna", "ben"]);
    for device in [all[0], all[1]] {
        assert_eq!(face(&world, device, &group), expected);
    }
}

/// Nor can a change of now that says it was made next year.
#[test]
fn grp_049_what_is_passed_on_cannot_freeze_a_group() {
    let mut world = World::new();
    let all = members(&mut world);
    world.settle();
    let group = world.group(all[0], "Harbour", &["ben", "carl"]);
    let year = world.now() + 365 * 24 * 3_600_000;
    for (n, mut content) in [named("Ahead"), removed("carl")].into_iter().enumerate() {
        content["asOf"] = year.into();
        let at = world.now() + n as u64;
        world.deliver(control("anna", "ben", &group, content, at));
    }
    world.wait(5_000);
    let expected = faced("Ahead", "anna", &["anna", "ben"]);
    assert_eq!(face(&world, all[1], &group), expected);
    let news = [named("Pier"), added("carl")];
    for (n, content) in news.into_iter().enumerate() {
        let at = world.now() + n as u64;
        world.deliver(control("anna", "ben", &group, content, at));
    }
    world.settle();
    let expected = faced("Pier", "anna", &["anna", "ben", "carl"]);
    assert_eq!(face(&world, all[1], &group), expected);
}

#[test]
fn del_060_a_group_that_was_deleted_left_or_lost_stays_gone() {
    for (who, command) in [(0, 0), (1, 1), (1, 2)] {
        let mut world = World::new();
        let all = members(&mut world);
        let laptop = world.device(["anna", "ben"][who]);
        world.settle();
        let group = world.group(all[0], "Harbour", &["ben", "carl"]);
        world.write(all[1], &group, "private");
        world.settle();
        let old = world.sql(all[who], "SELECT entry FROM group_chat", &[]);
        let old: Value = serde_json::from_str(old[0].text(0).unwrap()).unwrap();
        world.wait(2_000);
        match command {
            0 => world.command(all[0], delete(&group)),
            1 => world.command(all[1], leave(&group)),
            _ => world.command(all[0], remove(&group, "ben")),
        }
        world.settle();
        for round in 0..3 {
            for device in [all[who], laptop] {
                assert!(world.chat(device, &group).is_none(), "{command} {round}");
                for private in ["private", "Harbour"] {
                    assert!(
                        world.tables_with(device, private).is_empty(),
                        "{command} {round}"
                    );
                }
                let entry = world.sql(device, "SELECT entry FROM group_chat", &[]);
                let entry: Value = serde_json::from_str(entry[0].text(0).unwrap()).unwrap();
                let at = entry["updatedAt"].as_u64().unwrap();
                assert_eq!(
                    entry,
                    json!({"id": group, "updatedAt": at, "deleted": true})
                );
                world.restart(device);
                world.sql(device, "DELETE FROM handled", &[]);
                let groups = vec![serde_json::from_value(old.clone()).unwrap()];
                world.give(
                    device,
                    Input::Learned {
                        contacts: Vec::new(),
                        groups,
                    },
                );
            }
            world.replay(0);
            world.settle();
        }
        // The others go on, unless it was deleted for them.
        let left = world.chat(all[2], &group).is_some();
        assert_eq!(left, command != 0);
        if left {
            assert_eq!(world.stored(all[2], &group), ["private"]);
            let expected = faced("Harbour", "anna", &["anna", "carl"]);
            assert_eq!(face(&world, all[2], &group), expected);
        }
    }
}

/// A delete as it comes from another device of this account, with what hangs on it.
#[test]
fn del_060_a_group_deleted_on_another_device_goes_here_too() {
    let mut world = World::new();
    let [anna, ben, _] = members(&mut world);
    world.settle();
    let group = world.group(anna, "Harbour", &["ben", "carl"]);
    world.write(anna, &group, "private");
    world.settle();
    world.relay_goes_away(0);
    world.write(ben, &group, "private too");
    world.settle();
    let gone = json!({"id": group, "updatedAt": world.now() / 1000, "deleted": true});
    let groups = vec![serde_json::from_value(gone).unwrap()];
    world.give(
        ben,
        Input::Learned {
            contacts: Vec::new(),
            groups,
        },
    );
    world.settle();
    assert!(world.chat(ben, &group).is_none());
    for private in ["private", "Harbour"] {
        assert!(world.tables_with(ben, private).is_empty());
    }
    world.relay_comes_back(0);
    world.wait(600_000);
    assert_eq!(world.stored(anna, &group), ["private"]);
}

#[test]
fn del_063_a_delete_that_comes_before_its_group_waits() {
    let group = own_id("anna");
    for deletes in ["anna", "carl"] {
        let mut world = World::new();
        let ben = world.device("ben");
        world.settle();
        let now = world.now();
        let over = json!({"type": "group_delete"});
        world.deliver(control(deletes, "ben", &group, over, now + 2_000));
        world.settle();
        assert!(world.sql(ben, "SELECT 1 FROM deleted", &[]).is_empty());
        assert!(world.sql(ben, "SELECT 1 FROM group_chat", &[]).is_empty());
        world.wait(3_000);
        let whole = create("Harbour", &["anna", "ben", "carl"]);
        world.deliver(control("anna", "ben", &group, whole, now));
        world.settle();
        for _ in 0..2 {
            assert_eq!(world.chat(ben, &group).is_none(), deletes == "anna");
            world.restart(ben);
            world.settle();
        }
    }
}

#[test]
fn del_064_a_flood_of_false_deletes_does_not_push_out_a_real_one() {
    let mut world = World::new();
    let ben = world.device("ben");
    world.settle();
    let (group, now) = (own_id("anna"), world.now());
    let over = || json!({"type": "group_delete"});
    for n in 0..600 {
        if n == 300 {
            world.deliver(control("anna", "ben", &group, over(), now + 2_000));
        }
        // One who is a contact, and sixteen who are nobody.
        let who = if n % 2 == 0 {
            "carl".into()
        } else {
            format!("s{}", n % 16)
        };
        let other = format!("{}{n:032x}", id(&who));
        world.deliver(control(&who, "ben", &other, over(), now + n));
        world.settle();
    }
    let most = "SELECT max(n) FROM (SELECT count(*) AS n FROM unread GROUP BY control_by)";
    assert!(world.sql(ben, most, &[])[0].integer(0).unwrap() <= 100);
    world.wait(3_000);
    let whole = create("Harbour", &["anna", "ben"]);
    world.deliver(control("anna", "ben", &group, whole, now));
    world.settle();
    assert!(world.chat(ben, &group).is_none());
}

#[test]
fn del_082_own_messages_go_for_everyone_and_the_admin_deletes_any() {
    let mut world = World::new();
    let all = members(&mut world);
    world.settle();
    let group = world.group(all[0], "Harbour", &["ben", "carl"]);
    for (writer, text) in [
        (1, "private 1"),
        (1, "private 2"),
        (2, "private 3"),
        (2, "stays"),
    ] {
        world.write(all[writer], &group, text);
        world.settle();
    }
    let of = |world: &mut World, text: &str| {
        let row = world.sql(all[0], "SELECT id FROM message WHERE text = ?1", &[text]);
        row[0].text(0).unwrap().to_owned()
    };
    let [one, two, three, stays] =
        ["private 1", "private 2", "private 3", "stays"].map(|text| of(&mut world, text));
    world.store_is_stuck(all[2], true);
    let delete = |id: &str, for_everyone| Command::DeleteMessages {
        ids: vec![id.into()],
        for_everyone,
    };
    // Ben cannot delete what Carl wrote, in this app or any other.
    world.changes(all[1]);
    world.command(all[1], delete(&stays, true));
    world.settle();
    assert_eq!(world.failures(all[1]).len(), 1);
    let false_one = json!({"type": "group_delete_message", "eventIds": [stays]});
    for to in ["anna", "carl"] {
        for who in ["ben", "dora"] {
            world.deliver(control(who, to, &group, false_one.clone(), world.now()));
        }
    }
    world.command(all[1], delete(&one, true));
    world.command(all[1], delete(&two, false));
    world.command(all[0], delete(&three, true));
    world.settle();
    world.store_is_stuck(all[2], false);
    for _ in 0..2 {
        world.settle();
        assert_eq!(world.stored(all[0], &group), ["private 2", "stays"]);
        assert_eq!(world.stored(all[1], &group), ["stays"]);
        assert_eq!(world.stored(all[2], &group), ["private 2", "stays"]);
        for device in all {
            world.sql(device, "DELETE FROM handled", &[]);
            world.restart(device);
        }
        world.replay(0);
    }
    for gone in [&one, &three] {
        let left = world.tables_with(all[0], gone);
        assert_eq!(left, ["deleted"]);
    }
    // Someone who is not in it any more deletes nothing, also not their own.
    world.wait(2_000);
    world.command(all[0], remove(&group, "carl"));
    world.settle();
    world.wait(2_000);
    for to in ["anna", "ben"] {
        world.deliver(control("carl", to, &group, false_one.clone(), world.now()));
    }
    world.settle();
    assert_eq!(world.stored(all[1], &group), ["stays"]);
}

#[test]
fn grp_003_a_damaged_change_from_another_app_changes_nothing() {
    let mut world = World::new();
    let ben = world.device("ben");
    world.settle();
    let (group, now) = (own_id("anna"), world.now());
    // As long as a key, and no point of the curve.
    let no_key = "f".repeat(64);
    let mut damaged = create("Harbour", &["anna", "ben"]);
    let members = damaged["memberPubkeys"].as_array_mut().unwrap();
    members.push(no_key.clone().into());
    world.deliver(control("anna", "ben", &group, damaged, now));
    world.settle();
    assert!(world.chat(ben, &group).is_none());
    let whole = create("Harbour", &["anna", "ben"]);
    world.deliver(control("anna", "ben", &group, whole, now + 1));
    for (n, change) in [
        json!({"type": "group_add_member", "targetPubkey": no_key}),
        json!({"type": "group_add_member"}),
        named(" \n"),
        json!({"type": "group_info_update", "groupName": 5}),
        json!({"type": "group_admin_transfer", "adminPubkey": no_key}),
    ]
    .into_iter()
    .enumerate()
    {
        world.deliver(control("anna", "ben", &group, change, now + 2 + n as u64));
    }
    for _ in 0..2 {
        world.settle();
        assert_eq!(
            face(&world, ben, &group),
            faced("Harbour", "anna", &["anna", "ben"])
        );
        world.restart(ben);
    }
}

/// A group that Anna made, with Ben, Carl and Dora. Whoever is admin leaves without handing
/// over, in this app or in today's. Who is next has no hand-over, and invites somebody new and
/// somebody who was in it.
#[test]
fn grp_047_who_is_admin_without_a_hand_over_can_invite() {
    let everyone = ["anna", "ben", "carl", "dora"];
    for (is_signed, steps) in [(false, 1), (false, 2), (true, 1), (true, 2)] {
        let mut world = World::new();
        let devices = everyone.map(|who| world.device(who));
        let gus = world.device("gus");
        for device in devices {
            world.knows(device, "gus", None);
        }
        world.settle();
        let group = world.group(devices[0], "Harbour", &everyone[1..]);
        let mut all = everyone.to_vec();
        let device_of = |who: &str| devices[everyone.iter().position(|one| *one == who).unwrap()];
        let mut admin_now = "anna";
        for _ in 0..steps {
            world.wait(3_000);
            let leaver = if is_signed {
                // They are made admin and leave before they hear of it.
                let heir = *all.iter().rfind(|who| **who != admin_now).unwrap();
                world.store_is_stuck(device_of(heir), true);
                world.command(device_of(admin_now), admin(&group, heir));
                world.wait(100);
                world.command(device_of(heir), leave(&group));
                world.store_is_stuck(device_of(heir), false);
                heir
            } else {
                let now = world.now();
                for to in &all {
                    let what = json!({"type": "group_leave"});
                    world.deliver(control(admin_now, to, &group, what, now));
                }
                admin_now
            };
            world.wait(3_000);
            all.retain(|who| *who != leaver);
            admin_now = all.iter().copied().min_by_key(|who| id(who)).unwrap();
            for who in &all {
                let expected = faced("Harbour", admin_now, &all);
                assert_eq!(
                    face(&world, device_of(who), &group),
                    expected,
                    "{is_signed}"
                );
            }
        }
        let back = *everyone.iter().find(|who| !all.contains(who)).unwrap();
        world.command(device_of(admin_now), add(&group, &[back, "gus"]));
        world.wait(3_000);
        all.extend([back, "gus"]);
        // And after a hand-over the same.
        let last = *everyone
            .iter()
            .find(|who| !all.contains(who))
            .unwrap_or(&"emil");
        world.command(device_of(admin_now), admin(&group, back));
        world.wait(3_000);
        world.command(device_of(back), remove(&group, "gus"));
        world.command(device_of(back), add(&group, &[last]));
        world.wait(3_000);
        world.command(device_of(back), add(&group, &["gus"]));
        world.wait(3_000);
        all.push(last);
        let expected = faced("Harbour", back, &all);
        for who in all.iter().filter(|who| everyone.contains(who)) {
            assert_eq!(
                face(&world, device_of(who), &group),
                expected,
                "{who} {is_signed}"
            );
        }
        assert_eq!(face(&world, gus, &group), expected, "{is_signed} {steps}");
    }
}

/// Gus has the group by Ben's word, and a message goes: he or its writer deletes it, or Ben as
/// the admin, who was none. Then Anna's older invitation comes, and the same message again.
#[test]
fn del_080_grp_047_a_deleted_message_stays_gone_when_the_group_is_proven() {
    let (group, now) = (own_id("anna"), World::new().now());
    let all = ["anna", "ben", "carl", "gus"];
    let from = |by: &str, what: Value, at: u64| control(by, "gus", &group, what, now + at);
    let word = from("ben", create("Harbour", &all), 3_000);
    let proof = from("anna", create("Harbour", &all), 1_000);
    let hands_over = from("anna", handed("anna", "ben", &group, now + 2_000), 2_000);
    for deletes in ["gus", "gus for all", "carl", "ben", "ben and carl"] {
        for (ends, restarts) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut world = World::new();
            world.sleep(20_000);
            let gus = hears(&mut world, "gus", std::slice::from_ref(&word));
            let writer = if deletes == "gus for all" {
                "gus"
            } else {
                "carl"
            };
            let message = text(writer, "gus", &group, "secret", now + 5_000);
            let rumor = unwrap_nip17(&message, &keys("gus")).unwrap();
            let mut wrapped = (1..4).map(|seed| {
                let mut random = StdRng::seed_from_u64(seed);
                let (from, to) = (keys(writer), keys("gus").public_key());
                envelope(&mut random, &rumor, &from, &to, now + 5_000).unwrap()
            });
            world.deliver(message);
            world.settle();
            assert_eq!(world.stored(gus, &group), ["secret"]);
            if deletes.starts_with("gus") {
                let for_everyone = deletes != "gus";
                let ids = vec![rumor.id.clone()];
                world.command(gus, Command::DeleteMessages { ids, for_everyone });
                world.settle();
            }
            for who in deletes.split(" and ").filter(|who| !who.starts_with("gus")) {
                let what = json!({"type": "group_delete_message", "eventIds": [rumor.id]});
                world.deliver(from(who, what, 6_000));
                world.settle();
            }
            assert!(world.stored(gus, &group).is_empty());
            if ends {
                world.deliver(from("ben", json!({"type": "group_delete"}), 7_000));
                world.settle();
                assert!(world.chat(gus, &group).is_none());
            }
            for (n, event) in [&proof, &hands_over].into_iter().enumerate() {
                world.deliver(event.clone());
                world.settle();
                if restarts {
                    world.restart(gus);
                    world.settle();
                }
                world.deliver(wrapped.next().unwrap());
                world.settle();
                // Ben's delete counts for nothing until he is admin.
                let is_back = deletes == "ben" && n == 0;
                let stored = world.stored(gus, &group);
                assert_eq!(stored.len(), usize::from(is_back), "{deletes} {ends} {n}");
            }
        }
    }
}

/// Anna is admin, was not for a moment, and is again. Her device hears of that late, one step
/// at a time: so Dora, whom she added, seems to be out of the group in between.
#[test]
fn grp_043_046_who_was_out_for_a_moment_misses_nothing() {
    let all = [
        ("offline", false),
        ("offline", true),
        ("online", false),
        ("online", true),
    ];
    for (relay, restarts) in all {
        let context = format!("{relay} {restarts}");
        let (group, mut world) = (own_id("ben"), World::new());
        let now = world.now();
        world.sleep(40_000);
        let anna = world.device("anna");
        world.knows(anna, "dora", None);
        let to_ben = handed("ben", "anna", &group, now + 4_000);
        let back = handed_on(&to_ben, "anna", "ben", &group, now + 6_000);
        let again = handed_on(&back, "ben", "anna", &group, now + 8_000);
        let to =
            |by: &str, what: &Value, at: u64| control(by, "anna", &group, what.clone(), now + at);
        world.deliver(to("ben", &create("Harbour", &["anna", "ben", "carl"]), 0));
        world.deliver(text("carl", "anna", &group, "before", now + 1_000));
        world.deliver(to("ben", &to_ben, 4_000));
        world.settle();
        world.relays[0].refuses = true;
        world.command(anna, add(&group, &["dora"]));
        world.write(anna, &group, "for all of them");
        world.settle();
        let late = world.now() + 1_000;
        let step = |world: &mut World| {
            world.settle();
            if restarts {
                world.restart(anna);
                world.settle();
            }
        };
        step(&mut world);
        world.deliver(to("anna", &back, 6_000));
        step(&mut world);
        assert!(!face(&world, anna, &group).unwrap().2.contains(&id("dora")));
        // Carl knows her, and Ben does not.
        for (by, to, at) in [("carl", "anna ben dora", 1), ("ben", "anna carl", 2)] {
            let to: Vec<&str> = to.split(' ').collect();
            world.deliver(writes(by, "anna", &group, by, &to, late + at));
        }
        step(&mut world);
        let connects = |world: &mut World| {
            world.relay_goes_away(0);
            world.relays[0].refuses = false;
            world.relay_comes_back(0);
            world.wait(1_500_000);
        };
        if relay == "online" {
            connects(&mut world);
            for kind in ["text", "group_history_backfill"] {
                assert_eq!(controls_to(&world, "dora", kind), 0, "{context}");
            }
        }
        world.deliver(to("ben", &again, 8_000));
        step(&mut world);
        connects(&mut world);
        // What Carl wrote to her himself she would have anyway.
        let dora = world.device("dora");
        world.wait(20_000);
        let expected = ["before", "for all of them", "ben"];
        assert_eq!(world.stored(dora, &group), expected, "{context}");
        let sent = sent_to(&world, "dora");
        world.restart(anna);
        world.wait(1_500_000);
        assert_eq!(sent_to(&world, "dora"), sent, "{context}");
    }
}

/// The same, and the app starts again meanwhile. What waits for Dora stays for 30 days from the
/// first start at which she is out, however old it is, and each time anew.
#[test]
fn grp_043_046_del_065_what_waits_for_who_is_out_stays_for_30_days() {
    for (days_out, is_kept) in [
        (&[0][..], true),
        (&[20], true),
        (&[20, 20], true),
        (&[31], false),
        (&[20, 31], false),
    ] {
        let (group, mut world) = (own_id("ben"), World::new());
        let now = world.now();
        world.sleep(40_000);
        let anna = world.device("anna");
        world.knows(anna, "dora", None);
        let to =
            |by: &str, what: &Value, at: u64| control(by, "anna", &group, what.clone(), now + at);
        world.deliver(to("ben", &create("Harbour", &["anna", "ben", "carl"]), 0));
        world.deliver(text("carl", "anna", &group, "before", now + 1_000));
        let mut before = handed("ben", "anna", &group, now + 4_000);
        world.deliver(to("ben", &before, 4_000));
        world.settle();
        world.write(anna, &group, "mine");
        world.settle();
        world.relays[0].refuses_for = Some("dora".into());
        world.command(anna, add(&group, &["dora"]));
        world.write(anna, &group, "for all of them");
        let at = world.now();
        world.deliver(writes(
            "carl",
            "anna",
            &group,
            "to gus",
            &["anna", "gus"],
            at,
        ));
        world.wait(40 * 24 * 3_600_000);
        let find = "SELECT id FROM message WHERE text = 'mine'";
        let id_of = world.sql(anna, find, &[])[0].text(0).unwrap().to_owned();
        world.command(
            anna,
            Command::React {
                id: id_of,
                emoji: "❤".into(),
                on: true,
            },
        );
        world.settle();
        let mut hands_over = |world: &mut World, n: u64| {
            let (from, heir) = if n % 2 == 1 {
                ("anna", "ben")
            } else {
                ("ben", "anna")
            };
            let at = 4_000 + 1_000 * n;
            before = handed_on(&before, from, heir, &group, now + at);
            world.deliver(to(from, &before, at));
            world.settle();
        };
        let has_dora = |world: &World| face(world, anna, &group).unwrap().2.contains(&id("dora"));
        for (n, days) in days_out.iter().enumerate() {
            hands_over(&mut world, 2 * n as u64 + 1);
            assert!(!has_dora(&world));
            world.restart(anna);
            world.wait(days * 24 * 3_600_000);
            world.restart(anna);
            world.settle();
            let waits = "SELECT 1 FROM outgoing WHERE about != '' AND reader = ?1
                 UNION ALL SELECT 1 FROM older WHERE reader = ?1";
            let waits = world.sql(anna, waits, &[&id("dora")]).len();
            assert_eq!(waits == 0, n + 1 == days_out.len() && !is_kept);
            hands_over(&mut world, 2 * n as u64 + 2);
            assert!(has_dora(&world));
        }
        world.relay_goes_away(0);
        world.relays[0].refuses_for = None;
        world.relay_comes_back(0);
        world.wait(1_500_000);
        for kind in ["text", "group_reaction", "group_history_backfill"] {
            // Who becomes admin again gives the last part again.
            let wanted = usize::from(is_kept || kind == "group_history_backfill");
            assert_eq!(controls_to(&world, "dora", kind), wanted, "{kind}");
        }
        if days_out == [0] {
            // He was there all the time, and Carl knew it.
            world.deliver(to("ben", &added("gus"), 2_000));
            world.wait(1_500_000);
            let gus = world.sql(
                anna,
                "SELECT at FROM older WHERE reader = ?1",
                &[&id("gus")],
            );
            assert_eq!(gus.len(), 1);
            assert_eq!(gus[0].integer(0), Ok(0));
        }
    }
}

/// A text that says who gets it.
pub fn writes(by: &str, to: &str, group: &str, words: &str, others: &[&str], at: u64) -> Event {
    let content = json!({"type": "text", "content": words, "id": at.to_string()});
    let others = ids(others);
    let mut tags = vec![vec!["group", group]];
    tags.extend(others.iter().map(|who| vec!["p", &**who]));
    let tags: Vec<&[&str]> = tags.iter().map(|tag| &**tag).collect();
    naming_nobody(by, to, &content.to_string(), &tags, at)
}

/// How much of this kind this reader was sent.
pub fn controls_to(world: &World, reader: &str, kind: &str) -> usize {
    let all = all_controls_to(world, reader);
    all.iter().filter(|content| content["type"] == kind).count()
}

fn all_controls_to(world: &World, reader: &str) -> Vec<Value> {
    let events = world.relays.iter().flat_map(|relay| &relay.events);
    let opened = events.filter_map(|event| unwrap_nip17(event, &keys(reader)).ok());
    let content = opened.filter_map(|rumor| serde_json::from_str(&rumor.content).ok());
    content.collect()
}

/// Anna adds Carl and leaves. Ben leaves too, and hears only after that of Carl. So Carl is alone
/// there, and Ben tells him. If Ben left before Carl was added, it counts if Anna's list says that
/// she added Ben before that, and not if she added him again since or if her app does not say it, or
/// not any more in a later list. It is the same if Ben left with another device that has today's app
/// and signs nothing. He says it once, however often he hears of Carl.
#[test]
fn grp_046_who_left_tells_whom_they_did_not_know() {
    let all = [
        (2_000, None, false, true),
        (8_000, Some(0), false, true),
        (8_000, Some(7_000), false, false),
        (8_000, None, false, false),
        (8_000, Some(0), true, false),
    ];
    for (at, added_at, again, is_alone) in all {
        for (restarts, signs) in [false, true]
            .into_iter()
            .flat_map(|r| [(r, false), (r, true)])
        {
            let case = format!("{at} {added_at:?} {again} {restarts} {signs}");
            let (mut world, now) = (World::new(), World::new().now());
            let (ben, carl) = (world.device("ben"), world.device("carl"));
            world.settle();
            let group = own_id("anna");
            let say = |to: &str, what: Value, at: u64| control("anna", to, &group, what, now + at);
            world.deliver(say("ben", create("Harbour", &["anna", "ben"]), 0));
            let mut whole = create("Harbour", &["anna", "ben", "carl"]);
            if let Some(added_at) = added_at {
                whole["addedAt"] = json!({ id("ben"): now + added_at });
            }
            world.deliver(say("carl", whole, at));
            if again {
                let whole = create("Harbour", &["anna", "ben", "carl"]);
                world.deliver(say("carl", whole, 8_500));
            }
            world.wait(5_000);
            if signs {
                let group = group.clone();
                world.command(ben, Command::LeaveGroup { group });
            } else {
                let what = json!({"type": "group_leave"});
                world.deliver(control("ben", "ben", &group, what, world.now()));
            }
            world.wait(5_000);
            // What he wrote before he left stays.
            world.deliver(text("ben", "carl", &group, "Bye", now + 2_500));
            world.deliver(say(
                "carl",
                left("anna", "carl", &group, now + 9_000),
                9_000,
            ));
            if restarts {
                world.restart(ben);
                world.settle();
            }
            let told = |world: &World| {
                let all = all_controls_to(world, "carl").into_iter();
                let all =
                    all.filter(|all| all["type"] == "group_leave" || all["type"] == "group_signed");
                all.filter(|all| all["proof"]["pubkey"] != id("anna"))
                    .count()
            };
            assert_eq!(told(&world), 0, "{case}");
            for at in [at, at + 100, at + 1_000] {
                world.deliver(say("ben", added("carl"), at));
                world.wait(60_000);
                if restarts {
                    world.restart(ben);
                    world.settle();
                }
            }
            assert_eq!(told(&world), 1, "{case}");
            let (_, _, members) = face(&world, carl, &group).unwrap();
            assert_eq!(!members.contains(&id("ben")), is_alone, "{case}");
            assert!(!members.contains(&id("anna")), "{case}");
            assert_eq!(world.stored(carl, &group), ["Bye"], "{case}");
            assert_eq!(face(&world, ben, &group), None, "{case}");
        }
    }
}

/// Dora leaves. Carl has not heard it: he removes Anna, adds her again with Dora in the list, hands
/// over to her and leaves. So nobody else can tell Anna, whenever she hears it, and she tells Ben.
/// If the list says that Dora was added again since, or does not say when, she stays.
#[test]
fn grp_045_046_who_left_before_the_second_invitation_is_out() {
    let hears = |added_at: Option<u64>, how: &str, place: usize, restarts: bool| {
        let mut world = World::new();
        let (group, now) = (own_id("carl"), world.now());
        let anna = world.device("anna");
        world.settle();
        let say = |from: &str, what: Value, at| control(from, "anna", &group, what, now + at);
        let mut first = create("Harbour", &["anna", "ben", "carl", "dora"]);
        let mut again = first.clone();
        first["addedAt"] = json!({ id("dora"): now });
        if let Some(added_at) = added_at {
            again["addedAt"] = json!({ id("dora"): now + added_at });
        }
        let over = handed("carl", "anna", &group, now + 7_000);
        let gone = left_after(&over, "carl", "anna", &group, now + 8_000);
        let mut events = vec![
            say("carl", first, 0),
            say("carl", removed("anna"), 5_000),
            say("carl", again, 6_000),
            say("carl", over, 7_000),
            say("carl", gone, 8_000),
        ];
        let leaves = json!({"type": "group_leave"});
        let news = match how {
            "signed" => say("dora", left("dora", "carl", &group, now + 4_500), 4_500),
            "unsigned" => say("dora", leaves, 4_500),
            // By another device of the admin.
            "removed" => say("carl", removed("dora"), 4_500),
            _ => {
                let mut what = removed("dora");
                what["asOf"] = json!(now + 4_500);
                say("carl", what, 4_800)
            }
        };
        events.insert(place, news);
        events.insert(1, text("dora", "anna", &group, "Bye", now + 4_000));
        world.wait(10_000);
        for event in events {
            world.deliver(event);
            world.wait(1_000);
            if restarts {
                world.restart(anna);
                world.settle();
            }
        }
        world.wait(120_000);
        let (_, admin, members) = face(&world, anna, &group).unwrap();
        assert_eq!(admin, id("anna"));
        let all = all_controls_to(&world, "ben");
        let of = |one: &Value| *one == *id("dora");
        let removes = all.iter().filter(|what| of(&what["targetPubkey"])).count();
        let signed = all
            .iter()
            .filter(|what| of(&what["proof"]["pubkey"]) && what["type"] == "group_signed");
        let told = [removes, signed.count()];
        (!members.contains(&id("dora")), told)
    };
    for how in ["signed", "unsigned", "passed on", "removed"] {
        for place in 1..=5 {
            for restarts in [false, true] {
                let case = format!("{how} {place} {restarts}");
                // Who removes somebody tells everybody himself.
                let (is_out, told) = hears(Some(0), how, place, restarts);
                assert!(is_out, "{case}");
                let is_told = told != [0, 0];
                assert!(is_told || how == "removed" || how == "passed on", "{case}");
                for added_at in [Some(5_500), None] {
                    let (is_out, told) = hears(added_at, how, place, restarts);
                    // What she signed says when she left, and not that she is out now.
                    assert!(!is_out && told[0] == 0, "{case} {added_at:?}");
                }
            }
        }
    }
}

/// Carl removes Dora and Anna on a device that does not know that he hands over to Dora. Dora invites
/// Anna again, and that Carl handed over to her proves that she was in the group after all. It was
/// seed 1151 of the storm. The same for Ben, if Carl was not admin any more when he removed him.
#[test]
fn grp_046_who_became_admin_after_a_removal_is_not_out() {
    for (restarts, who, at) in [
        (false, "dora", 3_000),
        (true, "dora", 3_000),
        (false, "ben", 5_200),
        (true, "ben", 5_200),
    ] {
        let mut world = World::new();
        let (group, now) = (own_id("carl"), world.now());
        let anna = world.device("anna");
        world.settle();
        let say = |from: &str, what: Value, at| control(from, "anna", &group, what, now + at);
        let mut whole = create("Harbour", &["anna", "ben", "carl", "dora"]);
        whole["addedAt"] = json!({ id("ben"): now, id("carl"): now, id("dora"): now });
        let first = say("carl", whole.clone(), 0);
        let over = handed("carl", "dora", &group, now + 5_000);
        whole["adminProofs"] = json!([over["proof"]]);
        world.wait(10_000);
        for event in [
            first,
            say("carl", removed(who), at),
            say("carl", removed("anna"), at + 200),
            say("dora", whole, 6_000),
        ] {
            world.deliver(event);
            world.wait(1_000);
            if restarts {
                world.restart(anna);
                world.settle();
            }
        }
        let expected = faced("Harbour", "dora", &["anna", "ben", "carl", "dora"]);
        assert_eq!(face(&world, anna, &group), expected, "{who} {restarts}");
    }
}

/// Anna handed over, and another device of hers that does not know it ends the group or takes
/// out Ben. Who heard that first has lost it. So Gus invites them again, each time once.
#[test]
fn grp_046_who_lost_the_group_to_an_earlier_admin_is_invited_again() {
    let (group, now) = (own_id("anna"), World::new().now());
    let to = |what: Value, at: u64| control("anna", "gus", &group, what, now + at);
    let everyone = ["anna", "ben", "carl", "gus"];
    for (what, lost) in [
        (
            json!({"type": "group_delete"}),
            &["ben", "carl", "anna"][..],
        ),
        (removed("ben"), &["ben"]),
    ] {
        let hand_over = handed("anna", "gus", &group, now + 2_000);
        let start = [
            to(create("Harbour", &everyone), 0),
            names(
                "anna",
                "gus",
                &group,
                hand_over,
                &["ben", "carl"],
                now + 2_000,
            ),
        ];
        for restarts in [false, true] {
            let mut world = World::new();
            world.sleep(60_000);
            let gus = hears(&mut world, "gus", &start);
            let says = |world: &mut World, at: u64| {
                world.deliver(to(what.clone(), at));
                world.settle();
                if restarts {
                    world.restart(gus);
                }
                world.wait(2_000);
            };
            says(&mut world, 5_000);
            says(&mut world, 5_000);
            // She knows on one device that she handed over, and has lost it on this one.
            for who in ["ben", "carl", "anna"] {
                let invited = usize::from(lost.contains(&who));
                assert_eq!(controls_to(&world, who, "group_create"), invited, "{who}");
            }
            // It ends, however often she does it.
            for n in 1..15 {
                says(&mut world, 5_000 + n * 1_000);
            }
            assert_eq!(controls_to(&world, "ben", "group_create"), 10);
            // They had it all the time as everybody else sees it.
            assert_eq!(
                face(&world, gus, &group),
                faced("Harbour", "gus", &everyone)
            );
            assert_eq!(controls_to(&world, "ben", "group_add_member"), 0);
        }
        // Who heard the hand-over last has it back, with the name and the members.
        let mut world = World::new();
        world.sleep(60_000);
        let (gus, ben) = (hears(&mut world, "gus", &start), world.device("ben"));
        world.knows(ben, "gus", None);
        let to_ben = |what: &Value, at: u64| control("anna", "ben", &group, what.clone(), now + at);
        world.deliver(to_ben(&create("Harbour", &everyone), 0));
        world.deliver(to_ben(&what, 5_000));
        world.wait(2_000);
        assert!(face(&world, ben, &group).is_none());
        world.deliver(to(what.clone(), 5_000));
        world.wait(5_000);
        for device in [gus, ben] {
            let expected = faced("Harbour", "gus", &everyone);
            assert_eq!(face(&world, device, &group), expected);
        }
    }
}

/// The same if Gus was out himself for a while after the delete, also if he hears of it before he
/// knows that he is admin, or is back, and if he lost the group to it himself. Those were the seeds
/// 10237, 10536 and 15466 of the storm.
#[test]
fn grp_046_a_delete_from_before_our_second_invitation_is_answered_too() {
    for (restarts, known) in [false, true]
        .into_iter()
        .flat_map(|r| [1, 2, 3, 4].map(|n| (r, n)))
    {
        let (group, now) = (own_id("anna"), World::new().now());
        let to = |what: Value, at: u64| control("anna", "gus", &group, what, now + at);
        let everyone = ["anna", "ben", "gus"];
        let mut world = World::new();
        world.sleep(60_000);
        let events = [
            to(create("Harbour", &everyone), 0),
            to(removed("gus"), 3_000),
            to(create("Harbour", &everyone), 4_000),
            to(handed("anna", "gus", &group, now + 6_000), 6_000),
        ];
        let gus = hears(&mut world, "gus", &events[..known]);
        let end = to(json!({"type": "group_delete"}), 2_000);
        for event in [&end].into_iter().chain(&events[known..]).chain([&end]) {
            world.deliver(event.clone());
            world.wait(2_000);
            if restarts {
                world.restart(gus);
                world.settle();
            }
        }
        for who in ["anna", "ben"] {
            assert_eq!(
                controls_to(&world, who, "group_create"),
                1,
                "{who} {restarts} {known}"
            );
        }
        let expected = faced("Harbour", "gus", &everyone);
        assert_eq!(face(&world, gus, &group), expected);
    }
}

/// The two cases next to it. Gus lost the group to the delete, and gives it a new name at any moment
/// while the hand-over comes in: everybody is invited once. And if Gus had left by himself, nobody is.
#[test]
fn grp_046_who_lost_the_group_invites_once_and_who_left_nobody() {
    let mut names = BTreeSet::new();
    for (was_deleted, steps) in [true, false]
        .into_iter()
        .flat_map(|was| (0..16).map(move |n| (was, n)))
    {
        let (group, now) = (own_id("anna"), World::new().now());
        let to = |what: Value, at: u64| control("anna", "gus", &group, what, now + at);
        let everyone = ["anna", "ben", "gus"];
        let mut world = World::new();
        world.sleep(60_000);
        let gus = hears(&mut world, "gus", &[to(create("Harbour", &everyone), 0)]);
        if was_deleted {
            world.deliver(to(json!({"type": "group_delete"}), 2_000));
        } else {
            world.command(gus, leave(&group));
        }
        world.wait(2_000);
        assert!(world.chat(gus, &group).is_none());
        let back = world.now() - now + 1_000;
        world.deliver(to(create("Harbour", &everyone), back));
        world.wait(2_000);
        let over = handed("anna", "gus", &group, now + back + 1_000);
        world.deliver(to(over, back + 1_000));
        for _ in 0..steps {
            world.step();
        }
        world.store_is_stuck(gus, true);
        world.settle();
        world.command(gus, rename(&group, "Quay"));
        world.settle();
        world.store_is_stuck(gus, false);
        world.wait(60_000);
        names.insert(face(&world, gus, &group).unwrap().0);
        for who in ["anna", "ben"] {
            let invited = controls_to(&world, who, "group_create");
            assert_eq!(
                invited,
                usize::from(was_deleted),
                "{who} {was_deleted} {steps}"
            );
        }
    }
    // Too early it is refused, and after that it counts.
    assert_eq!(names.len(), 2);
}

/// Gus is the admin now, and an old delete of Anna comes in. He invites everybody again, and also
/// another device of his: if it heard that before the hand-over, it has thrown the group away. So
/// what comes in later from before that is for that device too, once. It was seed 1151 of the storm.
#[test]
fn grp_043_046_what_comes_late_reaches_our_own_device_that_lost_the_group() {
    for restarts in [false, true] {
        let (group, now) = (own_id("anna"), World::new().now());
        let to = |what: Value, at: u64| control("anna", "gus", &group, what, now + at);
        let everyone = ["anna", "ben", "gus"];
        let mut world = World::new();
        world.sleep(60_000);
        let events = [
            to(create("Harbour", &everyone), 0),
            to(handed("anna", "gus", &group, now + 6_000), 6_000),
            to(json!({"type": "group_delete"}), 4_000),
        ];
        let gus = hears(&mut world, "gus", &events);
        world.wait(5_000);
        let others = ["anna", "gus"];
        let after = world.now();
        let older = history("gus", &[(&"7".repeat(64), "ben", now + 2_000, "sent on")]);
        for event in [
            writes("ben", "gus", &group, "late", &others, now + 1_000),
            to(older, 3_000),
            writes("ben", "gus", &group, "new", &others, after),
        ] {
            world.deliver(event);
            world.wait(5_000);
            if restarts {
                world.restart(gus);
            }
        }
        world.wait(60_000);
        let all = all_controls_to(&world, "gus");
        let has = |text: &str| {
            all.iter()
                .filter(|all| all.to_string().contains(text))
                .count()
        };
        // Each came in once. Two of them are sent on.
        let found = [has("late"), has("sent on"), has("new")];
        assert_eq!(found, [2, 2, 1], "{restarts}");
    }
}

/// The same when a second old delete comes in while that is on its way. What Gus sends to his other
/// device comes back to this one, and he does not send it again and again.
#[test]
fn grp_043_046_what_we_send_to_our_own_device_ends() {
    for wait in [0, 500, 1_500, 4_000] {
        let (group, now) = (own_id("anna"), World::new().now());
        let to = |what: Value, at: u64| control("anna", "gus", &group, what, now + at);
        let end = |at: u64| to(json!({"type": "group_delete"}), at);
        let everyone = ["anna", "ben", "gus"];
        let mut world = World::new();
        world.sleep(60_000);
        let events = [
            to(create("Harbour", &everyone), 0),
            to(handed("anna", "gus", &group, now + 6_000), 6_000),
            end(4_000),
        ];
        hears(&mut world, "gus", &events);
        world.wait(5_000);
        world.relays[0].slow_yes_ms = 3_000;
        // His other device has sent it on already.
        let late = history("gus", &[(&"7".repeat(64), "ben", now + 1_000, "late")]);
        world.deliver(control("gus", "gus", &group, late, now + 7_000));
        world.wait(wait);
        world.deliver(end(5_000));
        world.wait(120_000);
        let all = all_controls_to(&world, "gus");
        let all = all.iter().filter(|all| all.to_string().contains("late"));
        // It came in once, and goes once for each time that the group was lost.
        assert!((2..=4).contains(&all.count()), "{wait}");
    }
}

/// Ben had the group from Anna and gave it to Carl. She removes Ben with a date from before that,
/// which counts for nothing. An invitation that Ben made while he was admin comes back from a relay,
/// and it changes nothing either. It was seed 10353 of the storm.
#[test]
fn grp_046_an_own_invitation_that_comes_back_puts_nobody_out() {
    let (group, now) = (own_id("anna"), World::new().now());
    let to = |by: &str, what: Value, at: u64| control(by, "ben", &group, what, now + at);
    let first = handed("anna", "ben", &group, now + 5_000);
    let next = handed_on(&first, "ben", "carl", &group, now + 7_000);
    let mut whole = create("Harbour", &["anna", "ben", "carl"]);
    whole["adminProofs"] = json!([first["proof"]]);
    whole["addedAt"] = json!({ id("anna"): now, id("ben"): now, id("carl"): now });
    let events = [
        to("anna", first, 5_000),
        to("anna", removed("ben"), 2_000),
        to("ben", whole, 5_000),
        to("ben", next, 7_000),
    ];
    for order in orders(&events) {
        let mut world = World::new();
        world.sleep(60_000);
        let start = to("anna", create("Harbour", &["anna", "ben", "carl"]), 0);
        // From another device of his.
        let text = text("ben", "ben", &group, "Hello", now + 3_000);
        let ben = hears(&mut world, "ben", &[start, text]);
        // If he hears of the removal first, he is out until somebody invites him.
        if order[0] == events[1] {
            continue;
        }
        for event in order {
            world.deliver(event);
            world.settle();
        }
        let expected = faced("Harbour", "carl", &["anna", "ben", "carl"]);
        assert_eq!(face(&world, ben, &group), expected);
        assert_eq!(world.stored(ben, &group), ["Hello"]);
    }
}

/// Carl was taken out, once or twice, and then Ben. Later both are back. What Carl wrote while he was
/// in the group is there when the admin sends it on: who was taken out was in it before, and how he
/// went the first time says nothing any more. It was seed 11172 of the storm. If only Ben is back, he
/// gets nothing from Carl (GRP-043), as in the seeds 10526 and 10533.
#[test]
fn grp_045_046_who_was_taken_out_was_in_the_group_before() {
    for (twice, is_back) in [(false, true), (true, true), (false, false)] {
        let (group, now) = (own_id("anna"), World::new().now());
        let to = |what: Value, at: u64| control("anna", "ben", &group, what, now + at);
        let mut world = World::new();
        world.sleep(60_000);
        let mut events = vec![to(create("Harbour", &["anna", "ben", "carl"]), 0)];
        if twice {
            events.extend([to(removed("carl"), 2_000), to(added("carl"), 3_000)]);
        }
        let back = ("7".repeat(64), now + 4_000);
        events.extend([
            to(removed("carl"), 5_000),
            to(removed("ben"), 6_000),
            to(create("Harbour", &["anna", "ben"]), 7_000),
        ]);
        events.extend(is_back.then(|| to(added("carl"), 8_000)));
        events.extend([to(
            history("ben", &[(&back.0, "carl", back.1, "Back")]),
            9_000,
        )]);
        let ben = hears(&mut world, "ben", &events);
        let (texts, count) = if is_back {
            (&["Back"][..], 3)
        } else {
            (&[][..], 2)
        };
        assert_eq!(world.stored(ben, &group), texts, "{twice}");
        let expected = faced("Harbour", "anna", &["anna", "ben", "carl"][..count]);
        assert_eq!(face(&world, ben, &group), expected, "{twice}");
    }
}

/// Anna added Ben again and made him admin. Another device of hers gave the group a name before that,
/// and this one hears of it last. Ben was out then, so it is for her to tell him, also if he has sent
/// her a list of all members since. It was seed 10740 of the storm.
#[test]
fn grp_046_who_invited_somebody_tells_them_an_older_name() {
    for has_list in [false, true] {
        let (group, now) = (own_id("anna"), World::new().now());
        let to = |by: &str, what: Value, at: u64| control(by, "anna", &group, what, now + at);
        let everyone = ["anna", "ben", "carl"];
        let mut world = World::new();
        world.sleep(60_000);
        let hand_over = handed("anna", "ben", &group, now + 6_000);
        let mut list = create("Harbour", &everyone);
        list["groupNameAt"] = now.into();
        list["adminProofs"] = json!([hand_over["proof"]]);
        list["addedAt"] = json!({ id("anna"): now, id("ben"): now + 4_000, id("carl"): now });
        let mut events = vec![
            to("anna", create("Harbour", &everyone), 0),
            to("anna", removed("ben"), 2_000),
            to("anna", added("ben"), 4_000),
            to("anna", hand_over, 6_000),
        ];
        events.extend(has_list.then(|| to("ben", list, 6_000)));
        let name = json!({"type": "group_info_update", "groupName": "Late"});
        events.push(names("anna", "anna", &group, name, &everyone, now + 3_000));
        let anna = hears(&mut world, "anna", &events);
        world.wait(5_000);
        assert_eq!(face(&world, anna, &group), faced("Late", "ben", &everyone));
        let told = |who: &str| controls_to(&world, who, "group_info_update");
        assert_eq!([told("ben"), told("carl")], [1, 0], "{has_list}");
    }
}

/// Dora takes out Carl, as another device of hers still does after it. She adds Ben again, and that
/// list has Carl with the date of his first time. Then she makes Carl admin: so he was there. It was
/// seed 975 of the storm.
#[test]
fn grp_046_a_list_does_not_hide_that_somebody_was_made_admin() {
    let (group, now) = (own_id("anna"), World::new().now());
    let to = |what: Value, at: u64| control("anna", "ben", &group, what, now + at);
    let everyone = ["anna", "ben", "carl"];
    let mut again = create("Harbour", &everyone);
    again["groupNameAt"] = now.into();
    again["addedAt"] = json!({ id("anna"): now, id("ben"): now + 4_000, id("carl"): now });
    let events = [
        to(removed("carl"), 2_000),
        to(again, 4_000),
        to(handed("anna", "carl", &group, now + 6_000), 6_000),
    ];
    for order in orders(&events) {
        let mut world = World::new();
        world.sleep(60_000);
        let start = [
            to(create("Harbour", &everyone), 0),
            to(removed("ben"), 3_000),
        ];
        let ben = hears(&mut world, "ben", &[&start[..], &order].concat());
        let expected = faced("Harbour", "carl", &everyone);
        assert_eq!(face(&world, ben, &group), expected);
    }
}

/// Carl gave the group a name while he was admin, and Ben hears of it last: Anna, who invited him
/// after that, did not know it. It counts if the list has an older name and shows that Carl was the
/// admin then. It was seed 1145 of the storm.
#[test]
fn grp_046_a_name_from_before_our_invitation_counts_if_it_is_newer() {
    for (at, named_at, by, counts) in [
        (2_000, 0, "carl", true),
        (2_000, 3_000, "carl", false),
        (5_000, 0, "carl", false),
        (2_000, 0, "anna", false),
        (5_000, 0, "anna", true),
    ] {
        for is_out in [false, true] {
            let (group, now) = (own_id("carl"), World::new().now());
            let to = |by: &str, what: Value, at: u64| control(by, "ben", &group, what, now + at);
            let everyone = ["anna", "ben", "carl"];
            let mut whole = create("Harbour", &everyone);
            whole["groupNameAt"] = (now + named_at).into();
            whole["adminProofs"] = json!([handed("carl", "anna", &group, now + 4_000)["proof"]]);
            let invited = to("anna", whole, 7_000);
            let late = to(by, named("Late"), at);
            let mut events = vec![invited, late];
            if is_out {
                // He was in it before, and hears that while he is out.
                events.reverse();
                let first = to("carl", create("Harbour", &everyone), 0);
                events.splice(0..0, [first, to("anna", removed("ben"), 6_000)]);
                events.insert(
                    1,
                    to("carl", handed("carl", "anna", &group, now + 4_000), 4_000),
                );
            }
            let mut world = World::new();
            world.sleep(60_000);
            let ben = hears(&mut world, "ben", &events);
            let name = if counts { "Late" } else { "Harbour" };
            let case = format!("{at} {named_at} {by} {is_out}");
            assert_eq!(
                face(&world, ben, &group),
                faced(name, "anna", &everyone),
                "{case}"
            );
        }
    }
}

/// Anna sent on a text, handed over to Carl, and he took Ben out and added him again. Ben hears of
/// that last, after Carl has given him the text once more. So it is from after that, and stays. Its
/// words are still those from Anna: nobody says that it was edited. It was seed 1045 of the storm.
#[test]
fn grp_043_044_what_the_next_admin_gives_again_outlasts_an_older_removal() {
    let (group, now) = (own_id("anna"), World::new().now());
    let to = |by: &str, what: Value, at: u64| control(by, "ben", &group, what, now + at);
    let everyone = ["anna", "ben", "carl"];
    let gives = |words: &str| history("ben", &[(&"7".repeat(64), "carl", now + 1_000, words)]);
    let over = handed("anna", "carl", &group, now + 3_000);
    let mut again = create("Harbour", &everyone);
    again["adminProofs"] = json!([over["proof"]]);
    let last = [
        to("carl", removed("ben"), 5_000),
        to("carl", again, 7_000),
        to("carl", gives("Changed"), 8_000),
    ];
    for order in orders(&last) {
        let mut world = World::new();
        world.sleep(60_000);
        let start = [
            to("anna", create("Harbour", &everyone), 0),
            to("anna", gives("Hello"), 2_000),
            to("anna", over.clone(), 3_000),
        ];
        let ben = hears(&mut world, "ben", &[&start[..], &order].concat());
        // If the removal comes first, he is out and has nothing to compare it with.
        let has_lost = order[0] == last[0];
        let expected = if has_lost { "Changed" } else { "Hello" };
        assert_eq!(world.stored(ben, &group), [expected]);
    }
}

/// The same for a text that is out of sight at that moment, because Ben thinks that Carl was out when
/// he wrote it: from Carl himself, or sent on. It was seed 11620 of the storm.
#[test]
fn grp_043_044_what_is_given_again_out_of_sight_outlasts_an_older_removal() {
    let (group, now) = (own_id("anna"), World::new().now());
    let to = |what: Value, at: u64| control("anna", "ben", &group, what, now + at);
    let everyone = ["anna", "ben", "carl"];
    let own = text("carl", "ben", &group, "Hello", now + 3_500);
    let number = unwrap_nip17(&own, &keys("ben")).unwrap().id;
    let gives = |words: &str, edited: bool| {
        let mut all = history("ben", &[(&number, "carl", now + 3_500, words)]);
        if edited {
            let words = json!({"type": "text", "content": words, "timestamp": now + 3_500,
                "editedAt": now + 3_800});
            all["historyItems"][0]["payload"] = words.to_string().into();
        }
        all
    };
    let mut again = create("Harbour", &everyone);
    again["addedAt"] = json!({ id("anna"): now, id("ben"): now + 7_000, id("carl"): now + 3_000 });
    for (first, edited) in [
        (own, false),
        (to(gives("Hello", false), 4_000), false),
        (to(gives("Hello", false), 4_000), true),
    ] {
        let words = if edited { "Changed" } else { "Hello" };
        let last = [
            to(added("carl"), 3_000),
            to(removed("ben"), 5_000),
            to(again.clone(), 7_000),
            to(gives(words, edited), 8_000),
        ];
        let place = |order: &[Event], n: usize| order.iter().position(|one| *one == last[n]);
        for order in orders(&last) {
            // He hears that Carl was back before he goes out himself.
            if place(&order, 0) > place(&order, 1) {
                continue;
            }
            let mut world = World::new();
            world.sleep(60_000);
            let start = [
                to(create("Harbour", &everyone), 0),
                to(removed("carl"), 1_000),
                first.clone(),
            ];
            let ben = hears(&mut world, "ben", &[&start[..], &order].concat());
            assert_eq!(world.stored(ben, &group), [words]);
        }
    }
}

/// Carl writes, changes and deletes something before he hears that Dora is there. The admin
/// sends all of it on to her, and nothing that she has already.
#[test]
fn grp_043_del_082_what_somebody_does_who_does_not_know_a_new_member_reaches_them() {
    for restarts in [false, true] {
        for late in some_orders(&["added", "wrote", "changed", "deleted"]) {
            let mut world = World::new();
            let (anna, dora) = (world.device("anna"), world.device("dora"));
            world.settle();
            let group = world.group(anna, "Harbour", &["ben", "carl"]);
            world.wait(5_000);
            world.sleep(60_000);
            let at = world.now() - 30_000;
            let carls =
                |words: &str, at: u64| writes("carl", "anna", &group, words, &["anna", "ben"], at);
            let event = carls("first", at);
            let gone = carls("gone", at + 1_000);
            let id_of = |event| unwrap_nip17(event, &keys("anna")).unwrap().id;
            let to_both =
                |what: Value, n: u64| names("carl", "anna", &group, what, &["ben"], at + n);
            let edit = json!({"type": "group_edit_message", "targetEventId": id_of(&event),
                "newText": "second"});
            let edit = to_both(edit, 2_000);
            let delete = json!({"type": "group_delete_message", "eventIds": [id_of(&gone)]});
            let delete = to_both(delete, 3_000);
            for step in late {
                match step {
                    "added" => world.command(anna, add(&group, &["dora"])),
                    "wrote" => {
                        world.deliver(event.clone());
                        world.deliver(gone.clone());
                    }
                    "changed" => world.deliver(edit.clone()),
                    _ => world.deliver(delete.clone()),
                }
                world.wait(3_000);
                if restarts {
                    world.restart(anna);
                    world.wait(3_000);
                }
            }
            world.wait(10_000);
            assert_eq!(world.stored(anna, &group), ["second"]);
            assert_eq!(world.stored(dora, &group), ["second"]);
            let sent = sent_to(&world, "dora");
            world.restart(anna);
            world.wait(60_000);
            assert_eq!(sent_to(&world, "dora"), sent);
        }
    }
}

/// Today's app writes a change once for each reader, and names only that one. That says nothing
/// about the others, so the admin sends on only what has to be: that somebody left.
#[test]
fn grp_046_msg_100_del_082_what_todays_app_writes_for_each_reader_is_not_sent_on() {
    let mut world = World::new();
    let all = members(&mut world);
    let dora = world.device("dora");
    world.settle();
    let everyone = ["anna", "ben", "carl", "dora"];
    let group = world.group(all[0], "Harbour", &everyone[1..]);
    for words in ["first", "gone"] {
        world.wait(2_000);
        world.write(all[2], &group, words);
    }
    world.wait(5_000);
    let mut id_of = |words: &str| {
        let sql = "SELECT id FROM message WHERE text = ?1";
        world.sql(all[0], sql, &[words])[0]
            .text(0)
            .unwrap()
            .to_owned()
    };
    let (first, gone) = (id_of("first"), id_of("gone"));
    // Of this kind by Anna to Ben and Dora.
    let sent = |world: &World, kind: &str| {
        ["ben", "dora"].map(|who| {
            let opened = world.relays[0].events.iter();
            let opened = opened.filter_map(|event| unwrap_nip17(event, &keys(who)).ok());
            let annas = opened.filter(|rumor| rumor.pubkey == id("anna"));
            annas.filter(|rumor| rumor.content.contains(kind)).count()
        })
    };
    let edit = json!({"type": "group_edit_message", "targetEventId": first, "newText": "second"});
    let delete = json!({"type": "group_delete_message", "eventIds": [gone]});
    let react = json!({"type": "group_reaction", "targetEventId": first, "emoji": "👍"});
    for what in [edit, delete, react] {
        let before = world.relays[0].events.len();
        let now = world.now();
        for reader in ["anna", "ben", "dora"] {
            world.deliver(control("carl", reader, &group, what.clone(), now));
        }
        world.wait(60_000);
        // And the two confirmations of nothing: it is no message.
        assert_eq!(world.relays[0].events.len(), before + 3, "{what}");
    }
    for device in [all[0], all[1], dora] {
        assert_eq!(world.stored(device, &group), ["second"]);
    }
    let now = world.now();
    for reader in ["anna", "ben", "dora"] {
        let leaves = json!({"type": "group_leave"});
        world.deliver(control("carl", reader, &group, leaves, now));
    }
    world.wait(60_000);
    assert_eq!(sent(&world, "group_remove_member"), [1, 1]);
    for device in all.into_iter().chain([dora]) {
        world.restart(device);
    }
    world.wait(60_000);
    assert_eq!(sent(&world, "group_remove_member"), [1, 1]);
}

/// The admin has today's app, changes some things and leaves it. Ben is admin then, and hears
/// each of these before that or after it.
#[test]
fn grp_046_047_what_an_admin_with_todays_app_changed_is_not_told_again() {
    let (group, now) = (own_id("anna"), World::new().now());
    let to = |what: Value, at: u64| control("anna", "ben", &group, what, now + at);
    let everyone = ["anna", "ben", "carl", "dora"];
    let events = [
        to(named("Pier"), 1_000),
        to(added("emil"), 2_000),
        to(removed("carl"), 3_000),
        to(json!({"type": "group_leave"}), 4_000),
    ];
    for order in orders(&events) {
        let mut world = World::new();
        world.sleep(40_000);
        let first = to(create("Harbour", &everyone), 0);
        let ben = hears_between_restarts(&mut world, "ben", &[&[first], &order[..]].concat());
        world.wait(60_000);
        let members = &["ben", "dora", "emil"];
        let admin = members.iter().min_by_key(|who| id(who)).unwrap();
        assert_eq!(face(&world, ben, &group), faced("Pier", admin, members));
        for who in ["dora", "emil"] {
            for kind in ["group_info_update", "group_add_member"] {
                // Emil may have come after the name, and nobody knows who told him what.
                let most = usize::from(who == "emil" && kind == "group_info_update");
                assert!(controls_to(&world, who, kind) <= most, "{who} {kind}");
            }
        }
        // That she left, and to Emil, if Ben heard of him last, that Carl is out. Each once.
        for (who, most) in [("dora", 1), ("emil", 2)] {
            assert!(controls_to(&world, who, "group_remove_member") <= most);
        }
    }
}

/// Ben was the admin. Anna is it now, takes him out and adds him again, and only then hears what
/// he changed before. He wrote that himself, but his device began anew with her invitation.
#[test]
fn grp_046_048_who_is_added_again_hears_what_they_changed_before() {
    let (group, now) = (own_id("ben"), World::new().now());
    let all = ["anna", "ben", "carl", "dora"];
    let by_ben = |to: &str, what: Value, at: u64| names("ben", to, &group, what, &all, now + at);
    for late in some_orders(&[
        ("name", named("Pier"), 2_000),
        ("out", removed("carl"), 3_000),
    ]) {
        let mut world = World::new();
        world.sleep(60_000);
        let (anna, ben) = (world.device("anna"), world.device("ben"));
        for (device, other) in [(anna, "ben"), (ben, "anna")] {
            world.knows(device, other, None);
        }
        for to in ["anna", "ben"] {
            world.deliver(by_ben(to, create("Harbour", &all), 0));
            world.deliver(by_ben(
                to,
                handed("ben", "anna", &group, now + 5_000),
                5_000,
            ));
        }
        world.wait(5_000);
        world.command(anna, remove(&group, "ben"));
        world.wait(5_000);
        assert!(face(&world, ben, &group).is_none());
        world.command(anna, add(&group, &["ben"]));
        world.wait(5_000);
        for (_, what, at) in late {
            world.deliver(by_ben("anna", what, at));
            world.wait(5_000);
        }
        let expected = faced("Pier", "anna", &["anna", "ben", "dora"]);
        for device in [anna, ben] {
            assert_eq!(face(&world, device, &group), expected);
            world.restart(device);
        }
        let sent = sent_to(&world, "ben");
        world.wait(60_000);
        assert_eq!(sent_to(&world, "ben"), sent);
    }
}

/// Two changes of one millisecond, by two people and by one, and another member misses each of
/// them. Who changed it is gone, so Anna tells them as the new admin: each the one they missed.
#[test]
fn grp_046_what_changed_in_one_moment_is_told_to_who_missed_it() {
    let (group, now) = (own_id("kai"), World::new().now());
    let all = ["anna", "ben", "carl", "dora", "gus", "kai"];
    let leaves = || json!({"type": "group_leave"});
    let cases = [
        // (the two changes, what Dora has to hear, what Gus has to hear)
        (
            [("ben", leaves()), ("carl", leaves())],
            [removed("ben"), removed("carl")],
        ),
        (
            [("kai", named("Pier")), ("kai", removed("carl"))],
            [named("Pier"), removed("carl")],
        ),
    ];
    for (changes, hears_of) in cases {
        for restarts in [false, true] {
            for turned in [false, true] {
                let mut world = World::new();
                world.sleep(60_000);
                let to_anna = |by: &str, what: Value, without: &str, at: u64| {
                    let others = all.iter().copied().filter(|who| *who != without);
                    names(
                        by,
                        "anna",
                        &group,
                        what,
                        &others.collect::<Vec<_>>(),
                        now + at,
                    )
                };
                let anna = world.device("anna");
                world.knows(anna, "kai", None);
                world.deliver(to_anna("kai", create("Harbour", &all), "", 0));
                world.settle();
                let [one, other] = changes.clone();
                let mut news = vec![
                    to_anna(one.0, one.1, "dora", 2_000),
                    to_anna(other.0, other.1, "gus", 2_000),
                ];
                if turned {
                    news.reverse();
                }
                let hand_over = handed("kai", "anna", &group, now + 5_000);
                let after = left_after(&hand_over, "kai", "anna", &group, now + 6_000);
                news.push(to_anna("kai", hand_over, "", 5_000));
                news.push(to_anna("kai", after, "", 6_000));
                for event in news {
                    world.deliver(event);
                    world.wait(2_000);
                    if restarts {
                        world.restart(anna);
                    }
                }
                world.wait(30_000);
                for (to, what) in ["dora", "gus"].into_iter().zip(&hears_of) {
                    let events = world.relays.iter().flat_map(|relay| &relay.events);
                    let opened = events.filter_map(|event| unwrap_nip17(event, &keys(to)).ok());
                    let mut heard: BTreeMap<String, Value> = BTreeMap::new();
                    for rumor in opened {
                        heard.insert(rumor.id, serde_json::from_str(&rumor.content).unwrap());
                    }
                    let heard: Vec<&Value> = heard.values().collect();
                    assert_eq!(heard.len(), 1, "{to}: {heard:?}");
                    for (field, value) in what.as_object().unwrap() {
                        assert_eq!(heard[0][field], *value, "{to}");
                    }
                }
            }
        }
    }
}

/// Anna goes and signs a hand-over for later than that. Nobody can tell whether she took the
/// group with her, or takes a hand-over back with an old date (../../README.md). So each
/// member keeps the one they heard of first, also after a restart.
#[test]
fn grp_041_046_of_a_going_and_a_later_hand_over_the_first_one_heard_stays() {
    let (group, now) = (own_id("anna"), World::new().now());
    let all = ["anna", "ben", "carl", "dora"];
    for goes in [
        json!({"type": "group_leave"}),
        left("anna", "ben", &group, now + 4_000),
        removed("anna"),
    ] {
        let to = |what: Value, at: u64| control("anna", "dora", &group, what, now + at);
        let goes = to(goes, 4_000);
        let hands_over = to(handed("anna", "carl", &group, now + 6_000), 6_000);
        for (first, second, expected) in [
            (&goes, &hands_over, faced("Harbour", "ben", &all[1..])),
            (&hands_over, &goes, faced("Harbour", "carl", &all)),
        ] {
            let mut world = World::new();
            world.sleep(20_000);
            let news = [&to(create("Harbour", &all), 1_000), first, second];
            let dora = hears_between_restarts(&mut world, "dora", &news.map(Clone::clone));
            assert_eq!(face(&world, dora, &group), expected);
        }
    }
}

/// Who hands over first and goes after that does both, in every order.
#[test]
fn grp_041_046_who_hands_over_and_then_goes_does_both_in_every_order() {
    let (group, now) = (own_id("anna"), World::new().now());
    let all = ["anna", "ben", "carl", "dora"];
    let hand_over = handed("anna", "carl", &group, now + 4_000);
    for goes in [
        json!({"type": "group_leave"}),
        left_after(&hand_over, "anna", "ben", &group, now + 6_000),
        removed("anna"),
    ] {
        for reader in ["ben", "carl", "dora"] {
            let to = |by: &str, what: Value, at: u64| control(by, reader, &group, what, now + at);
            let news = [
                to("anna", hand_over.clone(), 4_000),
                to("anna", goes.clone(), 6_000),
                to("carl", named("Pier"), 9_000),
            ];
            for order in orders(&news) {
                let mut world = World::new();
                world.sleep(20_000);
                let start = vec![to("anna", create("Harbour", &all), 1_000)];
                let events = [start, order].concat();
                let device = hears_between_restarts(&mut world, reader, &events);
                let expected = faced("Pier", "carl", &all[1..]);
                assert_eq!(face(&world, device, &group), expected);
            }
        }
    }
}

/// Anna hears that Ben left after she added Carl again. She tells Carl, and that may come before
/// he hears that he was out. It is from after his return, so it does not go with the earlier stay.
#[test]
fn grp_045_046_who_is_added_again_keeps_what_is_from_after_it() {
    let (group, now) = (own_id("anna"), World::new().now());
    let all = ["anna", "ben", "carl", "dora"];
    let signed = left("ben", "anna", &group, now + 2_000);
    let mut passed = removed("ben");
    passed["proof"] = signed["proof"].clone();
    let to = |by: &str, what: Value, at: u64| control(by, "carl", &group, what, now + at);
    let news = [
        to("ben", signed, 2_000),
        to("anna", removed("carl"), 4_000),
        to("anna", create("Harbour", &all), 6_000),
        to("anna", as_of(passed, 2_000), 6_000),
    ];
    for order in orders(&news) {
        let mut world = World::new();
        world.sleep(20_000);
        let start = vec![to("anna", create("Harbour", &all), 0)];
        let carl = hears_between_restarts(&mut world, "carl", &[start, order].concat());
        let expected = faced("Harbour", "anna", &["anna", "carl", "dora"]);
        assert_eq!(face(&world, carl, &group), expected);
    }
}

/// Carl writes without a connection. Dora is added 30 hours later, and then his text gets here.
/// It goes to her as if it had been here when she came: not if more than a new member gets is
/// newer, and not by a device of the admin that is new and finds all of it on the relays.
#[test]
fn grp_043_what_comes_in_late_reaches_a_new_member() {
    for (newer, restarts) in [(1, false), (1, true), (9, false)] {
        let mut world = World::new();
        let (anna, dora) = (world.device("anna"), world.device("dora"));
        world.settle();
        let group = world.group(anna, "Harbour", &["ben", "carl"]);
        world.wait(5_000);
        let at = world.now();
        let late = writes("carl", "anna", &group, "late", &["anna", "ben"], at);
        world.wait(5_000);
        for n in 0..newer {
            world.write(anna, &group, &format!("{n}{}", "a".repeat(4_000)));
            world.wait(2_000);
        }
        world.sleep(30 * 3_600_000);
        world.command(anna, add(&group, &["dora"]));
        world.wait(5_000);
        if restarts {
            world.restart(anna);
        }
        world.deliver(late);
        world.wait(10_000);
        let has = world.stored(dora, &group).contains(&"late".into());
        assert_eq!(has, newer == 1);
        let sent = sent_to(&world, "dora");
        let other = world.device("anna");
        world.wait(1_800_000);
        assert!(world.stored(other, &group).contains(&"late".into()));
        assert_eq!(sent_to(&world, "dora"), sent);
    }
}

/// Anna handed over, and takes out Ben with a device that does not know it. Gus invites him
/// again, and hears only then that he had left. So he tells him: nobody else has him in the group.
#[test]
fn grp_041_046_who_had_left_is_not_brought_back() {
    let (group, now) = (own_id("anna"), World::new().now());
    let all = ["anna", "ben", "carl", "gus"];
    for (goes, restarts) in [
        (json!({"type": "group_leave"}), false),
        (left("ben", "anna", &group, now + 4_000), true),
    ] {
        let mut world = World::new();
        world.sleep(60_000);
        let (gus, ben) = (world.device("gus"), world.device("ben"));
        world.knows(ben, "gus", None);
        let to = |by: &str, to: &str, what: &Value, at: u64| {
            names(by, to, &group, what.clone(), &all, now + at)
        };
        let hand_over = handed("anna", "gus", &group, now + 2_000);
        for reader in ["gus", "ben"] {
            world.deliver(to("anna", reader, &create("Harbour", &all), 0));
            world.deliver(to("anna", reader, &hand_over, 2_000));
        }
        world.deliver(to("ben", "ben", &goes, 4_000));
        world.settle();
        world.deliver(to("anna", "gus", &removed("ben"), 5_000));
        world.wait(5_000);
        assert!(face(&world, ben, &group).is_some());
        world.deliver(to("ben", "gus", &goes, 4_000));
        world.wait(5_000);
        if restarts {
            world.restart(gus);
            world.restart(ben);
            world.wait(5_000);
        }
        assert!(face(&world, ben, &group).is_none());
        let expected = faced("Harbour", "gus", &["anna", "carl", "gus"]);
        assert_eq!(face(&world, gus, &group), expected);
    }
}

/// Carl was added before the hand-over, and Ben hears that after he deleted the group. He did not
/// know Carl when he told everybody, so he tells him now: once, and nobody who is a stranger can
/// make him tell anybody.
#[test]
fn grp_046_del_060_who_was_added_before_the_group_was_deleted_hears_it() {
    let (group, now) = (own_id("anna"), World::new().now());
    for restarts in [false, true] {
        let mut world = World::new();
        world.sleep(60_000);
        let (ben, carl) = (world.device("ben"), world.device("carl"));
        world.knows(carl, "ben", None);
        let to = |by: &str, to: &str, what: Value, at: u64| {
            names(by, to, &group, what, &["ben", "carl"], now + at)
        };
        let hand_over = handed("anna", "ben", &group, now + 4_000);
        world.deliver(to("anna", "ben", create("Harbour", &["anna", "ben"]), 0));
        world.deliver(to("anna", "ben", hand_over.clone(), 4_000));
        world.settle();
        world.command(
            ben,
            Command::DeleteGroup {
                group: group.clone(),
            },
        );
        world.wait(5_000);
        world.deliver(to(
            "anna",
            "carl",
            create("Harbour", &["anna", "ben", "carl"]),
            2_000,
        ));
        world.deliver(to("anna", "carl", hand_over, 4_000));
        world.settle();
        assert!(face(&world, carl, &group).is_some());
        if restarts {
            world.restart(ben);
        }
        world.deliver(to("gus", "ben", added("dora"), 2_000));
        world.deliver(to("anna", "ben", added("carl"), 2_000));
        world.wait(5_000);
        assert!(face(&world, carl, &group).is_none());
        assert_eq!(controls_to(&world, "carl", "group_delete"), 1);
        assert_eq!(sent_to(&world, "dora"), 0);
    }
}

/// An earlier admin takes out Ben, who is the admin now, or ends the group. One of his devices
/// hears that before the hand-over, and the other one gives the group back to it.
#[test]
fn grp_046_another_device_of_the_admin_gets_the_group_back() {
    let (group, now) = (own_id("anna"), World::new().now());
    let all = ["anna", "ben", "carl"];
    for what in [removed("ben"), json!({"type": "group_delete"})] {
        let mut world = World::new();
        world.sleep(60_000);
        let first = world.device("ben");
        let to_ben =
            |what: &Value, at: u64| names("anna", "ben", &group, what.clone(), &all, now + at);
        world.deliver(to_ben(&create("Harbour", &all), 0));
        world.settle();
        world.deliver(writes("carl", "ben", &group, "hello", &all, now + 1_000));
        world.settle();
        let hand_over = to_ben(&handed("anna", "ben", &group, now + 4_000), 4_000);
        world.deliver(hand_over.clone());
        world.settle();
        // The other one does not get that yet.
        world.relays[0]
            .events
            .retain(|event| event.id != hand_over.id);
        let other = world.device("ben");
        world.settle();
        assert_eq!(face(&world, other, &group), faced("Harbour", "anna", &all));
        world.deliver(to_ben(&what, 2_000));
        world.wait(30_000);
        world.deliver(hand_over);
        world.wait(30_000);
        let devices = [first, other];
        for device in devices {
            assert_eq!(face(&world, device, &group), faced("Harbour", "ben", &all));
            assert_eq!(world.stored(device, &group), ["hello"]);
        }
    }
}

/// The same, and it is Ben's other device or Gus who lost the group. After that Ben hears of a
/// change from before the hand-over: his invitation did not have it, so he tells it (storm
/// seed 1551).
#[test]
fn grp_046_who_is_invited_again_hears_what_the_invitation_did_not_have() {
    let (group, now) = (own_id("anna"), World::new().now());
    let (all, without) = (["anna", "ben", "carl", "gus"], ["anna", "ben", "gus"]);
    let more = ["anna", "ben", "carl", "dora", "gus"];
    for lost in ["ben", "gus"] {
        for (news, name, members) in [
            (removed("carl"), "Harbour", &without[..]),
            (added("dora"), "Harbour", &more),
            (named("Pier"), "Pier", &all),
        ] {
            let mut world = World::new();
            world.sleep(60_000);
            let first = world.device("ben");
            let to = |who: &str, what: &Value, at: u64| {
                names("anna", who, &group, what.clone(), &all, now + at)
            };
            let hand_over = handed("anna", "ben", &group, now + 4_000);
            world.deliver(to("ben", &create("Harbour", &all), 0));
            let hand_over = to("ben", &hand_over, 4_000);
            world.deliver(hand_over.clone());
            world.settle();
            // The other one does not get that yet.
            let events = &mut world.relays[0].events;
            events.retain(|event| event.id != hand_over.id);
            let other = world.device(lost);
            world.knows(other, "ben", None);
            if lost == "gus" {
                world.deliver(to(lost, &create("Harbour", &all), 0));
            }
            world.deliver(to(lost, &removed(lost), 5_000));
            if lost == "gus" {
                world.deliver(to("ben", &removed(lost), 5_000));
            }
            world.wait(30_000);
            world.deliver(hand_over);
            world.wait(30_000);
            for who in ["ben", "gus"] {
                world.deliver(to(who, &news, 3_000));
            }
            world.wait(30_000);
            for device in [first, other] {
                let expected = faced(name, "ben", members);
                assert_eq!(face(&world, device, &group), expected, "{lost} {news}");
            }
            let sent = world.relays[0].events.len();
            world.replay(0);
            world.restart(first);
            world.wait(30_000);
            assert_eq!(world.relays[0].events.len(), sent, "{lost} {news}");
        }
    }
}

/// Gus is the admin and has two devices. He takes somebody out and adds them again on one, and
/// the other hears the removal first. Once it had to invite Ben again, and that changes nothing.
#[test]
fn grp_045_046_two_devices_of_the_admin_take_nobody_out_who_is_back() {
    let (group, now) = (own_id("anna"), World::new().now());
    let all = ["anna", "ben", "carl", "gus"];
    for (who, was, gap, restarts) in [
        ("carl", false, 0, false),
        ("carl", true, 0, false),
        ("carl", true, 30_000, true),
        ("ben", true, 30_000, false),
        ("ben", true, 0, true),
    ] {
        let mut world = World::new();
        world.sleep(60_000);
        let (gus, them) = (world.device("gus"), world.device(who));
        world.knows(them, "gus", None);
        let to = |by: &str, to: &str, what: &Value, at: u64| {
            names(by, to, &group, what.clone(), &all, now + at)
        };
        let hand_over = handed("anna", "gus", &group, now + 2_000);
        for reader in ["gus", who] {
            world.deliver(to("anna", reader, &create("Harbour", &all), 0));
            world.deliver(to("anna", reader, &hand_over, 2_000));
        }
        world.settle();
        if was {
            world.deliver(to("anna", "gus", &removed("ben"), 5_000));
            world.wait(5_000);
        }
        // Before and after the invitation of that time.
        for at in [3_000, 20_000] {
            world.deliver(to("gus", who, &removed(who), at));
            world.deliver(to("gus", who, &create("Harbour", &all), at + 1_000));
            world.wait(5_000);
            world.deliver(to("gus", "gus", &removed(who), at));
            world.wait(gap);
            if restarts {
                world.restart(gus);
            }
            world.deliver(to("gus", "gus", &added(who), at + 1_000));
            world.wait(60_000);
            for device in [gus, them] {
                let expected = faced("Harbour", "gus", &all);
                assert_eq!(face(&world, device, &group), expected, "{who} {was} {at}");
            }
        }
    }
}

/// Gus confirms a message that Anna wrote on another device, before this one has it. He seems to
/// be out when the app starts again, and was in the group all the time.
#[test]
fn msg_030_del_065_a_tick_of_who_seems_to_be_out_stays_for_30_days() {
    for (days, before, counts) in [
        (0, false, true),
        (0, true, true),
        (29, false, true),
        (29, true, true),
        (31, false, false),
    ] {
        let (group, mut world) = (own_id("anna"), World::new());
        let now = world.now();
        world.sleep(60_000);
        let (anna, all) = (world.device("anna"), ["anna", "gus"]);
        let to = |by: &str, what: Value, at: u64| names(by, "anna", &group, what, &all, now + at);
        world.deliver(to("anna", create("Harbour", &all), 0));
        let text = writes("anna", "anna", &group, "hello", &["gus"], now + 2_000);
        let text = unwrap_nip17(&text, &keys("anna")).unwrap();
        let message = text.id.clone();
        let tags: [&[&str]; 2] = [&["e", &message], &["receipt-type", "delivery"]];
        world.deliver(by_hand("gus", "anna", "", &tags, now + 3_000));
        world.deliver(to("anna", removed("gus"), 4_000));
        world.settle();
        world.restart(anna);
        world.wait(days * 24 * 3_600_000);
        world.restart(anna);
        // The other device had no connection until now.
        let (mut random, me) = (StdRng::seed_from_u64(1), keys("anna"));
        let text = envelope(&mut random, &text, &me, &me.public_key(), world.now()).unwrap();
        let back = to("anna", added("gus"), 5_000);
        for event in if before { [text, back] } else { [back, text] } {
            world.deliver(event);
        }
        world.settle();
        let state = world.sql(anna, "SELECT state FROM message WHERE id = ?1", &[&message]);
        let expected = if counts {
            State::Delivered
        } else {
            State::Sent
        };
        assert!(!state.is_empty(), "{days} {before}");
        assert_eq!(state[0].integer(0), Ok(expected as i64), "{days} {before}");
    }
}

/// The admin sends an older text of Carl to Ben twice, the second time with other words and an edit
/// time that is not later: the same one, or none at all, as today's app does. Ben thinks at first that
/// Carl was out when he wrote it, or does not. What he reads may not depend on that.
#[test]
fn grp_043_044_what_is_given_again_out_of_sight_follows_the_same_rule() {
    let (group, now) = (own_id("anna"), World::new().now());
    let by = |who: &str, what: Value, at: u64| control(who, "ben", &group, what, now + at);
    let everyone = ["anna", "ben", "carl", "dora"];
    let number = unwrap_nip17(
        &text("carl", "ben", &group, "First", now + 3_500),
        &keys("ben"),
    )
    .unwrap()
    .id;
    let gives = |words: &str, edited: Option<u64>| {
        let mut all = history("ben", &[(&number, "carl", now + 3_500, words)]);
        if let Some(edited) = edited {
            let words = json!({"type": "text", "content": words, "timestamp": now + 3_500,
                "editedAt": now + edited});
            all["historyItems"][0]["payload"] = words.to_string().into();
        }
        all
    };
    for (name, first, second, next) in [
        ("same admin, no edit time", None, None, false),
        (
            "same admin, equal edit time",
            Some(3_800),
            Some(3_800),
            false,
        ),
        (
            "same admin, later edit time",
            Some(3_800),
            Some(3_900),
            false,
        ),
        (
            "same admin, older edit time",
            Some(3_800),
            Some(3_700),
            false,
        ),
        ("next admin, no edit time", None, None, true),
        (
            "next admin, equal edit time",
            Some(3_800),
            Some(3_800),
            true,
        ),
        (
            "next admin, later edit time",
            Some(3_800),
            Some(3_900),
            true,
        ),
    ] {
        for restarts in [false, true] {
            let back = by("anna", added("carl"), 3_000);
            let one = by("anna", gives("First", first), 4_000);
            let hand = by("anna", handed("anna", "dora", &group, now + 5_000), 5_000);
            let two = by(
                if next { "dora" } else { "anna" },
                gives("Second", second),
                8_000,
            );
            let mut seen = Vec::new();
            for place in 0..3 {
                let mut last = vec![one.clone()];
                if next {
                    last.push(hand.clone());
                }
                last.push(two.clone());
                let at = [0, 1, last.len()][place];
                last.insert(at, back.clone());
                let mut world = World::new();
                world.sleep(60_000);
                let start = [
                    by("anna", create("Harbour", &everyone), 0),
                    by("anna", removed("carl"), 1_000),
                ];
                let ben = world.device("ben");
                world.settle();
                for event in start.into_iter().chain(last) {
                    world.deliver(event);
                    world.settle();
                    if restarts {
                        world.restart(ben);
                    }
                }
                world.wait(5_000);
                seen.push(world.stored(ben, &group).join("+"));
            }
            let is_same = seen.iter().all(|one| *one == seen[0]);
            assert!(is_same, "{name}, {restarts}: {seen:?}");
        }
    }
}

/// Ben, the first admin, hands over to Anna and leaves, and she hears of the hand-over last. Until then
/// Carl seems to be the next admin, also to himself, and sends her the same text as Ben, and later.
/// When it turns out that he never was admin, what Ben sent still counts, also if something else in the
/// group has changed in between.
#[test]
fn grp_043_044_what_the_admin_sent_on_counts_also_if_another_one_sent_it_after_that() {
    let (group, now) = (own_id("ben"), World::new().now());
    let by = |who: &str, what: Value, at: u64| control(who, "anna", &group, what, now + at);
    let gives = || history("anna", &[(&"7".repeat(64), "ben", now + 1_000, "Hello")]);
    let gave = handed("ben", "anna", &group, now + 5_000);
    let leaves = left_after(&gave, "ben", "carl", &group, now + 7_000);
    let events = [
        by("ben", create("Pier", &["anna", "ben", "carl"]), 2_000),
        by("ben", gives(), 3_000),
        by("ben", leaves, 7_000),
        by("carl", gives(), 9_000),
        by("ben", gave, 5_000),
    ];
    for mut order in orders(&events) {
        let last = order.iter().position(|one| *one == events[4]).unwrap();
        order.insert(last, by("carl", named("Quay"), 10_000));
        let mut world = World::new();
        world.sleep(60_000);
        let anna = hears(&mut world, "anna", &order);
        let (_, admin, _) = face(&world, anna, &group).unwrap();
        assert_eq!(admin, id("anna"));
        assert_eq!(world.stored(anna, &group), ["Hello"]);
    }
}

/// Anna sent Ben an older text, and so did Dora, the next admin. Ben reacts to it while no relay takes
/// that, and then it goes out of sight. He deletes Dora, and her copy goes, but not the other one. So
/// when the text is back, the reaction still goes out.
#[test]
fn grp_043_044_del_065_what_waits_about_a_text_stays_with_the_other_copy() {
    let (group, now) = (own_id("anna"), World::new().now());
    let by = |who: &str, what: Value, at: u64| control(who, "ben", &group, what, now + at);
    let number = "7".repeat(64);
    let gives = || history("ben", &[(&number, "carl", now + 4_000, "Hello")]);
    let mut world = World::new();
    world.sleep(60_000);
    let start = [
        by(
            "anna",
            create("Harbour", &["anna", "ben", "carl", "dora"]),
            0,
        ),
        by("anna", gives(), 6_000),
        by("anna", handed("anna", "dora", &group, now + 7_000), 7_000),
        by("dora", gives(), 8_000),
    ];
    let ben = hears(&mut world, "ben", &start);
    world.relays[0].refuses = true;
    let react = Command::React {
        id: number.clone(),
        emoji: "👍".into(),
        on: true,
    };
    world.command(ben, react);
    world.settle();
    world.deliver(by("anna", removed("carl"), 1_000));
    world.settle();
    assert!(world.stored(ben, &group).is_empty());
    world.command(ben, Command::DeleteContact { id: id("dora") });
    world.settle();
    world.deliver(by("anna", added("carl"), 3_000));
    world.settle();
    assert_eq!(world.stored(ben, &group), ["Hello"]);
    world.relays[0].refuses = false;
    world.wait(1_500_000);
    assert_eq!(controls_to(&world, "anna", "group_reaction"), 1);
}

/// Carl invites Dora, hands over to her, and she gives him an older text. He does not send it back: she
/// has it. If he gave it to her, and she has invited him again since, he does not have it any more and
/// gets it. Two apps that both think that the other one came later would go on for ever.
#[test]
fn grp_043_who_sends_an_older_text_on_has_it() {
    let (group, now) = (own_id("carl"), World::new().now());
    let number = "7".repeat(64);
    for (me, other, sent, expected) in [("carl", "dora", 6_000, 0), ("dora", "carl", 1_000, 1)] {
        let by = |who: &str, what: Value, at: u64| control(who, me, &group, what, now + at);
        let mut world = World::new();
        world.sleep(60_000);
        let all = ["carl", "anna", "ben", "dora"];
        let mut events = vec![
            by("carl", create("Harbour", &all), 0),
            by("carl", removed("dora"), 500),
            by("carl", added("dora"), 1_000),
            by("carl", handed("carl", "dora", &group, now + 2_000), 2_000),
        ];
        if me == "dora" {
            events.remove(1);
            events.push(by("dora", removed("carl"), 3_000));
            events.push(by("dora", added("carl"), 4_000));
        }
        events.push(by(
            other,
            history(me, &[(&number, "ben", now + 500, "Hello")]),
            sent,
        ));
        let device = hears(&mut world, me, &events);
        world.wait(5_000);
        assert_eq!(world.stored(device, &group), ["Hello"], "{me}");
        assert_eq!(
            controls_to(&world, other, "group_history_backfill"),
            expected,
            "{me}"
        );
    }
}

/// Anna, the admin, sends Ben an older text of Carl, hands over to Dora, and sends it once more from a
/// device that has not heard of that. What she sent as the admin counts, with its words, in every order.
/// If Dora hands back to her, the later one counts too, if it is from after that.
#[test]
fn grp_043_044_what_comes_after_the_hand_over_takes_nothing_away() {
    let (group, now) = (own_id("anna"), World::new().now());
    let by = |who: &str, what: Value, at: u64| control(who, "ben", &group, what, now + at);
    let first = text("carl", "ben", &group, "First", now + 3_500);
    let number = unwrap_nip17(&first, &keys("ben")).unwrap().id;
    let gives = |words: &str| history("ben", &[(&number, "carl", now + 3_500, words)]);
    let hand = handed("anna", "dora", &group, now + 7_000);
    let returns = handed_on(&hand, "dora", "anna", &group, now + 9_000);
    for (is_out, is_back, again, expected) in [
        (true, false, 8_000, "First"),
        (false, false, 8_000, "First"),
        (true, false, 6_500, "Second"),
        (false, true, 8_000, "First"),
        (false, true, 10_000, "Second"),
    ] {
        let mut events = vec![
            by("anna", gives("First"), 6_000),
            by("anna", gives("Second"), again),
            by("anna", hand.clone(), 7_000),
        ];
        if is_out {
            events.push(by("anna", added("carl"), 3_000));
        }
        if is_back {
            events.push(by("dora", returns.clone(), 9_000));
        }
        for (n, order) in orders(&events).into_iter().enumerate() {
            let mut world = World::new();
            world.sleep(60_000);
            let everyone = ["anna", "ben", "carl", "dora"];
            let mut start = vec![by("anna", create("Harbour", &everyone), 0)];
            if is_out {
                start.push(by("anna", removed("carl"), 1_000));
            }
            let ben = hears(&mut world, "ben", &start);
            for event in order {
                world.deliver(event);
                world.settle();
                if n % 2 == 0 {
                    world.restart(ben);
                }
            }
            world.wait(5_000);
            let when = format!("out {is_out}, back {is_back}, {again}, order {n}");
            assert_eq!(world.stored(ben, &group), [expected], "{when}");
        }
    }
}

/// Anna sends Ben an older text of Carl with its edit, and later once more without it. He reads the
/// edited one, whichever he hears first. And what Carl himself sent stays as it is.
#[test]
fn grp_043_044_the_words_do_not_depend_on_which_comes_first() {
    let (group, now) = (own_id("anna"), World::new().now());
    let by = |what: Value, at: u64| control("anna", "ben", &group, what, now + at);
    let own = text("carl", "ben", &group, "Own", now + 3_500);
    let number = unwrap_nip17(&own, &keys("ben")).unwrap().id;
    let gives = |words: &str, edited: Option<u64>| {
        let mut all = history("ben", &[(&number, "carl", now + 3_500, words)]);
        let edited = edited.map(|at| now + at);
        let words = json!({"type": "text", "content": words, "timestamp": now + 3_500,
            "editedAt": edited});
        all["historyItems"][0]["payload"] = words.to_string().into();
        all
    };
    let one = by(gives("Edited", Some(3_800)), 4_000);
    let two = by(gives("Before that", None), 5_000);
    for (events, expected) in [
        (vec![one.clone(), two.clone()], "Edited"),
        (vec![one, two, own], "Own"),
    ] {
        for order in orders(&events) {
            let mut world = World::new();
            world.sleep(60_000);
            let everyone = ["anna", "ben", "carl", "dora"];
            let start = [by(create("Harbour", &everyone), 0)];
            let ben = hears(&mut world, "ben", &start);
            for event in order {
                world.deliver(event);
                world.settle();
            }
            assert_eq!(world.stored(ben, &group), [expected]);
            let own = "SELECT given_by IS NULL FROM message WHERE id = ?1";
            let is_own = world.sql(ben, own, &[&number])[0].integer(0);
            assert_eq!(is_own, Ok(i64::from(expected == "Own")));
        }
    }
}

/// Anna sends Ben an older text of Carl, once or twice, and hands over to him. Ben thinks that Carl was
/// out when he wrote it, and invites Gus. Then he hears that Carl was in: Gus gets it.
#[test]
fn grp_043_what_is_back_goes_on_however_often_it_was_given() {
    let (group, now) = (own_id("anna"), World::new().now());
    let by = |what: Value, at: u64| control("anna", "ben", &group, what, now + at);
    let number = "7".repeat(64);
    let gives = || history("ben", &[(&number, "carl", now + 4_000, "Hello")]);
    for times in [1, 2] {
        let mut world = World::new();
        world.sleep(60_000);
        let mut start = vec![
            by(create("Harbour", &["anna", "ben", "carl", "dora"]), 0),
            by(removed("carl"), 1_000),
            by(gives(), 5_000),
            by(gives(), 6_000),
            by(handed("anna", "ben", &group, now + 7_000), 7_000),
        ];
        if times == 1 {
            start.remove(3);
        }
        let ben = hears(&mut world, "ben", &start);
        world.knows(ben, "gus", None);
        let members = vec![id("gus")];
        world.command(
            ben,
            Command::AddMembers {
                group: group.clone(),
                members,
            },
        );
        world.wait(5_000);
        assert_eq!(controls_to(&world, "gus", "group_history_backfill"), 0);
        world.deliver(by(added("carl"), 3_000));
        world.wait(5_000);
        assert_eq!(world.stored(ben, &group), ["Hello"]);
        assert_eq!(
            controls_to(&world, "gus", "group_history_backfill"),
            1,
            "{times}"
        );
    }
}

/// Ben has an older text of Carl in `outside`, because he thinks that Carl was out. Anna sends it again
/// with the same date and an edit: that is there when Carl turns out to have been in. A few of what
/// she sends are kept, however often she does it. And what she says was edited, after she had handed
/// over, changes nothing of what the next admin sent.
#[test]
fn grp_043_044_what_is_kept_out_of_sight_of_one_text() {
    let (group, now) = (own_id("anna"), World::new().now());
    let by = |who: &str, what: Value, at: u64| control(who, "ben", &group, what, now + at);
    let number = "7".repeat(64);
    let gives = |words: &str, edited: Option<u64>| {
        let mut all = history("ben", &[(&number, "carl", now + 3_500, words)]);
        let edited = edited.map(|at| now + at);
        let words = json!({"type": "text", "content": words, "timestamp": now + 3_500,
            "editedAt": edited});
        all["historyItems"][0]["payload"] = words.to_string().into();
        all
    };
    let everyone = ["anna", "ben", "carl", "dora"];
    let out = [
        by("anna", create("Harbour", &everyone), 0),
        by("anna", removed("carl"), 1_000),
    ];
    let rows = "SELECT count(*) FROM outside WHERE id = ?1";

    let mut world = World::new();
    world.sleep(60_000);
    let ben = hears(&mut world, "ben", &out);
    world.deliver(by("anna", gives("First", None), 5_000));
    world.deliver(by("anna", gives("Edited", Some(4_000)), 5_000));
    world.settle();
    assert_eq!(world.sql(ben, rows, &[&number])[0].integer(0), Ok(1));
    world.deliver(by("anna", added("carl"), 3_000));
    world.settle();
    assert_eq!(world.stored(ben, &group), ["Edited"]);

    let mut world = World::new();
    world.sleep(60_000);
    let ben = hears(&mut world, "ben", &out);
    for n in 0..12 {
        world.deliver(by("anna", gives("First", None), 5_000 + n * 1_000));
        world.settle();
    }
    assert_eq!(world.sql(ben, rows, &[&number])[0].integer(0), Ok(10));

    let mut world = World::new();
    world.sleep(60_000);
    let hand = handed("anna", "dora", &group, now + 7_000);
    let events = [
        out[0].clone(),
        by("anna", gives("False", Some(7_900)), 8_000),
        by("anna", hand, 7_000),
        by("dora", gives("First", None), 9_000),
        by("dora", named("Quay"), 10_000),
    ];
    let ben = hears(&mut world, "ben", &events);
    assert_eq!(world.stored(ben, &group), ["First"]);
}

/// Anna, Ben and Carl are admin one after the other, and each takes the next one out, invites them
/// again and hands over to them. They hear it in such an order that nobody loses the group, so each
/// thinks that the two others came later. An older text that one of them gives to another goes to who
/// misses it, and does not go round.
#[test]
fn grp_043_046_an_older_text_does_not_go_round_among_three() {
    let (group, now) = (own_id("anna"), World::new().now());
    let names = ["anna", "ben", "carl"];
    let number = "7".repeat(64);
    let mut said = vec![(
        "anna",
        create("Harbour", &["anna", "ben", "carl", "dora"]),
        0,
    )];
    let mut hand = json!(null);
    for (n, by) in names.into_iter().enumerate() {
        let (next, at) = (names[(n + 1) % 3], n as u64 * 3_000);
        hand = handed_on(&hand, by, next, &group, now + at + 3_000);
        said.push((by, removed(next), at + 1_000));
        said.push((by, added(next), at + 2_000));
        said.push((by, hand.clone(), at + 3_000));
    }
    for (by, at, expected) in [
        ("anna", 2_500, [1, 3]),
        ("ben", 5_500, [2, 3]),
        ("carl", 8_500, [2, 1]),
        ("anna", 9_500, [1, 1]),
    ] {
        let others = names.into_iter().filter(|to| *to != by);
        for (to, expected) in others.zip(expected) {
            let mut world = World::new();
            world.sleep(60_000);
            let devices = names.map(|name| world.device(name));
            world.settle();
            for name in names {
                // The removal last.
                let mut all = said.clone();
                all.sort_by_key(|(_, what, _)| *what == removed(name));
                for (by, what, at) in all {
                    world.deliver(control(by, name, &group, what, now + at));
                    world.settle();
                }
            }
            world.wait(600_000);
            let text = history(to, &[(&number, "dora", now + 500, "Hello")]);
            world.deliver(control(by, to, &group, text, now + at));
            world.wait(600_000);
            let count = |world: &World| {
                let all = names.map(|name| controls_to(world, name, "group_history_backfill"));
                all.into_iter().sum::<usize>()
            };
            let (sent, when) = (count(&world), format!("{by} {at} {to}"));
            assert_eq!(sent, expected, "{when}");
            for device in devices {
                world.restart(device);
            }
            world.wait(600_000);
            assert_eq!(count(&world), sent, "{when}");
        }
    }
}

/// Carl gives the group a new name, takes Anna out, and his other device, which does not know that
/// name, invites her again, makes her admin and leaves. So Anna's first device had the name and has thrown
/// it away with the group. Her second one is new and hears the last news first. Nobody else is there to
/// tell the first one, so the second one does, also if it hears only later that Anna is the admin.
#[test]
fn grp_046_del_060_our_own_device_tells_a_name_that_the_other_one_lost() {
    let (group, now) = (own_id("carl"), World::new().now());
    let by = |what: Value, at: u64| control("carl", "anna", &group, what, now + at);
    let everyone = ["anna", "carl", "dora"];
    let hand = handed("carl", "anna", &group, now + 4_000);
    let gone = left_after(&hand, "carl", "anna", &group, now + 5_000);
    for admin_last in [false, true] {
        let mut world = World::new();
        world.sleep(60_000);
        let mut events = vec![
            by(create("Harbour", &everyone), 0),
            by(named("Quay"), 1_000),
            by(removed("anna"), 2_000),
            by(create("Harbour", &everyone), 3_000),
        ];
        events[3] = by(
            {
                let mut again = create("Harbour", &everyone);
                again["groupNameAt"] = now.into();
                again
            },
            3_000,
        );
        let last = [by(hand.clone(), 4_000), by(gone.clone(), 5_000)];
        if !admin_last {
            events.extend(last.clone());
        }
        let first = hears(&mut world, "anna", &events);
        let second = world.device("anna");
        world.settle();
        if admin_last {
            for event in last {
                world.deliver(event);
                world.settle();
            }
        }
        world.wait(600_000);
        let sent = controls_to(&world, "anna", "group_info_update");
        for device in [first, second] {
            let (name, admin, _) = face(&world, device, &group).unwrap();
            assert_eq!((&*name, admin), ("Quay", id("anna")), "{admin_last}");
        }
        world.restart(second);
        world.wait(600_000);
        let again = controls_to(&world, "anna", "group_info_update");
        assert_eq!((sent, again), (2, 2), "{admin_last}");
    }
}

/// The old words of an edited message are gone at once, from every table. Ben has an older text of Carl,
/// given once or twice, by one admin or by two, in sight or not. Carl edits it, or the admin gives it edited.
/// It is the same in every order and after a restart.
#[test]
fn grp_043_044_msg_100_old_words_stay_nowhere() {
    let (group, now) = (own_id("anna"), World::new().now());
    let by = |who: &str, what: Value, at: u64| control(who, "ben", &group, what, now + at);
    let own = text("carl", "ben", &group, "First", now + 3_500);
    let number = unwrap_nip17(&own, &keys("ben")).unwrap().id;
    let gives = |words: &str, edited: Option<u64>| {
        let mut all = history("ben", &[(&number, "carl", now + 3_500, words)]);
        let edited = edited.map(|at| now + at);
        let words = json!({"type": "text", "content": words, "timestamp": now + 3_500,
            "editedAt": edited});
        all["historyItems"][0]["payload"] = words.to_string().into();
        all
    };
    let edit = |who: &str, words: &str, at: u64| {
        let what = json!({"type": "group_edit_message", "targetEventId": number, "newText": words});
        by(who, what, at)
    };
    let new = edit("carl", "New", 20_000);
    let hand = by("anna", handed("anna", "dora", &group, now + 7_000), 7_000);
    let one = by("anna", gives("First", None), 5_000);
    let again = by("anna", gives("First", None), 6_000);
    let next = by("dora", gives("First", None), 8_000);
    let given = by("anna", gives("New", Some(5_500)), 6_500);
    let after = by("dora", gives("New", Some(7_500)), 8_000);
    let back = by("anna", added("carl"), 3_000);
    let middle = edit("carl", "First, edited", 4_500);
    for (is_out, events) in [
        (false, vec![&one, &new]),
        (false, vec![&one, &again, &new]),
        (false, vec![&one, &hand, &next, &new]),
        (false, vec![&one, &given]),
        (false, vec![&one, &again, &hand, &after]),
        (false, vec![&one, &middle, &given]),
        (true, vec![&one, &new, &back]),
        (true, vec![&one, &again, &new, &back]),
        (true, vec![&own, &new, &back]),
        (true, vec![&one, &given, &back]),
    ] {
        let events: Vec<Event> = events.into_iter().cloned().collect();
        for (n, order) in orders(&events).into_iter().enumerate() {
            let mut world = World::new();
            world.sleep(60_000);
            let everyone = ["anna", "ben", "carl", "dora"];
            let mut start = vec![by("anna", create("Harbour", &everyone), 0)];
            if is_out {
                start.push(by("anna", removed("carl"), 1_000));
                start.push(by("anna", added("carl"), 15_000));
            }
            let ben = hears(&mut world, "ben", &start);
            let mut heard = Vec::new();
            for event in order {
                heard.push(event.clone());
                let has = |one: &Event| heard.contains(one);
                let is_edited = has(&new) || has(&given) || has(&after) && has(&hand);
                world.deliver(event);
                world.settle();
                if is_edited {
                    // Only the writer can say that their own edit is old.
                    let waits: &[&str] = if has(&middle) { &["early"] } else { &[] };
                    assert_eq!(world.tables_with(ben, "First"), waits, "{is_out}, {n}");
                }
                if n % 2 == 1 {
                    world.restart(ben);
                }
            }
            assert_eq!(world.stored(ben, &group), ["New"], "{is_out}, {n}");
        }
    }
    // What the writer sent takes no words of the admin. And no copy takes them from who was not admin.
    let false_one = by("anna", gives("False", Some(7_900)), 8_000);
    let out = by("anna", removed("carl"), 1_000);
    let later = by("anna", added("carl"), 15_000);
    for (events, expected) in [
        ([&own, &out, &later, &given, &back], "First"),
        ([&own, &out, &later, &new, &back], "New"),
        ([&out, &later, &false_one, &hand, &one], "First"),
    ] {
        let mut world = World::new();
        world.sleep(60_000);
        let everyone = ["anna", "ben", "carl", "dora"];
        let start = [by("anna", create("Harbour", &everyone), 0)];
        let ben = hears(&mut world, "ben", &start);
        for event in events {
            world.deliver(event.clone());
            world.settle();
            let is_old = *event == new && !world.tables_with(ben, "First").is_empty();
            assert!(!is_old, "the old words are still there");
        }
        world.deliver(back.clone());
        world.settle();
        assert_eq!(world.stored(ben, &group), [expected]);
    }
    // By somebody else, too late, and for another chat.
    let other = json!({"type": "group_edit_message", "targetEventId": number, "newText": "False"});
    for false_one in [
        edit("dora", "False", 20_000),
        edit("carl", "False", 3_500 + 48 * 3_600_000 + 1),
        by_hand(
            "carl",
            "ben",
            &other.to_string(),
            &[&["control", "true"]],
            now + 20_000,
        ),
    ] {
        let mut world = World::new();
        world.sleep(60_000);
        let start = [
            by(
                "anna",
                create("Harbour", &["anna", "ben", "carl", "dora"]),
                0,
            ),
            by("anna", removed("carl"), 1_000),
            by("anna", added("carl"), 15_000),
            one.clone(),
        ];
        let ben = hears(&mut world, "ben", &start);
        world.wait(49 * 3_600_000);
        world.deliver(false_one);
        world.deliver(again.clone());
        world.settle();
        world.deliver(back.clone());
        world.settle();
        assert_eq!(world.stored(ben, &group), ["First"]);
    }
}

/// Anna, the admin, deletes a text of Carl for everyone, hands over to Dora, and deletes it once more
/// from a device that has not heard of that. What she did as the admin counts, in every order.
#[test]
fn grp_044_del_082_a_later_delete_takes_nothing_from_one_that_counts() {
    let (group, now) = (own_id("anna"), World::new().now());
    let by = |what: Value, at: u64| control("anna", "ben", &group, what, now + at);
    let own = text("carl", "ben", &group, "First", now + 3_500);
    let number = unwrap_nip17(&own, &keys("ben")).unwrap().id;
    let deletes = || json!({"type": "group_delete_message", "eventIds": [number]});
    let hand = handed("anna", "dora", &group, now + 7_000);
    for (first, expected) in [(6_000, 0), (7_500, 1)] {
        let events = [
            own.clone(),
            by(deletes(), first),
            by(deletes(), 8_000),
            by(hand.clone(), 7_000),
        ];
        for (n, order) in orders(&events).into_iter().enumerate() {
            let mut world = World::new();
            world.sleep(60_000);
            let everyone = ["anna", "ben", "carl", "dora"];
            let start = [by(create("Harbour", &everyone), 0)];
            let ben = hears(&mut world, "ben", &start);
            for event in &order {
                world.deliver(event.clone());
                world.settle();
            }
            let place = |event: &Event| order.iter().position(|one| one == event).unwrap();
            // Who hears of a delete before the hand-over has lost the text (../../README.md).
            let is_lost = place(&own) < place(&events[3])
                && place(&events[1]).min(place(&events[2])) < place(&events[3]);
            let left = world.stored(ben, &group).len();
            if expected == 0 || !is_lost {
                assert_eq!(left, expected, "{first}, order {n}");
            }
        }
    }
}

/// Anna adds Dora, deletes the group, and hands over to Ben from a device that knows of neither. So that
/// delete counts for nothing, and Ben invites again who had lost the group by it. He hears only after
/// that, or before it, that Dora was there too: then she is invited as well, and nobody twice.
#[test]
fn grp_046_who_was_there_by_late_news_is_invited_again_too() {
    let (group, now) = (own_id("anna"), World::new().now());
    let first = ["anna", "ben", "carl"];
    let with_dora = ["anna", "ben", "carl", "dora"];
    let to = |to: &str, what: Value, at: u64| control("anna", to, &group, what, now + at);
    let end = json!({"type": "group_delete"});
    let events = [
        to("ben", end.clone(), 3_000),
        to("ben", handed("anna", "ben", &group, now + 4_000), 4_000),
        to("ben", added("dora"), 2_000),
    ];
    let place = |order: &[Event], n: usize| order.iter().position(|one| *one == events[n]);
    // If Ben hears of the delete before the hand-over, he has lost the group himself (../../README.md).
    let mut all = orders(&events);
    all.retain(|order| place(order, 1) < place(order, 0));
    for (n, order) in all.into_iter().enumerate() {
        let mut world = World::new();
        world.sleep(60_000);
        let start = [to("ben", create("Harbour", &first), 0)];
        let ben = hears(&mut world, "ben", &start);
        let start = [
            to("dora", create("Harbour", &with_dora), 2_000),
            to("dora", end.clone(), 3_000),
        ];
        let dora = hears(&mut world, "dora", &start);
        assert!(world.chat(dora, &group).is_none());
        for event in order {
            world.deliver(event);
            world.settle();
            if n % 2 == 0 {
                world.restart(ben);
            }
        }
        world.wait(600_000);
        let there = faced("Harbour", "ben", &with_dora);
        for device in [ben, dora] {
            assert_eq!(face(&world, device, &group), there, "order {n}");
        }
        assert_eq!(controls_to(&world, "dora", "group_create"), 2, "order {n}");
        assert_eq!(controls_to(&world, "carl", "group_create"), 1, "order {n}");
    }
}

/// Carl edits his text, and Ben hears that before the text. The admin sends it on with other words and a
/// later edit time. What came from Carl takes only what Carl said, in every order. Who has the text
/// only from the admin sees what the admin says. It is the same for a text from before Ben was invited.
#[test]
fn grp_044_msg_100_an_edit_that_waits_takes_no_words_of_the_admin() {
    let (group, now) = (own_id("anna"), World::new().now());
    let by = |who: &str, what: Value, at: u64| control(who, "ben", &group, what, now + at);
    let own = text("carl", "ben", &group, "First", now + 3_500);
    let number = unwrap_nip17(&own, &keys("ben")).unwrap().id;
    let gives = |words: &str, edited: u64| {
        let mut all = history("ben", &[(&number, "carl", now + 3_500, words)]);
        let words = json!({"type": "text", "content": words, "timestamp": now + 3_500,
            "editedAt": now + edited});
        all["historyItems"][0]["payload"] = words.to_string().into();
        by("anna", all, 22_000)
    };
    let edit = |words: &str, at: u64| {
        let what = json!({"type": "group_edit_message", "targetEventId": number, "newText": words});
        by("carl", what, at)
    };
    let (mine, again) = (edit("Mine", 20_000), edit("Mine again", 20_500));
    let (other, older) = (gives("Other", 21_000), gives("Other", 19_000));
    let same = gives("Mine again", 20_500);
    for (events, expected, invited) in [
        (vec![&mine, &other, &own], "Mine", 10_000),
        (vec![&mine, &again, &other, &own], "Mine again", 10_000),
        (vec![&mine, &other, &own], "Mine", 0),
        (vec![&mine, &again, &other, &own], "Mine again", 0),
        (vec![&mine, &older, &own], "Mine", 0),
        (vec![&other, &own], "First", 0),
        (vec![&mine, &other], "Other", 0),
        (vec![&mine, &older], "Mine", 0),
        (vec![&mine, &same, &own], "Mine", 0),
    ] {
        let events: Vec<Event> = events.into_iter().cloned().collect();
        for (n, order) in orders(&events).into_iter().enumerate() {
            let mut world = World::new();
            world.sleep(60_000);
            let everyone = ["anna", "ben", "carl", "dora"];
            let start = [by("anna", create("Harbour", &everyone), invited)];
            let ben = hears(&mut world, "ben", &start);
            for event in order {
                world.deliver(event);
                world.settle();
                if n % 2 == 1 {
                    world.restart(ben);
                }
            }
            let when = format!("{} events, {expected}, {invited}, order {n}", events.len());
            assert_eq!(world.stored(ben, &group), [expected], "{when}");
        }
    }
}

/// Ben was invited after Carl wrote, and has the text from the admin as Carl had changed it. Carl
/// changes it once more: the words from before that are in no table. And what somebody says who was not
/// admin any more is not in the writer's own copy. But if Ben hears of the hand-over only after that copy, it
/// has the false words until Carl changes it: the first ones are gone (README.md).
#[test]
fn grp_043_044_msg_100_old_and_false_words_of_the_admin_stay_nowhere() {
    let (group, now) = (own_id("anna"), World::new().now());
    let by = |who: &str, what: Value, at: u64| control(who, "ben", &group, what, now + at);
    let own = text("carl", "ben", &group, "First", now + 3_500);
    let number = unwrap_nip17(&own, &keys("ben")).unwrap().id;
    let gives = |words: &str, edited: u64, at: u64| {
        let mut all = history("ben", &[(&number, "carl", now + 3_500, words)]);
        let words = json!({"type": "text", "content": words, "timestamp": now + 3_500,
            "editedAt": now + edited});
        all["historyItems"][0]["payload"] = words.to_string().into();
        by("anna", all, at)
    };
    let edit = |words: &str, at: u64| {
        let what = json!({"type": "group_edit_message", "targetEventId": number, "newText": words});
        by("carl", what, at)
    };
    // The same in another envelope.
    let (mut random, to) = (StdRng::seed_from_u64(1), keys("ben").public_key());
    let first = unwrap_nip17(&own, &keys("ben")).unwrap();
    let twice = envelope(&mut random, &first, &keys("carl"), &to, now + 3_500).unwrap();
    let once = gives("Oldword", 5_000, 11_000);
    let (new, newer) = (edit("New", 20_000), edit("Newer", 25_000));
    let hand = by("anna", handed("anna", "dora", &group, now + 12_000), 12_000);
    let wrong = gives("Falseword", 5_500, 13_000);
    // The admin does not say that Carl changed it.
    let plain = history("ben", &[(&number, "carl", now + 3_500, "Falseword")]);
    let plain = by("anna", plain, 11_000);
    for (events, expected, gone) in [
        (vec![&once, &own], "Oldword", "First"),
        (vec![&once, &new], "New", "Oldword"),
        (vec![&once, &new, &newer], "Newer", "Oldword"),
        (vec![&once, &new, &own], "New", "Oldword"),
        (vec![&plain, &own], "First", "Falseword"),
        (vec![&wrong, &hand, &own], "First", "Falseword"),
        (vec![&wrong, &hand, &own, &new], "New", "Falseword"),
        (vec![&once, &own, &twice, &new], "New", "Oldword"),
    ] {
        let events: Vec<Event> = events.into_iter().cloned().collect();
        for (n, order) in orders(&events).into_iter().enumerate() {
            let place = |event: &Event| order.iter().position(|one| one.id == event.id);
            let is_late = place(&wrong) < place(&own) && place(&own) < place(&hand);
            let (expected, gone) = if is_late && expected == "First" {
                ("Falseword", "First")
            } else {
                (expected, gone)
            };
            if expected == "Oldword" && place(&own) < place(&once) {
                continue;
            }
            for restarts in [false, true] {
                let mut world = World::new();
                world.sleep(60_000);
                let everyone = ["anna", "ben", "carl", "dora"];
                let start = [by("anna", create("Harbour", &everyone), 10_000)];
                let ben = hears(&mut world, "ben", &start);
                for event in &order {
                    world.deliver(event.clone());
                    world.settle();
                    if restarts {
                        world.restart(ben);
                    }
                }
                let when = format!("{expected}, order {n}, restarts {restarts}");
                assert_eq!(world.stored(ben, &group), [expected], "{when}");
                let tables = world.tables_with(ben, gone);
                assert!(tables.is_empty(), "{when}: {gone} in {tables:?}");
            }
        }
    }
}

/// Ben knows that Carl was taken out, and then hears that he was taken out himself before that. The
/// next invitation says when Carl was back: what Carl wrote from then on counts, and not what Carl wrote
/// in between. Nobody was back later than the invitation, whatever it says.
#[test]
fn grp_044_045_who_was_back_before_our_invitation_counts_from_then() {
    let (group, now) = (own_id("anna"), World::new().now());
    let by = |who: &str, what: Value, at: u64| control(who, "ben", &group, what, now + at);
    let says = |words: &str, at: u64| text("carl", "ben", &group, words, now + at);
    let all = ["anna", "ben", "carl"];
    for (added_at, expected) in [(3_000, &["back", "new"][..]), (99_000, &["new"])] {
        let mut again = create("Harbour", &all);
        again["addedAt"] =
            json!({ id("anna"): now, id("ben"): now + 9_000, id("carl"): now + added_at });
        let events = [
            says("between", 2_500),
            says("back", 4_000),
            says("new", 10_000),
            by("anna", again, 9_000),
        ];
        for (n, order) in orders(&events).into_iter().enumerate() {
            let mut world = World::new();
            world.sleep(60_000);
            let start = [
                by("anna", create("Harbour", &all), 0),
                by("anna", removed("carl"), 2_000),
                by("anna", removed("ben"), 1_000),
            ];
            let ben = hears(&mut world, "ben", &start);
            for event in order {
                world.deliver(event);
                world.settle();
                if n % 2 == 1 {
                    world.restart(ben);
                }
            }
            assert_eq!(world.stored(ben, &group), expected, "{added_at}, order {n}");
        }
    }
}

/// The same with Dora, who left and was added again, and whom a signature made the admin after that. The
/// list may have the date of her first time, or none: then she is back from the signature on, and
/// not only from a later one or from the invitation.
#[test]
fn grp_044_045_046_who_was_back_by_a_signature_counts_from_then() {
    let (group, now) = (own_id("anna"), World::new().now());
    let by = |who: &str, what: Value, at: u64| control(who, "ben", &group, what, now + at);
    let says = |words: &str, at: u64| text("dora", "ben", &group, words, now + at);
    let all = ["anna", "ben", "carl", "dora"];
    let first = handed("anna", "dora", &group, now + 5_000);
    let second = handed_on(&first, "dora", "carl", &group, now + 7_000);
    let one = vec![&first["proof"]];
    let both = vec![&first["proof"], &second["proof"]];
    for (inviter, proofs) in [("dora", &one), ("carl", &both)] {
        for (added_at, from) in [(Some(0), 5), (Some(3_000), 3), (Some(99_000), 5), (None, 5)] {
            let mut again = create("Harbour", &all);
            again["adminProofs"] = json!(proofs);
            again["addedAt"] = json!({ id("anna"): now, id("ben"): now + 9_000, id("carl"): now });
            if let Some(at) = added_at {
                again["addedAt"][id("dora")] = json!(now + at);
            }
            let events = [
                says("between", 2_500),
                says("four", 4_000),
                says("six", 6_000),
                says("ten", 10_000),
                by(inviter, again, 9_000),
            ];
            let expected: &[&str] = match (inviter, from) {
                // Dora signed something after that, so the leaving counts for nothing.
                ("carl", _) => &["between", "four", "six", "ten"],
                (_, 3) => &["four", "six", "ten"],
                _ => &["six", "ten"],
            };
            for (n, order) in some_orders(&events).into_iter().enumerate() {
                let mut world = World::new();
                world.sleep(60_000);
                let start = [
                    by("anna", create("Harbour", &all), 0),
                    by("dora", json!({"type": "group_leave"}), 2_000),
                    by("anna", removed("ben"), 1_000),
                ];
                let ben = hears(&mut world, "ben", &start);
                for event in order {
                    world.deliver(event);
                    world.settle();
                    if n % 2 == 1 {
                        world.restart(ben);
                        world.settle();
                    }
                }
                let when = format!("{inviter} {added_at:?} order {n}");
                assert_eq!(
                    face(&world, ben, &group),
                    faced("Harbour", inviter, &all),
                    "{when}"
                );
                assert_eq!(world.stored(ben, &group), expected, "{when}");
            }
        }
    }
}

/// Dora left, a signature made her the admin again, and she gave the group to Ben. His list is without
/// her, or he takes her out. Then he invites all once more: what she wrote in between counts for nothing,
/// and neither her older signature nor an older date changes that.
#[test]
fn grp_044_045_046_who_was_dropped_by_a_list_was_out_until_the_next() {
    let (group, now) = (own_id("anna"), World::new().now());
    let by = |who: &str, what: Value, at: u64| control(who, "carl", &group, what, now + at);
    let says = |words: &str, at: u64| text("dora", "carl", &group, words, now + at);
    let all = ["anna", "ben", "carl", "dora"];
    let first = handed("anna", "dora", &group, now + 3_000);
    let second = handed_on(&first, "dora", "ben", &group, now + 5_000);
    let list = |who: &[&str], proofs: &[&Value], dora: Option<u64>| {
        let mut list = create("Harbour", who);
        list["adminProofs"] = json!(proofs);
        list["addedAt"] = json!({ id("anna"): now, id("ben"): now, id("carl"): now });
        if let Some(at) = dora {
            list["addedAt"][id("dora")] = json!(now + at);
        }
        list
    };
    let (one, two) = (
        &[&first["proof"]][..],
        &[&first["proof"], &second["proof"]][..],
    );
    let without = by("ben", list(&all[..3], two, None), 6_000);
    let hers = by("dora", list(&all, one, None), 3_500);
    let signed = [
        by("anna", first.clone(), 3_000),
        by("dora", second.clone(), 5_000),
    ];
    let taken = by("ben", removed("dora"), 6_000);
    for (name, went) in [
        ("list", vec![hers.clone(), without.clone()]),
        ("not heard", vec![without.clone()]),
        ("removed", [&signed[..], &[hers, taken.clone()]].concat()),
        ("both", [&signed[..], &[without, taken]].concat()),
    ] {
        for added_at in [None, Some(0), Some(9_000)] {
            // Who was taken out is not back by a list with the date of before.
            if added_at == Some(0) && matches!(name, "removed" | "both") {
                continue;
            }
            let mut events = vec![
                says("four", 4_000),
                says("seven", 7_000),
                says("ten", 10_000),
                by("ben", list(&all, two, added_at), 9_000),
            ];
            events.extend(went.clone());
            for (n, order) in some_orders(&events).into_iter().take(20).enumerate() {
                let mut world = World::new();
                world.sleep(60_000);
                let start = [
                    by("anna", create("Harbour", &all), 0),
                    by("dora", json!({"type": "group_leave"}), 2_000),
                ];
                let carl = hears(&mut world, "carl", &start);
                for event in order {
                    world.deliver(event);
                    world.settle();
                    if n % 2 == 1 {
                        world.restart(carl);
                        world.settle();
                    }
                }
                let when = format!("{name} {added_at:?} order {n}");
                assert_eq!(
                    face(&world, carl, &group),
                    faced("Harbour", "ben", &all),
                    "{when}"
                );
                assert_eq!(world.stored(carl, &group), ["four", "ten"], "{when}");
            }
        }
    }
}

/// Carl never hears the hand-overs, only Ben's list of 9 with their signatures. It proves who was
/// admin when, so what Ben changed at 6 counts, and nothing by who was not admin then.
#[test]
fn grp_045_046_a_list_proves_who_could_remove_somebody_before_it() {
    let (group, now) = (own_id("anna"), World::new().now());
    let by = |who: &str, what: Value, at: u64| control(who, "carl", &group, what, now + at);
    let says = |who: &str, words: &str, at: u64| text(who, "carl", &group, words, now + at);
    let all = ["anna", "ben", "carl", "dora", "erik"];
    let first = handed("anna", "dora", &group, now + 3_000);
    let second = handed_on(&first, "dora", "ben", &group, now + 5_000);
    let list = |who: &[&str], proofs: &[&Value]| {
        let mut list = create("Harbour", who);
        list["adminProofs"] = json!(proofs);
        list
    };
    let two = &[&first["proof"], &second["proof"]][..];
    let hers = by("dora", list(&all, &two[..1]), 3_500);
    for who in ["dora", "erik"] {
        let without: Vec<&str> = all.into_iter().filter(|one| *one != who).collect();
        for (name, went, is_out, is_back) in [
            ("ben", vec![by("ben", removed(who), 6_000)], true, true),
            (
                "ben, not back",
                vec![by("ben", removed(who), 6_000)],
                true,
                false,
            ),
            (
                "hers",
                vec![by("ben", removed(who), 6_000), hers.clone()],
                true,
                true,
            ),
            (
                "ben too early",
                vec![by("ben", removed(who), 4_000)],
                false,
                true,
            ),
            (
                "anna too late",
                vec![by("anna", removed(who), 6_000)],
                false,
                true,
            ),
            (
                "dora too late",
                vec![by("dora", removed("erik"), 6_000)],
                false,
                true,
            ),
        ] {
            let there = if is_back { &all[..] } else { &without };
            let mut events = vec![
                says(who, "two", 2_000),
                says(who, "seven", 7_000),
                by("ben", list(there, two), 9_000),
            ];
            let mut wanted = vec!["two", "seven"];
            if is_out {
                wanted.pop();
            }
            if is_back {
                events.push(says(who, "ten", 10_000));
                wanted.push("ten");
            }
            events.extend(went);
            for (n, order) in some_orders(&events).into_iter().take(12).enumerate() {
                let mut world = World::new();
                world.sleep(60_000);
                let start = [by("anna", create("Harbour", &all), 0)];
                let carl = hears(&mut world, "carl", &start);
                for event in order {
                    world.deliver(event);
                    world.settle();
                    if n % 2 == 1 {
                        world.restart(carl);
                        world.settle();
                    }
                }
                let when = format!("{who}, {name}, order {n}");
                let is_so = faced("Harbour", "ben", there);
                assert_eq!(face(&world, carl, &group), is_so, "{when}");
                assert_eq!(world.stored(carl, &group), wanted, "{when}");
            }
        }
    }
}

/// Ben did not know yet that Dora had been added when he invited Carl. He tells it after that, with the
/// date of then: Dora is in the group.
#[test]
fn grp_046_048_who_was_missing_in_a_list_is_in_by_older_news() {
    let (group, now) = (own_id("anna"), World::new().now());
    let by = |who: &str, what: Value, at: u64| control(who, "carl", &group, what, now + at);
    let first = handed("anna", "ben", &group, now + 5_000);
    let mut list = create("Harbour", &["anna", "ben", "carl"]);
    list["adminProofs"] = json!([first["proof"]]);
    list["addedAt"] = json!({ id("anna"): now, id("ben"): now, id("carl"): now + 6_000 });
    let mut told = added("dora");
    told["asOf"] = json!(now + 4_000);
    let all = ["anna", "ben", "carl", "dora"];
    for order in orders(&[by("ben", list, 6_000), by("ben", told, 8_000)]) {
        let mut world = World::new();
        world.sleep(60_000);
        let carl = hears(
            &mut world,
            "carl",
            &[by("anna", create("Harbour", &all), 0)],
        );
        for event in order {
            world.deliver(event);
            world.settle();
        }
        assert_eq!(face(&world, carl, &group), faced("Harbour", "ben", &all));
    }
}

/// Carl wrote something, and Ben has not confirmed it. Then Anna takes Ben out, adds him again and
/// makes Carl the admin. Ben does not have it any more, so Carl gives it to him.
#[test]
fn grp_043_046_the_new_admin_gives_what_they_wrote_before_somebody_was_back() {
    let group = own_id("anna");
    for in_between in [true, false] {
        for restarts in [false, true] {
            let mut world = World::new();
            world.sleep(60_000);
            let now = world.now();
            let by = |what: Value, at: u64| control("anna", "carl", &group, what, now + at);
            let all = ["anna", "ben", "carl"];
            let start = [by(create("Harbour", &all), 0)];
            let carl = hears(&mut world, "carl", &start);
            world.write(carl, &group, "mine");
            world.settle();
            world.wait(10_000);
            let at = world.now() - now;
            if in_between {
                world.deliver(by(removed("ben"), at));
                world.deliver(by(added("ben"), at + 2_000));
            }
            let over = handed("anna", "carl", &group, now + at + 4_000);
            world.wait(5_000);
            world.deliver(by(over, at + 4_000));
            world.settle();
            if restarts {
                world.restart(carl);
            }
            world.wait(60_000);
            let given = world.relays[0].events.iter().filter_map(|event| {
                let rumor = unwrap_nip17(event, &keys("ben")).ok()?;
                let is_given = rumor.content.contains("group_history_backfill");
                Some(is_given && rumor.content.contains("mine"))
            });
            let given = given.filter(|is| *is).count();
            assert_eq!(given, usize::from(in_between), "{in_between} {restarts}");
        }
    }
}

/// Anna handed over to Ben, and her other device does not know it: it deletes the group, and takes Carl
/// out again and again. Ten such changes are answered, and not one more. Who turns up late was there
/// when the group was deleted, and is invited too, however many they are.
#[test]
fn grp_046_ten_changes_are_answered_however_many_turn_up_late() {
    let (group, now) = (own_id("anna"), World::new().now());
    let to = |what: Value, at: u64| control("anna", "ben", &group, what, now + at);
    for (late, removals) in [(12, 1), (5, 9), (5, 10)] {
        let names: Vec<String> = (0..late).map(|n| format!("late {n}")).collect();
        let adds = (2_000..).zip(&names).map(|(at, who)| to(added(who), at));
        let takes = (0..removals).map(|n| to(removed("carl"), 5_000 + n * 100));
        let (adds, takes): (Vec<_>, Vec<_>) = (adds.collect(), takes.collect());
        let mut mixed = [&adds[..], &takes].concat();
        mixed.shuffle(&mut StdRng::seed_from_u64(1));
        let all = [
            [&adds[..], &takes].concat(),
            [&takes[..], &adds].concat(),
            mixed,
        ];
        for (n, order) in all.into_iter().enumerate() {
            let mut world = World::new();
            world.sleep(120_000);
            let start = [
                to(create("Harbour", &["anna", "ben", "carl"]), 0),
                to(handed("anna", "ben", &group, now + 4_000), 4_000),
                to(json!({"type": "group_delete"}), 3_000),
            ];
            let ben = hears(&mut world, "ben", &start);
            for event in order {
                world.deliver(event);
                // So that no invitation takes the place of one that still waits.
                world.wait(30_000);
                if n % 2 == 0 {
                    world.restart(ben);
                }
            }
            world.wait(600_000);
            let invited = |who: &str| controls_to(&world, who, "group_create");
            let when = format!("{late} late, {removals} removals, order {n}");
            // The delete is one of the ten.
            assert_eq!(invited("carl"), 10.min(1 + removals as usize), "{when}");
            for who in &names {
                assert_eq!(invited(who), 1, "{when}: {who}");
            }
        }
    }
}
