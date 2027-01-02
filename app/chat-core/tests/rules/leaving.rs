//! Who leaves a group before a relay takes what they still have to give (GRP-043, GRP-044). It goes
//! out after that, closed. Ben has made the group, and hands it over to Anna.
use nostr::Event;
use phantomyard_chat_core::store::Row;
use phantomyard_chat_core::Command;
use phantomyard_chat_protocol::crypto::unwrap_nip17;
use serde_json::{json, Value};

use crate::groups::face;
use crate::members::{names, orders, writes};
use crate::world::{id, keys, World};

const DAY: u64 = 24 * 3_600_000;

struct Pier {
    world: World,
    ben: usize,
    anna: usize,
    group: String,
    /// The ids of what Carl wrote: "first", "private" and "last".
    carls: Vec<String>,
    /// How many envelopes there were when the relay began to refuse.
    before: usize,
}

/// Everybody has what Carl wrote, and from then on the relay takes nothing. Ben takes Anna out and
/// invites her again. Carl does not know that she is back when he changes "first",
/// deletes "private" and writes "new". So that one she can only get from Ben.
fn pier() -> Pier {
    let mut world = World::new();
    let [ben, anna, carl] = ["ben", "anna", "carl"].map(|who| world.device(who));
    world.settle();
    let group = world.group(ben, "Pier", &["anna", "carl"]);
    world.wait(5_000);
    for words in ["first", "private", "last"] {
        world.write(carl, &group, words);
        world.wait(2_000);
    }
    let rows = world.sql(ben, "SELECT id FROM message ORDER BY written_at", &[]);
    let carls: Vec<String> = rows.iter().map(|row| row.text(0).unwrap().into()).collect();
    world.relays[0].refuses = true;
    let before = world.relays[0].events.len();
    let member = id("anna");
    let out = Command::RemoveMember {
        group: group.clone(),
        member: member.clone(),
    };
    let back = Command::AddMembers {
        group: group.clone(),
        members: vec![member],
    };
    for command in [out, back] {
        world.command(ben, command);
        world.wait(2_000);
    }
    let now = world.now();
    let edit = json!({"type": "group_edit_message", "targetEventId": carls[0],
        "newText": "changed"});
    let delete = json!({"type": "group_delete_message", "eventIds": [carls[1]]});
    for what in [edit, delete] {
        world.deliver(names("carl", "ben", &group, what, &["ben"], now));
    }
    world.deliver(writes("carl", "ben", &group, "new", &["ben"], now));
    world.wait(2_000);
    Pier {
        world,
        ben,
        anna,
        group,
        carls,
        before,
    }
}

impl Pier {
    fn hands_over(&mut self) {
        let (group, member) = (self.group.clone(), id("anna"));
        self.world
            .command(self.ben, Command::MakeAdmin { group, member });
        self.world.wait(2_000);
    }

    fn leaves(&mut self) {
        let group = self.group.clone();
        self.world.command(self.ben, Command::LeaveGroup { group });
        self.world.settle();
        assert!(self.world.chat(self.ben, &self.group).is_none());
        assert!(self.world.failures(self.ben).is_empty());
    }

    /// The envelopes that wait at Ben and are closed already, each with all its dates.
    fn closed(&mut self) -> Vec<Vec<Event>> {
        let all = "SELECT event FROM outgoing WHERE event ->> '$.sealed' IS NOT NULL";
        let rows = self.world.sql(self.ben, all, &[]);
        let dated = |row: &Row| {
            let mut event: Value = serde_json::from_str(row.text(0).unwrap()).unwrap();
            let sealed = event["sealed"].take();
            let with = |one: &Value| {
                let mut event = event.clone();
                (event["created_at"], event["id"], event["sig"]) =
                    (one[0].clone(), one[1].clone(), one[2].clone());
                serde_json::from_value(event).unwrap()
            };
            sealed.as_array().unwrap().iter().map(with).collect()
        };
        rows.iter().map(dated).collect()
    }

    fn relay_takes_it(&mut self) {
        self.world.relays[0].refuses = false;
        self.world.wait(1_500_000);
    }

    /// What Ben has sent to Anna since the relay refused it.
    fn since(&self) -> Vec<Event> {
        let is_bens = |event: &&Event| {
            unwrap_nip17(event, &keys("anna")).is_ok_and(|rumor| rumor.pubkey == id("ben"))
        };
        let events = self.world.relays[0].events[self.before..].iter();
        events.filter(is_bens).cloned().collect()
    }

    fn annas(&mut self) -> Vec<String> {
        self.world.stored(self.anna, &self.group)
    }
}

