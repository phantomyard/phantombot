//! Asking a relay what is new, and remembering how far everything is in. How the
//! start of a look is chosen, and what it costs, is in `../README.md`.
use std::collections::BTreeSet;

use nostr::{Event, Filter, Timestamp};
use serde_json::json;

use crate::relays::{Relay, Relays, LOOK, OLDER};
use crate::store::{Row, Statement, Value};
use crate::Outside;

/// Seconds that a look starts before the moment up to which everything is in:
/// clocks differ, and a message takes time to get to a relay.
const OVERLAP: u64 = 120;
/// Some senders put a date up to two days back on the envelope (SEC-022). Two
/// hours extra, because such a look may come an hour late.
const WIDE: u64 = 50 * 3_600;
const WIDE_EVERY_MS: u64 = 3_600_000;
/// The most envelopes to ask for at once.
const PAGE: usize = 500;
/// A relay may give fewer than we ask for, but none on the list gives fewer than this
/// when it has more. So only a smaller page is the last one. That counts for a question
/// of up to `PAGE`: to a larger one a relay may give fewer, or nothing.
const SMALL: usize = 20;
/// How many seconds to remember that did not fit in a page.
const FULL: usize = 100;
/// How many seconds the store may be behind, to spare the disk.
const SAVE_EVERY: u64 = 300;

/// Fetching everything since a moment, newest first, a page at a time. The next
/// page is asked for when this one is safely stored.
pub(crate) struct Look {
    /// When it is done, everything up to this moment is in. Seconds.
    started: u64,
    /// The same moment, in the time for waiting.
    began: u64,
    since: Option<u64>,
    until: Option<u64>,
    wide: bool,
    /// The full second that is tried again at the end.
    again: Option<u64>,
    /// Asks for more than a page, and whatever its date: `until` is a second that
    /// filled one. Only something older shows that all of that second has come.
    more: Option<usize>,
    /// The name of the next question. An answer that is still on its way to an earlier
    /// one must not count for this one.
    name: &'static str,
    /// The envelopes of this page that may not be stored yet.
    page: BTreeSet<String>,
    /// The date of the last one. They come newest first.
    last: u64,
    /// How many there were, when it has ended.
    end: Option<usize>,
}

impl Look {
    fn new(started: u64, began: u64, relay: &Relay, wide: bool) -> Self {
        let back = if wide { WIDE } else { OVERLAP };
        let turn = started as usize % relay.full.len().max(1);
        Self {
            started,
            began,
            since: relay.reached.map(|at| at.min(started).saturating_sub(back)),
            until: None,
            wide,
            again: relay.full.iter().nth(turn).copied().filter(|_| wide),
            more: None,
            name: LOOK,
            page: BTreeSet::new(),
            last: u64::MAX,
            end: None,
        }
    }

    fn turn_page(&mut self) {
        self.page.clear();
        self.last = u64::MAX;
        self.end = None;
    }

    /// Where the question begins: after the next full second.
    fn from(&self, full: &BTreeSet<u64>) -> Option<u64> {
        if self.more.is_some() {
            return None;
        }
        let below = full.range(..=self.until.unwrap_or(u64::MAX)).next_back();
        below.map(|second| second.saturating_add(1)).max(self.since)
    }

    /// Chooses the next question. `None` when the look is done.
    fn go_on(&mut self, len: usize, full: &mut BTreeSet<u64>) -> Option<()> {
        let until = self.until.unwrap_or(u64::MAX);
        let from = self.from(full);
        let more = self.more.take();
        let mut next = if len < SMALL && more.is_none() {
            // Nothing leaves `full`: `from` is after every full second up to `until`, so
            // there was none in this question.
            from.and_then(|from| from.checked_sub(1))
        } else if self.last < until {
            full.retain(|second| *second > until || *second <= self.last);
            Some(self.last)
        } else if more.is_none() {
            // Every 15 seconds only as much as it takes to get past this second.
            self.more = Some(4 * if self.wide { PAGE } else { len.min(PAGE) });
            Some(until)
        } else {
            // Also when nothing came: the page before had some of this second.
            full.insert(until);
            until.checked_sub(1)
        };
        while next.is_some_and(|second| full.contains(&second)) {
            next = next.and_then(|second| second.checked_sub(1));
        }
        if next.is_none() || next < self.since {
            // Unless it left `full` on the way: an answer reached below it, or it was the
            // oldest of too many, and `given_up` has it or an earlier one.
            next = Some(self.again.take().filter(|second| full.contains(second))?);
            self.more = Some(4 * PAGE);
            // And nothing after it.
            self.since = Some(u64::MAX);
        }
        self.until = next;
        let other = self.name == OLDER[0];
        self.name = OLDER[usize::from(other)];
        self.turn_page();
        Some(())
    }
}

impl Relay {
    pub(crate) fn places() -> Statement {
        Statement::new(
            "SELECT url, reached, look_started, look_until, given_up, full FROM relay",
            [],
        )
    }

    pub(crate) fn read_place(&mut self, row: &Row) {
        let seconds = |column| u64::try_from(row.integer(column).ok()?).ok();
        self.reached = seconds(1);
        self.saved = self.reached.unwrap_or(0);
        self.given_up = seconds(4);
        let full = row.text(5).ok();
        self.full = full
            .and_then(|full| serde_json::from_str(full).ok())
            .unwrap_or_default();
        if let (Some(started), Some(until)) = (seconds(2), seconds(3)) {
            let mut look = Look::new(started, 0, self, true);
            look.until = Some(until);
            look.name = OLDER[0];
            self.look = Some(look);
        }
    }

