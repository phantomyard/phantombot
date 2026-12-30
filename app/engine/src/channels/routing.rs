//! Channel-neutral group addressing and prompt-envelope formatting.
//! These pure helpers do not authenticate a sender or start a turn.
use std::{collections::BTreeMap, time::Duration};

use tokio::time::Instant;

use crate::js;

pub const PHANTOM_HANDOFF_BUDGET: u64 = 10_000;
pub const MAX_WHOLE_HANDOFF_BYTES: usize = 8_000;
pub const GROUP_BUFFER_MAX: usize = 100;
pub const GROUP_BUFFER_TEXT_MAX: usize = 2_000;

// ECMAScript non-Unicode /i canonicalization: a non-ASCII character may not
// fold to ASCII, and a multi-code-unit uppercase mapping stays unchanged.
// This keeps K and ſ from accidentally becoming k/s mentions in Rust regexes.
fn canonical(c: char) -> char {
    if c.len_utf16() != 1 {
        return c;
    }
    let mut upper = c.to_uppercase();
    let first = upper.next().unwrap();
    if upper.next().is_some() || (!c.is_ascii() && first.is_ascii()) {
        c
    } else {
        first
    }
}

fn matches(text: &str, name: &str, at: bool) -> bool {
    let text: Vec<char> = text.chars().map(canonical).collect();
    let needle: Vec<char> = name.chars().map(canonical).collect();
    if needle.is_empty() {
        return false;
    }
    let letter = |c: char| c.is_ascii_alphabetic();
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    for (start, candidate) in text.windows(needle.len()).enumerate() {
        if candidate != needle {
            continue;
        }
        let end = start + needle.len();
        if at {
            if start == 0 || text[start - 1] != '@' {
                continue;
            }
            if start >= 2 && (word(text[start - 2]) || text[start - 2] == '@') {
                continue;
            }
            if text.get(end).copied().is_some_and(word) {
                continue;
            }
        } else if (start > 0 && letter(text[start - 1]))
            || text.get(end).copied().is_some_and(letter)
        {
            continue;
        }
        return true;
    }
    false
}

fn match_names(text: &str, names: &[String], at: bool) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in names {
        if !name.is_empty()
            && !out.iter().any(|n| n.to_lowercase() == name.to_lowercase())
            && matches(text, name, at)
        {
            out.push(name.clone());
        }
    }
    out
}

pub fn match_persona_names(text: &str, names: &[String]) -> Vec<String> {
    match_names(text, names, false)
}

pub fn match_at_mentions(text: &str, names: &[String]) -> Vec<String> {
    match_names(text, names, true)
}

/// Human name-bearing messages replace the addressed set; an unnamed follow-up
/// keeps it. Phantom mentions must use the separate handoff gate below.
pub fn decide_group_reply(
    self_name: &str,
    matched: &[String],
    last_addressed: &[String],
) -> (bool, Vec<String>) {
    let next = if matched.is_empty() {
        last_addressed
    } else {
        matched
    };
    (
        next.iter()
            .any(|name| name.to_lowercase() == self_name.to_lowercase()),
        next.to_vec(),
    )
}

pub fn sanitize_envelope_field(text: &str) -> String {
    let mut out = String::new();
    let mut space = false;
    for c in text.chars() {
        // Same whitespace class as ECMAScript \s (not Rust's extra U+0085).
        if js::trim(&c.to_string()).is_empty() {
            space = !out.is_empty();
            continue;
        }
        if space {
            out.push(' ');
            space = false;
        }
        out.push(match c {
            '[' => '［',
            ']' => '］',
            _ => c,
        });
    }
    out
}

pub fn format_group_context_line(from: &str, text: &str) -> String {
    js::trim(&format!(
        "{}: {}",
        sanitize_envelope_field(from),
        sanitize_envelope_field(text)
    ))
    .to_owned()
}

pub fn format_group_context(entries: &[(String, String)]) -> String {
    if entries.is_empty() {
        return String::new();
    }
    let lines: Vec<String> = entries
        .iter()
        .map(|(from, text)| format_group_context_line(from, text))
        .collect();
    format!(
        "[Recent group messages you saw but didn't reply to, for context:\n{}\n]",
        lines.join("\n")
    )
}

