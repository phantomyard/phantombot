//! Every way to hear of a change of a group, for everybody who can hear it, in many orders
//! (GRP-040 to GRP-048, DEL-065). Anna made the group and hands over to Ben, who may hand over to
//! Dora. Emil is a member. Before the hand-over Fay comes, Carl goes, or the group gets a name.
use nostr::secp256k1::rand::{rngs::StdRng, seq::SliceRandom, SeedableRng};
use nostr::Event;
use serde_json::{json, Value};

use crate::groups::{create, face, faced, text};
use crate::members::{added, handed, handed_on, left, names, own_id, removed};
use crate::world::World;

const FIRST: [&str; 5] = ["anna", "ben", "carl", "dora", "emil"];

#[derive(Clone, Copy, Debug, PartialEq)]
enum News {
    Comes,
    /// With a signature or without.
    Leaves(bool),
    Removed,
    Named,
    /// Nothing but the hand-over itself.
    HandOver,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Way {
    Itself,
    /// By the admin after that.
    Once,
    /// And by the next one, who heard it from that one.
    Twice,
    /// The list, the name and the proofs in an invitation, and nothing else.
    Invited,
    /// What is signed, passed on by a member.
    Proof,
}

/// The change itself: who made it, and what it says. And what passes it on.
fn change(news: News, group: &str, at: u64) -> (&'static str, Value, Value) {
    let name = json!({"type": "group_info_update", "groupName": "Pier"});
    let leaves = |proof: Value| {
        let mut passed = removed("carl");
        let mut what = json!({"type": "group_leave"});
        if !proof.is_null() {
            (what["proof"], passed["proof"]) = (proof.clone(), proof);
        }
        ("carl", what, passed)
    };
    match news {
        News::Comes => ("anna", added("fay"), added("fay")),
        News::Removed => ("anna", removed("carl"), removed("carl")),
        News::Named => ("anna", name.clone(), name),
        News::Leaves(true) => leaves(left("carl", "anna", group, at)["proof"].clone()),
        News::Leaves(false) => leaves(Value::Null),
        News::HandOver => ("anna", Value::Null, Value::Null),
    }
}

/// What this reader gets, or nothing if they cannot hear it in this way.
fn events(news: News, way: Way, reader: &str, now: u64) -> Option<Vec<Event>> {
    let group = own_id("anna");
    let to = |by: &str, what: Value, others: &[&str], at: u64| {
        names(by, reader, &group, what, others, now + at)
    };
    let is_new = reader == "gus";
    let is_signed = matches!(news, News::Leaves(true) | News::HandOver);
    match (way, is_new) {
        // What is from before they came they hear from who invited them, and in no other way.
        (Way::Itself, true) | (Way::Invited, false) => return None,
        (Way::Proof, true) => return None,
        (Way::Proof, _) if !is_signed => return None,
        _ => {}
    }
    let first = handed("anna", "ben", &group, now + 4_000);
    let second = handed_on(&first, "ben", "dora", &group, now + 12_000);
    let signed = |of: &Value| json!({"type": "group_signed", "proof": of["proof"]});
    let (by, itself, mut passed) = change(news, &group, now + 2_000);
    let mut all = Vec::new();
    if is_new {
        // Ben may not have heard of it himself.
        let knows = way == Way::Invited;
        let mut list = FIRST.to_vec();
        list.push("gus");
        match news {
            News::Comes if knows => list.push("fay"),
            News::Leaves(_) | News::Removed if knows => list.retain(|who| *who != "carl"),
            _ => {}
        }
        let name = if knows && news == News::Named {
            "Pier"
        } else {
            "Harbour"
        };
        let mut whole = create(name, &list);
        whole["groupNameAt"] = json!(if name == "Pier" { now + 2_000 } else { now });
        whole["adminProofs"] = json!([first["proof"]]);
        all.push(to("ben", whole, &[], 6_000));
    } else {
        all.push(to("anna", create("Harbour", &FIRST), &FIRST, 0));
        all.push(match way {
            Way::Proof if news == News::HandOver => to("carl", signed(&first), &[], 9_000),
            _ => to("anna", first.clone(), &FIRST, 4_000),
        });
    }
    if way == Way::Twice {
        all.push(to("ben", second, &FIRST, 12_000));
    }
    if news != News::HandOver {
        passed["asOf"] = json!(now + 2_000);
        match way {
            Way::Itself => all.push(to(by, itself, &[], 2_000)),
            Way::Once => all.push(to("ben", passed, &[], 10_000)),
            Way::Twice => {
                if news == News::Removed || matches!(news, News::Leaves(_)) {
                    passed["saidAt"] = json!(now + 10_000);
                }
                all.push(to("dora", passed, &[], 14_000));
            }
            Way::Proof => all.push(to("emil", signed(&itself), &[], 9_000)),
            Way::Invited => {}
        }
    }
    if !is_new {
        // One from before it and one from after it, by who goes.
        all.push(text("carl", reader, &group, "before", now + 1_000));
        all.push(text("carl", reader, &group, "after", now + 3_000));
    }
    Some(all)
}

fn cell(news: News, way: Way, reader: &str) {
    let now = World::new().now();
    let Some(all) = events(news, way, reader, now) else {
        return;
    };
    let group = own_id("anna");
    let goes = matches!(news, News::Leaves(_) | News::Removed);
    let mut list = FIRST.to_vec();
    list.extend((reader == "gus").then_some("gus"));
    list.extend((news == News::Comes).then_some("fay"));
    list.retain(|who| !(goes && *who == "carl"));
    let name = if news == News::Named {
        "Pier"
    } else {
        "Harbour"
    };
    let admin = if way == Way::Twice { "dora" } else { "ben" };
    let about = goes && reader == "carl";
    let expected = faced(name, admin, &list).filter(|_| !about);
    let texts: &[&str] = match (reader, goes) {
        ("gus", _) => &[],
        _ if about => &[],
        (_, true) => &["before"],
        _ => &["before", "after"],
    };
    let mut random = StdRng::seed_from_u64(3);
    let mut order = all;
    for n in 0..12 {
        let mut world = World::new();
        world.sleep(40_000);
        let device = world.device(reader);
        for who in ["ben", "dora"].into_iter().filter(|who| *who != reader) {
            world.knows(device, who, None);
        }
        world.settle();
        for event in &order {
            world.deliver(event.clone());
            world.settle();
            if n % 2 == 1 {
                world.restart(device);
                world.settle();
            }
        }
        let context = format!("{news:?} {way:?} {reader} {n}");
        assert_eq!(face(&world, device, &group), expected, "{context}");
        assert_eq!(world.stored(device, &group), texts, "{context}");
        // The first was from the oldest to the newest, the second the other way.
        match n {
            0 => order.reverse(),
            _ => order.shuffle(&mut random),
        }
    }
}

fn every_way(news: News) {
    let ways = [Way::Itself, Way::Once, Way::Twice, Way::Invited, Way::Proof];
    // A member, the admin, the next one, who was admin, who is invited, and who goes.
    let readers = ["emil", "ben", "dora", "anna", "gus", "carl"];
    std::thread::scope(|scope| {
        for way in ways {
            scope.spawn(move || readers.iter().for_each(|reader| cell(news, way, reader)));
        }
    });
}

#[test]
fn grp_040_045_who_comes_is_heard_of_in_every_way() {
    every_way(News::Comes);
}

#[test]
fn grp_046_del_065_who_leaves_is_heard_of_in_every_way() {
    every_way(News::Leaves(true));
}

/// With today's app, which signs nothing.
#[test]
fn grp_046_del_065_who_leaves_without_a_signature_is_heard_of_in_every_way() {
    every_way(News::Leaves(false));
}

#[test]
fn grp_045_del_065_who_is_removed_is_heard_of_in_every_way() {
    every_way(News::Removed);
}

#[test]
fn grp_048_a_new_name_is_heard_of_in_every_way() {
    every_way(News::Named);
}

#[test]
fn grp_046_a_hand_over_is_heard_of_in_every_way() {
    every_way(News::HandOver);
}
