//! What a new member still has to get of the conversation, and what becomes of its messages
//! before it goes out (GRP-043, DEL-065). Anna is the admin, and Ben was it before her.
use nostr::Event;
use phantomyard_chat_core::store::Row;
use phantomyard_chat_core::{Command, Input, State};
use phantomyard_chat_protocol::crypto::unwrap_nip17;
use serde_json::{json, Value};

use crate::groups::{control, create, text};
use crate::members::{
    added, controls_to, handed, handed_on, history, names, orders, own_id, removed, writes,
};
use crate::ticks::by_hand;
use crate::world::{id, keys, World};

/// Longer than any wait between two attempts.
const LONG: u64 = 1_500_000;

struct Harbour {
    world: World,
    anna: usize,
    start: u64,
    groups: Vec<String>,
}

fn rumor(event: &Event) -> String {
    unwrap_nip17(event, &keys("anna")).unwrap().id
}

/// Anna's device with so many groups. Carl has written "before", at 4 seconds "hidden" and
/// then "after" in each, with its number.
fn harbour(groups: usize) -> Harbour {
    harbour_in(World::new(), groups)
}

fn harbour_in(mut world: World, groups: usize) -> Harbour {
    let anna = world.device("anna");
    world.settle();
    let group = |n: usize| match n {
        0 => own_id("ben"),
        _ => format!("{}{n:032x}", id("ben")),
    };
    let start = world.now();
    let it = Harbour {
        world,
        anna,
        start,
        groups: (0..groups).map(group).collect(),
    };
    it.with_messages()
}

impl Harbour {
    fn with_messages(mut self) -> Self {
        for (n, group) in self.groups.clone().into_iter().enumerate() {
            let hands_over = handed("ben", "anna", &group, self.start + 7_000);
            let members = create("Harbour", &["anna", "ben", "carl"]);
            for event in [
                self.news(n, members, 0),
                self.carls(n, "before", 1_000),
                self.carls(n, "hidden", 4_000),
                self.carls(n, "after", 6_000),
                self.news(n, hands_over, 7_000),
            ] {
                self.world.deliver(event);
            }
        }
        self.world.wait(10_000);
        self
    }

    fn news(&self, n: usize, content: Value, at: u64) -> Event {
        control("ben", "anna", &self.groups[n], content, self.start + at)
    }

    fn carls(&self, n: usize, words: &str, at: u64) -> Event {
        let words = format!("{words} {n}");
        text("carl", "anna", &self.groups[n], &words, self.start + at)
    }

    /// Late news: Carl was out of this group when he wrote "hidden".
    fn hides(&mut self, n: usize) {
        self.hears(self.news(n, added("carl"), 5_000));
        self.hears(self.news(n, removed("carl"), 2_000));
        assert_eq!(self.count("SELECT 1 FROM outside"), 1);
    }

    /// And later news: he was back before that.
    fn shows(&mut self, n: usize) {
        self.hears(self.news(n, added("carl"), 3_000));
        assert_eq!(self.count("SELECT 1 FROM outside"), 0);
    }

    fn hears(&mut self, event: Event) {
        self.world.deliver(event);
        self.world.settle();
    }

    fn command(&mut self, command: Command) {
        self.world.command(self.anna, command);
        self.world.settle();
    }

    fn adds(&mut self, n: usize, who: &[&str]) {
        for name in who {
            self.world.knows(self.anna, name, None);
        }
        let members = who.iter().map(|who| id(who)).collect();
        let group = self.groups[n].clone();
        self.command(Command::AddMembers { group, members });
    }

    fn restart_if(&mut self, restarts: bool) {
        if restarts {
            self.world.restart(self.anna);
            self.world.settle();
        }
    }

    /// The relay takes nothing of ours. We still hear the news.
    fn refuses(&mut self) {
        self.world.relays[0].refuses = true;
    }

    fn connects(&mut self) {
        self.world.relay_goes_away(0);
        self.world.relays[0].refuses = false;
        self.world.relay_comes_back(0);
        self.world.wait(LONG);
    }

    fn count(&mut self, rows: &'static str) -> usize {
        self.world.sql(self.anna, rows, &[]).len()
    }

    /// The messages that a new member still has to get, without those of [`Self::too_large`].
    fn rows(&mut self) -> Vec<String> {
        let waits = r#"SELECT message FROM older WHERE message NOT IN (
            SELECT id FROM message WHERE text LIKE '""""%')"#;
        let rows = self.world.sql(self.anna, waits, &[]);
        let id = |row: &Row| row.text(0).unwrap().to_owned();
        rows.iter().map(id).collect()
    }

    /// Carl writes one that fits in no envelope with older messages. Returns its id.
    fn too_large(&mut self, at: u64) -> String {
        let event = self.carls(0, &"\"".repeat(6_000), at);
        self.hears(event.clone());
        rumor(&event)
    }

    fn deletes(&mut self, ids: Vec<String>) {
        self.command(Command::DeleteMessages {
            ids,
            for_everyone: false,
        });
    }

    /// Leaves out the three that are there from the start.
    fn only_new_ones(&mut self) {
        let ids = ["before", "hidden", "after"].map(|words| self.id_of(words));
        self.deletes(ids.to_vec());
    }

    /// A change of the group, a start and time: nothing is read for a new member.
    fn reads_no_more(&mut self) {
        self.world.ran.clear();
        let (chat, name) = (self.groups[0].clone(), "Port".into());
        self.command(Command::Rename { chat, name });
        self.world.wait(LONG);
        self.restart_if(true);
        self.world.wait(LONG);
        assert_eq!(self.reads(), 0);
    }

    /// How often the store looked for the texts of older messages.
    fn reads(&self) -> usize {
        let text = "reply_to, edited_at, at, number FROM older";
        let all = self.world.ran.iter();
        all.filter(|statement| statement.sql.contains(text)).count()
    }

    /// The id of one of Carl's messages in the first group.
    fn id_of(&self, words: &str) -> String {
        let at = [("before", 1_000), ("hidden", 4_000), ("after", 6_000)];
        let (_, at) = at.into_iter().find(|(name, _)| *name == words).unwrap();
        rumor(&self.carls(0, words, at))
    }

    /// The older texts a relay has for `who`, each as often as it is there. None of these
    /// envelopes is empty.
    fn got(&self, who: &str) -> Vec<String> {
        texts(self.world.relays[0].events.iter(), who)
    }

    /// The same of all that was sent since this line of the log, taken or not.
    fn sent_since(&self, line: usize, who: &str) -> Vec<String> {
        let to_relay = format!("{} >", self.anna);
        let frames = self.world.log[line..]
            .iter()
            .filter(|line| line.contains(&to_relay));
        let events = frames.filter_map(|line| {
            let frame: Value = serde_json::from_str(&line[line.find('[')?..]).ok()?;
            let event = frame.as_array().filter(|parts| parts[0] == "EVENT")?;
            serde_json::from_value::<Event>(event[1].clone()).ok()
        });
        texts(events.collect::<Vec<_>>().iter(), who)
    }

    /// Carl's "hidden" comes back, or a text that he wrote then and did not send to Dora gets
    /// here. Returns how often she gets it.
    fn gives_late(&mut self, waits: bool, at: u64) -> usize {
        let late = if waits { "hidden 0" } else { "late 0" };
        assert!(!self.got("dora").contains(&late.to_owned()));
        if waits {
            self.shows(0);
        } else {
            let (group, at) = (&self.groups[0], self.start + at);
            let event = writes("carl", "anna", group, late, &["anna", "ben"], at);
            self.hears(event);
        }
        self.world.wait(LONG);
        let got = self.got("dora");
        got.iter().filter(|text| *text == late).count()
    }

    /// Nothing waits, in the store or in an app that has just started.
    fn is_done(&mut self) {
        let waits = "SELECT id FROM older_ready UNION ALL SELECT id FROM outgoing";
        assert_eq!(self.count(waits), 0);
        let line = self.world.log.len();
        self.restart_if(true);
        self.world.wait(LONG);
        for who in ["dora", "emil"] {
            assert!(self.sent_since(line, who).is_empty());
        }
    }
}

fn texts<'a>(events: impl Iterator<Item = &'a Event>, who: &str) -> Vec<String> {
    let mut all = Vec::new();
    for event in events {
        let Ok(rumor) = unwrap_nip17(event, &keys(who)) else {
            continue;
        };
        let content: Value = serde_json::from_str(&rumor.content).unwrap_or_default();
        if content["type"] != "group_history_backfill" {
            continue;
        }
        let items = content["historyItems"].as_array().unwrap();
        assert!(!items.is_empty());
        for item in items {
            let payload = serde_json::from_str::<Value>(item["payload"].as_str().unwrap());
            all.push(payload.unwrap()["content"].as_str().unwrap().to_owned());
        }
    }
    all.sort();
    all
}

/// Late news, the invitation and the connection, in every order.
#[test]
fn grp_043_del_065_a_new_member_never_gets_what_is_out_of_sight() {
    for restarts in [false, true] {
        for order in ["anc", "acn", "nac", "nca", "can", "cna"] {
            let mut it = harbour(1);
            it.refuses();
            for step in order.chars() {
                match step {
                    'a' => it.adds(0, &["dora"]),
                    'n' => it.hides(0),
                    _ => it.connects(),
                }
                it.restart_if(restarts);
            }
            it.world.wait(LONG);
            // It went out before anybody knew.
            let went = order == "acn" || order == "can";
            let all: &[&str] = match went {
                true => &["after 0", "before 0", "hidden 0"],
                false => &["after 0", "before 0"],
            };
            assert_eq!(it.got("dora"), all, "{order} {restarts}");
            if !went {
                let waits = "SELECT message FROM older";
                assert_eq!(it.count(waits), usize::from(order == "anc"));
            }
        }
    }
}

/// Two groups, two new members: what happens in one group changes nothing in the other.
#[test]
fn grp_043_del_065_only_the_group_with_the_news_is_changed() {
    for restarts in [false, true] {
        let mut it = harbour(2);
        it.refuses();
        it.adds(0, &["dora", "emil"]);
        it.adds(1, &["dora"]);
        it.restart_if(restarts);
        it.hides(0);
        it.restart_if(restarts);
        it.connects();
        let other = ["after 1", "before 1", "hidden 1"];
        let mut doras = ["after 0", "before 0"].to_vec();
        doras.extend(other);
        doras.sort();
        assert_eq!(it.got("dora"), doras);
        assert_eq!(it.got("emil"), ["after 0", "before 0"]);
        // It comes back when the others are out, and goes to both, alone.
        it.restart_if(restarts);
        it.shows(0);
        it.world.wait(LONG);
        doras.push("hidden 0");
        doras.sort();
        assert_eq!(it.got("dora"), doras);
        assert_eq!(it.got("emil"), ["after 0", "before 0", "hidden 0"]);
        it.is_done();
    }
}

