//! What waits to be sent about a message that is out of sight, because its writer was not in
//! the group then, as far as we know (MSG-020, DEL-065).
use nostr::Event;
use phantomyard_chat_core::{Command, State};
use phantomyard_chat_protocol::crypto::unwrap_nip17;
use serde_json::{json, Value};

use crate::groups::{control, create, text};
use crate::members::{handed, history, inner, names, orders, own_id, removed};
use crate::world::{id, keys, World};

const ALL: [&str; 3] = ["anna", "ben", "dora"];
/// Longer than any wait between two attempts.
const LONG: u64 = 1_500_000;

/// A group of Anna with Dora's app, after four seconds.
struct Harbour {
    world: World,
    dora: usize,
    group: String,
    start: u64,
}

fn harbour() -> Harbour {
    let mut world = World::new();
    let dora = world.device("dora");
    world.settle();
    let (group, start) = (own_id("anna"), world.now());
    world.deliver(control(
        "anna",
        "dora",
        &group,
        create("Harbour", &ALL),
        start,
    ));
    world.wait(4_000);
    Harbour {
        world,
        dora,
        group,
        start,
    }
}

impl Harbour {
    fn news(&self, content: Value, at: u64) -> Event {
        control("anna", "dora", &self.group, content, self.start + at)
    }

    /// That `who` was out from 2 until 6 seconds, and that they came back at 3.
    fn was_out(&self, who: &str) -> [Event; 3] {
        [
            self.news(create("Harbour", &ALL), 6_000),
            self.news(removed(who), 2_000),
            self.news(create("Harbour", &ALL), 3_000),
        ]
    }

    fn hears(&mut self, event: &Event, restarts: bool) {
        self.world.deliver(event.clone());
        self.world.settle();
        if restarts {
            self.restart();
        }
    }

    fn restart(&mut self) {
        self.world.restart(self.dora);
        self.world.settle();
    }

    fn write(&mut self, text: &str) -> String {
        let chat = self.group.clone();
        self.world.write(self.dora, &chat, text);
        self.world.settle();
        let find = "SELECT id FROM message WHERE text = ?1";
        let rows = self.world.sql(self.dora, find, &[text]);
        rows[0].text(0).unwrap().to_owned()
    }

    fn command(&mut self, command: Command) {
        self.world.command(self.dora, command);
        self.world.settle();
    }

    fn try_again(&mut self, message: &str) {
        let id = message.into();
        self.command(Command::Retry { id });
    }

    fn refuses(&mut self, refuses: bool) {
        self.world.relays[0].refuses = refuses;
    }

    fn count(&mut self, rows: &'static str) -> usize {
        self.world.sql(self.dora, rows, &[]).len()
    }

    fn is_out_of_sight(&mut self) -> bool {
        self.count("SELECT 1 FROM outside") > 0
    }

    fn state(&mut self, message: &str) -> i64 {
        let state = "SELECT state FROM message WHERE id = ?1";
        let rows = self.world.sql(self.dora, state, &[message]);
        rows[0].integer(0).unwrap()
    }

    /// All that Dora sent: to whom, the id, and what it is.
    fn sent(&self) -> Vec<(&'static str, String, String)> {
        let mut all = Vec::new();
        for event in &self.world.relays[0].events {
            for who in ALL {
                let Ok(rumor) = unwrap_nip17(event, &keys(who)) else {
                    continue;
                };
                let content: Value = serde_json::from_str(&rumor.content).unwrap_or_default();
                let kind = content["type"].as_str().unwrap_or("receipt");
                if rumor.pubkey == id("dora") {
                    all.push((who, rumor.id, kind.to_owned()));
                }
            }
        }
        all.sort();
        all
    }

    /// Who has this message, each as often as it went out.
    fn readers(&self, message: &str) -> Vec<&'static str> {
        let sent = self.sent().into_iter();
        let mine = sent.filter(|(_, id, _)| id == message);
        mine.map(|(who, _, _)| who).collect()
    }

    /// How often each kind went out.
    fn kinds(&self) -> Vec<(String, usize)> {
        let mut kinds: Vec<String> = self.sent().into_iter().map(|(_, _, kind)| kind).collect();
        kinds.sort();
        let count = |group: &[String]| (group[0].clone(), group.len());
        kinds.chunk_by(|a, b| a == b).map(count).collect()
    }
}