/// When a message reached this host. A repeat after a failed delivery keeps the
/// first arrival. The sender's timestamp is not used: its clock can be hours
/// off, and teammates count by arrival too.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Arrival {
    /// Orders messages among themselves, exactly.
    pub at: Instant,
    /// The same moment on the wall clock (ms), which our own handoffs are
    /// stamped with because other processes send them.
    pub ms: u64,
}

impl Arrival {
    pub fn new(at: Instant) -> Self {
        let waited = at.elapsed().as_millis() as u64;
        Self {
            at,
            ms: (js::now_ms() as u64).saturating_sub(waited),
        }
    }
}

/// Messages of all groups that have arrived and are not delivered yet, by id.
#[derive(Default)]
pub struct Undelivered(BTreeMap<String, Arrival>);

impl Undelivered {
    /// One whose delivery failed comes again; it keeps its place.
    pub fn arrived(&mut self, id: &str, at: Instant) -> Arrival {
        *self
            .0
            .entry(id.to_owned())
            .or_insert_with(|| Arrival::new(at))
    }

    pub fn delivered(&mut self, id: &str) {
        self.0.remove(id);
    }

    fn oldest(&self) -> Option<Instant> {
        self.0.values().map(|arrival| arrival.at).min()
    }
}

/// How long a message may wait unseen, in the reader's queue, while a catch-up
/// pull delivers a newer one.
const OVERTAKEN: Duration = Duration::from_secs(60 * 60);

/// One instance per group. The caller must authenticate membership, establish
/// bot identity, and exclude own echoes before recording a phantom handoff.
/// Count handoffs to *all* teammates, including ones not addressed to this bot.
#[derive(Clone, Debug)]
pub struct HandoffBudget {
    limit: u64,
    /// When people refilled it, when teammates' handoffs arrived, and when we
    /// sent ours (ms), each oldest first. Messages can be judged out of order,
    /// because one whose delivery failed comes again. So each is judged as of
    /// its arrival, from the refill before it: a refill deletes nothing, or a
    /// repeat from before it would find its spent budget gone.
    refills: Vec<Arrival>,
    theirs: Vec<Instant>,
    own: Vec<u64>,
    paused_notified: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct HandoffDecision {
    pub wake: bool,
    pub pause_notice: Option<String>,
    /// True only when this wake came from a phantom teammate's handoff, not a
    /// human message. Drives the phantom-wake prompt and SILENT handling.
    pub woken_by_phantom: bool,
}

impl Default for HandoffBudget {
    fn default() -> Self {
        Self::new(PHANTOM_HANDOFF_BUDGET)
    }
}

impl HandoffBudget {
    /// Injectable limit mirrors the server's handoffBudget test seam.
    pub fn new(limit: u64) -> Self {
        Self {
            limit,
            refills: Vec::new(),
            theirs: Vec::new(),
            own: Vec::new(),
            paused_notified: false,
        }
    }

    /// Add to a log, oldest first.
    fn log<T: Ord>(entries: &mut Vec<T>, entry: T) {
        let place = entries.partition_point(|other| *other <= entry);
        entries.insert(place, entry);
    }

    /// Drop what no message from `since` on can need: everything up to the last
    /// refill before it. Never by size, or a repeat could be judged wrongly.
    fn forget_before(&mut self, since: Instant) {
        let before = self.refills.partition_point(|refill| refill.at <= since);
        if before > 0 {
            self.refills.drain(..before - 1);
            let refill = self.refills[0];
            self.theirs.retain(|at| *at > refill.at);
            self.own.retain(|sent| *sent > refill.ms);
        }
    }

    /// A person spoke: every handoff from before that is refilled.
    pub fn human_message(&mut self, arrival: Arrival) {
        if !self.refilled_since(arrival) {
            self.paused_notified = false;
        }
        Self::log(&mut self.refills, arrival);
    }