/// It was seeds 11640, 11813, 12160 and 12243 of the storm.
#[test]
fn grp_043_044_del_082_who_leaves_still_gives_what_waited_for_a_relay() {
    for restarts in [false, true] {
        let mut it = pier();
        it.hands_over();
        it.leaves();
        // Nothing of it can be read on this device any more, also not with the key of the account.
        let closed = it.closed();
        assert_eq!(closed.len(), 2, "the texts and the delete");
        for event in closed.iter().flatten() {
            assert!(unwrap_nip17(event, &keys("ben")).is_err());
            assert!(unwrap_nip17(event, &keys("anna")).is_ok());
        }
        for words in [
            "first",
            "changed",
            "private",
            "last",
            "new",
            &*it.carls[2].clone(),
        ] {
            let left = it.world.tables_with(it.ben, words);
            assert!(left.is_empty(), "{words}: {left:?}");
        }
        if restarts {
            it.world.restart(it.ben);
            it.world.settle();
        }
        it.relay_takes_it();
        assert_eq!(it.annas(), ["changed", "last", "new"]);
        let (_, admin, members) = face(&it.world, it.anna, &it.group).unwrap();
        assert!(admin == id("anna") && !members.contains(&id("ben")));
        let waits = it.world.sql(it.ben, "SELECT event FROM outgoing", &[]);
        assert!(waits.is_empty());
        let sent = it.world.relays[0].events.len();
        it.world.restart(it.ben);
        it.world.wait(DAY);
        assert_eq!(it.world.relays[0].events.len(), sent);
    }
}

/// The removal, the invitation, the hand-over, the leaving, the texts and the delete. If Anna hears any
/// of the others before she hears that she was out, she still has the one from Carl himself, and nobody but
/// he changes that (../../README.md).
#[test]
fn grp_043_044_what_who_left_still_gives_counts_in_every_order() {
    let mut it = pier();
    it.hands_over();
    it.leaves();
    it.relay_takes_it();
    let earlier: Vec<Event> = it.world.relays[0].events[..it.before].to_vec();
    let late = it.since();
    assert!(late.len() >= 6);
    for order in orders(&late) {
        let mut world = World::new();
        world.sleep(3_000_000);
        let anna = world.device("anna");
        world.settle();
        for event in earlier.iter().chain(&order) {
            world.deliver(event.clone());
            world.settle();
        }
        let place = |kind: &str| {
            let is = |event: &Event| {
                unwrap_nip17(event, &keys("anna"))
                    .unwrap()
                    .content
                    .contains(kind)
            };
            order.iter().position(is).unwrap()
        };
        let out = place("group_remove_member");
        let news = [
            "group_create",
            "group_admin_transfer",
            "group_history_backfill",
        ];
        let was_out = news.iter().all(|kind| out < place(kind));
        let first = if was_out { "changed" } else { "first" };
        assert_eq!(world.stored(anna, &it.group), [first, "last", "new"]);
    }
}

/// The other device hears everything but that Anna has nothing yet. When it hears that Ben left, it
/// stops, and the first one still gives all.
#[test]
fn grp_043_044_who_leaves_with_two_devices_gives_it_once_and_it_ends() {
    let mut it = pier();
    it.world.relays[0].refuses = false;
    it.world.relays[0].refuses_for = Some("anna".into());
    let other = it.world.device("ben");
    it.world.wait(60_000);
    let notes = |it: &mut Pier| it.world.sql(other, "SELECT 1 FROM older", &[]).len();
    assert!(notes(&mut it) > 0);
    it.hands_over();
    it.leaves();
    it.world.wait(60_000);
    assert!(it.world.chat(other, &it.group).is_none() && notes(&mut it) == 0);
    it.world.relays[0].refuses_for = None;
    it.world.wait(1_500_000);
    assert_eq!(it.annas()[1..], ["last", "new"]);
    let sent = it.world.relays[0].events.len();
    it.world.wait(DAY);
    assert_eq!(it.world.relays[0].events.len(), sent);
}

/// Who deletes the group wants it gone, and who is taken out has no say in it any more.
#[test]
fn grp_043_del_060_only_who_leaves_gives_something_then() {
    let mut it = pier();
    let group = it.group.clone();
    it.world.command(it.ben, Command::DeleteGroup { group });
    it.world.settle();
    assert!(it.world.chat(it.ben, &it.group).is_none() && it.closed().is_empty());

    let mut it = pier();
    it.hands_over();
    let (what, at) = (
        json!({"type": "group_remove_member", "targetPubkey": id("ben")}),
        it.world.now(),
    );
    it.world
        .deliver(names("anna", "ben", &it.group, what, &["ben"], at));
    it.world.settle();
    assert!(it.world.chat(it.ben, &it.group).is_none() && it.closed().is_empty());
}