/// Dora writes while she cannot send, or while Anna does not get it. Later she hears that
/// she was out of the group at that time, and then that she was not.
#[test]
fn msg_020_del_065_what_is_out_of_sight_is_not_sent_until_it_counts() {
    let first = harbour().was_out("dora");
    for (refused, before) in [(None, &[][..]), (Some("anna"), &["ben", "dora"])] {
        for (order, restarts) in orders(&first)
            .into_iter()
            .flat_map(|order| [(order.clone(), false), (order, true)])
        {
            let mut it = harbour();
            it.refuses(refused.is_none());
            it.world.relays[0].refuses_for = refused.map(str::to_owned);
            let message = it.write("hello");
            let mut was_hidden = false;
            for event in &order {
                it.hears(event, restarts);
                if it.is_out_of_sight() {
                    was_hidden = true;
                    it.refuses(false);
                    it.world.relays[0].refuses_for = None;
                    it.world.wait(LONG);
                    assert_eq!(it.readers(&message), before);
                    it.try_again(&message);
                    it.world.wait(LONG);
                    assert_eq!(it.readers(&message), before);
                }
            }
            it.refuses(false);
            it.world.relays[0].refuses_for = None;
            it.world.wait(LONG);
            // Who hears first that she was removed has no group until she is invited.
            let group_went = order[0].id == first[1].id;
            assert_eq!(was_hidden, group_went || order[2].id == first[2].id);
            assert_eq!(it.readers(&message), ALL);
            assert_eq!(it.state(&message), State::Sent as i64);
            assert_eq!(it.count("SELECT 1 FROM outgoing"), 0);
        }
    }
}

/// A message that had failed comes back as that, and goes out with "try again".
#[test]
fn msg_020_del_065_what_had_failed_waits_for_try_again() {
    for restarts in [false, true] {
        let mut it = harbour();
        it.refuses(true);
        let message = it.write("hello");
        it.world.wait(26 * 3_600_000);
        assert_eq!(it.state(&message), State::Failed as i64);
        it.refuses(false);
        let [again, out, back] = it.was_out("dora");
        it.hears(&again, restarts);
        it.hears(&out, restarts);
        it.try_again(&message);
        it.world.wait(LONG);
        it.hears(&back, restarts);
        it.world.wait(LONG);
        assert!(it.readers(&message).is_empty());
        assert_eq!(it.state(&message), State::Failed as i64);
        it.try_again(&message);
        it.world.wait(LONG);
        assert_eq!(it.readers(&message), ALL);
        assert_eq!(it.state(&message), State::Sent as i64);
    }
}

/// An edit, reactions and a receipt wait with their message. A delete for everyone does not:
/// others may have what it deletes.
#[test]
fn msg_020_del_065_all_about_it_waits_too_but_no_delete() {
    let first = harbour();
    let [again, dora_out, back] = first.was_out("dora");
    let [_, ben_out, _] = first.was_out("ben");
    for order in orders(&[again, dora_out.clone(), ben_out.clone(), back.clone()]) {
        // Otherwise she has no group any more, or Ben is out of it and gets nothing.
        if [dora_out.id, ben_out.id].contains(&order[0].id) {
            continue;
        }
        let mut it = harbour();
        let (mine, other) = (it.write("mine"), it.write("other"));
        it.refuses(true);
        let bens = text("ben", "dora", &it.group, "from Ben", it.start + 4_000);
        it.hears(&bens, false);
        for id in [&mine, &inner(&bens)] {
            let (id, emoji) = (id.clone(), "👍".into());
            it.command(Command::React {
                id,
                emoji,
                on: true,
            });
        }
        it.command(Command::Edit {
            id: mine,
            text: "changed".into(),
        });
        it.command(Command::DeleteMessages {
            ids: vec![other],
            for_everyone: true,
        });
        let text = ("text".to_owned(), 6);
        let delete = ("group_delete_message".to_owned(), 3);
        assert_eq!(it.kinds(), std::slice::from_ref(&text));
        let (last, before) = order.split_last().unwrap();
        for event in before {
            it.hears(event, true);
        }
        if last.id == back.id {
            it.refuses(false);
            it.world.wait(LONG);
            assert_eq!(it.kinds(), [delete.clone(), text.clone()]);
        }
        it.hears(last, false);
        it.refuses(false);
        it.world.wait(LONG);
        let edit = ("group_edit_message".to_owned(), 3);
        let react = ("group_reaction".to_owned(), 6);
        let receipt = ("receipt".to_owned(), 1);
        assert_eq!(it.kinds(), [delete, edit, react, receipt, text]);
        assert_eq!(it.count("SELECT 1 FROM outgoing"), 0);
    }
}

