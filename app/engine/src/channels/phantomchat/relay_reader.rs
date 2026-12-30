//! Persistent inbound sockets, independent of publish health/quarantine. Every
//! replay uses the original filters so reconnect cannot skip an offline event.
//! Events and EOSE enter one bounded ordered queue; downstream owns deduplication,
//! ingestion and success-only catch-up bookkeeping. Connecting is not catch-up.
use super::relay_session::{Error, Incoming, RelaySession, OPERATION_TIMEOUT};
use crate::channels::moment::Moment;
use futures_util::future::{select, Either};
use nostr::{Filter, Keys, RelayUrl};
use std::{collections::BTreeMap, time::Duration};
use tokio::{
    sync::mpsc,
    task::JoinSet,
    time::{sleep, Instant},
};

#[derive(Clone)]
pub struct Subscription {
    pub id: String,
    pub filters: Vec<Filter>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ReadNotice {
    pub relay: String,
    pub received_at: Moment,
    /// A failure never substitutes for an EOSE. No received payload is logged.
    pub result: Result<Incoming, Error>,
}

#[derive(Clone, Copy)]
pub struct ReaderTiming {
    pub retry_base: Duration,
    pub retry_max: Duration,
    pub poll: Duration,
}
impl Default for ReaderTiming {
    fn default() -> Self {
        Self {
            retry_base: Duration::from_secs(1),
            retry_max: Duration::from_secs(60),
            poll: OPERATION_TIMEOUT,
        }
    }
}

pub struct RelayReader {
    workers: JoinSet<()>,
    notices: mpsc::Receiver<ReadNotice>,
    closed: bool,
}
impl RelayReader {
    /// Call inside an entered Tokio runtime. Invalid configuration starts no
    /// workers/sockets. Each normalized relay gets exactly one worker.
    pub fn start(
        relays: Vec<String>,
        keys: Keys,
        subscriptions: Vec<Subscription>,
        capacity: usize,
        timing: ReaderTiming,
    ) -> Result<Self, Error> {
        if relays.len() > 32
            || subscriptions.is_empty()
            || subscriptions.len() > 256
            || !(1..=256).contains(&capacity)
            || timing.retry_base.is_zero()
            || timing.retry_max < timing.retry_base
            || timing.poll.is_zero()
            || timing.poll > OPERATION_TIMEOUT
        {
            return Err(Error::InvalidRequest);
        }
        let mut ids = std::collections::BTreeSet::new();
        for sub in &subscriptions {
            if sub.id.is_empty()
                || sub.id.len() > 64
                || sub.filters.is_empty()
                || sub.filters.len() > 32
                || !ids.insert(&sub.id)
            {
                return Err(Error::InvalidRequest);
            }
        }
        let mut urls = Vec::new();
        for relay in relays {
            let url = RelayUrl::parse(&relay).map_err(|_| Error::InvalidRequest)?;
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
        let (tx, notices) = mpsc::channel(capacity);
        let mut workers = JoinSet::new();
        for url in urls {
            workers.spawn(read_worker(
                url.to_string(),
                keys.clone(),
                subscriptions.clone(),
                tx.clone(),
                timing,
            ));
        }
        Ok(Self {
            workers,
            notices,
            closed: false,
        })
    }

    pub(super) fn relay_count(&self) -> usize {
        self.workers.len()
    }

    /// A worker panic is surfaced even if other relays keep delivering.
    pub async fn next(&mut self, wait: Duration) -> Result<ReadNotice, Error> {
        if self.closed {
            return Err(Error::Closed);
        }
        tokio::time::timeout(wait, async {
            loop {
                if self.workers.is_empty() {
                    return self.notices.recv().await.ok_or(Error::Closed);
                }
                let done = std::pin::pin!(self.workers.join_next());
                let notice = std::pin::pin!(self.notices.recv());
                match select(done, notice).await {
                    Either::Left((Some(result), _)) => result.map_err(|_| Error::Io)?,
                    Either::Left((None, _)) => continue,
                    Either::Right((notice, _)) => return notice.ok_or(Error::Closed),
                }
            }
        })
        .await
        .map_err(|_| Error::Timeout)?
    }

    pub async fn close(&mut self) {
        self.closed = true;
        self.notices.close();
        self.workers.abort_all();
        while self.workers.join_next().await.is_some() {}
        while self.notices.try_recv().is_ok() {}
    }
}
// JoinSet aborts workers on drop, including connect, retry sleep and a blocked
// queue send. No detached task may reconnect after replacement/shutdown.

async fn read_worker(
    relay: String,
    keys: Keys,
    subscriptions: Vec<Subscription>,
    tx: mpsc::Sender<ReadNotice>,
    timing: ReaderTiming,
) {
    let mut backoff = timing.retry_base;
    loop {
        let failure = match RelaySession::connect(&relay, keys.clone()).await {
            Ok(mut session) => {
                let mut error = None;
                for sub in &subscriptions {
                    if let Err(failure) = session.subscribe(&sub.id, sub.filters.clone()).await {
                        error = Some(failure);
                        break;
                    }
                }
                if let Some(error) = error {
                    error
                } else {
                    // CLOSED may precede AUTH. Allow the session to replay, but
                    // a refused sub cannot hang forever while others are live.
                    let mut refused = BTreeMap::new();
                    loop {
                        let deadline = refused.values().min().copied();
                        let wait = deadline.map_or(timing.poll, |at: Instant| {
                            timing
                                .poll
                                .min(at.saturating_duration_since(Instant::now()))
                        });
                        match session.next(wait).await {
                            Ok(incoming) => {
                                match &incoming {
                                    Incoming::Closed(id) => {
                                        refused
                                            .entry(id.clone())
                                            .or_insert(Instant::now() + OPERATION_TIMEOUT);
                                    }
                                    Incoming::Event {
                                        subscription: id, ..
                                    }
                                    | Incoming::Eose(id) => {
                                        refused.remove(id);
                                        backoff = timing.retry_base;
                                    }
                                }
                                // Await capacity: never silently drop a verified
                                // event or let EOSE overtake it when overloaded.
                                if tx
                                    .send(ReadNotice {
                                        relay: relay.clone(),
                                        received_at: Moment::now(),
                                        result: Ok(incoming),
                                    })
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            Err(Error::Timeout) => {
                                if session.authentication_pending()
                                    || deadline.is_some_and(|at| at <= Instant::now())
                                {
                                    break Error::Timeout;
                                }
                            }
                            Err(error) => break error,
                        }
                        if refused.values().any(|at| *at <= Instant::now()) {
                            break Error::Timeout;
                        }
                    }
                }
            }
            Err(error) => error,
        };
        if tx
            .send(ReadNotice {
                relay: relay.clone(),
                received_at: Moment::now(),
                result: Err(failure),
            })
            .await
            .is_err()
        {
            return;
        }
        // A successful TCP handshake does not reset backoff on a flapping peer.
        let jitter = rand::random_range(0.75..=1.25);
        sleep(backoff.mul_f64(jitter).min(timing.retry_max)).await;
        backoff = backoff.saturating_mul(2).min(timing.retry_max);
    }
}

#[cfg(test)]
mod tests;