/// Also if he deleted it only for himself.
#[test]
fn grp_043_del_080_what_was_deleted_before_the_leaving_is_not_given() {
    for for_everyone in [false, true] {
        let mut it = pier();
        let ids = vec![it.carls[2].clone()];
        it.world
            .command(it.ben, Command::DeleteMessages { ids, for_everyone });
        it.world.settle();
        it.hands_over();
        it.leaves();
        it.relay_takes_it();
        assert_eq!(it.annas(), ["changed", "new"]);
    }
}

/// The store does not say what there is to give.
#[test]
fn grp_043_nothing_holds_up_the_leaving() {
    let mut it = pier();
    it.hands_over();
    it.world.store_fails(it.ben, 1);
    it.leaves();
    assert!(it.closed().is_empty());
    it.relay_takes_it();
    let (_, _, members) = face(&it.world, it.anna, &it.group).unwrap();
    assert!(!members.contains(&id("ben")));
}

#[test]
fn grp_043_del_065_what_no_relay_takes_is_kept_for_a_month() {
    let mut it = pier();
    it.hands_over();
    it.leaves();
    for (days, waits) in [(0, true), (30, true), (2, false)] {
        it.world.sleep(days * DAY);
        it.world.restart(it.ben);
        it.world.settle();
        assert_eq!(!it.closed().is_empty(), waits, "{days}");
    }
}

/// Meanwhile Anna opens her app, which gets all that is there until then. When a relay takes what Ben
/// has, her app is closed, and after that she opens it again. It asks only for the dates of these days.
#[test]
fn grp_043_what_was_closed_arrives_as_long_as_it_is_kept() {
    for hours in [0, 24, 47, 52, 72, 24 * 10, 24 * 30] {
        for is_open in [true, false] {
            let mut it = pier();
            it.hands_over();
            it.leaves();
            it.world.sleep(hours * 3_600_000);
            it.world.restart(it.anna);
            it.world.restart(it.ben);
            it.world.wait(1_200_000);
            it.world.relays[0].announces_nothing = !is_open;
            it.world.relays[0].refuses = false;
            it.world.wait(3_000_000);
            // No relay is given a date that is still to come.
            let now = it.world.now() / 1000;
            let dates = it.world.relays[0].events.iter();
            assert!(dates
                .map(|event| event.created_at.as_secs())
                .all(|at| at <= now));
            it.world.relays[0].announces_nothing = false;
            it.world.restart(it.anna);
            it.world.wait(600_000);
            let case = format!("{hours} hours, {is_open}");
            assert_eq!(it.annas(), ["changed", "last", "new"], "{case}");
            assert!(it.closed().is_empty(), "{case}");
        }
    }
}

/// The relay says yes to the one of yesterday when the next one is on its way already. Anna may get both.
#[test]
fn grp_043_msg_020_a_late_yes_to_another_date_counts() {
    let mut it = pier();
    it.hands_over();
    it.leaves();
    let closed = it.closed();
    it.world.sleep(DAY - 600_000);
    it.world.restart(it.ben);
    it.world.relays[0].slow_yes_ms = 1_500_000;
    it.relay_takes_it();
    it.world.wait(300_000);
    let sent = it.since();
    for dates in closed {
        assert!(sent.contains(&dates[0]) && sent.contains(&dates[1]));
    }
    assert!(it.closed().is_empty());
    assert_eq!(it.annas(), ["changed", "last", "new"]);
}

/// Of two dates of one envelope the second says nothing new. And a clock that was put back has the first.
#[test]
fn grp_043_two_dates_of_one_envelope_are_one() {
    let mut it = pier();
    it.hands_over();
    it.leaves();
    let closed = it.closed();
    it.world.clock_is_off(it.ben, -3_600_000);
    it.world.restart(it.ben);
    it.relay_takes_it();
    let sent = it.since();
    for dates in &closed {
        assert!(sent.contains(&dates[0]) && !sent.contains(&dates[1]));
    }
    assert_eq!(it.annas(), ["changed", "last", "new"]);
    it.world.wait(2 * DAY);
    let count = it.world.relays[0].events.len();
    for dates in closed {
        it.world.deliver(dates[1].clone());
    }
    it.world.wait(1_500_000);
    assert_eq!(it.annas(), ["changed", "last", "new"]);
    assert_eq!(it.world.relays[0].events.len(), count + 2);
}