#[test]
fn grp_043_del_065_a_message_that_comes_back_in_time_goes_with_the_others() {
    for restarts in [false, true] {
        let mut it = harbour(1);
        it.refuses();
        it.adds(0, &["dora"]);
        it.hides(0);
        it.restart_if(restarts);
        it.world.wait(LONG);
        it.shows(0);
        it.restart_if(restarts);
        it.connects();
        assert_eq!(it.got("dora"), ["after 0", "before 0", "hidden 0"]);
        it.is_done();
    }
}

/// Nothing empty goes out if the only message is hidden, and it goes when it is back.
#[test]
fn grp_043_del_065_nothing_empty_goes_out() {
    for restarts in [false, true] {
        let mut it = harbour(1);
        let ids = vec![it.id_of("before"), it.id_of("after")];
        it.command(Command::DeleteMessages {
            ids,
            for_everyone: false,
        });
        it.refuses();
        it.adds(0, &["dora"]);
        it.hides(0);
        it.restart_if(restarts);
        let line = it.world.log.len();
        it.connects();
        assert!(it.sent_since(line, "dora").is_empty());
        it.shows(0);
        it.world.wait(LONG);
        assert_eq!(it.got("dora"), ["hidden 0"]);
        it.is_done();
    }
}

/// What else can happen between the invitation and the connection.
#[test]
fn grp_043_del_080_it_says_what_is_there_when_it_goes_out() {
    type Act = fn(&mut Harbour);
    fn deletes(it: &mut Harbour, for_everyone: bool) {
        let ids = vec![it.id_of("hidden")];
        it.command(Command::DeleteMessages { ids, for_everyone });
    }
    fn of_carl(it: &mut Harbour, content: Value) {
        let (group, at) = (it.groups[0].clone(), it.start + 9_000);
        it.hears(control("carl", "anna", &group, content, at));
    }
    let rest: &[&str] = &["after 0", "before 0"];
    let cases: [(&str, Act, &[&str]); 8] = [
        ("for me", |it| deletes(it, false), rest),
        ("by the admin", |it| deletes(it, true), rest),
        (
            "by its writer",
            |it| {
                let ids = [it.id_of("hidden")];
                of_carl(it, json!({"type": "group_delete_message", "eventIds": ids}));
            },
            rest,
        ),
        (
            "edited",
            |it| {
                let target = it.id_of("hidden");
                of_carl(
                    it,
                    json!({"type": "group_edit_message", "targetEventId": target,
                        "newText": "changed"}),
                );
            },
            &["after 0", "before 0", "changed"],
        ),
        (
            "edited, and too long for any new member",
            |it| {
                let target = it.id_of("hidden");
                of_carl(
                    it,
                    json!({"type": "group_edit_message", "targetEventId": target,
                        "newText": "x".repeat(32 * 1024 + 1)}),
                );
            },
            rest,
        ),
        (
            "taken out again",
            |it| {
                let (group, member) = (it.groups[0].clone(), id("dora"));
                it.command(Command::RemoveMember { group, member });
            },
            &[],
        ),
        (
            "left",
            |it| {
                let (group, member) = (it.groups[0].clone(), id("carl"));
                it.command(Command::MakeAdmin { group, member });
                let group = it.groups[0].clone();
                it.command(Command::LeaveGroup { group });
            },
            &["after 0", "before 0", "hidden 0"],
        ),
        (
            "the group",
            |it| {
                let group = it.groups[0].clone();
                it.command(Command::DeleteGroup { group });
            },
            &[],
        ),
    ];
    for (name, act, expected) in cases {
        for restarts in [false, true] {
            let mut it = harbour(1);
            it.refuses();
            it.adds(0, &["dora"]);
            it.restart_if(restarts);
            act(&mut it);
            it.restart_if(restarts);
            let line = it.world.log.len();
            it.connects();
            assert_eq!(it.got("dora"), expected, "{name} {restarts}");
            let mut sent = it.sent_since(line, "dora");
            sent.dedup();
            assert_eq!(sent, expected, "{name} {restarts}");
            it.is_done();
        }
    }
}

/// Taken out and added again: once the whole conversation, as it is then.
#[test]
fn grp_043_045_who_is_added_again_gets_it_all_once() {
    for restarts in [false, true] {
        let mut it = harbour(1);
        it.refuses();
        it.adds(0, &["dora"]);
        it.restart_if(restarts);
        let (group, member) = (it.groups[0].clone(), id("dora"));
        it.command(Command::RemoveMember { group, member });
        it.restart_if(restarts);
        it.adds(0, &["dora"]);
        it.restart_if(restarts);
        it.connects();
        assert_eq!(it.got("dora"), ["after 0", "before 0", "hidden 0"]);
        it.is_done();
    }
}

/// Anna hands over before it is out. She was admin when she added Dora, so it counts, also
/// what comes back later.
#[test]
fn grp_043_046_it_counts_after_a_hand_over_too() {
    for restarts in [false, true] {
        let mut it = harbour(1);
        let dora = it.world.device("dora");
        it.refuses();
        it.adds(0, &["dora"]);
        it.hides(0);
        let (group, member) = (it.groups[0].clone(), id("carl"));
        it.command(Command::MakeAdmin { group, member });
        it.restart_if(restarts);
        it.connects();
        let chat = it.groups[0].clone();
        assert_eq!(it.world.stored(dora, &chat), ["before 0", "after 0"]);
        it.shows(0);
        it.world.wait(LONG);
        assert_eq!(
            it.world.stored(dora, &chat),
            ["before 0", "hidden 0", "after 0"]
        );
        it.is_done();
    }
}

/// Ben had sent on a message of Carl with another text. Carl's own copy comes before it
/// goes to Dora.
#[test]
fn grp_043_044_a_new_member_gets_the_text_of_the_own_copy() {
    for restarts in [false, true] {
        let mut it = harbour(1);
        let own = it.carls(0, "own", 6_200);
        let items = [(&*rumor(&own), "carl", it.start + 6_200, "false")];
        it.hears(it.news(0, history("anna", &items), 6_800));
        it.refuses();
        it.adds(0, &["dora"]);
        it.restart_if(restarts);
        it.hears(own);
        it.restart_if(restarts);
        it.connects();
        assert_eq!(it.got("dora"), ["after 0", "before 0", "hidden 0", "own 0"]);
        it.is_done();
    }
}

/// A relay wants to know who we are, and a message is deleted before or after we say it.
/// Nothing that leaves the app from then on has it.
#[test]
fn grp_043_del_080_a_sign_in_sends_no_old_copy() {
    for step in 0..12 {
        let mut it = harbour(1);
        it.world.relay_goes_away(0);
        it.world.relays[0].asks_sign_in = true;
        it.world.relays[0].delay_ms = 1_000;
        it.adds(0, &["dora"]);
        it.world.relay_comes_back(0);
        it.world.wait(step * 500);
        let ids = vec![it.id_of("hidden")];
        it.command(Command::DeleteMessages {
            ids,
            for_everyone: false,
        });
        let line = it.world.log.len();
        // No need to wait for the next attempt.
        it.world.wait(8_000);
        let got = it.got("dora");
        assert!(
            got.starts_with(&["after 0".into(), "before 0".into()]),
            "{step}"
        );
        let late = it.sent_since(line, "dora");
        assert!(!late.contains(&"hidden 0".to_owned()), "{step}");
        it.world.wait(LONG);
        it.is_done();
    }
}

/// More than fits in one envelope: each goes out once, whatever fails or stops, and a
/// message that fits in none does not hold up the others.
#[test]
fn grp_043_msg_020_several_envelopes_lose_nothing() {
    for fails in 0..4 {
        for stop in 0..8 {
            let mut it = harbour(1);
            for n in 0..4 {
                let words = format!("{n}{}", "\"\n".repeat(2_000));
                it.hears(it.carls(0, &words, 8_000 + n));
            }
            it.hears(it.carls(0, &"\"".repeat(6_000), 9_000));
            let expected = {
                let mut all = it.world.stored(it.anna, &it.groups[0].clone());
                all.retain(|text| text.len() != 6_002);
                all.sort();
                all
            };
            it.refuses();
            it.adds(0, &["dora"]);
            it.world.relays[0].refuses = false;
            it.world.relays[0].delay_ms = 500;
            it.world.store_fails(it.anna, fails);
            it.world.wait(stop * 400);
            it.restart_if(stop > 0);
            it.world.wait(LONG);
            let mut got = it.got("dora");
            got.dedup();
            assert!(got == expected, "{fails} {stop}");
            assert_eq!(it.count("SELECT id FROM outgoing"), 0);
            assert_eq!(it.rows(), [""; 0]);
        }
    }
}

/// The first attempt went without "hidden", the second has it and is refused. Then the relay
/// says yes to the first: "hidden" still has to go.
#[test]
fn grp_043_msg_020_a_late_yes_is_for_what_was_in_it() {
    for yes_ms in [3_000, 8_000, 12_000, 15_000, 25_000] {
        let mut it = harbour(1);
        it.refuses();
        it.adds(0, &["dora"]);
        it.hides(0);
        it.world.relay_goes_away(0);
        it.world.relays[0].refuses = false;
        it.world.relays[0].slow_yes_ms = yes_ms;
        it.world.relay_comes_back(0);
        it.world.wait(1_000);
        assert_eq!(it.got("dora"), ["after 0", "before 0"]);
        it.refuses();
        it.shows(0);
        it.world.wait(60_000);
        it.world.relays[0].refuses = false;
        it.world.wait(LONG);
        let mut got = it.got("dora");
        got.dedup();
        assert_eq!(got, ["after 0", "before 0", "hidden 0"], "{yes_ms}");
        it.is_done();
    }
}

