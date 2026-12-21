//! Owns the relay workers and the ingestion state shared by push and pull.
use super::{
    inbox_filter,
    ingress::{Inbound, Ingress},
    relay_catchup::{PullReport, RelayCatchUp, POLL_INTERVAL},
    relay_pool::{OutboundRelayPool, ReadbackTiming, RecoveryReport},
    relay_reader::{ReadNotice, ReaderTiming, RelayReader, Subscription},
    relay_session::{Error, Incoming},
};
use nostr::Keys;
use std::{
    future::{poll_fn, Future},
    pin::pin,
    task::Poll,
};

use tokio::time::{interval_at, Instant, Interval, MissedTickBehavior};

const INBOX_SUBSCRIPTION: &str = "inbox";
const LIVE_REPLAY_SECONDS: u64 = 120;

#[derive(Debug)]
pub enum TransportWake {
    Read(ReadNotice),
    Poll { elapsed_ms: u64 },
}

pub struct RelayTransport {
    closed: bool,
    started: Instant,
    cadence: Interval,
    ingress: Ingress,
    reader: RelayReader,
    catchup: RelayCatchUp,
    outbound: OutboundRelayPool,
}

impl RelayTransport {
    pub fn start(
        keys: Keys,
        read_relays: Vec<String>,
        write_relays: Vec<String>,
        now_seconds: u64,
    ) -> Result<Self, Error> {
        let catchup = RelayCatchUp::new(read_relays.clone(), keys.clone())?;
        let outbound =
            OutboundRelayPool::new(write_relays, keys.clone(), ReadbackTiming::default())?;
        let reader = RelayReader::start(
            read_relays,
            keys.clone(),
            vec![Subscription {
                id: INBOX_SUBSCRIPTION.into(),
                filters: vec![inbox_filter(
                    keys.public_key(),
                    now_seconds.saturating_sub(LIVE_REPLAY_SECONDS),
                )],
            }],
            32,
            ReaderTiming::default(),
        )?;
        let started = Instant::now();
        let mut cadence = interval_at(started + POLL_INTERVAL, POLL_INTERVAL);
        cadence.set_missed_tick_behavior(MissedTickBehavior::Skip);
        Ok(Self {
            closed: false,
            started,
            cadence,
            ingress: Ingress::new(keys),
            reader,
            catchup,
            outbound,
        })
    }

    /// Prioritize maintenance when due even if inbound traffic keeps the queue full.
    /// The caller handles the poll with its current live state and shared sink.
    pub async fn next(&mut self) -> Result<TransportWake, Error> {
        if self.closed {
            return Err(Error::Closed);
        }
        let mut read = pin!(self.reader.next(POLL_INTERVAL.saturating_mul(2)));
        poll_fn(|cx| {
            if self.cadence.poll_tick(cx).is_ready() {
                return Poll::Ready(Ok(TransportWake::Poll {
                    elapsed_ms: self.started.elapsed().as_millis() as u64,
                }));
            }
            read.as_mut()
                .poll(cx)
                .map(|result| result.map(TransportWake::Read))
        })
        .await
    }

    /// The caller determines live/history mode from the subscription and its EOSE.
    pub async fn ingest(
        &mut self,
        incoming: Incoming,
        live: bool,
        sink: impl AsyncFnOnce(Inbound) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if let Incoming::Event { event, .. } = incoming {
            self.ingress.ingest(*event, live, sink).await?;
        }
        Ok(())
    }

    pub async fn poll_catchup(
        &mut self,
        now_seconds: u64,
        live: bool,
        mut sink: impl AsyncFnMut(Inbound) -> Result<(), Error>,
    ) -> Option<Result<PullReport, Error>> {
        let ingress = &mut self.ingress;
        self.catchup
            .poll(now_seconds, live, async |event| {
                ingress.ingest(event, true, &mut sink).await
            })
            .await
    }

    /// Call on the inbound poll cadence with monotonic elapsed milliseconds.
    pub fn poll_recovery(&mut self, at_ms: u64) -> Result<Vec<RecoveryReport>, Error> {
        let reports = self.outbound.take_recovery_completed()?;
        self.outbound.offer_recovery_probe(at_ms)?;
        Ok(reports)
    }

    pub fn outbound(&mut self) -> &mut OutboundRelayPool {
        &mut self.outbound
    }

    pub async fn close(&mut self) {
        self.closed = true;
        self.catchup.close();
        self.reader.close().await;
        self.outbound.close().await;
    }
}