    /// Whether a person refilled it after this message arrived.
    fn refilled_since(&self, arrival: Arrival) -> bool {
        self.refills.last().is_some_and(|last| last.at > arrival.at)
    }

    /// Handoffs up to this arrival, from the last refill before it.
    fn spent(&self, arrival: Arrival) -> u64 {
        let refill = self.refills.iter().rfind(|refill| refill.at <= arrival.at);
        let theirs = |until| self.theirs.partition_point(|at| *at <= until);
        let own = |until| self.own.partition_point(|sent| *sent <= until);
        let (their_start, own_start) =
            refill.map_or((0, 0), |refill| (theirs(refill.at), own(refill.ms)));
        // The wall clock can be set back between the two.
        (theirs(arrival.at) - their_start + own(arrival.ms).saturating_sub(own_start)) as u64
    }

    /// Whether a message hands off to anyone but its sender. It counts once,
    /// however many teammates it names. One rule for our own messages and
    /// theirs, so every phantom's count agrees.
    fn is_handoff(text: &str, sender_name: &str, roster: &[String]) -> bool {
        let others: Vec<String> = roster
            .iter()
            .filter(|n| n.to_lowercase() != sender_name.to_lowercase())
            .cloned()
            .collect();
        !match_at_mentions(text, &others).is_empty()
    }

    pub fn phantom_message(
        &mut self,
        text: &str,
        arrival: Arrival,
        sender_name: &str,
        roster: &[String],
        self_name: &str,
    ) -> HandoffDecision {
        if !Self::is_handoff(text, sender_name, roster) {
            return HandoffDecision {
                wake: false,
                pause_notice: None,
                woken_by_phantom: false,
            };
        }
        Self::log(&mut self.theirs, arrival.at);
        let for_us = !match_at_mentions(text, &[self_name.to_owned()]).is_empty();
        let wake = for_us && self.spent(arrival) <= self.limit;
        // A repeat from before the last refill stays asleep, but nobody has to
        // say "continue" again.
        let paused = for_us && !wake && !self.refilled_since(arrival);
        let pause_notice = if paused && !self.paused_notified {
            self.paused_notified = true;
            Some(format!(
                "⏸ Paused: {} phantom handoffs since a human spoke. Say \"continue\" to carry on.",
                self.limit
            ))
        } else {
            None
        };
        HandoffDecision {
            wake,
            pause_notice,
            woken_by_phantom: wake,
        }
    }
}

/// Addressing state for one group. Callers establish sender identity and
/// membership before passing live messages here.
#[derive(Clone, Default)]
pub struct GroupAddressing {
    last_addressed: Vec<String>,
    handoffs: HandoffBudget,
}

impl GroupAddressing {
    /// A message we sent ourselves, from a turn or a background run. It wakes
    /// nobody here, but teammates count its handoff, so we do too.
    pub fn own_message(&mut self, text: &str, sent_ms: u64, roster: &[String], self_name: &str) {
        if HandoffBudget::is_handoff(text, self_name, roster) {
            HandoffBudget::log(&mut self.handoffs.own, sent_ms);
        }
    }

    /// Call after each delivery. The budget keeps the history that a message
    /// still to be delivered, in whatever group, is judged by.
    pub fn forget_settled(&mut self, undelivered: &Undelivered) {
        let oldest = undelivered.oldest().unwrap_or_else(Instant::now);
        if let Some(since) = oldest.checked_sub(OVERTAKEN) {
            self.handoffs.forget_before(since);
        }
    }

    pub fn solo_human_message(&mut self, arrival: Arrival, self_name: &str) {
        self.handoffs.human_message(arrival);
        self.last_addressed = vec![self_name.to_owned()];
    }

    /// Rebuild the human thread from history without changing the live budget.
    pub fn replay_human_message(
        &mut self,
        text: &str,
        roster: &[String],
        self_name: &str,
        other_bot: bool,
    ) {
        if !other_bot {
            self.last_addressed = vec![self_name.to_owned()];
            return;
        }
        let matched = match_persona_names(text, roster);
        self.retain_current_addressees(roster);
        if !matched.is_empty() {
            self.last_addressed = matched;
        }
    }