/// A relay says yes just while the message goes out of sight.
#[test]
fn msg_020_del_065_a_late_yes_counts_out_of_sight_too() {
    for steps in 0..5 {
        let mut it = harbour();
        it.world.relays[0].slow_yes_ms = 3_000;
        let message = it.write("hello");
        let [again, out, back] = it.was_out("dora");
        it.hears(&again, false);
        it.world.store_is_stuck(it.dora, true);
        it.world.deliver(out);
        it.world.settle();
        for _ in 0..steps {
            if it.world.is_storing(it.dora) {
                it.world.step_store(it.dora);
                it.world.settle();
            }
        }
        it.world.wait(4_000);
        it.world.store_is_stuck(it.dora, false);
        it.world.settle();
        assert!(it.is_out_of_sight());
        it.restart();
        it.hears(&back, false);
        it.world.wait(LONG);
        assert_eq!(it.state(&message), State::Sent as i64, "{steps}");
        assert_eq!(it.count("SELECT 1 FROM outgoing"), 0);
    }
}

/// Ben has not got it, and leaves while it is out of sight. Anna has confirmed it.
#[test]
fn grp_009_del_065_who_has_left_gets_nothing_that_comes_back() {
    for restarts in [false, true] {
        let mut it = harbour();
        it.world.relays[0].refuses_for = Some("ben".into());
        let message = it.write("hello");
        let tags: [&[&str]; 2] = [&["e", &message], &["receipt-type", "delivery"]];
        let tick = crate::ticks::by_hand("anna", "dora", "", &tags, it.start + 5_000);
        let [again, out, back] = it.was_out("dora");
        for event in [tick, again, out, it.news(removed("ben"), 7_000), back] {
            it.hears(&event, restarts);
        }
        it.world.relays[0].refuses_for = None;
        it.world.wait(LONG);
        assert_eq!(it.readers(&message), ["anna", "dora"]);
        assert_eq!(it.state(&message), State::Delivered as i64);
        assert_eq!(it.count("SELECT 1 FROM awaits"), 0);
    }
}

/// After 30 days, or with the group, nothing of it stays.
#[test]
fn msg_020_del_065_what_goes_for_good_leaves_nothing_that_waits() {
    for leaves in [false, true] {
        let mut it = harbour();
        it.refuses(true);
        it.write("private");
        let [again, out, _] = it.was_out("dora");
        it.hears(&again, true);
        it.hears(&out, true);
        let waits = "SELECT 1 FROM outgoing WHERE about != '' UNION ALL SELECT 1 FROM unconfirmed";
        assert_eq!(it.count(waits), 5);
        if leaves {
            let group = it.group.clone();
            it.command(Command::LeaveGroup { group });
        } else {
            it.world.wait(31 * 24 * 3_600_000);
            it.restart();
        }
        assert_eq!(it.count(waits), 0);
        assert!(it.world.tables_with(it.dora, "private").is_empty());
    }
}

/// Dora reacts to a message of Ben that Anna sent on. Anna was no admin any more, and then
/// Ben's own copy comes.
#[test]
fn msg_020_grp_044_what_waits_goes_on_with_the_own_copy() {
    for restarts in [false, true] {
        what_waits_goes_on(restarts);
    }
}