/// Anna sends Dora a text that Carl did not. Then she hears that Ben was the admin at that moment,
/// and is not any more. So Dora did not take it, and the yes of the relay is about that one only.
#[test]
fn grp_043_044_a_late_yes_to_what_did_not_count_is_none_to_the_next() {
    for late in [false, true] {
        let mut world = World::new();
        let (anna, group, start) = (world.device("anna"), own_id("ben"), world.now());
        world.settle();
        let first = handed("ben", "anna", &group, start + 1_000);
        let away = handed_on(&first, "anna", "ben", &group, start + 2_000);
        let members = create("Harbour", &["anna", "ben", "carl", "dora"]);
        world.deliver(control("ben", "anna", &group, members, start));
        world.deliver(control("ben", "anna", &group, first, start + 1_000));
        world.wait(10_000);
        world.relays[0].slow_yes_ms = if late { 8_000 } else { 0 };
        let at = world.now();
        world.deliver(writes("carl", "anna", &group, "new", &["anna", "ben"], at));
        world.wait(3_000);
        assert_eq!(texts(world.relays[0].events.iter(), "dora"), ["new"]);
        let at = world.now();
        let back = handed_on(&away, "ben", "anna", &group, at);
        world.deliver(control("anna", "anna", &group, away, start + 2_000));
        world.deliver(control("ben", "anna", &group, back, at));
        world.wait(LONG);
        let got = texts(world.relays[0].events.iter(), "dora");
        assert_eq!(got.len(), if late { 2 } else { 1 });
        assert!(world.sql(anna, "SELECT 1 FROM older", &[]).is_empty());
    }
}

/// After 30 days out of sight the message goes, and with it that Dora should get it.
#[test]
fn grp_043_del_065_what_goes_for_good_does_not_wait() {
    let mut it = harbour(1);
    it.refuses();
    it.adds(0, &["dora"]);
    it.hides(0);
    it.connects();
    assert_eq!(it.count("SELECT 1 FROM older"), 1);
    it.restart_if(true);
    it.world.wait(31 * 24 * 3_600_000);
    it.restart_if(true);
    it.is_done();
    assert_eq!(it.got("dora"), ["after 0", "before 0"]);
}

/// The relay has it, the store cannot note that, and Dora goes and comes back meanwhile.
#[test]
fn grp_043_045_a_late_note_takes_nothing_from_who_is_added_again() {
    for restarts in [false, true] {
        let mut it = harbour(1);
        it.world.store_is_stuck(it.anna, true);
        it.adds(0, &["dora"]);
        let mut noted = false;
        for _ in 0..50 {
            if !it.world.is_storing(it.anna) {
                it.world.wait(100);
                continue;
            }
            if it.got("dora").is_empty() || noted {
                it.world.step_store(it.anna);
            } else {
                // All that waits for the store is about what the relay has now.
                while it.world.is_storing(it.anna) {
                    it.world.fail_store(it.anna);
                }
                noted = true;
                break;
            }
            it.world.settle();
        }
        assert!(noted);
        it.world.store_is_stuck(it.anna, false);
        it.world.relays[0].refuses = true;
        let (group, member) = (it.groups[0].clone(), id("dora"));
        it.command(Command::RemoveMember { group, member });
        it.adds(0, &["dora"]);
        it.world.wait(20_000);
        assert_eq!(it.rows().len(), 3);
        it.restart_if(restarts);
        it.connects();
        let twice = [
            "after 0", "after 0", "before 0", "before 0", "hidden 0", "hidden 0",
        ];
        assert_eq!(it.got("dora"), twice);
    }
}

#[test]
fn grp_043_what_is_too_large_for_any_envelope_is_not_read() {
    for restarts in [false, true] {
        let mut it = harbour(1);
        it.only_new_ones();
        it.too_large(8_000);
        it.too_large(8_001);
        it.world.relay_goes_away(0);
        it.adds(0, &["dora"]);
        it.restart_if(restarts);
        let line = it.world.log.len();
        it.connects();
        assert!(it.sent_since(line, "dora").is_empty());
        assert_eq!(it.count("SELECT 1 FROM older"), 2);
        it.reads_no_more();
    }
}

/// The longest text of today's app and of this one, with what takes the most room in there. It
/// may also be the edit of another one.
#[test]
fn grp_043_msg_006_everything_that_an_app_lets_you_write_fits() {
    for (n, longest) in ["\u{1}", "\"", "\n", "\u{1F30A}"].iter().enumerate() {
        let mut it = harbour(1);
        it.only_new_ones();
        let words = longest.repeat(4_094);
        it.hears(it.carls(0, &words, 8_000));
        it.adds(0, &["dora"]);
        it.connects();
        assert!(it.got("dora") == [format!("{words} 0")], "{n}");
    }
}

/// Older than several full envelopes.
/// A text of Carl gets here after Dora was added, or is out of sight until then. She gets it if
/// an invitation of now would have it: what nobody has, and what somebody wrote who was out when
/// she came, takes no room from it.
#[test]
fn grp_043_a_late_message_is_measured_as_an_invitation_does() {
    let cases = [(400, 1), (9, 4_000)];
    for (writer, waits) in [
        ("anna", true),
        ("anna", false),
        ("emil", true),
        ("emil", false),
        ("carl", true),
        ("carl", false),
    ] {
        for (many, long) in cases {
            let mut it = harbour(1);
            if waits {
                it.hides(0);
            }
            it.adds(0, &["emil"]);
            let (group, now) = (it.groups[0].clone(), it.world.now());
            for n in 0..many {
                let words = "a".repeat(long);
                let event = text(writer, "anna", &group, &words, now + n);
                it.world.deliver(event);
            }
            it.world.wait(5_000);
            if writer == "anna" {
                let failed = "UPDATE message SET state = -1 WHERE text LIKE 'a%' RETURNING 1";
                assert!(it.count(failed) >= many as usize);
            }
            let member = id("emil");
            it.command(Command::RemoveMember { group, member });
            it.adds(0, &["dora"]);
            it.world.wait(LONG);
            let got = it.gives_late(waits, 6_500);
            let expected = usize::from(writer != "carl");
            assert_eq!(got, expected, "{writer} {waits} {many}");
        }
    }
}

/// Ben does not know that he handed over, and takes out Dora. That counts for nothing, but she
/// has lost the group, so Anna invites her again. Emil wrote a lot before she first came, and
/// left before that second invitation: so it does not have his texts, and a late one of Carl
/// fits. It does not if it is Carl who wrote a lot. What is from after she first came she gets.
#[test]
fn grp_043_046_a_late_message_fits_in_the_last_invitation() {
    for (writer, many, long) in [("emil", 400, 1), ("emil", 9, 4_000), ("carl", 400, 1)] {
        for (waits, restarts) in [(true, false), (true, true), (false, false), (false, true)] {
            let mut it = harbour(1);
            if waits {
                it.hides(0);
            }
            it.adds(0, &["emil"]);
            let (group, now) = (it.groups[0].clone(), it.world.now());
            let says = |it: &mut Harbour, n: u64| {
                let words = "a".repeat(long);
                it.world
                    .deliver(text(writer, "anna", &group, &words, now + n));
            };
            (0..many).for_each(|n| says(&mut it, n));
            it.world.wait(5_000);
            it.adds(0, &["dora"]);
            it.world.wait(5_000);
            // While she is a member, and before all that Carl writes then.
            let in_it = it.world.now() - it.start;
            if writer == "carl" {
                (20_000..20_000 + many).for_each(|n| says(&mut it, n));
                it.world.wait(20_000);
            }
            let (chat, member) = (group.clone(), id("emil"));
            it.command(Command::RemoveMember {
                group: chat,
                member,
            });
            it.world.wait(5_000);
            let at = it.world.now() - it.start;
            it.hears(it.news(0, removed("dora"), at));
            it.world.wait(LONG);
            assert_eq!(controls_to(&it.world, "dora", "group_create"), 2);
            it.restart_if(restarts);
            let expected = usize::from(writer == "emil");
            let what = format!("{writer} {many} {waits} {restarts}");
            assert_eq!(it.gives_late(waits, 6_500), expected, "{what}");
            if !waits && writer == "carl" {
                let late = |it: &Harbour| it.got("dora").contains(&"in it".to_owned());
                assert!(!late(&it));
                let at = it.start + in_it;
                let event = writes("carl", "anna", &group, "in it", &["anna", "ben"], at);
                it.hears(event);
                it.world.wait(LONG);
                assert!(late(&it), "{what}");
            }
        }
    }
}

/// Anna invites Dora again in the same way, on two devices, and then makes Gus the admin. He
/// invited nobody, and has to know it all the same. He came after Ben had handed over.
#[test]
fn grp_043_046_a_new_admin_knows_who_was_invited_again() {
    for (writer, many, long) in [("emil", 400, 1), ("emil", 9, 4_000), ("carl", 400, 1)] {
        for restarts in [false, true] {
            let mut world = World::new();
            world.device("anna");
            let gus = world.device("gus");
            let mut it = harbour_in(world, 1);
            let group = it.groups[0].clone();
            it.adds(0, &["emil", "gus"]);
            it.world.wait(5_000);
            let to_both = |it: &mut Harbour, event: &dyn Fn(&str) -> Event| {
                for to in ["anna", "gus"] {
                    it.world.deliver(event(to));
                }
                it.world.wait(5_000);
            };
            let late = it.world.now();
            it.world.wait(3_000);
            for n in 0..many {
                let words = "a".repeat(long);
                let said = |to: &str| text(writer, to, &group, &words, late + 1_000 + n);
                it.world.deliver(said("anna"));
                it.world.deliver(said("gus"));
            }
            it.world.wait(5_000);
            it.adds(0, &["dora"]);
            it.world.wait(5_000);
            let (chat, member) = (group.clone(), id("emil"));
            it.command(Command::RemoveMember {
                group: chat,
                member,
            });
            it.world.wait(5_000);
            let at = it.world.now();
            to_both(&mut it, &|to| {
                control("ben", to, &group, removed("dora"), at)
            });
            it.world.wait(LONG);
            let (chat, member) = (group.clone(), id("gus"));
            it.command(Command::MakeAdmin {
                group: chat,
                member,
            });
            it.world.wait(60_000);
            if restarts {
                it.world.restart(gus);
                it.world.settle();
            }
            let all = ["anna", "ben", "gus", "emil"];
            to_both(&mut it, &|to| {
                writes("carl", to, &group, "late 0", &all, late)
            });
            it.world.wait(LONG);
            let got = it.got("dora");
            let got = got.iter().filter(|text| *text == "late 0").count();
            let expected = usize::from(writer == "emil");
            assert_eq!(got, expected, "{writer} {many} {restarts}");
        }
    }
}

