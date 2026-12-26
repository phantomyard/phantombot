//! Bounded one-shot pulls on the full read set. Push and pull must share the
//! caller's id/rumor deduplicating ingestion sink. No store or turn dispatch here.
use super::relay_session::{Error, Incoming, RelaySession};
use nostr::{Event, EventId, Filter, Keys, Kind, PublicKey, RelayUrl};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
use tokio::{sync::mpsc, task::JoinSet, time::Instant};

pub const POLL_INTERVAL: Duration = Duration::from_secs(15);
pub const WINDOW_SECONDS: u64 = 90;
pub const PULL_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_EVENTS: usize = 4096;

#[derive(Debug, PartialEq, Eq)]
pub struct PullReport {
    pub ingested: usize,
    pub relays: Vec<(String, Result<(), Error>)>,
}
impl PullReport {
    pub fn complete(&self) -> bool {
        !self.relays.is_empty() && self.relays.iter().all(|(_, result)| result.is_ok())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RelayProfile {
    pub bot: bool,
    pub name: Option<String>,
}

/// One owner prevents overlapping polls. Cancellation drops all socket workers;
/// success is recorded only after every EOSE and every ingestion acknowledgement.
/// The application drives `poll` on its existing cadence and gates it on live.
#[derive(Clone)]
pub struct RelayCatchUp {
    relays: Vec<String>,
    keys: Keys,
    interval: Duration,
    timeout: Duration,
    next_due: Instant,
    last_success: Option<u64>,
    closed: bool,
}
impl RelayCatchUp {
    pub fn new(relays: Vec<String>, keys: Keys) -> Result<Self, Error> {
        Self::with_timing(relays, keys, POLL_INTERVAL, PULL_TIMEOUT)
    }

    pub fn with_timing(
        relays: Vec<String>,
        keys: Keys,
        interval: Duration,
        timeout: Duration,
    ) -> Result<Self, Error> {
        if relays.is_empty()
            || relays.len() > 32
            || interval.is_zero()
            || timeout.is_zero()
            || timeout > PULL_TIMEOUT
        {
            return Err(Error::InvalidRequest);
        }
        let mut urls = Vec::new();
        for relay in relays {
            let url = RelayUrl::parse(&relay).map_err(|_| Error::InvalidRequest)?;
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
        Ok(Self {
            relays: urls.into_iter().map(|url| url.to_string()).collect(),
            keys,
            interval,
            timeout,
            next_due: Instant::now() + interval,
            last_success: None,
            closed: false,
        })
    }

    pub async fn profile_bot_flag(&self, author: PublicKey) -> Option<bool> {
        self.profiles([author])
            .await
            .remove(&author)
            .map(|profile| profile.bot)
    }

    /// Resolve the latest parseable kind-0 profile per requested author within
    /// one relay deadline. Keep observations even if a relay stalls.
    pub async fn profiles(
        &self,
        authors: impl IntoIterator<Item = PublicKey>,
    ) -> BTreeMap<PublicKey, RelayProfile> {
        let authors: BTreeSet<_> = authors.into_iter().collect();
        if self.closed || authors.is_empty() {
            return BTreeMap::new();
        }
        let mut latest = BTreeMap::new();
        let filter = Filter::new()
            .kind(Kind::Metadata)
            .authors(authors.iter().copied());
        let mut observe = async |event: Event| {
            if event.kind != Kind::Metadata || !authors.contains(&event.pubkey) {
                return Ok(());
            }
            if let Ok(profile) = serde_json::from_str::<serde_json::Value>(&event.content) {
                // Nostr replaceable events prefer the lowest id at equal timestamps.
                let rank = (event.created_at, std::cmp::Reverse(event.id));
                if profile.is_object()
                    && latest
                        .get(&event.pubkey)
                        .is_none_or(|(previous, _)| rank > *previous)
                {
                    let name = ["name", "display_name"]
                        .iter()
                        .filter_map(|field| profile[*field].as_str())
                        .find(|name| !name.is_empty())
                        .map(str::to_owned);
                    latest.insert(
                        event.pubkey,
                        (
                            rank,
                            RelayProfile {
                                bot: profile["bot"].as_bool() == Some(true),
                                name,
                            },
                        ),
                    );
                }
            }
            Ok(())
        };
        let _ = tokio::time::timeout(
            self.timeout,
            pull(&self.relays, &self.keys, filter, &mut observe, MAX_EVENTS),
        )
        .await;
        latest
            .into_iter()
            .map(|(author, (_, profile))| (author, profile))
            .collect()
    }

    pub fn last_success(&self) -> Option<u64> {
        self.last_success
    }
    pub fn close(&mut self) {
        self.closed = true;
    }

    /// Wall time controls only the overlapping filter window. Monotonic time
    /// owns cadence/deadlines; clock changes cannot suppress or flood polls.
    /// A failed or cancelled poll retries next interval without moving success.
    pub async fn poll<F>(
        &mut self,
        now_seconds: u64,
        live: bool,
        mut ingest: F,
    ) -> Option<Result<PullReport, Error>>
    where
        F: AsyncFnMut(Event) -> Result<(), Error>,
    {
        if self.closed || !live || Instant::now() < self.next_due {
            return None;
        }
        self.next_due = Instant::now() + self.interval;
        let filter = super::inbox_filter(
            self.keys.public_key(),
            now_seconds.saturating_sub(WINDOW_SECONDS),
        );
        let result = tokio::time::timeout(
            self.timeout,
            pull(&self.relays, &self.keys, filter, &mut ingest, MAX_EVENTS),
        )
        .await
        .unwrap_or(Err(Error::Timeout));
        if result.as_ref().is_ok_and(PullReport::complete) {
            self.last_success = Some(now_seconds);
        }
        Some(result)
    }
}

enum Notice {
    Event(Box<Event>),
    Finished(String, Result<(), Error>),
}

async fn pull<F>(
    relays: &[String],
    keys: &Keys,
    filter: Filter,
    ingest: &mut F,
    max_events: usize,
) -> Result<PullReport, Error>
where
    F: AsyncFnMut(Event) -> Result<(), Error>,
{
    let (tx, mut rx) = mpsc::channel(32);
    let mut workers = JoinSet::new();
    for relay in relays {
        let (relay, keys, filter, tx) = (relay.clone(), keys.clone(), filter.clone(), tx.clone());
        workers.spawn(async move {
            let result = read_pull(&relay, keys, filter, &tx).await;
            let _ = tx.send(Notice::Finished(relay, result)).await;
        });
    }
    drop(tx);
    let mut seen: BTreeSet<EventId> = BTreeSet::new();
    let mut report = PullReport {
        ingested: 0,
        relays: Vec::new(),
    };
    while let Some(notice) = rx.recv().await {
        match notice {
            Notice::Event(event) => {
                if seen.contains(&event.id) {
                    continue;
                }
                if seen.len() >= max_events {
                    return Err(Error::BufferFull);
                }
                seen.insert(event.id);
                ingest(*event).await?;
                report.ingested += 1;
            }
            Notice::Finished(relay, result) => report.relays.push((relay, result)),
        }
    }
    while let Some(done) = workers.join_next().await {
        done.map_err(|_| Error::Io)?;
    }
    report.relays.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(report)
}

async fn read_pull(
    relay: &str,
    keys: Keys,
    filter: Filter,
    tx: &mpsc::Sender<Notice>,
) -> Result<(), Error> {
    let mut session = RelaySession::connect(relay, keys).await?;
    session.subscribe("catchup", vec![filter]).await?;
    loop {
        match session.next(PULL_TIMEOUT).await? {
            Incoming::Event { event, .. } => {
                tx.send(Notice::Event(event))
                    .await
                    .map_err(|_| Error::Closed)?;
            }
            Incoming::Eose(_) => return Ok(()),
            // AUTH-required CLOSED can precede the challenge. The outer hard
            // deadline bounds the replay grace; refusal is never success.
            Incoming::Closed(_) => {}
        }
    }
}

#[cfg(test)]
mod tests;