fn what_waits_goes_on(restarts: bool) {
    let mut it = harbour();
    it.refuses(true);
    let own = text("ben", "dora", &it.group, "from Ben", it.start + 1_000);
    let message = inner(&own);
    let items = [(&*message, "ben", it.start + 1_000, "from Ben")];
    let given = it.news(history("dora", &items), 3_000);
    it.hears(&given, restarts);
    let id = message.clone();
    it.command(Command::React {
        id,
        emoji: "👍".into(),
        on: true,
    });
    let at = it.start + 2_000;
    let hands_over = handed("anna", "ben", &it.group, at);
    it.hears(
        &names("anna", "dora", &it.group, hands_over, &ALL, at),
        restarts,
    );
    assert!(it.is_out_of_sight());
    it.hears(&own, restarts);
    it.refuses(false);
    it.world.wait(LONG);
    let react = ("group_reaction".to_owned(), 3);
    assert_eq!(it.kinds(), [react, ("receipt".to_owned(), 1)]);
}

/// Ben puts a reaction on, and takes it off after he was removed. When he is added again he
/// does both. Only what he did while he was in the group counts, in every order.
#[test]
fn cmp_042_del_065_what_was_done_outside_changes_no_earlier_reaction() {
    let it = harbour();
    let message = text("anna", "dora", &it.group, "hello", it.start + 100);
    let target = crate::members::inner(&message);
    let react = |removed: bool, at: u64| {
        let what = json!({"type": "group_reaction", "targetEventId": target, "emoji": "👍",
            "removed": removed});
        control("ben", "dora", &it.group, what, it.start + at)
    };
    let events = [
        message.clone(),
        react(false, 1_000),
        it.news(removed("ben"), 2_000),
        react(true, 2_500),
    ];
    let back = [it.news(create("Harbour", &ALL), 3_500), react(true, 3_800)];
    for restarts in [false, true] {
        for order in orders(&events) {
            let mut it = harbour();
            for event in &order {
                it.hears(event, restarts);
            }
            let shown = |it: &Harbour| {
                let row = it.world.chat(it.dora, &it.group).unwrap();
                row.last.clone().unwrap().reactions.len()
            };
            assert_eq!(shown(&it), 1);
            for event in &back {
                it.hears(event, restarts);
            }
            assert_eq!(shown(&it), 0);
        }
    }
    // However often somebody does it.
    let mut it = harbour();
    it.hears(&message, false);
    for n in 0..40 {
        it.hears(&react(n % 2 == 0, 1_000 + n), false);
    }
    assert_eq!(it.count("SELECT 1 FROM reaction"), 10);
}

/// Dora is taken out before a relay has what she wrote, or a change of it. That goes out when
/// she is added again, and is gone if she is not, or if the group is deleted.
#[test]
fn msg_020_del_065_what_no_relay_has_yet_goes_out_when_they_are_back() {
    let end = || json!({"type": "group_delete"});
    for restarts in [false, true] {
        for (goes, days, is_back) in [
            (removed("dora"), 1, true),
            (removed("dora"), 31, false),
            (end(), 1, false),
        ] {
            let mut it = harbour();
            let sent = it.write("sent");
            it.refuses(true);
            let text = it.write("changed");
            it.command(Command::Edit {
                id: sent.clone(),
                text: "better".into(),
            });
            let before = it.sent();
            it.hears(&it.news(goes, 5_000), restarts);
            assert!(it.world.chat(it.dora, &it.group).is_none());
            it.refuses(false);
            it.restart();
            it.world.wait(days * 24 * 3_600_000);
            it.restart();
            assert_eq!(it.sent(), before);
            assert_eq!(
                it.world.tables_with(it.dora, "changed").is_empty(),
                !is_back
            );
            let now = it.world.now() - it.start;
            it.hears(&it.news(create("Harbour", &ALL), now), restarts);
            it.world.wait(LONG);
            let mut stored = it.world.stored(it.dora, &it.group.clone());
            stored.sort();
            let expected: &[&str] = if is_back { &["better", "changed"] } else { &[] };
            assert_eq!(stored, expected);
            assert_eq!(it.readers(&text), if is_back { &ALL[..] } else { &[] });
            let edits = it
                .kinds()
                .into_iter()
                .find(|(kind, _)| kind == "group_edit_message");
            assert_eq!(
                edits.map_or(0, |(_, count)| count),
                if is_back { 3 } else { 0 }
            );
        }
    }
}
