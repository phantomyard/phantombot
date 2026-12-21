//! Owns the relay workers and the ingestion state shared by push and pull.
use super::{
    ingress::{Inbound, Ingress},
    relay_catchup::{PullReport, RelayCatchUp},
    relay_pool::{OutboundRelayPool, ReadbackTiming, RecoveryReport},
    relay_reader::{ReadNotice, ReaderTiming, RelayReader, Subscription},
    relay_session::{Error, Incoming},
};
use nostr::Keys;
use std::time::Duration;

pub struct RelayTransport {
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
        subscriptions: Vec<Subscription>,
    ) -> Result<Self, Error> {
        let catchup = RelayCatchUp::new(read_relays.clone(), keys.clone())?;
        let outbound =
            OutboundRelayPool::new(write_relays, keys.clone(), ReadbackTiming::default())?;
        let reader = RelayReader::start(
            read_relays,
            keys.clone(),
            subscriptions,
            32,
            ReaderTiming::default(),
        )?;
        Ok(Self {
            ingress: Ingress::new(keys),
            reader,
            catchup,
            outbound,
        })
    }

    pub async fn next(&mut self, wait: Duration) -> Result<ReadNotice, Error> {
        self.reader.next(wait).await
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
        self.catchup.close();
        self.reader.close().await;
        self.outbound.close().await;
    }
}
