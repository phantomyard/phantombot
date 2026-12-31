//! Asking a relay what is new, and remembering how far everything is in. How the
//! start of a look is chosen, and what it costs, is in `../README.md`.
use std::collections::BTreeSet;

use nostr::{Event, Filter, Timestamp};

use crate::relays::{Relay, Relays, LOOK};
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
/// when it has more. So a smaller page is the last one, and so is one that is smaller
/// than an earlier page.
const SMALL: usize = 20;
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
    /// The envelopes of this page that may not be stored yet.
    page: BTreeSet<String>,
    oldest: u64,
    end: Option<End>,
    /// The largest page so far.
    largest: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum End {
    OfPage,
    OfLook,
}

impl Look {
    fn new(started: u64, began: u64, complete: Option<u64>, wide: bool) -> Self {
        let back = if wide { WIDE } else { OVERLAP };
        Self {
            started,
            began,
            since: complete.map(|at| at.min(started).saturating_sub(back)),
            until: None,
            wide,
            page: BTreeSet::new(),
            oldest: u64::MAX,
            end: None,
            largest: SMALL,
        }
    }

    fn turn_page(&mut self) {
        self.page.clear();
        self.oldest = u64::MAX;
        self.end = None;
    }
}

impl Relay {
    pub(crate) fn places() -> Statement {
        Statement::new(
            "SELECT url, complete, look_started, look_until FROM relay",
            [],
        )
    }

    pub(crate) fn read_place(&mut self, row: &Row) {
        let seconds = |column| u64::try_from(row.integer(column).ok()?).ok();
        self.complete = seconds(1);
        self.saved = self.complete.unwrap_or(0);
        if let (Some(started), Some(until)) = (seconds(2), seconds(3)) {
            let mut look = Look::new(started, 0, self.complete, true);
            look.until = Some(until);
            self.look = Some(look);
        }
    }

    fn save_place(&self, url: &str) -> (String, Vec<Statement>) {
        let number = |seconds: Option<u64>| {
            seconds.map_or(Value::Null, |seconds| Value::Integer(seconds as i64))
        };
        let look = self.look.as_ref();
        let save = Statement::new(
            "INSERT OR REPLACE INTO relay (url, complete, look_started, look_until)
             VALUES (?1, ?2, ?3, ?4)",
            [
                url.into(),
                number(self.complete),
                number(look.map(|look| look.started)),
                number(look.and_then(|look| look.until)),
            ],
        );
        (format!("relay {url}"), vec![save])
    }

    pub(crate) fn move_place_back(&mut self, seconds: u64) {
        let look = self.look.iter_mut().map(|look| &mut look.started);
        for place in look.chain(&mut self.complete) {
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
        self.ask(url, inbox, now, out);
    }

    /// Asks what is new. The same question also shows whether the relay still
    /// answers, so it is repeated while the store has not finished the last page.
    pub(crate) fn ask(&mut self, url: &str, inbox: &Filter, now: u64, out: &mut Outside) {
        let look = self.look.get_or_insert_with(|| {
            let late = |at| self.gap && now >= at + WIDE_EVERY_MS;
            let wide = self.wide_at.is_none_or(late);
            self.gap &= !wide;
            Look::new(out.clock.now_ms() / 1000, now, self.complete, wide)
        });
        let mut filter = inbox.clone().limit(PAGE);
        filter.since = look.since.map(Timestamp::from);
        filter.until = look.until.map(Timestamp::from);
        self.asked_at = now;
        self.answered = false;
        self.request(url, LOOK, filter, out);
    }

    /// Takes in an envelope of the page, or its end.
    pub(crate) fn seen(&mut self, event: Option<&Event>, now: u64) {
        let Some(look) = &mut self.look else {
            return;
        };
        if let Some(event) = event {
            // A page may take longer than the time in which a relay has to answer.
            self.asked_at = now;
            look.page.insert(event.id.to_hex());
            look.oldest = look.oldest.min(event.created_at.as_secs());
        } else if look.end.is_none() {
            let more = look.page.len() >= look.largest;
            look.end = Some(if more { End::OfPage } else { End::OfLook });
            look.largest = look.largest.max(look.page.len());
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
            let Some(end) = look.end else {
                continue;
            };
            while look.page.first().is_some_and(|id| !in_hand.contains(id)) {
                look.page.pop_first();
            }
            if !look.page.is_empty() {
                continue;
            }
            if end == End::OfPage {
                // From the last second again, which may not have fitted, unless that
                // second filled the whole page.
                let stuck = look.until.is_some_and(|until| look.oldest >= until);
                look.until = Some(look.oldest.saturating_sub(u64::from(stuck)));
                look.turn_page();
                self.saves.push(relay.save_place(url));
                relay.ask(url, &self.inbox, now, out);
                continue;
            }
            let (started, long) = (look.started, look.until.is_some());
            relay.complete = Some(started);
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