/// Carl sent Dora a text while she was a member, and Anna gets it only after she took Dora out
/// and added her again. Dora's app has thrown it away since, and Anna could not send it with
/// the invitation. So she does it now (storm seed 199).
#[test]
fn grp_043_045_what_reaches_the_admin_after_somebody_is_back_goes_to_them() {
    for restarts in [false, true] {
        let mut it = harbour(1);
        it.adds(0, &["dora"]);
        it.world.wait(5_000);
        let (group, at) = (it.groups[0].clone(), it.world.now());
        it.world.wait(5_000);
        let (chat, member) = (group.clone(), id("dora"));
        it.command(Command::RemoveMember {
            group: chat,
            member,
        });
        it.world.wait(5_000);
        it.adds(0, &["dora"]);
        it.world.wait(LONG);
        it.restart_if(restarts);
        let others = ["anna", "ben", "dora"];
        it.hears(writes("carl", "anna", &group, "late", &others, at));
        // Ben was admin before, and sends on what Anna may not have.
        let sent = [(&*"b".repeat(64), "carl", at, "sent on")];
        let older = history("anna", &sent);
        it.hears(control("ben", "anna", &group, older, it.start + 6_900));
        // What is from after she came back she has.
        let at = it.world.now();
        it.hears(writes("carl", "anna", &group, "new", &others, at));
        it.world.wait(LONG);
        let got = it.got("dora");
        let count = |words: &str| got.iter().filter(|text| *text == words).count();
        let counts = ["late", "sent on", "new"].map(count);
        assert_eq!(counts, [1, 1, 0], "{restarts}");
    }
}

/// Ben adds Emil, takes Dora out and adds her again. Then he hands over to Anna, who may have had
/// Carl's text from before that all the time. Ben may get it only now, and may not send it on
/// any more. So Anna does, in every order (storm seeds 561, 734, 936, 2214).
#[test]
fn grp_043_046_a_new_admin_gives_what_the_one_before_may_not_have() {
    let (group, now) = (own_id("ben"), World::new().now() - 20_000);
    let news = |content: Value, at: u64| control("ben", "anna", &group, content, now + at);
    let everyone = ["anna", "ben", "carl", "dora"];
    let said = |words: &str, all: &[&str], at| writes("carl", "anna", &group, words, all, now + at);
    let events = [
        news(create("Harbour", &everyone), 0),
        said("before", &everyone, 1_000),
        news(removed("dora"), 3_000),
        news(added("dora"), 6_000),
        news(added("emil"), 8_000),
        said("since", &[&everyone[..], &["emil"]].concat(), 10_000),
        news(handed("ben", "anna", &group, now + 12_000), 12_000),
    ];
    let shuffled = orders(&events).into_iter().take(40);
    for (n, order) in [events.to_vec()].into_iter().chain(shuffled).enumerate() {
        let mut world = World::new();
        let anna = world.device("anna");
        world.settle();
        for event in order {
            world.deliver(event);
            world.settle();
            if n % 2 == 1 {
                world.restart(anna);
                world.settle();
            }
        }
        world.wait(LONG);
        for who in ["dora", "emil"] {
            let mut got = texts(world.relays[0].events.iter(), who);
            // Who seemed to be out for a moment may get what they have.
            got.retain(|text| text != "since");
            assert_eq!(got, ["before"], "{who} {n}");
        }
    }
}

/// Anna adds Dora, perhaps again after taking her out, and makes her the admin. Carl's text from
/// before that gets to Anna only now. Nobody else may give it to Dora, so Anna does, as of when
/// she was admin (storm seed 936).
#[test]
fn grp_043_046_who_made_somebody_admin_gives_them_what_comes_late() {
    for (again, restarts) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut world = World::new();
        let dora = world.device("dora");
        let mut it = harbour_in(world, 1);
        let (group, member) = (it.groups[0].clone(), id("dora"));
        let mut others = vec!["anna", "ben"];
        let mut at = it.world.now();
        it.world.wait(5_000);
        if again {
            others.push("dora");
            it.adds(0, &["dora"]);
            it.world.wait(5_000);
            at = it.world.now();
            it.world.wait(5_000);
            let (group, member) = (group.clone(), member.clone());
            it.command(Command::RemoveMember { group, member });
            it.world.wait(5_000);
        }
        it.adds(0, &["dora"]);
        it.world.wait(LONG);
        let chat = group.clone();
        it.command(Command::MakeAdmin {
            group: chat,
            member,
        });
        it.world.wait(5_000);
        it.restart_if(restarts);
        it.hears(writes("carl", "anna", &group, "late", &others, at));
        it.world.wait(LONG);
        let got = it.got("dora");
        let got = got.iter().filter(|text| *text == "late").count();
        assert_eq!(got, 1, "{again} {restarts}");
        let has = "SELECT 1 FROM message WHERE text = 'late'";
        assert_eq!(it.world.sql(dora, has, &[]).len(), 1, "{again} {restarts}");
    }
}

/// Anna notes what Dora misses while Ben is still the admin. He gets it only after he has handed
/// over to her, or never, so she gives it. Each event has the time at which Anna hears it: that
/// decides the date of the note.
#[test]
fn grp_043_046_what_was_noted_before_the_hand_over_is_given_after_it() {
    let (group, now) = (own_id("ben"), World::new().now());
    let news = |content: Value, at: u64| control("ben", "anna", &group, content, now + at);
    let old = ["anna", "ben", "carl"];
    let all = ["anna", "ben", "carl", "dora"];
    let said =
        |heard: u64, to: &[&str], at| (heard, writes("carl", "anna", &group, "late", to, now + at));
    let hand = |at: u64| (12_500, news(handed("ben", "anna", &group, now + at), at));
    let start = [
        (500, news(create("Harbour", &old), 0)),
        (2_500, news(added("dora"), 2_000)),
    ];
    let again = [
        (6_500, news(removed("dora"), 6_000)),
        (8_500, news(added("dora"), 8_000)),
    ];
    let out = &again[..1];
    // What is wanted, what Dora does, when Ben hands over, and Carl's text.
    let none = &again[..0];
    let cases = [
        (1, none, 12_000, said(13_000, &old, 4_000)),
        (1, none, 12_000, said(4_500, &old, 4_000)),
        // Anna's clock is behind that of Ben.
        (1, none, 32_000, said(4_500, &old, 4_000)),
        (1, &again[..], 12_000, said(4_500, &old, 4_000)),
        (1, &again[..], 12_000, said(9_500, &old, 4_000)),
        (1, &again[..], 12_000, said(13_000, &old, 4_000)),
        (1, none, 12_000, said(1_500, &old, 1_000)),
        (1, none, 12_000, said(4_500, &old, 1_000)),
        (1, &again[..], 12_000, said(4_500, &old, 1_000)),
        (1, &again[..], 12_000, said(4_500, &all, 4_000)),
        // She has it, or nobody hands over and Ben gives it, or she is out.
        (0, none, 12_000, said(4_500, &all, 4_000)),
        (0, none, 0, said(4_500, &old, 4_000)),
        (0, &again[..], 0, said(4_500, &old, 4_000)),
        (0, out, 12_000, said(4_500, &old, 4_000)),
        (0, out, 12_000, said(1_500, &old, 1_000)),
    ];
    for (n, (wanted, comes, handed_at, text)) in cases.into_iter().enumerate() {
        for restarts in [false, true] {
            let mut events = [&start[..], std::slice::from_ref(&text), comes].concat();
            if handed_at > 0 {
                events.push(hand(handed_at));
            }
            let world = hears_at(events, restarts, now);
            let got = texts(world.relays[0].events.iter(), "dora");
            assert_eq!(got.len(), wanted, "{n} {restarts}");
        }
    }
}

/// A device of Anna that hears each of these at its time after `now`.
fn hears_at(mut events: Vec<(u64, Event)>, restarts: bool, now: u64) -> World {
    events.sort_by_key(|(heard, _)| *heard);
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    for (heard, event) in events {
        world.wait((now + heard).saturating_sub(world.now()));
        world.deliver(event);
        world.settle();
        if restarts {
            world.restart(anna);
            world.settle();
        }
    }
    world.wait(LONG);
    world
}

/// The same for an edit and a delete by Carl. Dora has the text itself. And Anna may have been the
/// admin before, and have invited her.
#[test]
fn grp_043_046_msg_100_del_082_what_was_noted_about_a_text_goes_too() {
    let (group, now) = (own_id("anna"), World::new().now());
    let old = ["anna", "ben", "carl"];
    let all = ["anna", "ben", "carl", "dora"];
    let to_ben = handed("anna", "ben", &group, now + 3_000);
    let back = handed_on(&to_ben, "ben", "anna", &group, now + 12_000);
    let by = |who: &str, content: Value, at| control(who, "anna", &group, content, now + at);
    let text = writes("carl", "anna", &group, "first", &all, now + 4_000);
    let target = rumor(&text);
    let edit = json!({"type": "group_edit_message", "targetEventId": target,
        "newText": "changed"});
    let delete = json!({"type": "group_delete_message", "eventIds": [target]});
    let start = [
        (500, by("anna", create("Harbour", &old), 0)),
        (2_500, by("anna", added("dora"), 2_000)),
        (3_500, by("anna", to_ben, 3_000)),
        (4_500, text),
    ];
    let change =
        |what: &Value, to: &[&str]| names("carl", "anna", &group, what.clone(), to, now + 5_000);
    for restarts in [false, true] {
        for (what, to, hands_back, wanted) in [
            (&edit, &old[..], true, [1, 0]),
            (&edit, &all[..], true, [0, 0]),
            (&edit, &old[..], false, [0, 0]),
            (&delete, &old[..], true, [0, 1]),
            (&delete, &all[..], true, [0, 0]),
            (&delete, &old[..], false, [0, 0]),
        ] {
            let mut events = start.to_vec();
            events.push((5_500, change(what, to)));
            if hands_back {
                events.push((12_500, by("ben", back.clone(), 12_000)));
            }
            let world = hears_at(events, restarts, now);
            let edits = texts(world.relays[0].events.iter(), "dora");
            assert!(edits.iter().all(|text| text == "changed"), "{edits:?}");
            let got = [
                edits.len(),
                controls_to(&world, "dora", "group_delete_message"),
            ];
            assert_eq!(got, wanted, "{what} {to:?} {hands_back} {restarts}");
        }
    }
}

/// Ben leaves with today's app, so the lowest key is next, and that is Dora. Then she hears that
/// Emil was added before that: he is it, until he leaves too. Nothing could go out to Anna yet. A
/// hand-over that is signed cannot be undone like this. Dora has two devices, and each gives it.
#[test]
fn grp_043_046_who_was_admin_for_a_moment_loses_no_note() {
    let (group, now) = (own_id("ben"), World::new().now());
    let by = |who: &str, content: Value, at| control(who, "dora", &group, content, now + at);
    let left = || json!({"type": "group_leave"});
    let old = ["ben", "carl", "dora"];
    let mut world = World::new();
    world.relays[0].refuses = true;
    let devices = [world.device("dora"), world.device("dora")];
    world.settle();
    for (event, wanted) in [
        (by("ben", create("Harbour", &old), 0), 0),
        (by("ben", added("anna"), 2_000), 0),
        (writes("carl", "dora", &group, "late", &old, now + 4_000), 0),
        (by("ben", left(), 12_000), 1),
        (by("ben", added("emil"), 11_000), 0),
        (by("emil", left(), 24_000), 1),
    ] {
        world.wait(5_000);
        world.deliver(event);
        world.settle();
        for device in devices {
            let ready = "SELECT id FROM older_ready WHERE reader = ?1";
            let ready = world.sql(device, ready, &[&id("anna")]).len();
            assert_eq!(ready, wanted);
        }
    }
    world.relay_goes_away(0);
    world.relays[0].refuses = false;
    world.relay_comes_back(0);
    world.wait(LONG);
    let got = texts(world.relays[0].events.iter(), "anna");
    assert_eq!(got, ["late", "late"]);
}

