//! Channel-neutral group addressing and prompt-envelope formatting.
//! These pure helpers do not authenticate a sender or start a turn.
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

/// One instance per group. The caller must authenticate membership, establish
/// bot identity, and exclude own echoes before recording a phantom handoff.
/// Count handoffs to *all* teammates, including ones not addressed to this bot.
#[derive(Clone, Debug)]
pub struct HandoffBudget {
    limit: u64,
    /// Teammates' handoffs since a person last spoke.
    count: u64,
    /// When we sent ours (ms). Every message is judged as of its arrival, on the
    /// same clock: what we sent while it waited is neither held against it nor
    /// refilled by it.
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
            count: 0,
            own: Vec::new(),
            paused_notified: false,
        }
    }

    /// A person's message arrived at `at_ms`: what we sent after that is still
    /// spent.
    pub fn human_message(&mut self, at_ms: u64) {
        self.count = 0;
        self.own.retain(|sent| *sent > at_ms);
        self.paused_notified = false;
    }

    fn spent(&self, at_ms: u64) -> u64 {
        let own = self.own.iter().filter(|sent| **sent <= at_ms).count();
        self.count.saturating_add(own as u64)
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
        at_ms: u64,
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
        self.count = self.count.saturating_add(1);
        let for_us = !match_at_mentions(text, &[self_name.to_owned()]).is_empty();
        let wake = for_us && self.spent(at_ms) <= self.limit;
        let pause_notice = if for_us && !wake && !self.paused_notified {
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
            self.handoffs.own.push(sent_ms);
        }
    }

    pub fn solo_human_message(&mut self, at_ms: u64, self_name: &str) {
        self.handoffs.human_message(at_ms);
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
        at_ms: u64,
        roster: &[String],
        self_name: &str,
    ) -> bool {
        self.handoffs.human_message(at_ms);
        let matched = match_persona_names(text, roster);
        self.retain_current_addressees(roster);
        let (wake, addressed) = decide_group_reply(self_name, &matched, &self.last_addressed);
        self.last_addressed = addressed;
        wake
    }

    pub fn phantom_message(
        &mut self,
        text: &str,
        at_ms: u64,
        sender_name: &str,
        roster: &[String],
        self_name: &str,
    ) -> HandoffDecision {
        self.handoffs
            .phantom_message(text, at_ms, sender_name, roster, self_name)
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

    #[test]
    fn history_rebuilds_human_thread_without_refilling_handoff_budget() {
        let roster = ["Kai".to_owned(), "Lena".to_owned()];
        let mut group = GroupAddressing {
            handoffs: HandoffBudget::new(1),
            ..GroupAddressing::default()
        };
        assert!(
            group
                .phantom_message("@Kai check this", 9, "Lena", &roster, "Kai")
                .wake
        );
        group.replay_human_message("first message", &roster[..1], "Kai", false);
        group.replay_human_message("another message", &roster, "Kai", true);
        let exhausted = group.phantom_message("@Kai again", 9, "Lena", &roster, "Kai");
        assert!(!exhausted.wake);
        assert!(exhausted.pause_notice.is_some());
        assert!(group.human_message("and this", 0, &roster, "Kai"));
        group.replay_human_message("Lena, check this", &roster, "Kai", true);
        assert!(!group.human_message("and this", 0, &roster, "Kai"));
    }

    #[test]
    fn our_own_handoffs_spend_the_shared_budget() {
        let roster = ["Kai".to_owned(), "Lena".to_owned()];
        let budget = || GroupAddressing {
            handoffs: HandoffBudget::new(3),
            ..GroupAddressing::default()
        };
        let roster = [&roster[..], &["Robbie".to_owned()]].concat();
        let (mut kai, mut lena) = (budget(), budget());
        // Kai's report names two teammates: one handoff on both sides. His
        // status line and his own name are none.
        for text in ["@Lena @Robbie please review", "All green", "@Kai"] {
            kai.own_message(text, 1, &roster, "Kai");
            lena.phantom_message(text, 9, "Kai", &roster, "Lena");
            assert_eq!(kai.handoffs.spent(9), lena.handoffs.spent(9), "{text}");
        }
        assert_eq!(kai.handoffs.spent(9), 1);
        for _ in 0..2 {
            assert!(kai.phantom_message("@Kai", 9, "Lena", &roster, "Kai").wake);
        }
        let spent = kai.phantom_message("@Kai", 9, "Lena", &roster, "Kai");
        assert!(!spent.wake && spent.pause_notice.is_some());
        // A message is judged as of its arrival, however late that happens: what
        // we sent since is not held against a teammate, nor refilled by a person.
        kai.human_message("continue", 9, &roster, "Kai");
        for sent in [20, 20, 20] {
            kai.own_message("@Lena one more", sent, &roster, "Kai");
        }
        let waited = kai.phantom_message("@Kai", 19, "Lena", &roster, "Kai");
        assert!(waited.wake);
        assert!(!kai.phantom_message("@Kai", 20, "Lena", &roster, "Kai").wake);
        kai.human_message("continue", 19, &roster, "Kai");
        assert_eq!(kai.handoffs.spent(20), 3);
        kai.human_message("continue", 20, &roster, "Kai");
        assert_eq!(kai.handoffs.spent(20), 0);
    }

    #[test]
    fn history_drops_an_addressee_removed_during_replay() {
        let mut group = GroupAddressing::default();
        let roster = ["Kai".to_owned(), "Lena".to_owned(), "Robbie".to_owned()];
        group.replay_human_message("Kai, check this", &roster, "Kai", true);
        group.replay_human_message("and this", &roster[1..], "Kai", true);
        assert!(!group.human_message("one more", 0, &roster, "Kai"));
    }

    #[test]
    fn human_follow_up_cannot_reuse_addressing_after_roster_removal() {
        let mut group = GroupAddressing::default();
        let roster = ["Kai".to_owned(), "Lena".to_owned()];
        assert!(group.human_message("Kai, check this", 0, &roster, "Kai"));
        assert!(group.human_message("and this", 0, &roster, "Kai"));
        assert!(!group.human_message("and this", 0, &roster[1..], "Kai"));
        assert!(!group.human_message("and this", 0, &roster, "Kai"));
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
                .phantom_message("@Omar / Kai approved", 9, "Omar", &roster, "Kai")
                .wake
        );
        assert!(
            budget
                .phantom_message("@Kai review", 9, "Omar", &roster, "Kai")
                .wake
        );
        assert!(
            !budget
                .phantom_message("@Lena review", 9, "Omar", &roster, "Kai")
                .wake
        );
        let paused = budget.phantom_message("@Kai review", 9, "Lena", &roster, "Kai");
        assert!(!paused.wake);
        assert_eq!(
            paused.pause_notice.as_deref(),
            Some("⏸ Paused: 2 phantom handoffs since a human spoke. Say \"continue\" to carry on.")
        );
        assert_eq!(
            budget
                .phantom_message("@Kai again", 9, "Lena", &roster, "Kai")
                .pause_notice,
            None
        );
        budget.human_message(0);
        assert!(
            budget
                .phantom_message("@Kai continue", 9, "Lena", &roster, "Kai")
                .wake
        );
        assert!(
            budget
                .phantom_message("@Kai next", 9, "Lena", &roster, "Kai")
                .wake
        );
        assert!(budget
            .phantom_message("@Kai cap", 9, "Lena", &roster, "Kai")
            .pause_notice
            .is_some());
    }

    #[test]
    fn default_budget_is_not_a_pacing_limit() {
        let mut budget = HandoffBudget::default();
        for _ in 0..10_000 {
            assert!(
                budget
                    .phantom_message("@Kai ship", 9, "Lena", &["Kai".into()], "Kai")
                    .wake
            );
        }
        assert!(
            !budget
                .phantom_message("@Kai stop", 9, "Lena", &["Kai".into()], "Kai")
                .wake
        );
    }
}
