//! The PWA notification shim's ids (see api.js) and the close ledger that
//! keeps a closed notification from being posted late (see notify_mac.rs).

use std::collections::VecDeque;

/// The shim posts every notification under `pyai-<base36 time>-<seq>`. The
/// id becomes a Notification Center identifier, so anything else is refused.
pub fn valid_id(id: &str) -> bool {
    id.len() <= 64
        && id.strip_prefix("pyai-").is_some_and(|rest| {
            !rest.is_empty()
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// How many closed ids are remembered. Ids are never reused (time + counter),
/// so only a close racing a still-pending post needs one; that window is a
/// few callbacks long, and the oldest tombstones go first.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const CLOSED_CAP: usize = 512;

/// Ids the page has closed (or replaced). Posting is asynchronous on macOS
/// (authorisation, then the add, each with its own callback) and a close may
/// even reach the shell before the post does, so every stage of a post asks
/// the ledger, and a post that landed after its close is retracted.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Default)]
pub struct CloseLedger {
    closed: VecDeque<String>,
}

/// What to do once macOS has answered an add request.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Posted {
    /// Shown, and still wanted: tell the page.
    Shown,
    /// Shown, but closed meanwhile: remove it again and report not shown.
    Retract,
    /// Not shown.
    Failed,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl CloseLedger {
    pub const fn new() -> Self {
        Self {
            closed: VecDeque::new(),
        }
    }

    pub fn close(&mut self, id: &str) {
        if self.is_closed(id) {
            return;
        }
        self.closed.push_back(id.to_owned());
        while self.closed.len() > CLOSED_CAP {
            self.closed.pop_front();
        }
    }

    pub fn is_closed(&self, id: &str) -> bool {
        self.closed.iter().any(|c| c == id)
    }

    /// Before asking for authorisation and again before the add itself.
    pub fn may_post(&self, id: &str) -> bool {
        !self.is_closed(id)
    }

    /// After the add's completion handler.
    pub fn posted(&self, id: &str, accepted: bool) -> Posted {
        match (accepted, self.is_closed(id)) {
            (false, _) => Posted::Failed,
            (true, true) => Posted::Retract,
            (true, false) => Posted::Shown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_shim_ids_only() {
        assert!(valid_id("pyai-mabc12-1"));
        assert!(valid_id("pyai-0-12345"));
        assert!(!valid_id(""));
        assert!(!valid_id("pyai-"));
        assert!(!valid_id("other-1"));
        assert!(!valid_id("pyai-ABC"));
        assert!(!valid_id("pyai-a b"));
        assert!(!valid_id("pyai-../x"));
        assert!(!valid_id(&format!("pyai-{}", "a".repeat(60))));
    }

    #[test]
    fn close_before_the_post_reaches_native_stops_it() {
        let mut l = CloseLedger::default();
        l.close("pyai-a-1");
        assert!(!l.may_post("pyai-a-1"));
        assert!(l.may_post("pyai-a-2"));
    }

    #[test]
    fn close_during_authorisation_stops_the_add() {
        let mut l = CloseLedger::default();
        assert!(l.may_post("pyai-a-1")); // show() starts
        l.close("pyai-a-1"); // page closes while the OS decides
        assert!(!l.may_post("pyai-a-1")); // authorised callback: no add
    }

    #[test]
    fn close_during_the_add_retracts_it() {
        let mut l = CloseLedger::default();
        assert!(l.may_post("pyai-a-1"));
        l.close("pyai-a-1"); // close's removal ran before the add landed
        assert_eq!(l.posted("pyai-a-1", true), Posted::Retract);
        assert_eq!(l.posted("pyai-a-1", false), Posted::Failed);
    }

    #[test]
    fn untouched_posts_show_and_refusals_fail() {
        let l = CloseLedger::default();
        assert_eq!(l.posted("pyai-a-1", true), Posted::Shown);
        assert_eq!(l.posted("pyai-a-1", false), Posted::Failed);
    }

    #[test]
    fn the_ledger_is_bounded_and_idempotent() {
        let mut l = CloseLedger::default();
        l.close("pyai-a-0");
        l.close("pyai-a-0");
        assert_eq!(l.closed.len(), 1);
        for n in 1..=CLOSED_CAP {
            l.close(&format!("pyai-a-{n}"));
        }
        assert_eq!(l.closed.len(), CLOSED_CAP);
        assert!(!l.is_closed("pyai-a-0"));
        assert!(l.is_closed(&format!("pyai-a-{CLOSED_CAP}")));
    }
}