/// Ben adds Dora and gives her Carl's text, which Carl then deletes without knowing her. Ben gets
/// that only after he has handed over to Anna. So she tells Dora, whatever she hears first, also
/// if Dora was out for a while around it.
#[test]
fn grp_043_046_del_082_a_delete_reaches_who_was_not_told_in_every_order() {
    let (group, now) = (own_id("ben"), World::new().now() - 20_000);
    let news = |content: Value, at: u64| control("ben", "anna", &group, content, now + at);
    let old = ["anna", "ben", "carl"];
    let all = ["anna", "ben", "carl", "dora"];
    let text = writes("carl", "anna", &group, "first", &old, now + 1_000);
    let what = json!({"type": "group_delete_message", "eventIds": [rumor(&text)]});
    let delete = |to: &[&str], at| names("carl", "anna", &group, what.clone(), to, now + at);
    let hand = || news(handed("ben", "anna", &group, now + 12_000), 12_000);
    let start = [
        news(create("Harbour", &old), 0),
        text.clone(),
        news(added("dora"), 2_000),
    ];
    let deletes = |order: &[Event], restarts: bool| {
        let mut world = World::new();
        let anna = world.device("anna");
        world.settle();
        for event in order {
            world.deliver(event.clone());
            world.settle();
            if restarts {
                world.restart(anna);
                world.settle();
            }
        }
        world.wait(LONG);
        controls_to(&world, "dora", "group_delete_message")
    };
    for out in [
        None,
        Some((3_000, 4_000)),
        Some((4_000, 6_000)),
        Some((6_000, 8_000)),
    ] {
        let mut events = [&start[..], &[delete(&old, 5_000), hand()]].concat();
        if let Some((went, back)) = out {
            events.extend([news(removed("dora"), went), news(added("dora"), back)]);
        }
        let some = orders(&events).into_iter().take(40);
        for (n, order) in [events].into_iter().chain(some).enumerate() {
            assert_eq!(deletes(&order, n % 2 == 1), 1, "{out:?} {n}");
        }
    }
    // It is from before she came, but Ben may not have known it. Or she was told, or Ben is still the
    // admin, or nobody knows who was told: today's app writes it once for each.
    let todays = control("carl", "anna", &group, what.clone(), now + 5_000);
    for (delete, is_handed, wanted) in [
        (delete(&old, 1_500), true, 1),
        (delete(&old, 1_500), false, 0),
        (delete(&all, 5_000), true, 0),
        (delete(&old, 5_000), false, 0),
        (todays, true, 0),
    ] {
        let mut events = [&start[..], &[delete]].concat();
        events.extend(is_handed.then(hand));
        for restarts in [false, true] {
            assert_eq!(deletes(&events, restarts), wanted);
        }
    }
    // Carl knew her when he wrote, and Anna did not yet. And the delete does not name her.
    let text = writes("carl", "anna", &group, "first", &all, now + 4_000);
    let what = json!({"type": "group_delete_message", "eventIds": [rumor(&text)]});
    let delete = |to: &[&str]| names("carl", "anna", &group, what.clone(), to, now + 5_000);
    for (delete, is_handed, wanted) in [
        (delete(&old), true, 1),
        (delete(&all), true, 0),
        (delete(&old), false, 0),
    ] {
        let mut events = vec![start[0].clone(), text.clone(), start[2].clone(), delete];
        events.extend(is_handed.then(hand));
        for restarts in [false, true] {
            assert_eq!(deletes(&events, restarts), wanted);
        }
    }
}

/// What happens on Anna's device.
#[derive(Clone)]
enum Step {
    Hears(Box<Event>),
    Writes,
    Edits,
    Deletes(bool),
}

fn hears(event: Event) -> Step {
    Step::Hears(Box::new(event))
}

/// What Dora is sent of it: texts that say "changed", and deletes.
fn steps(mut steps: Vec<(u64, Step)>, group: &str, restarts: bool) -> [usize; 2] {
    steps.sort_by_key(|(heard, _)| *heard);
    let mut world = World::new();
    let anna = world.device("anna");
    world.settle();
    let now = world.now();
    for (heard, step) in steps {
        world.wait((now + heard).saturating_sub(world.now()));
        let mine = "SELECT id FROM message WHERE text = 'mine'";
        let id = world.sql(anna, mine, &[]);
        let id = id.first().map_or("", |row| row.text(0).unwrap()).to_owned();
        match step {
            Step::Hears(event) => world.deliver(*event),
            Step::Writes => world.write(anna, group, "mine"),
            Step::Edits => {
                let text = "changed".into();
                world.command(anna, Command::Edit { id, text });
            }
            Step::Deletes(for_everyone) => {
                let ids = vec![id];
                world.command(anna, Command::DeleteMessages { ids, for_everyone });
            }
        }
        world.settle();
        if restarts {
            world.restart(anna);
            world.settle();
        }
    }
    world.wait(LONG);
    let edits = texts(world.relays[0].events.iter(), "dora");
    [
        edits.iter().filter(|text| *text == "changed").count(),
        controls_to(&world, "dora", "group_delete_message"),
    ]
}

/// Anna changes or deletes a text while Ben is the admin, and does not know yet that he has added
/// Dora. When she is the admin she tells Dora, once.
#[test]
fn grp_043_046_msg_100_del_082_what_we_did_ourselves_reaches_who_we_did_not_know() {
    use Step::{Deletes, Edits, Writes};
    let old = ["anna", "ben", "carl"];
    let all = ["anna", "ben", "carl", "dora"];
    let (group, now) = (own_id("ben"), World::new().now());
    let by = |who: &str, what: Value, at: u64| hears(control(who, "anna", &group, what, now + at));
    let start = (500, by("ben", create("Harbour", &old), 0));
    let adds = |heard: u64| (heard, by("ben", added("dora"), 2_000));
    let hand = || {
        let hand = handed("ben", "anna", &group, now + 12_000);
        (12_500, by("ben", hand, 12_000))
    };
    let text_by = |who: &str| writes(who, "anna", &group, "mine", &old, now + 1_000);
    let delete_by = |who: &str| {
        let gone = json!({"type": "group_delete_message", "eventIds": [rumor(&text_by(who))]});
        hears(names(who, "anna", &group, gone, &old, now + 5_800))
    };
    let mut cases = Vec::new();
    for heard in [2_500, 9_000, 13_000] {
        for is_handed in [true, false] {
            let with = |step: Step| {
                let some = [start.clone(), (4_000, Writes), adds(heard), (5_500, step)];
                let hand = is_handed.then(hand);
                some.into_iter().chain(hand).collect::<Vec<_>>()
            };
            // If Anna knows her, Dora gets it at once.
            let knows = heard < 5_000;
            let late = usize::from(!knows && is_handed);
            cases.push((with(Deletes(true)), [0, usize::from(knows || is_handed)]));
            cases.push((with(Deletes(false)), [0, 0]));
            cases.push((with(Edits), [late, 0]));
        }
        // Carl deletes for everyone what she had deleted only for herself.
        let some = [start.clone(), adds(heard), (5_500, Deletes(false)), hand()];
        let carls = [(1_500, hears(text_by("carl"))), (6_000, delete_by("carl"))];
        cases.push(([&some[..], &carls].concat(), [0, 1]));
        // Another device of hers does it.
        let some = [start.clone(), adds(heard), hand()];
        let other = [(1_500, hears(text_by("anna"))), (6_000, delete_by("anna"))];
        cases.push(([&some[..], &other].concat(), [0, 1]));
    }
    // She is taken out and added again after it.
    let back = create("Harbour", &all);
    cases.push((
        vec![
            start,
            (4_000, Writes),
            (5_500, Deletes(true)),
            (6_500, by("ben", removed("anna"), 6_000)),
            (7_500, by("ben", back, 7_000)),
            hand(),
        ],
        [0, 1],
    ));
    for (n, (some, wanted)) in cases.into_iter().enumerate() {
        for restarts in [false, true] {
            assert_eq!(
                steps(some.clone(), &group, restarts),
                wanted,
                "{n} {restarts}"
            );
        }
    }
}

/// Anna deletes a text of Carl as the admin, and does not know that another device of hers has
/// added Dora. If that one had handed over before the delete, it counts for nobody.
#[test]
fn grp_046_del_082_a_delete_as_admin_reaches_who_we_did_not_know_if_it_counts() {
    use Step::Deletes;
    let old = ["anna", "ben", "carl"];
    let (group, now) = (own_id("anna"), World::new().now());
    let by = |who: &str, what: Value, at: u64| hears(control(who, "anna", &group, what, now + at));
    for (handed_at, wanted) in [(7_000, 1), (3_000, 0)] {
        let to_ben = handed("anna", "ben", &group, now + handed_at);
        let back = handed_on(&to_ben, "ben", "anna", &group, now + 12_000);
        let text = writes("carl", "anna", &group, "mine", &old, now + 1_000);
        let some = vec![
            (500, by("anna", create("Harbour", &old), 0)),
            (1_500, hears(text)),
            (5_500, Deletes(true)),
            (8_500, by("anna", to_ben, handed_at)),
            (9_000, by("anna", added("dora"), 2_000)),
            (12_500, by("ben", back, 12_000)),
        ];
        for restarts in [false, true] {
            let got = steps(some.clone(), &group, restarts);
            assert_eq!(got, [0, wanted], "{handed_at} {restarts}");
        }
    }
}

#[test]
fn grp_043_what_is_too_large_comes_after_full_envelopes() {
    for restarts in [false, true] {
        let mut it = harbour(1);
        it.only_new_ones();
        it.too_large(7_500);
        it.too_large(7_600);
        let mut all = Vec::new();
        for n in 0..3 {
            let words = format!("{n}{}", "\"\n".repeat(2_000));
            it.hears(it.carls(0, &words, 8_000 + n));
            all.push(format!("{words} 0"));
        }
        it.refuses();
        it.adds(0, &["dora"]);
        it.restart_if(restarts);
        it.connects();
        assert!(it.got("dora") == all);
        assert_eq!(it.rows(), [""; 0]);
        it.reads_no_more();
        it.is_done();
    }
}