    fn save_place(&self, url: &str) -> (String, Vec<Statement>) {
        let number = |seconds: Option<u64>| {
            seconds.map_or(Value::Null, |seconds| Value::Integer(seconds as i64))
        };
        let look = self.look.as_ref();
        let save = Statement::new(
            "INSERT OR REPLACE INTO relay
                 (url, reached, look_started, look_until, given_up, full)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            [
                url.into(),
                number(self.reached),
                number(look.map(|look| look.started)),
                number(look.and_then(|look| look.until)),
                number(self.given_up),
                (&*json!(self.full).to_string()).into(),
            ],
        );
        (format!("relay {url}"), vec![save])
    }

    pub(crate) fn move_place_back(&mut self, seconds: u64) {
        let look = self.look.iter_mut().map(|look| &mut look.started);
        for place in look.chain(&mut self.reached) {
            *place = place.saturating_sub(seconds);
        }
    }

    /// The first question on a new connection. A look that was past its first page
    /// goes on where it was.
    pub(crate) fn look_after_a_gap(
        &mut self,
        url: &str,
        inbox: &Filter,
        now: u64,
        out: &mut Outside,
    ) {
        self.gap = true;
        self.look.take_if(|look| look.until.is_none());
        if let Some(look) = &mut self.look {
            look.turn_page();
        }
        self.ask_again(url, inbox, now, out);
    }

    /// When the time for the last question is over. Asking for more than a page may be
    /// what a relay refuses or hangs up at, so that is not repeated.
    pub(crate) fn ask_again(&mut self, url: &str, inbox: &Filter, now: u64, out: &mut Outside) {
        let big = |look: &&mut Look| look.more.is_some() && look.end.is_none();
        if let Some(look) = self.look.as_mut().filter(big) {
            look.last = u64::MAX;
            look.end = Some(PAGE);
            (self.asked_at, self.answered) = (now, true);
            return;
        }
        self.ask(url, inbox, now, out);
    }

    /// Asks what is new. The same question also shows whether the relay still
    /// answers, so it is repeated while the store has not finished the last page.
    fn ask(&mut self, url: &str, inbox: &Filter, now: u64, out: &mut Outside) {
        let look = self.look.take().unwrap_or_else(|| {
            let late = |at| self.gap && now >= at + WIDE_EVERY_MS;
            let wide = self.wide_at.is_none_or(late);
            self.gap &= !wide;
            Look::new(out.clock.now_ms() / 1000, now, self, wide)
        });
        let mut filter = inbox.clone().limit(look.more.unwrap_or(PAGE));
        filter.since = look.from(&self.full).map(Timestamp::from);
        filter.until = look.until.map(Timestamp::from);
        self.asked_at = now;
        self.answered = false;
        let before = std::mem::replace(&mut self.question, look.name);
        if before != look.name {
            let close = self.conversation.unsubscribe(before);
            out.sockets.send(url, close.to_string());
        }
        self.request(url, look.name, filter, out);
        self.look = Some(look);
    }

    /// Takes in an envelope of the page, or its end.
    pub(crate) fn seen(&mut self, event: Option<&Event>, now: u64) {
        // A page may take longer than the time in which a relay has to answer.
        if event.is_some() {
            self.asked_at = now;
        }
        // What comes after the end is new, and may have any date.
        let Some(look) = self.look.as_mut().filter(|look| look.end.is_none()) else {
            return;
        };
        if let Some(event) = event {
            look.page.insert(event.id.to_hex());
            look.last = event.created_at.as_secs();
        } else {
            look.end = Some(look.page.len());
        }
    }
}

impl Relays {
    /// Goes on with every look whose page is stored. `in_hand` has the envelopes that
    /// are not.
    pub(crate) fn go_on_looking(
        &mut self,
        in_hand: &BTreeSet<String>,
        now: u64,
        out: &mut Outside,
    ) {
        for (url, relay) in self.relays.iter_mut().filter(|(_, r)| r.is_open()) {
            let Some(look) = &mut relay.look else {
                continue;
            };
            let Some(len) = look.end else {
                continue;
            };
            while look.page.first().is_some_and(|id| !in_hand.contains(id)) {
                look.page.pop_first();
            }
            if !look.page.is_empty() {
                continue;
            }
            let long = look.until.is_some();
            let goes_on = look.go_on(len, &mut relay.full).is_some();
            if relay.full.len() > FULL {
                let oldest = relay.full.pop_first();
                relay.given_up = relay.given_up.or(oldest).min(oldest);
            }
            if goes_on {
                // Not while a full second is tried again: the look itself is done.
                if look.until >= look.since {
                    self.saves.push(relay.save_place(url));
                }
                relay.ask(url, &self.inbox, now, out);
                continue;
            }
            let started = look.started;
            relay.reached = Some(started);
            if look.wide {
                relay.wide_at = Some(look.began);
            }
            relay.look = None;
            relay.looked = true;
            self.synced = true;
            let late = relay.saved + SAVE_EVERY <= started || started < relay.saved;
            // An envelope from the live feed may be older than all of the look. After a
            // stop only an early beginning brings it again.
            if in_hand.is_empty() && (long || late) {
                relay.saved = started;
                self.saves.push(relay.save_place(url));
            }
        }
    }
}