    fn retain_current_addressees(&mut self, roster: &[String]) {
        self.last_addressed.retain(|name| {
            roster
                .iter()
                .any(|member| member.to_lowercase() == name.to_lowercase())
        });
    }

    pub fn human_message(
        &mut self,
        text: &str,
        arrival: Arrival,
        roster: &[String],
        self_name: &str,
    ) -> bool {
        self.handoffs.human_message(arrival);
        let matched = match_persona_names(text, roster);
        self.retain_current_addressees(roster);
        let (wake, addressed) = decide_group_reply(self_name, &matched, &self.last_addressed);
        self.last_addressed = addressed;
        wake
    }

    pub fn phantom_message(
        &mut self,
        text: &str,
        arrival: Arrival,
        sender_name: &str,
        roster: &[String],
        self_name: &str,
    ) -> HandoffDecision {
        self.handoffs
            .phantom_message(text, arrival, sender_name, roster, self_name)
    }
}

/// Shared prompt fragments interpolate the same runaway guard as admission.
pub fn handoff_prompt(team_guide: bool) -> String {
    if team_guide {
        format!("- Phantom-to-phantom handoffs share a budget of {PHANTOM_HANDOFF_BUDGET} per group; any human message\n  refills it. When it runs out the phantoms pause until a human writes.")
    } else {
        format!("  - Handoffs between phantoms share a budget of {PHANTOM_HANDOFF_BUDGET} per group. Any human message\n    refills it. When it is spent the woken phantom posts one pause notice and\n    runs no turn until a human writes.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::time::Duration;

    #[test]
    fn history_rebuilds_human_thread_without_refilling_handoff_budget() {
        let roster = ["Kai".to_owned(), "Lena".to_owned()];
        let mut group = GroupAddressing {
            handoffs: HandoffBudget::new(1),
            ..GroupAddressing::default()
        };
        assert!(
            group
                .phantom_message(
                    "@Kai check this",
                    Arrival::new(Instant::now()),
                    "Lena",
                    &roster,
                    "Kai"
                )
                .wake
        );
        group.replay_human_message("first message", &roster[..1], "Kai", false);
        group.replay_human_message("another message", &roster, "Kai", true);
        let exhausted = group.phantom_message(
            "@Kai again",
            Arrival::new(Instant::now()),
            "Lena",
            &roster,
            "Kai",
        );
        assert!(!exhausted.wake);
        assert!(exhausted.pause_notice.is_some());
        assert!(group.human_message("and this", Arrival::new(Instant::now()), &roster, "Kai"));
        group.replay_human_message("Lena, check this", &roster, "Kai", true);
        assert!(!group.human_message("and this", Arrival::new(Instant::now()), &roster, "Kai"));
    }

    #[test]
    fn our_own_handoffs_spend_the_shared_budget() {
        let roster = ["Kai", "Lena", "Robbie"].map(str::to_owned);
        let budget = || GroupAddressing {
            handoffs: HandoffBudget::new(3),
            ..GroupAddressing::default()
        };
        let start = Instant::now();
        let at = |ms: u64| Arrival {
            at: start + Duration::from_millis(ms),
            ms,
        };
        let (mut kai, mut lena) = (budget(), budget());
        // Kai's report names two teammates: one handoff on both sides. His
        // status line and his own name are none.
        for text in ["@Lena @Robbie please review", "All green", "@Kai"] {
            kai.own_message(text, 1, &roster, "Kai");
            lena.phantom_message(text, at(1), "Kai", &roster, "Lena");
            assert_eq!(
                kai.handoffs.spent(at(1)),
                lena.handoffs.spent(at(1)),
                "{text}"
            );
        }
        assert_eq!(kai.handoffs.spent(at(1)), 1);
        let to_kai = |kai: &mut GroupAddressing, ms| {
            kai.phantom_message("@Kai", at(ms), "Lena", &roster, "Kai")
        };
        assert!(to_kai(&mut kai, 2).wake);
        assert!(to_kai(&mut kai, 3).wake);
        let paused = to_kai(&mut kai, 4);
        assert!(!paused.wake && paused.pause_notice.is_some());
        // What we sent later is not held against a teammate who waited.
        kai.human_message("continue", at(9), &roster, "Kai");
        for _ in 0..3 {
            kai.own_message("@Lena one more", 20, &roster, "Kai");
        }
        assert!(to_kai(&mut kai, 19).wake);
        assert!(!to_kai(&mut kai, 20).wake);
        // Three of ours and one of Lena's came after this person's message.
        kai.human_message("continue", at(19), &roster, "Kai");
        assert_eq!(kai.handoffs.spent(at(20)), 4);
        kai.human_message("continue", at(20), &roster, "Kai");
        assert_eq!(kai.handoffs.spent(at(20)), 0);
    }

    /// A message whose delivery failed is judged again after later ones.
    #[test]
    fn a_repeated_message_counts_as_of_its_first_arrival() {
        let roster = ["Kai", "Lena"].map(str::to_owned);
        let start = Instant::now();
        let at = |ms: u64| Arrival {
            at: start + Duration::from_millis(ms),
            ms,
        };
        // A budget of one: 2 and 5 are over it, 5 because of our own at 4.
        let expected = [true, false, true, true, false, true, true];
        for repeated in [1, 2, 3, 5, 6, 7] {
            let mut kai = GroupAddressing {
                handoffs: HandoffBudget::new(1),
                ..GroupAddressing::default()
            };
            let mut hear = |ms: u64| match ms {
                3 | 6 => (
                    kai.human_message("Kai, continue", at(ms), &roster, "Kai"),
                    None,
                ),
                4 => {
                    kai.own_message("@Lena", ms, &roster, "Kai");
                    (true, None)
                }
                _ => {
                    let heard = kai.phantom_message("@Kai", at(ms), "Lena", &roster, "Kai");
                    (heard.wake, heard.pause_notice)
                }
            };
            // Peers got every message in order; Kai gets `repeated` last.
            (1..=7).filter(|ms| *ms != repeated).for_each(|ms| {
                hear(ms);
            });
            let (wake, notice) = hear(repeated);
            assert_eq!(wake, expected[repeated as usize - 1], "message {repeated}");
            // A person has said "continue" since.
            assert_eq!(notice, None, "message {repeated}");
            assert_eq!(kai.handoffs.spent(at(7)), 1, "message {repeated}");
            // A repeated refill does not announce the same pause twice.
            let next = |kai: &mut GroupAddressing| {
                kai.phantom_message("@Kai", at(8), "Lena", &roster, "Kai")
                    .pause_notice
            };
            assert!(next(&mut kai).is_some(), "message {repeated}");
            kai.human_message("Kai, continue", at(3), &roster, "Kai");
            assert_eq!(next(&mut kai), None, "message {repeated}");
        }
    }

    /// People alone can speak any number of times before a repeat, and so can
    /// phantoms. Neither may change what the repeat was told at first.
    #[test]
    fn an_undelivered_message_keeps_the_history_it_is_judged_by() {
        let roster = ["Kai", "Lena"].map(str::to_owned);
        let hour = Duration::from_secs(3600);
        let start = Instant::now();
        for over_budget in [false, true] {
            for people in [true, false] {
                let mut undelivered = Undelivered::default();
                let mut kai = GroupAddressing {
                    handoffs: HandoffBudget::new(1),
                    ..GroupAddressing::default()
                };
                let mut hear = |kai: &mut GroupAddressing, n: u32, person: bool, fails: bool| {
                    let id = n.to_string();
                    let arrival = undelivered.arrived(&id, start + hour * n);
                    let mut heard = kai.clone();
                    let wake = if person {
                        heard.human_message("Kai, continue", arrival, &roster, "Kai")
                    } else {
                        heard
                            .phantom_message("@Kai", arrival, "Lena", &roster, "Kai")
                            .wake
                    };
                    if !fails {
                        undelivered.delivered(&id);
                        let oldest = undelivered.oldest().unwrap_or(arrival.at);
                        heard.handoffs.forget_before(oldest);
                        *kai = heard;
                    }
                    wake
                };
                // Spent, refilled, and spent again if this one is to be over.
                assert!(hear(&mut kai, 1, false, false));
                hear(&mut kai, 2, true, false);
                if over_budget {
                    assert!(hear(&mut kai, 3, false, false));
                }
                assert_eq!(hear(&mut kai, 4, false, true), !over_budget);
                for n in 5..100 {
                    hear(&mut kai, n, people || n == 5, false);
                }
                assert_eq!(hear(&mut kai, 4, false, false), !over_budget);
                // Nobody waits any more: only the last refill still matters.
                hear(&mut kai, 100, true, false);
                let kept = &kai.handoffs;
                assert_eq!((kept.refills.len(), kept.theirs.len()), (1, 0));
                assert!(hear(&mut kai, 101, false, false));
                assert!(!hear(&mut kai, 102, false, false));
            }
        }
    }

    #[test]
    fn settled_history_goes_unless_a_message_still_waits_for_it() {
        let hour = Duration::from_secs(3600);
        // Far enough ahead that a freshly started computer can subtract.
        let start = Instant::now() + hour * 10;
        let at = |n: u32| Arrival {
            at: start + hour * n,
            ms: 3_600_000 * u64::from(n),
        };
        let mut undelivered = Undelivered::default();
        undelivered.arrived("waiting", at(4).at);
        undelivered.arrived("newer", at(9).at);
        let mut kai = GroupAddressing::default();
        for n in [0, 1, 4, 5] {
            kai.handoffs.human_message(at(n));
            kai.handoffs.own.push(at(n).ms + 1);
        }
        // It waits since 4, and an overtaken one may be an hour older.
        kai.forget_settled(&undelivered);
        assert_eq!(kai.handoffs.refills, [at(1), at(4), at(5)]);
        assert_eq!(kai.handoffs.own.len(), 3);
        undelivered.delivered("waiting");
        kai.forget_settled(&undelivered);
        assert_eq!(kai.handoffs.refills, [at(5)]);
        assert_eq!(kai.handoffs.own.len(), 1);
    }

    #[test]
    fn history_drops_an_addressee_removed_during_replay() {
        let mut group = GroupAddressing::default();
        let roster = ["Kai".to_owned(), "Lena".to_owned(), "Robbie".to_owned()];
        group.replay_human_message("Kai, check this", &roster, "Kai", true);
        group.replay_human_message("and this", &roster[1..], "Kai", true);
        assert!(!group.human_message("one more", Arrival::new(Instant::now()), &roster, "Kai"));
    }

    #[test]
    fn human_follow_up_cannot_reuse_addressing_after_roster_removal() {
        let mut group = GroupAddressing::default();
        let roster = ["Kai".to_owned(), "Lena".to_owned()];
        assert!(group.human_message(
            "Kai, check this",
            Arrival::new(Instant::now()),
            &roster,
            "Kai"
        ));
        assert!(group.human_message("and this", Arrival::new(Instant::now()), &roster, "Kai"));
        assert!(!group.human_message(
            "and this",
            Arrival::new(Instant::now()),
            &roster[1..],
            "Kai"
        ));
        assert!(!group.human_message("and this", Arrival::new(Instant::now()), &roster, "Kai"));
    }

    #[test]
    fn recorded_typescript_routing() {
        let fixture: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/channel-routing-ts.json"))
                .unwrap();
        for row in fixture["names"].as_array().unwrap() {
            let names: Vec<String> = serde_json::from_value(fixture["nameRoster"].clone()).unwrap();
            let text = row["text"].as_str().unwrap();
            assert_eq!(
                serde_json::json!(match_persona_names(text, &names)),
                row["persona"],
                "{text:?}"
            );
            assert_eq!(
                serde_json::json!(match_at_mentions(text, &names)),
                row["at"],
                "{text:?}"
            );
        }
        for row in fixture["decisions"].as_array().unwrap() {
            let matched: Vec<String> = serde_json::from_value(row["matched"].clone()).unwrap();
            let last: Vec<String> = serde_json::from_value(row["lastAddressed"].clone()).unwrap();
            let (reply, next) = decide_group_reply(row["self"].as_str().unwrap(), &matched, &last);
            assert_eq!(
                serde_json::json!({"reply":reply,"nextLastAddressed":next}),
                row["expected"]
            );
        }
        for row in fixture["context"].as_array().unwrap() {
            let entries: Vec<(String, String)> = row["entries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| {
                    (
                        e["from"].as_str().unwrap().to_owned(),
                        e["text"].as_str().unwrap().to_owned(),
                    )
                })
                .collect();
            assert_eq!(
                format_group_context(&entries),
                row["expected"].as_str().unwrap()
            );
        }
        assert_eq!(
            handoff_prompt(true),
            fixture["teamPrompt"].as_str().unwrap()
        );
        assert_eq!(
            handoff_prompt(false),
            fixture["groupPrompt"].as_str().unwrap()
        );
        assert_eq!(
            PHANTOM_HANDOFF_BUDGET,
            fixture["handoffBudget"].as_u64().unwrap()
        );
    }

    #[test]
    fn handoffs_count_all_teammates_pause_once_and_reset_on_human() {
        let roster = vec!["Kai".into(), "Lena".into(), "Omar".into()];
        let mut budget = HandoffBudget::new(2);
        // Self-mentions and name-only chatter consume no budget.
        assert!(
            !budget
                .phantom_message(
                    "@Omar / Kai approved",
                    Arrival::new(Instant::now()),
                    "Omar",
                    &roster,
                    "Kai"
                )
                .wake
        );
        assert!(
            budget
                .phantom_message(
                    "@Kai review",
                    Arrival::new(Instant::now()),
                    "Omar",
                    &roster,
                    "Kai"
                )
                .wake
        );
        assert!(
            !budget
                .phantom_message(
                    "@Lena review",
                    Arrival::new(Instant::now()),
                    "Omar",
                    &roster,
                    "Kai"
                )
                .wake
        );
        let paused = budget.phantom_message(
            "@Kai review",
            Arrival::new(Instant::now()),
            "Lena",
            &roster,
            "Kai",
        );
        assert!(!paused.wake);
        assert_eq!(
            paused.pause_notice.as_deref(),
            Some("⏸ Paused: 2 phantom handoffs since a human spoke. Say \"continue\" to carry on.")
        );
        assert_eq!(
            budget
                .phantom_message(
                    "@Kai again",
                    Arrival::new(Instant::now()),
                    "Lena",
                    &roster,
                    "Kai"
                )
                .pause_notice,
            None
        );
        budget.human_message(Arrival::new(Instant::now()));
        assert!(
            budget
                .phantom_message(
                    "@Kai continue",
                    Arrival::new(Instant::now()),
                    "Lena",
                    &roster,
                    "Kai"
                )
                .wake
        );
        assert!(
            budget
                .phantom_message(
                    "@Kai next",
                    Arrival::new(Instant::now()),
                    "Lena",
                    &roster,
                    "Kai"
                )
                .wake
        );
        assert!(budget
            .phantom_message(
                "@Kai cap",
                Arrival::new(Instant::now()),
                "Lena",
                &roster,
                "Kai"
            )
            .pause_notice
            .is_some());
    }

    #[test]
    fn default_budget_is_not_a_pacing_limit() {
        let mut budget = HandoffBudget::default();
        for _ in 0..10_000 {
            assert!(
                budget
                    .phantom_message(
                        "@Kai ship",
                        Arrival::new(Instant::now()),
                        "Lena",
                        &["Kai".into()],
                        "Kai"
                    )
                    .wake
            );
        }
        assert!(
            !budget
                .phantom_message(
                    "@Kai stop",
                    Arrival::new(Instant::now()),
                    "Lena",
                    &["Kai".into()],
                    "Kai"
                )
                .wake
        );
    }
}