#[test]
fn grp_043_del_065_what_is_too_large_takes_no_hidden_one_with_it() {
    for restarts in [false, true] {
        let mut it = harbour(1);
        it.deletes(vec![it.id_of("before"), it.id_of("after")]);
        it.too_large(8_000);
        it.refuses();
        it.adds(0, &["dora"]);
        it.hides(0);
        it.restart_if(restarts);
        it.connects();
        assert_eq!(it.rows(), [it.id_of("hidden")]);
        it.reads_no_more();
        assert!(it.got("dora").is_empty());
        it.shows(0);
        it.world.wait(LONG);
        assert_eq!(it.got("dora"), ["hidden 0"]);
        assert_eq!(it.rows(), [""; 0]);
        it.is_done();
    }
}

#[test]
fn grp_043_045_what_is_too_large_and_who_is_added_again() {
    for restarts in [false, true] {
        for connected in [false, true] {
            let mut it = harbour(1);
            it.too_large(5_000);
            it.refuses();
            it.adds(0, &["dora"]);
            it.restart_if(restarts);
            if connected {
                it.world.wait(LONG);
            }
            let (group, member) = (it.groups[0].clone(), id("dora"));
            it.command(Command::RemoveMember { group, member });
            assert_eq!(it.count("SELECT 1 FROM older_ready"), 0);
            it.adds(0, &["dora"]);
            assert_eq!(it.rows().len(), 3);
            it.restart_if(restarts);
            it.connects();
            assert_eq!(it.got("dora"), ["after 0", "before 0", "hidden 0"]);
            assert_eq!(it.rows(), [""; 0]);
            it.is_done();
        }
    }
}

/// Anna writes something that no relay takes, and adds Dora. It has failed when the older
/// ones go: nobody has it, so Dora does not get it either, until somebody has it. Then it
/// goes by itself.
#[test]
fn grp_043_msg_020_a_failed_message_goes_when_somebody_has_it() {
    for restarts in [false, true] {
        for end in ["try again", "ticks", "a tick, and Ben goes", "deleted"] {
            let mut it = harbour(1);
            it.refuses();
            let chat = it.groups[0].clone();
            it.world.write(it.anna, &chat, "mine");
            it.world.wait(23 * 3_600_000);
            it.adds(0, &["dora"]);
            it.world.wait(2 * 3_600_000);
            let find = "SELECT id, state FROM message WHERE text = 'mine'";
            let row = it.world.sql(it.anna, find, &[]).remove(0);
            assert_eq!(row.integer(1), Ok(State::Failed as i64));
            let mine = row.text(0).unwrap().to_owned();
            it.restart_if(restarts);
            it.connects();
            assert_eq!(it.got("dora"), ["after 0", "before 0", "hidden 0"]);
            assert_eq!(it.rows(), std::slice::from_ref(&mine));
            it.reads_no_more();
            let tags: [&[&str]; 2] = [&["e", &mine], &["receipt-type", "delivery"]];
            let tick = |who| by_hand(who, "anna", "", &tags, it.world.now());
            let (bens, carls) = (tick("ben"), tick("carl"));
            match end {
                "try again" => it.command(Command::Retry { id: mine }),
                "ticks" => {
                    it.hears(carls);
                    assert_eq!(it.rows().len(), 1);
                    it.hears(bens);
                }
                "deleted" => it.deletes(vec![mine]),
                _ => {
                    it.hears(carls);
                    let (group, member) = (chat, id("ben"));
                    it.command(Command::RemoveMember { group, member });
                }
            }
            it.world.wait(LONG);
            let mut expected = ["after 0", "before 0", "hidden 0"].to_vec();
            if end != "deleted" {
                expected.push("mine");
            }
            assert_eq!(it.got("dora"), expected, "{end} {restarts}");
            assert_eq!(it.rows(), [""; 0]);
        }
    }
}

/// Nobody has it, and then nobody is left who could confirm it. It has still failed.
#[test]
fn grp_009_msg_020_what_nobody_has_stays_failed_when_they_go() {
    for who in [["ben", "carl"], ["carl", "ben"]] {
        let mut it = harbour(1);
        it.refuses();
        let chat = it.groups[0].clone();
        it.world.write(it.anna, &chat, "mine");
        it.world.wait(26 * 3_600_000);
        for who in who {
            let (group, member) = (chat.clone(), id(who));
            it.command(Command::RemoveMember { group, member });
        }
        let state = it.world.sql(
            it.anna,
            "SELECT state FROM message WHERE text = 'mine'",
            &[],
        );
        assert_eq!(state[0].integer(0), Ok(State::Failed as i64));
    }
}

/// The app gave up on one reader, and a relay takes it for another one after that.
#[test]
fn grp_043_msg_020_a_late_yes_brings_a_failed_message_to_a_new_member() {
    let mut it = harbour(1);
    let (group, member) = (it.groups[0].clone(), id("ben"));
    it.command(Command::RemoveMember { group, member });
    it.refuses();
    let chat = it.groups[0].clone();
    it.world.write(it.anna, &chat, "mine");
    it.world.settle();
    it.adds(0, &["dora"]);
    // As it is when the app gives up on a reader.
    it.count("UPDATE message SET state = -1 WHERE text = 'mine' AND state = 0 RETURNING 1");
    it.world.relays[0].refuses = false;
    it.world.relays[0].refuses_for = Some("carl".into());
    it.world.wait(LONG);
    assert_eq!(it.got("dora"), ["after 0", "before 0", "hidden 0"]);
    assert_eq!(it.rows().len(), 1);
    it.world.relays[0].refuses_for = None;
    it.world.wait(LONG);
    assert_eq!(it.got("dora"), ["after 0", "before 0", "hidden 0", "mine"]);
    assert_eq!(it.rows(), [""; 0]);
}

/// Ben sent on a message of Carl. Later Anna hears that Carl was out then, and then that he
/// was not. Carl's own copy comes in between.
#[test]
fn grp_043_044_the_own_copy_of_what_is_out_of_sight_goes_to_a_new_member() {
    for restarts in [false, true] {
        let mut it = harbour(1);
        let own = it.carls(0, "own", 2_500);
        let items = [(&*rumor(&own), "carl", 2_500 + it.start, "own 0")];
        it.hears(it.news(0, history("anna", &items), 4_000));
        it.refuses();
        it.adds(0, &["dora"]);
        assert_eq!(it.rows().len(), 4);
        it.hears(it.news(0, removed("carl"), 1_500));
        it.hears(it.news(0, added("carl"), 3_000));
        assert_eq!(it.count("SELECT 1 FROM outside"), 1);
        it.connects();
        assert_eq!(it.got("dora"), ["after 0", "before 0", "hidden 0"]);
        assert_eq!(it.rows(), [rumor(&own)]);
        it.restart_if(restarts);
        it.hears(own);
        it.hears(it.news(0, added("carl"), 2_200));
        it.world.wait(LONG);
        assert_eq!(it.got("dora"), ["after 0", "before 0", "hidden 0", "own 0"]);
        assert_eq!(it.rows(), [""; 0]);
    }
}

/// After a day without a relay that takes it: once an hour, and at once if one connects.
#[test]
fn grp_043_msg_020_what_no_relay_took_for_a_day_still_goes() {
    for connects in [false, true] {
        let mut it = harbour(1);
        it.refuses();
        it.adds(0, &["dora"]);
        it.world.wait(26 * 3_600_000);
        let line = it.world.log.len();
        it.world.wait(5 * 3_600_000);
        assert_eq!(it.sent_since(line, "dora").len(), 3 * 5);
        if connects {
            it.world.relay_goes_away(0);
            it.world.relays[0].refuses = false;
            it.world.relay_comes_back(0);
            it.world.wait(1_000);
        } else {
            it.world.relays[0].refuses = false;
            it.world.wait(3_600_000);
        }
        assert_eq!(it.got("dora"), ["after 0", "before 0", "hidden 0"]);
        assert_eq!(it.rows(), [""; 0]);
    }
}

/// In the background it neither stays connected for that nor sends it with each look. It
/// goes when the person comes back to the app.
#[test]
fn grp_043_rel_028_what_no_relay_takes_costs_little_in_the_background() {
    let mut it = harbour(1);
    it.refuses();
    it.adds(0, &["dora"]);
    // The invitation is given up after a day. Until then it stays connected for that.
    it.world.wait(26 * 3_600_000);
    it.world.give(it.anna, Input::Visible(false));
    it.world.wait(600_000);
    assert!(!it.world.is_connected(it.anna, 0));
    let line = it.world.log.len();
    it.world.wait(5 * 3_600_000);
    let sent = it.sent_since(line, "dora").len() / 3;
    assert!(sent <= 5, "{sent}");
    it.world.relays[0].refuses = false;
    it.world.give(it.anna, Input::Visible(true));
    it.world.wait(1_000);
    assert_eq!(it.got("dora"), ["after 0", "before 0", "hidden 0"]);
    assert_eq!(it.rows(), [""; 0]);
}

impl Harbour {
    /// Carl writes every three seconds. The most seconds without a break that the app was
    /// connected in this time.
    fn longest_connection(&mut self, seconds: u64) -> u64 {
        let (mut now, mut longest) = (0, 0);
        for second in 0..seconds {
            if second % 3 == 0 {
                let (group, at) = (self.groups[0].clone(), self.world.now());
                self.hears(text("carl", "anna", &group, &second.to_string(), at));
            }
            self.world.wait(1_000);
            let relays = 0..self.world.relays.len();
            let is_open = relays
                .into_iter()
                .any(|n| self.world.is_connected(self.anna, n));
            now = if is_open { now + 1 } else { 0 };
            longest = longest.max(now);
        }
        longest
    }

    /// No relay takes what is for Dora, for a day, and the last attempt was just now.
    fn is_refused_for_a_day(&mut self) {
        for relay in &mut self.world.relays {
            relay.refuses_for = Some("dora".into());
        }
        self.adds(0, &["dora"]);
        self.world.wait(26 * 3_600_000);
        let line = self.world.log.len();
        while self.sent_since(line, "dora").is_empty() {
            self.world.wait(1_000);
        }
    }
}

#[test]
fn grp_043_rel_028_older_messages_that_nobody_takes_keep_no_connection_open() {
    let mut it = harbour(1);
    it.is_refused_for_a_day();
    let line = it.world.log.len();
    it.world.give(it.anna, Input::Visible(false));
    let longest = it.longest_connection(300);
    assert!((58..=61).contains(&longest), "{longest}");
    assert!(it.sent_since(line, "dora").is_empty());
}

/// One relay never says that it has given everything, so the look ends at its limit.
#[test]
fn grp_043_rel_028_nor_in_a_look_that_is_not_finished() {
    let mut it = harbour_in(World::with_relays(2), 1);
    it.is_refused_for_a_day();
    let line = it.world.log.len();
    it.world.give(it.anna, Input::Visible(false));
    it.world.wait(61_000);
    assert!(!it.world.is_connected(it.anna, 0));
    let any = it.world.relays[0].events[0].clone();
    it.world.publish(1, any);
    it.world.relays[1].never_ends = true;
    let longest = it.longest_connection(300);
    assert!((15..=21).contains(&longest), "{longest}");
    assert!(it.sent_since(line, "dora").is_empty());
}

/// What is new for a new member does: it connects, and stays a little longer.
#[test]
fn grp_043_rel_028_what_is_new_for_a_new_member_goes_in_the_background() {
    let mut it = harbour(1);
    it.refuses();
    it.adds(0, &["dora"]);
    it.hides(0);
    it.connects();
    assert_eq!(it.got("dora"), ["after 0", "before 0"]);
    it.world.give(it.anna, Input::Visible(false));
    it.world.wait(55_000);
    it.shows(0);
    assert_eq!(it.got("dora"), ["after 0", "before 0", "hidden 0"]);
    it.world.wait(10_000);
    assert!(it.world.is_connected(it.anna, 0));
    it.world.wait(11_000);
    assert!(!it.world.is_connected(it.anna, 0));
    it.adds(0, &["emil"]);
    it.world.wait(1_000);
    assert_eq!(it.got("emil"), ["after 0", "before 0", "hidden 0"]);
}

/// The store cannot note that they are done. Until it can, others who write bring no new
/// attempt and hold no connection.
#[test]
fn grp_043_rel_028_msg_020_what_is_done_is_not_done_again_before_it_is_noted() {
    let mut it = harbour(1);
    it.count(
        "CREATE TRIGGER broken BEFORE DELETE ON older
         BEGIN SELECT RAISE(ABORT, 'the disk is full'); END",
    );
    it.world.ran.clear();
    let line = it.world.log.len();
    it.adds(0, &["dora"]);
    it.world.give(it.anna, Input::Visible(false));
    let longest = it.longest_connection(300);
    assert!((58..=61).contains(&longest), "{longest}");
    assert_eq!(it.reads(), 1);
    assert_eq!(it.sent_since(line, "dora").len(), 3);
    assert!(!it.rows().is_empty());
    it.count("DROP TRIGGER broken");
    it.world.wait(LONG);
    assert_eq!(it.rows(), [""; 0]);
    assert_eq!(it.sent_since(line, "dora").len(), 3);
}

/// A message of Carl is being written when the relay says yes. The store finds the older ones
/// there still, and they are done all the same.
#[test]
fn grp_043_msg_020_what_is_being_noted_as_done_is_not_read_again() {
    let mut it = harbour(1);
    it.world.relays[0].slow_yes_ms = 2_000;
    it.world.ran.clear();
    it.adds(0, &["dora"]);
    assert_eq!((it.got("dora").len(), it.rows().len()), (3, 3));
    it.world.store_is_stuck(it.anna, true);
    it.hears(it.carls(0, "new", 11_000));
    let writes = |it: &Harbour| {
        let mut all = it.world.to_store(it.anna).iter();
        all.any(|statement| statement.sql.starts_with("INSERT INTO message"))
    };
    while !writes(&it) {
        it.world.step_store(it.anna);
        it.world.settle();
    }
    it.world.wait(2_000);
    it.world.store_is_stuck(it.anna, false);
    it.world.wait(LONG);
    assert_eq!(it.reads(), 1);
    assert_eq!(it.rows(), [""; 0]);
}

/// Anna keeps 400 messages from before her time, and Dora gets those that Ben sends on to Anna
/// later. One that has to go for newer ones does not wait for her any more.
#[test]
fn grp_043_044_what_the_limit_takes_does_not_wait() {
    let mut it = harbour(1);
    it.refuses();
    let old = |it: &Harbour, from: u64, to: u64| {
        let ids: Vec<String> = (from..to).map(|n| format!("{n:064x}")).collect();
        let at = |n: u64| it.start - 1_000_000 + n * 1_000;
        let items = ids
            .iter()
            .zip(from..)
            .map(|(id, n)| (&**id, "carl", at(n), "old"));
        let items: Vec<_> = items.collect();
        it.news(0, history("anna", &items), 6_500 + from)
    };
    it.hears(old(&it, 0, 1));
    it.adds(0, &["dora"]);
    assert_eq!(it.rows().len(), 4);
    for part in 0..4 {
        it.hears(old(&it, 1 + part * 100, 101 + part * 100));
    }
    let gone = "SELECT 1 FROM message WHERE id = printf('%064d', 0)";
    assert_eq!(it.count(gone), 0);
    it.connects();
    // All that Anna has now, each of them once.
    let got = it.got("dora");
    assert_eq!(&got[..3], ["after 0", "before 0", "hidden 0"]);
    assert_eq!(got.len(), 403);
    // Nothing is left that could go. At the next start the row goes too.
    it.restart_if(true);
    assert_eq!(it.rows(), [""; 0]);
}

/// Dora is new. Ben, who was admin before, sends on a false message with the id of a real one,
/// and Anna sends on the real one. Dora hears of the hand-over at any moment.
#[test]
fn grp_044_a_false_older_message_does_not_keep_out_the_real_one() {
    let (group, now) = (own_id("ben"), World::new().now());
    let real = text("carl", "anna", &group, "real", now - 9_000);
    let target = rumor(&real);
    let items = |words| history("dora", &[(&*target, "carl", now - 9_000, words)]);
    let everyone = ["anna", "ben", "carl", "dora"];
    let to = |by: &str, what: Value, at: u64| control(by, "dora", &group, what, now + at);
    let events = [
        to("ben", handed("ben", "anna", &group, now + 2_000), 2_000),
        to("ben", items("false"), 3_000),
        to("anna", items("real"), 4_000),
        to(
            "anna",
            json!({"type": "group_info_update", "groupName": "Pier"}),
            5_000,
        ),
    ];
    for restarts in [false, true] {
        for order in crate::members::orders(&events) {
            let mut world = World::new();
            world.sleep(10_000);
            let dora = world.device("dora");
            world.settle();
            world.deliver(to("ben", create("Harbour", &everyone), 0));
            for event in order {
                world.deliver(event);
                world.settle();
                if restarts {
                    world.restart(dora);
                    world.settle();
                }
            }
            assert_eq!(world.stored(dora, &group), ["real"]);
        }
    }
}

/// Carl changed a message. Dora gets it as he changed it, and then his first copy comes, but
/// not his change. She sees that it was changed.
#[test]
fn grp_043_msg_100_what_was_changed_stays_so_when_the_own_copy_comes() {
    for restarts in [false, true] {
        let mut it = harbour(1);
        let edit = json!({"type": "group_edit_message", "targetEventId": it.id_of("before"),
            "newText": "changed"});
        let edit = control("carl", "anna", &it.groups[0], edit, it.start + 6_500);
        it.hears(edit);
        let dora = it.world.device("dora");
        it.adds(0, &["dora"]);
        it.world.wait(5_000);
        let chat = it.groups[0].clone();
        let all = ["changed", "hidden 0", "after 0"];
        assert_eq!(it.world.stored(dora, &chat), all);
        if restarts {
            it.world.restart(dora);
        }
        it.hears(text("carl", "dora", &chat, "before 0", it.start + 1_000));
        assert_eq!(it.world.stored(dora, &chat), all);
        let edited = "SELECT 1 FROM message WHERE edited_at IS NOT NULL AND given_by IS NULL";
        assert_eq!(it.world.sql(dora, edited, &[]).len(), 1);
    }
}

/// Carl makes a message shorter that was too large for any envelope, after all else went.
#[test]
fn grp_043_msg_100_what_was_too_large_goes_when_it_is_shorter() {
    for restarts in [false, true] {
        let mut it = harbour(1);
        let large = it.too_large(8_000);
        it.refuses();
        it.adds(0, &["dora"]);
        it.restart_if(restarts);
        it.connects();
        assert_eq!(it.count("SELECT 1 FROM older"), 1);
        it.reads_no_more();
        let edit = json!({"type": "group_edit_message", "targetEventId": large,
            "newText": "short"});
        let edit = control("carl", "anna", &it.groups[0], edit, it.start + 9_000);
        it.hears(edit);
        it.world.wait(LONG);
        assert_eq!(it.got("dora"), ["after 0", "before 0", "hidden 0", "short"]);
        it.is_done();
    }
}

/// Dora has the text from Ben as it was. Anna is the admin after him, and gives it as it was
/// changed: that is what Dora sees then, whichever comes first. If she has it from Carl himself,
/// no admin can change it.
#[test]
fn grp_043_046_msg_100_the_changed_text_takes_the_place_of_the_one_before() {
    let (group, now) = (own_id("ben"), World::new().now() - 20_000);
    let by = |who: &str, what: Value, at: u64| control(who, "dora", &group, what, now + at);
    let all = ["anna", "ben", "carl", "dora"];
    let own = writes("carl", "dora", &group, "first", &all, now + 3_000);
    let id = unwrap_nip17(&own, &keys("dora")).unwrap().id;
    let gives = |words: &str| history("dora", &[(&*id, "carl", now + 3_000, words)]);
    let mut changed = gives("changed");
    let payload = changed["historyItems"][0]["payload"].as_str().unwrap();
    let mut payload: Value = serde_json::from_str(payload).unwrap();
    payload["editedAt"] = json!(now + 4_000);
    changed["historyItems"][0]["payload"] = json!(payload.to_string());
    let start = by("ben", create("Harbour", &all), 2_000);
    let events = [
        by("ben", gives("first"), 5_000),
        by("ben", handed("ben", "anna", &group, now + 12_000), 12_000),
        by("anna", changed, 13_000),
    ];
    let with_own = [own, events[1].clone(), events[2].clone()];
    let given = orders(&events).into_iter().map(|order| (order, "changed"));
    let own = orders(&with_own).into_iter().map(|order| (order, "first"));
    for (order, wanted) in given.chain(own) {
        let mut world = World::new();
        let dora = world.device("dora");
        world.settle();
        world.deliver(start.clone());
        for event in order {
            world.deliver(event);
            world.settle();
        }
        world.wait(5_000);
        assert_eq!(world.stored(dora, &group), [wanted]);
    }
}

/// An older text is on its way to Dora when Carl changes or deletes it, and that does not name her.
/// The relay says yes to the text only after that. So what is new still has to get to her. Returns
/// how many of it she gets.
fn after_a_late_yes(
    deletes: bool,
    how: &str,
    (yes_ms, restarts, names_her): (u64, bool, bool),
) -> usize {
    let mut it = harbour(1);
    let group = it.groups[0].clone();
    let (is_late, is_admin) = (how != "plain" && how != "is admin", how.contains("admin"));
    let makes_admin = || Command::MakeAdmin {
        group: group.clone(),
        member: id("dora"),
    };
    if how == "seems out" {
        it.hears(it.news(0, added("dora"), 2_000));
    } else {
        it.world.relays[0].slow_yes_ms = if is_late { 0 } else { yes_ms };
        it.adds(0, &["dora"]);
    }
    let mut text = it.carls(0, "before", 1_000);
    if is_late {
        it.world.wait(LONG);
        it.world.relays[0].slow_yes_ms = yes_ms;
        if is_admin {
            it.command(makes_admin());
            it.world.wait(LONG);
        }
        let at = match how {
            "seems out" => it.start + 6_500,
            _ => it.world.now(),
        };
        text = writes("carl", "anna", &group, "late", &["anna", "ben"], at);
        it.hears(text.clone());
    } else if is_admin {
        it.command(makes_admin());
    }
    it.world.wait(1_000);
    let word = if is_late { "late" } else { "before 0" };
    assert!(it.got("dora").iter().any(|text| text == word), "{how}");
    if how == "seems out" {
        it.hears(it.news(0, removed("dora"), 4_000));
    }
    let what = match deletes {
        true => json!({"type": "group_delete_message", "eventIds": [rumor(&text)]}),
        false => {
            json!({"type": "group_edit_message", "targetEventId": rumor(&text), "newText": "changed"})
        }
    };
    let to = &["anna", "ben", "dora"][..if names_her { 3 } else { 2 }];
    it.hears(names("carl", "anna", &group, what, to, it.world.now()));
    it.restart_if(restarts);
    it.world.wait(20_000);
    if how == "seems out" {
        it.hears(it.news(0, added("dora"), 5_000));
    }
    it.world.wait(LONG);
    let count = |it: &Harbour| match deletes {
        true => controls_to(&it.world, "dora", "group_delete_message"),
        false => it
            .got("dora")
            .iter()
            .filter(|text| *text == "changed")
            .count(),
    };
    let sent = count(&it);
    // And that is the end of it.
    it.restart_if(true);
    if !is_admin {
        it.adds(0, &["gus"]);
    }
    it.world.wait(LONG);
    assert_eq!(count(&it), sent, "{how} {yes_ms} {restarts} {names_her}");
    sent
}

#[test]
fn grp_043_msg_100_del_082_a_late_yes_counts_for_what_was_sent() {
    let (slow, late) = (4_000, 9_000);
    for deletes in [false, true] {
        for how in [
            "plain",
            "late text",
            "is admin",
            "late text, is admin",
            "seems out",
        ] {
            for when in [
                (0, false, false),
                (0, true, false),
                (slow, false, false),
                (slow, true, false),
                (late, false, false),
                (14_000, false, false),
            ] {
                assert!(
                    after_a_late_yes(deletes, how, when) > 0,
                    "{deletes} {how} {when:?}"
                );
            }
            // Who came back gets it all anew.
            if deletes || how != "seems out" {
                assert_eq!(
                    after_a_late_yes(deletes, how, (slow, false, true)),
                    0,
                    "{deletes} {how}"
                );
            }
        }
    }
}

/// The same with more than one change in that time, a yes that could not be noted at first, and a
/// fast and a slow relay. Of several texts in one envelope only the changed one goes again.
#[test]
fn grp_043_msg_100_del_082_what_comes_between_a_text_and_its_yes() {
    for case in ["twice", "then deleted", "not noted", "two relays"] {
        for restarts in [false, true] {
            let relays = if case == "two relays" { 2 } else { 1 };
            let mut it = harbour_in(World::with_relays(relays), 1);
            let group = it.groups[0].clone();
            it.world.relays[relays - 1].slow_yes_ms = 4_000;
            it.adds(0, &["dora"]);
            assert_eq!(it.got("dora"), ["after 0", "before 0", "hidden 0"]);
            let message = rumor(&it.carls(0, "before", 1_000));
            let change = |it: &mut Harbour, what: Value| {
                let now = it.world.now();
                it.hears(names("carl", "anna", &group, what, &["anna", "ben"], now));
            };
            let edit = |words: &str| json!({"type": "group_edit_message", "targetEventId": message, "newText": words});
            it.world.wait(1_000);
            match case {
                "twice" => {
                    change(&mut it, edit("between"));
                    it.world.wait(1_000);
                    change(&mut it, edit("changed"));
                }
                "then deleted" => {
                    change(&mut it, edit("between"));
                    it.world.wait(1_000);
                    let what = json!({"type": "group_delete_message", "eventIds": [message]});
                    change(&mut it, what);
                }
                "not noted" => {
                    it.world.store_fails(it.anna, 1);
                    it.world.wait(3_100);
                    assert_eq!(it.world.fails_left(it.anna), 0);
                    change(&mut it, edit("changed"));
                }
                _ => change(&mut it, edit("changed")),
            }
            it.restart_if(restarts);
            it.world.wait(LONG);
            it.restart_if(true);
            it.world.wait(LONG);
            let got = it.got("dora");
            let count = |words: &str| got.iter().filter(|text| *text == words).count();
            let deletes = controls_to(&it.world, "dora", "group_delete_message");
            let is_deleted = case == "then deleted";
            let sent = if is_deleted {
                deletes
            } else {
                count("changed")
            };
            let say = format!("{case} {restarts} {deletes} {got:?}");
            if restarts {
                // Nobody knows any more of an envelope that waits for its yes, so it goes again.
                assert!(sent > 0, "{say}");
            } else {
                let once = ["before 0", "hidden 0", "after 0"].map(count);
                assert_eq!((sent, once), (1, [1, 1, 1]), "{say}");
            }
            assert!(!is_deleted || count("between") == 0, "{say}");
        }
    }
}

/// The same if an earlier admin sends us the changed text only then.
#[test]
fn grp_043_046_msg_100_a_late_yes_is_none_to_what_we_are_given_since() {
    for restarts in [false, true] {
        let mut it = harbour(1);
        let (group, start) = (it.groups[0].clone(), it.start);
        let id = "ab".repeat(32);
        let gives = |words: &str, edited_at: Option<u64>, at: u64| {
            let mut all = history("anna", &[(&*id, "carl", start + 1_500, words)]);
            let payload = all["historyItems"][0]["payload"].as_str().unwrap();
            let mut payload: Value = serde_json::from_str(payload).unwrap();
            if let Some(edited_at) = edited_at {
                payload["editedAt"] = json!(edited_at);
            }
            all["historyItems"][0]["payload"] = json!(payload.to_string());
            control("ben", "anna", &group, all, start + at)
        };
        it.hears(gives("first", None, 5_000));
        it.world.relays[0].slow_yes_ms = 4_000;
        it.adds(0, &["dora"]);
        assert!(it.got("dora").contains(&"first".to_owned()));
        it.world.wait(1_000);
        it.hears(gives("changed", Some(start + 6_000), 6_500));
        it.restart_if(restarts);
        it.world.wait(LONG);
        assert!(it
            .world
            .stored(it.anna, &group)
            .contains(&"changed".to_owned()));
        assert!(it.got("dora").contains(&"changed".to_owned()), "{restarts}");
    }
}

/// Dora has a text from Carl himself. What an admin sends of it never changes what she reads, also
/// not if the same or a later admin sends it again, in any order. Only Carl can change it. And it
/// stays his, also if that admin turns out not to have been one. Who has it only from an admin gets
/// the changed text.
#[test]
fn grp_043_046_msg_100_no_admin_changes_what_the_writer_sent_us() {
    let (group, now) = (own_id("ben"), World::new().now() - 30_000);
    let by = |who: &str, what: Value, at: u64| control(who, "dora", &group, what, now + at);
    let all = ["anna", "ben", "carl", "dora"];
    let own = || writes("carl", "dora", &group, "first", &all, now + 3_000);
    let id = unwrap_nip17(&own(), &keys("dora")).unwrap().id;
    let gives = |words: &str, edited_at: Option<u64>| {
        let mut all = history("dora", &[(&*id, "carl", now + 3_000, words)]);
        let payload = all["historyItems"][0]["payload"].as_str().unwrap();
        let mut payload: Value = serde_json::from_str(payload).unwrap();
        if let Some(at) = edited_at {
            payload["editedAt"] = json!(now + at);
        }
        all["historyItems"][0]["payload"] = json!(payload.to_string());
        all
    };
    let first = || by("ben", gives("first", None), 5_000);
    let changed = || by("ben", gives("changed", Some(4_000)), 8_000);
    let hands = || by("ben", handed("ben", "anna", &group, now + 12_000), 12_000);
    let later = || by("anna", gives("changed", Some(4_000)), 13_000);
    let edit = json!({"type": "group_edit_message", "targetEventId": id, "newText": "by carl"});
    let edit = || by("carl", edit.clone(), 9_000);
    for (events, wanted, is_own) in [
        (vec![own(), first(), changed()], "first", true),
        (vec![own(), changed()], "first", true),
        (vec![own(), first(), hands(), later()], "first", true),
        (vec![own(), hands(), later()], "first", true),
        (vec![own(), first(), changed(), edit()], "by carl", true),
        (vec![first(), changed()], "changed", false),
        (vec![first(), hands(), later()], "changed", false),
    ] {
        for (n, order) in orders(&events).into_iter().enumerate() {
            for restarts in [false, true] {
                let mut world = World::new();
                let dora = world.device("dora");
                world.settle();
                world.deliver(by("ben", create("Harbour", &all), 2_000));
                for event in &order {
                    world.deliver(event.clone());
                    world.settle();
                    if restarts {
                        world.restart(dora);
                        world.settle();
                    }
                }
                world.wait(5_000);
                let case = format!("{wanted} {} {n} {restarts}", events.len());
                assert_eq!(world.stored(dora, &group), [wanted], "{case}");
                let given = world.sql(
                    dora,
                    "SELECT 1 FROM message WHERE given_by IS NOT NULL",
                    &[],
                );
                assert_eq!(given.is_empty(), is_own, "{case}");
            }
        }
    }
}
