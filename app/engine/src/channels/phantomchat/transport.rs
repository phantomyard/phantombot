//! Owns the relay workers and the ingestion state shared by push and pull.
use super::{
    crypto::V2Context,
    envelope::{parse_envelope, Envelope},
    group_control::{
        addressed_members, classify, group_name, load_membership, note_roster, persist_control,
    },
    inbox_filter,
    ingress::{Inbound, Ingress},
    own_handoffs::{self, OwnHandoff},
    relay_catchup::{PullReport, RelayCatchUp, RelayProfile, POLL_INTERVAL},
    relay_pool::{OutboundRelayPool, ReadbackTiming, RecoveryReport},
    relay_reader::{ReadNotice, ReaderTiming, RelayReader, Subscription},
    relay_session::{Error, Incoming},
};
use crate::channels::{
    daemon_phantomchat_intake::BotProfiles,
    routing::{Arrival, GroupAddressing, HandoffDecision},
    vault_secret::parse_secret_command,
};
use nostr::{nips::nip19::FromBech32, Event, Keys, PublicKey, Timestamp};
use std::{
    collections::{BTreeMap, HashSet},
    future::{poll_fn, Future},
    path::Path,
    pin::pin,
    task::Poll,
    time::Duration,
};

use serde_json::Value;
use tokio::sync::mpsc;
use tokio::time::{interval_at, Instant, Interval, MissedTickBehavior};

const INBOX_SUBSCRIPTION: &str = "inbox";
const LIVE_FALLBACK: Duration = Duration::from_secs(8);
const LIVE_REPLAY_SECONDS: u64 = 120;

/// Delivery obligation for an admitted live group message.
#[derive(Debug, PartialEq, Eq)]
pub enum LiveGroupDelivery {
    Wake { woken_by_phantom: bool },
    Quiet { pause_notice: Option<String> },
}

impl LiveGroupDelivery {
    /// Apply the routing decision at the consumer boundary. Recording must be
    /// idempotent by rumor ID because ingress may retry after publication fails.
    pub async fn deliver(
        self,
        rumor: &super::crypto::Rumor,
        wake: impl AsyncFnOnce(&super::crypto::Rumor) -> Result<(), Error>,
        record_quiet: impl AsyncFnOnce(&super::crypto::Rumor) -> Result<(), Error>,
        publish_pause: impl AsyncFnOnce(&super::crypto::Rumor, &str) -> Result<(), Error>,
    ) -> Result<(), Error> {
        match self {
            Self::Wake { .. } => wake(rumor).await,
            Self::Quiet { pause_notice } => {
                record_quiet(rumor).await?;
                if let Some(notice) = pause_notice {
                    publish_pause(rumor, &notice).await?;
                }
                Ok(())
            }
        }
    }
}

impl From<HandoffDecision> for LiveGroupDelivery {
    fn from(decision: HandoffDecision) -> Self {
        match decision {
            HandoffDecision {
                wake: true,
                woken_by_phantom,
                ..
            } => Self::Wake { woken_by_phantom },
            HandoffDecision { pause_notice, .. } => Self::Quiet { pause_notice },
        }
    }
}

pub(in crate::channels) fn group_id(rumor: &super::crypto::Rumor) -> Option<&str> {
    rumor.tags.iter().find_map(|tag| match tag.as_slice() {
        [kind, id, ..] if kind == "group" && !id.is_empty() => Some(id.as_str()),
        _ => None,
    })
}

/// Decode the legacy typed text envelope or a plain NIP-17 message.
pub(in crate::channels) fn message_text(content: &str) -> Option<std::borrow::Cow<'_, str>> {
    use std::borrow::Cow;
    let envelope = serde_json::from_str::<serde_json::Value>(content).ok();
    match envelope.as_ref().and_then(|value| value["type"].as_str()) {
        Some("text") => envelope
            .and_then(|value| value["content"].as_str().map(str::to_owned))
            .map(Cow::Owned),
        Some(_) => None,
        None => Some(Cow::Borrowed(content)),
    }
}

/// Whether a group rumor is something a person said there. Only that names the
/// team: receipts, deletes and secrets are addressed to whoever they concern,
/// not to every member. [`classify`] has already taken out control traffic.
fn is_chat_message(rumor: &super::crypto::Rumor) -> bool {
    match parse_envelope(&rumor.content) {
        Envelope::Media { .. } => true,
        Envelope::Plain(text) => {
            !crate::js::trim(&text).is_empty() && parse_secret_command(&text).is_none()
        }
        Envelope::Text { content, .. } => parse_secret_command(&content).is_none(),
        Envelope::Delete { .. } | Envelope::Ignored => false,
    }
}

/// The persona store holds both trust tiers. A relay identity stays ineligible
/// for membership controls even when it also appears in the principal list.
fn configured_principal(persona_dir: &Path, sender: &str) -> bool {
    let Some(config) = super::load_channel_config(persona_dir) else {
        return false;
    };
    let contains = |field: &str| {
        config[field].as_array().into_iter().flatten().any(|entry| {
            let Some(key) = entry.as_str().map(str::trim) else {
                return false;
            };
            if key.starts_with("npub1") {
                PublicKey::from_bech32(key).is_ok_and(|key| key.to_hex() == sender)
            } else {
                key.eq_ignore_ascii_case(sender)
            }
        })
    };
    contains("allowed_npubs") && !contains("relay_npubs")
}

/// Names used by the addressing gate and whether it should engage.
#[derive(Debug, PartialEq, Eq)]
pub struct GroupRoster {
    pub names: Vec<String>,
    pub other_bot: bool,
}

impl GroupRoster {
    /// Evaluate an admitted live message. A phantom sender has a resolved
    /// name, or an empty name if its profile has no display name.
    pub fn address_live_message(
        &self,
        state: &mut GroupAddressing,
        text: &str,
        arrival: Arrival,
        self_name: &str,
        phantom_sender_name: Option<&str>,
    ) -> HandoffDecision {
        if let Some(sender_name) = phantom_sender_name {
            return state.phantom_message(text, arrival, sender_name, &self.names, self_name);
        }
        let wake = if self.other_bot {
            state.human_message(text, arrival, &self.names, self_name)
        } else {
            state.solo_human_message(arrival, self_name);
            true
        };
        HandoffDecision {
            wake,
            pause_notice: None,
            woken_by_phantom: false,
        }
    }

    fn from_profiles(
        self_name: &str,
        configured_names: &[String],
        members: &[PublicKey],
        own_key: PublicKey,
        siblings: &HashSet<PublicKey>,
        profiles: &BTreeMap<PublicKey, RelayProfile>,
    ) -> Self {
        let others = members.iter().filter(|key| **key != own_key);
        let remote_bots = others
            .clone()
            .filter_map(|key| profiles.get(key))
            .filter(|profile| profile.bot);
        let mut seen = HashSet::new();
        let names: Vec<_> = std::iter::once(self_name)
            .chain(configured_names.iter().map(String::as_str))
            .chain(
                remote_bots
                    .clone()
                    .filter_map(|profile| profile.name.as_deref()),
            )
            .filter(|name| !name.is_empty() && seen.insert(name.to_lowercase()))
            .map(str::to_owned)
            .collect();
        Self {
            other_bot: names.len() > 1
                || remote_bots.count() > 0
                || others.clone().any(|key| siblings.contains(key)),
            names,
        }
    }
}

#[cfg(test)]
#[test]
fn live_addressing_keeps_human_thread_across_phantom_handoff() {
    let solo = GroupRoster {
        names: vec!["Kai".into()],
        other_bot: false,
    };
    let team = GroupRoster {
        names: vec!["Kai".into(), "Lena".into()],
        other_bot: true,
    };
    let mut state = GroupAddressing::default();
    assert!(
        solo.address_live_message(
            &mut state,
            "hello",
            Arrival::new(Instant::now()),
            "Kai",
            None
        )
        .wake
    );
    assert!(
        team.address_live_message(
            &mut state,
            "and this?",
            Arrival::new(Instant::now()),
            "Kai",
            None
        )
        .wake
    );
    assert!(
        !team
            .address_live_message(
                &mut state,
                "Lena, hello",
                Arrival::new(Instant::now()),
                "Kai",
                None
            )
            .wake
    );
    assert!(
        team.address_live_message(
            &mut state,
            "@Kai take a look",
            Arrival::new(Instant::now()),
            "Kai",
            Some("Lena")
        )
        .wake
    );
    assert!(
        !team
            .address_live_message(
                &mut state,
                "and this?",
                Arrival::new(Instant::now()),
                "Kai",
                None
            )
            .wake
    );
}

#[cfg(test)]
#[test]
fn roster_ignores_human_names_and_detects_unnamed_bots() {
    let own = Keys::generate().public_key();
    let human = Keys::generate().public_key();
    let bot = Keys::generate().public_key();
    let profiles = BTreeMap::from([
        (
            human,
            RelayProfile {
                bot: false,
                name: Some("Andrew".into()),
            },
        ),
        (
            bot,
            RelayProfile {
                bot: true,
                name: None,
            },
        ),
    ]);
    let siblings = HashSet::new();
    let solo = GroupRoster::from_profiles("Kai", &[], &[own, human], own, &siblings, &profiles);
    assert_eq!(solo.names, ["Kai"]);
    assert!(!solo.other_bot);
    let team = GroupRoster::from_profiles(
        "Kai",
        &["kai".into()],
        &[own, human, bot],
        own,
        &siblings,
        &profiles,
    );
    assert_eq!(team.names, ["Kai"]);
    assert!(team.other_bot);
}

#[derive(Debug)]
pub enum TransportWake {
    Read { notice: ReadNotice, live: bool },
    Poll { elapsed_ms: u64 },
}

pub enum TransportStep {
    Read {
        relay: String,
        result: Result<(), Error>,
    },
    Maintenance {
        recovery: Result<Vec<RecoveryReport>, Error>,
        catchup: Option<Result<PullReport, Error>>,
    },
}

pub struct RelayTransport {
    closed: bool,
    started: Instant,
    cadence: Interval,
    initial_eose: HashSet<String>,
    read_relay_count: usize,
    backlog_drained_at: Option<Instant>,
    ingress: Ingress,
    reader: RelayReader,
    catchup: RelayCatchUp,
    outbound: OutboundRelayPool,
    direct: Option<DirectWraps>,
}

/// Gift wraps that arrived over P2P (`inboundSink`), with their arrival time.
pub type DirectWraps = mpsc::Receiver<(Event, Instant)>;

impl RelayTransport {
    /// Open the receive transport for a configured persona. `v2` is shared with
    /// its sender: whoever the persona writes to can be read from then on.
    #[cfg(test)]
    pub fn start_configured(
        persona_dir: &Path,
        v2: V2Context,
        now_seconds: u64,
    ) -> Result<Option<Self>, Error> {
        super::read_channel_config(persona_dir)?
            .map(|config| Self::start_from(persona_dir, &config, v2, now_seconds))
            .transpose()
    }

    /// `config` is the channel's settings as this start uses them: a host may
    /// have replaced the relays of `phantomchat.json`.
    fn start_from(
        persona_dir: &Path,
        config: &Value,
        v2: V2Context,
        now_seconds: u64,
    ) -> Result<Self, Error> {
        let keys = super::channel_keys(persona_dir, config).ok_or(Error::InvalidRequest)?;
        let relays = super::channel_relays(config);
        let mut transport = Self::start(keys, relays.clone(), relays, now_seconds)?;
        transport.ingress.share_keys(v2);
        // A v2 wrap is signed by a throwaway key, so only peers whose key is
        // already derived can be read (`warmSymmetricKeyCache`).
        for npub in config["allowed_npubs"].as_array().into_iter().flatten() {
            let peer = npub.as_str().and_then(crate::persona::decode_npub_to_hex);
            if let Some(peer) = peer.and_then(|hex| PublicKey::from_hex(&hex).ok()) {
                let _ = transport.ingress.warm_peer(&peer);
            }
        }
        Ok(transport)
    }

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
        let read_relay_count = reader.relay_count();
        Ok(Self {
            closed: false,
            started,
            cadence,
            initial_eose: HashSet::new(),
            read_relay_count,
            backlog_drained_at: None,
            ingress: Ingress::new(keys),
            reader,
            catchup,
            outbound,
            direct: None,
        })
    }

    /// Prioritize maintenance when due even if inbound traffic keeps the queue full.
    /// The caller handles the poll with its current live state and shared sink.
    pub async fn next(&mut self) -> Result<TransportWake, Error> {
        if self.closed {
            return Err(Error::Closed);
        }
        let notice = {
            let mut read = pin!(self.reader.next(POLL_INTERVAL.saturating_mul(2)));
            poll_fn(|cx| {
                if self.cadence.poll_tick(cx).is_ready() {
                    return Poll::Ready(Ok(None));
                }
                if let Poll::Ready(result) = read.as_mut().poll(cx) {
                    return Poll::Ready(result.map(Some));
                }
                match self.direct.as_mut().map(|direct| direct.poll_recv(cx)) {
                    Some(Poll::Ready(Some((event, received_at)))) => {
                        Poll::Ready(Ok(Some(ReadNotice {
                            relay: "p2p".into(),
                            received_at,
                            result: Ok(Incoming::Event {
                                subscription: INBOX_SUBSCRIPTION.into(),
                                event: Box::new(event),
                            }),
                        })))
                    }
                    _ => Poll::Pending,
                }
            })
            .await?
        };
        let Some(notice) = notice else {
            return Ok(TransportWake::Poll {
                elapsed_ms: self.started.elapsed().as_millis() as u64,
            });
        };
        if self.backlog_drained_at.is_none()
            && matches!(&notice.result, Ok(Incoming::Eose(id)) if id == INBOX_SUBSCRIPTION)
        {
            self.initial_eose.insert(notice.relay.clone());
            if self.initial_eose.len() == self.read_relay_count {
                self.backlog_drained_at = Some(notice.received_at);
            }
        }
        let live = self.live_at(notice.received_at);
        Ok(TransportWake::Read { notice, live })
    }

    /// Dispatch one wake through the shared ingress or run both maintenance jobs.
    /// Read and maintenance failures are returned separately from transport closure.
    pub async fn service_next(
        &mut self,
        mut sink: impl AsyncFnMut(Inbound) -> Result<(), Error>,
    ) -> Result<TransportStep, Error> {
        match self.next().await? {
            TransportWake::Read { notice, live } => {
                let result = match notice.result {
                    Ok(incoming) => {
                        self.ingest(incoming, live, notice.received_at, &mut sink)
                            .await
                    }
                    Err(error) => Err(error),
                };
                Ok(TransportStep::Read {
                    relay: notice.relay,
                    result,
                })
            }
            TransportWake::Poll { elapsed_ms } => {
                let recovery = self.poll_recovery(elapsed_ms);
                let catchup = self
                    .poll_catchup(Timestamp::now().as_secs(), &mut sink)
                    .await;
                Ok(TransportStep::Maintenance { recovery, catchup })
            }
        }
    }

    /// Drive the channel until its owner signals shutdown or the reader stops.
    /// Shutdown cancels pending delivery, catch-up, or reporting before joining relay workers.
    pub async fn run(
        mut self,
        shutdown: impl Future<Output = ()>,
        mut sink: impl AsyncFnMut(Inbound) -> Result<(), Error>,
        mut report: impl AsyncFnMut(TransportStep),
    ) -> Result<(), Error> {
        let mut shutdown = pin!(shutdown);
        let result = loop {
            let step = {
                let mut service = pin!(async {
                    let step = self.service_next(&mut sink).await?;
                    report(step).await;
                    Ok::<(), Error>(())
                });
                poll_fn(|cx| {
                    if shutdown.as_mut().poll(cx).is_ready() {
                        return Poll::Ready(None);
                    }
                    service.as_mut().poll(cx).map(Some)
                })
                .await
            };
            match step {
                None => break Ok(()),
                Some(Ok(())) => {}
                Some(Err(error)) => break Err(error),
            }
        };
        self.close().await;
        result
    }

    /// Evaluate live group addressing after the caller has admitted the sender.
    /// A persisted leave fences the roster before any relay lookup.
    #[allow(clippy::too_many_arguments)]
    async fn address_admitted_group(
        catchup: &RelayCatchUp,
        persona_dir: &Path,
        group_id: &str,
        own_key: PublicKey,
        self_name: &str,
        configured_names: &[String],
        siblings: &HashSet<PublicKey>,
        rumor: &super::crypto::Rumor,
        live: bool,
        arrival: Arrival,
        own_handoffs: &[OwnHandoff],
        state: &mut GroupAddressing,
    ) -> Result<Option<HandoffDecision>, Error> {
        let sender = PublicKey::from_hex(&rumor.pubkey).map_err(|_| Error::InvalidRequest)?;
        let observed_members = addressed_members(rumor)
            .iter()
            .filter_map(|key| PublicKey::from_hex(key).ok())
            .collect::<Vec<_>>();
        let load_members = || {
            let membership = load_membership(persona_dir, group_id).map_err(|_| Error::Io)?;
            Ok(match membership {
                Some(state) if state.left => None,
                Some(state) if live && (state.roster.is_some() || state.seen.is_some()) => Some(
                    state
                        .live_members()
                        .iter()
                        .filter_map(|key| PublicKey::from_hex(key).ok())
                        .collect::<Vec<_>>(),
                ),
                _ => Some(observed_members.clone()),
            })
        };
        let Some(mut members) = load_members()? else {
            return Ok(None);
        };
        let profiles = catchup
            .profiles(
                members
                    .iter()
                    .chain(&observed_members)
                    .copied()
                    .filter(|key| *key != own_key),
            )
            .await;
        // A concurrent membership update can invalidate the profile lookup.
        if load_members()?.as_ref() != Some(&members) {
            return Ok(None);
        }
        let profile = profiles.get(&sender);
        let is_phantom = siblings.contains(&sender) || profile.is_some_and(|p| p.bot);
        if !is_phantom && is_chat_message(rumor) && configured_principal(persona_dir, &rumor.pubkey)
        {
            note_roster(persona_dir, group_id, rumor, &own_key.to_hex()).map_err(|_| Error::Io)?;
            let Some(current) = load_members()? else {
                return Ok(None);
            };
            members = current;
        }
        let roster = GroupRoster::from_profiles(
            self_name,
            configured_names,
            &members,
            own_key,
            siblings,
            &profiles,
        );
        let phantom_name =
            is_phantom.then(|| profile.and_then(|p| p.name.as_deref()).unwrap_or_default());
        let text = message_text(&rumor.content).unwrap_or_default();
        if !live {
            if phantom_name.is_none() {
                state.replay_human_message(&text, &roster.names, self_name, roster.other_bot);
            }
            return Ok(None);
        }
        let team = load_membership(persona_dir, group_id).map_err(|_| Error::Io)?;
        let on_team = |key: &str| team.as_ref().is_some_and(|team| team.on_roster(key));
        // What we sent comes first: this may be the answer to it. The budget
        // sets aside what we sent after this message arrived.
        // Teammates count nothing from someone off the roster, so nor do we.
        if on_team(&own_key.to_hex()) {
            for sent in own_handoffs {
                state.own_message(&sent.text, sent.sent_ms, &roster.names, self_name);
            }
        }
        // A phantom may only wake a phantom of the team its principal put
        // together. The bot flag is the sender's own claim, and answering any
        // bot would let two of them keep each other going.
        if phantom_name.is_some() && !on_team(&rumor.pubkey) {
            return Ok(Some(HandoffDecision {
                wake: false,
                pause_notice: None,
                woken_by_phantom: false,
            }));
        }
        Ok(Some(roster.address_live_message(
            state,
            &text,
            arrival,
            self_name,
            phantom_name,
        )))
    }

    /// Start and drive the receiver when PhantomChat is configured.
    /// Admit group messages for routing state, including history replay. The sink
    /// handles wake, quiet context, and pause notices using that decision.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::channels) async fn run_configured_channel(
        persona_dir: &Path,
        config: &Value,
        v2: V2Context,
        now_seconds: u64,
        direct: Option<DirectWraps>,
        shutdown: impl Future<Output = ()>,
        siblings: &HashSet<PublicKey>,
        bots: &BotProfiles,
        self_name: &str,
        configured_names: &[String],
        mut admit_group: impl AsyncFnMut(&str, &super::crypto::Rumor) -> Result<bool, Error>,
        mut sink: impl AsyncFnMut(Inbound, Option<LiveGroupDelivery>) -> Result<(), Error>,
        report: impl AsyncFnMut(TransportStep),
    ) -> Result<(), Error> {
        let mut transport = Self::start_from(persona_dir, config, v2, now_seconds)?;
        transport.direct = direct;
        let own_public_key = transport.ingress.recipient_key();
        let canonical_own_key = own_public_key.to_hex();
        let profiles = transport.catchup.clone();
        let mut group_states = BTreeMap::<String, GroupAddressing>::new();
        own_handoffs::forget_all(persona_dir);
        let mut live_groups = HashSet::new();
        // A message whose delivery failed comes again; it keeps its place.
        let mut arrivals = BTreeMap::<String, Arrival>::new();
        transport
            .run_channel(
                shutdown,
                persona_dir,
                async |sender| {
                    let key = PublicKey::from_hex(sender).map_err(|_| Error::InvalidRequest)?;
                    if siblings.contains(&key) {
                        return Ok(false);
                    }
                    // TS `isHuman` reads the shared five-minute profile cache
                    // (`ensureProfiles`), never a fresh relay lookup per
                    // message or replayed naming control.
                    let hex = key.to_hex();
                    bots.resolve([hex.clone()]).await;
                    Ok(!bots.is_bot(&hex))
                },
                async |inbound| {
                    if let Inbound::Message {
                        rumor,
                        live,
                        received_at,
                    } = &inbound
                    {
                        let live = *live;
                        if let Some(group_id) = group_id(rumor) {
                            if !live
                                && (rumor.pubkey == canonical_own_key
                                    || live_groups.contains(group_id))
                            {
                                return sink(inbound, None).await;
                            }
                            let message_id = rumor.id.clone();
                            let arrival = *arrivals
                                .entry(message_id.clone())
                                .or_insert_with(|| Arrival::new(*received_at));
                            if !admit_group(group_id, rumor).await? {
                                arrivals.remove(&message_id);
                                // A group member neither allow-listed nor on
                                // the roster is not answered, but is still
                                // overheard in a group already open (TS
                                // `observeGroupMessage` checks `groupChats`,
                                // which history replay fills too): observe-only,
                                // never addressed. `observe_group` itself
                                // refuses to open a buffer for a group that has
                                // none, so no live group state is needed here.
                                if live {
                                    sink(
                                        inbound,
                                        Some(LiveGroupDelivery::Quiet { pause_notice: None }),
                                    )
                                    .await?;
                                    return Ok(());
                                }
                                return sink(inbound, None).await;
                            }
                            let group_id = group_id.to_owned();
                            // Ingress can replay after a sink failure. Only consume
                            // the addressing decision once delivery succeeds.
                            let mut state =
                                group_states.get(&group_id).cloned().unwrap_or_default();
                            let own = if live {
                                own_handoffs::pending(persona_dir, &group_id)
                            } else {
                                Vec::new()
                            };
                            let decision = Self::address_admitted_group(
                                &profiles,
                                persona_dir,
                                &group_id,
                                own_public_key,
                                self_name,
                                configured_names,
                                siblings,
                                rumor,
                                live,
                                arrival,
                                &own,
                                &mut state,
                            )
                            .await?;
                            if !live || decision.is_some() {
                                sink(inbound, decision.map(Into::into)).await?;
                                if live {
                                    live_groups.insert(group_id.clone());
                                }
                                group_states.insert(group_id, state);
                                own_handoffs::settle(own);
                            }
                            arrivals.remove(&message_id);
                            return Ok(());
                        }
                    }
                    sink(inbound, None).await
                },
                report,
            )
            .await
    }

    /// Route push and catch-up through the same control handler before turn delivery.
    /// The owner resolves whether the configured principal is human.
    pub async fn run_channel(
        self,
        shutdown: impl Future<Output = ()>,
        persona_dir: &Path,
        mut is_human: impl AsyncFnMut(&str) -> Result<bool, Error>,
        mut sink: impl AsyncFnMut(Inbound) -> Result<(), Error>,
        report: impl AsyncFnMut(TransportStep),
    ) -> Result<(), Error> {
        let own_key = self.ingress.recipient_key().to_hex();
        self.run(
            shutdown,
            async |inbound| {
                if let Inbound::Message { rumor, live, .. } = &inbound {
                    if let Some(control) = classify(rumor, *live, rumor.pubkey == own_key) {
                        let named = group_name(rumor);
                        if (control.membership.is_some() || named.is_some())
                            && configured_principal(persona_dir, &rumor.pubkey)
                            && is_human(&rumor.pubkey).await?
                            // The relay lookup can outlast an edit to the trust list.
                            && configured_principal(persona_dir, &rumor.pubkey)
                        {
                            if control.membership.is_some() {
                                persist_control(
                                    persona_dir,
                                    control,
                                    Some(&rumor.pubkey),
                                    &own_key,
                                )
                                .map_err(|_| Error::Io)?;
                            }
                            // A naming control states the group's name (and on
                            // a create its class) as well as its membership.
                            if let Some(named) = named {
                                crate::channels::group_state::record_group_name(
                                    persona_dir,
                                    &named.group_id,
                                    &named.name,
                                    rumor.created_at as f64,
                                    named.kind,
                                );
                            }
                        }
                        return Ok(());
                    }
                    if let Some(group_id) = group_id(rumor) {
                        let left = || {
                            load_membership(persona_dir, group_id)
                                .map(|state| state.is_some_and(|state| state.left))
                                .map_err(|_| Error::Io)
                        };
                        // A person writing to us in the group after we left it
                        // means we are back, even if the control that added us
                        // never arrived. `note_roster` refuses an older message.
                        if left()?
                            && rumor.pubkey != own_key
                            && is_chat_message(rumor)
                            && configured_principal(persona_dir, &rumor.pubkey)
                            && is_human(&rumor.pubkey).await?
                            && configured_principal(persona_dir, &rumor.pubkey)
                        {
                            note_roster(persona_dir, group_id, rumor, &own_key)
                                .map_err(|_| Error::Io)?;
                        }
                        if *live && left()? {
                            return Ok(());
                        }
                    }
                }
                sink(inbound).await
            },
            report,
        )
        .await
    }

    fn live_at(&self, at: Instant) -> bool {
        self.backlog_drained_at.is_some_and(|drained| at >= drained)
            || at.saturating_duration_since(self.started) >= LIVE_FALLBACK
    }

    /// The caller forwards the live snapshot carried by the read wake.
    pub async fn ingest(
        &mut self,
        incoming: Incoming,
        live: bool,
        received_at: Instant,
        sink: impl AsyncFnOnce(Inbound) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if let Incoming::Event { event, .. } = incoming {
            self.ingress.ingest(*event, live, received_at, sink).await?;
        }
        Ok(())
    }

    pub async fn poll_catchup(
        &mut self,
        now_seconds: u64,
        mut sink: impl AsyncFnMut(Inbound) -> Result<(), Error>,
    ) -> Option<Result<PullReport, Error>> {
        let live = self.live_at(Instant::now());
        let ingress = &mut self.ingress;
        self.catchup
            .poll(now_seconds, live, async |event| {
                ingress.ingest(event, true, Instant::now(), &mut sink).await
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

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::nips::nip19::ToBech32;

    fn v2() -> V2Context {
        V2Context::new(Keys::generate())
    }

    #[test]
    fn configured_start_distinguishes_absent_and_invalid_configuration() {
        let dir = tempfile::tempdir().unwrap();
        assert!(RelayTransport::start_configured(dir.path(), v2(), 0)
            .unwrap()
            .is_none());

        let path = dir.path().join("phantomchat.json");
        for content in ["{", "[]", "{}"] {
            std::fs::write(&path, content).unwrap();
            assert!(matches!(
                RelayTransport::start_configured(dir.path(), v2(), 0),
                Err(Error::InvalidRequest)
            ));
        }

        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(matches!(
            RelayTransport::start_configured(dir.path(), v2(), 0),
            Err(Error::Io)
        ));
    }

    #[test]
    fn a_configured_principal_can_send_v2_direct_messages() {
        let dir = tempfile::tempdir().unwrap();
        let (own, principal) = (Keys::generate(), Keys::generate());
        let config = serde_json::json!({
            "nsec": own.secret_key().to_secret_hex(),
            "relays": ["ws://127.0.0.1:1"],
            "allowed_npubs": [principal.public_key().to_bech32().unwrap()],
        });
        std::fs::write(dir.path().join("phantomchat.json"), config.to_string()).unwrap();
        let (event, _) = V2Context::new(principal)
            .wrap(&own.public_key(), "hello", None, 1_700_000_000_000)
            .unwrap();
        let incoming = Incoming::Event {
            subscription: INBOX_SUBSCRIPTION.into(),
            event: Box::new(event),
        };
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let v2 = V2Context::new(own);
                let mut transport = RelayTransport::start_configured(dir.path(), v2, 0)
                    .unwrap()
                    .unwrap();
                let mut seen = Vec::new();
                transport
                    .ingest(incoming, true, Instant::now(), async |inbound| {
                        if let Inbound::Message { rumor, .. } = inbound {
                            seen.push(rumor.content);
                        }
                        Ok(())
                    })
                    .await
                    .unwrap();
                transport.close().await;
                assert_eq!(seen, ["hello"]);
            });
    }

    #[test]
    fn a_direct_wrap_is_one_message_live_by_its_arrival() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let own = Keys::generate();
                let relays = vec!["ws://127.0.0.1:1".to_owned()];
                let mut transport =
                    RelayTransport::start(own.clone(), relays.clone(), relays, 0).unwrap();
                let (direct, arriving) = mpsc::channel(4);
                transport.direct = Some(arriving);
                let drained = transport.started + Duration::from_secs(1);
                transport.backlog_drained_at = Some(drained);

                let peer = Keys::generate();
                transport.ingress.warm_peer(&peer.public_key()).unwrap();
                let wrap = |text| {
                    V2Context::new(peer.clone())
                        .wrap(&own.public_key(), text, None, crate::js::now_ms() as u64)
                        .unwrap()
                        .0
                };
                let (early, late) = (wrap("early"), wrap("late"));
                for (event, at) in [(&early, transport.started), (&late, drained), (&late, drained)] {
                    direct.try_send((event.clone(), at)).unwrap();
                }
                drop(direct);

                let mut seen = Vec::new();
                let mut wraps = 0;
                while wraps < 3 {
                    let step = transport
                        .service_next(async |inbound| {
                            if let Inbound::Message { rumor, live, .. } = inbound {
                                seen.push((rumor.content, live));
                            }
                            Ok(())
                        })
                        .await
                        .unwrap();
                    wraps += usize::from(
                        matches!(step, TransportStep::Read { relay, result: Ok(()) } if relay == "p2p"),
                    );
                }
                assert_eq!(seen, [("early".into(), false), ("late".into(), true)]);
                // A stopped node leaves the relays reading.
                let next = tokio::time::timeout(Duration::from_millis(50), transport.next());
                assert!(!matches!(next.await, Ok(Err(_))));
                transport.close().await;
            });
    }

    #[test]
    fn live_delivery_carries_one_pause_notice_per_handoff_budget() {
        use crate::channels::routing::PHANTOM_HANDOFF_BUDGET;

        let roster = GroupRoster {
            names: vec!["Kai".into(), "Lena".into()],
            other_bot: true,
        };
        let mut state = GroupAddressing::default();
        for _ in 0..2 {
            for _ in 0..PHANTOM_HANDOFF_BUDGET {
                let decision = roster.address_live_message(
                    &mut state,
                    "@Kai",
                    Arrival::new(Instant::now()),
                    "Kai",
                    Some("Lena"),
                );
                assert_eq!(
                    LiveGroupDelivery::from(decision),
                    LiveGroupDelivery::Wake {
                        woken_by_phantom: true
                    }
                );
            }
            let decision = roster.address_live_message(
                &mut state,
                "@Kai",
                Arrival::new(Instant::now()),
                "Kai",
                Some("Lena"),
            );
            assert!(matches!(
                LiveGroupDelivery::from(decision),
                LiveGroupDelivery::Quiet { pause_notice: Some(notice) }
                    if notice.contains(&PHANTOM_HANDOFF_BUDGET.to_string())
            ));
            let decision = roster.address_live_message(
                &mut state,
                "@Kai",
                Arrival::new(Instant::now()),
                "Kai",
                Some("Lena"),
            );
            assert_eq!(
                LiveGroupDelivery::from(decision),
                LiveGroupDelivery::Quiet { pause_notice: None }
            );
            let decision = roster.address_live_message(
                &mut state,
                "@Kai continue",
                Arrival::new(Instant::now()),
                "Kai",
                None,
            );
            assert_eq!(
                LiveGroupDelivery::from(decision),
                LiveGroupDelivery::Wake {
                    woken_by_phantom: false
                }
            );
        }
    }

    /// The answer to our handoff can arrive before the relays return our own
    /// copy, and that copy can arrive after a person refilled the budget. What
    /// we send while messages wait behind a slow delivery is not held against
    /// them, nor refilled by them, whatever their senders' clocks say.
    #[test]
    fn our_handoff_is_spent_before_its_answer_whenever_our_copy_arrives() {
        use super::super::{crypto::wrap_group, own_handoffs};
        use crate::channels::routing::PHANTOM_HANDOFF_BUDGET;
        use futures_util::{SinkExt, StreamExt};
        use serde_json::json;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let [kai, lena, andrew] = [(); 3].map(|()| Keys::generate());
                let team = [&kai, &lena, &andrew].map(|keys| keys.public_key());
                let hexes = team.map(|key| key.to_hex());
                let dir = tempfile::tempdir().unwrap();
                let root = dir.path().to_path_buf();
                std::fs::write(
                    root.join("phantomchat-groups.json"),
                    json!({"group:room": {"roster": hexes}}).to_string(),
                )
                .unwrap();
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let relay = format!("ws://{}", listener.local_addr().unwrap());
                let config = json!({
                    "allowed_npubs": [nostr::nips::nip19::ToBech32::to_bech32(&team[2]).unwrap()],
                    "relays": [relay],
                    "nsec": kai.secret_key().to_secret_hex()
                });
                std::fs::write(root.join("phantomchat.json"), config.to_string()).unwrap();
                // What `from` said, as it reaches Kai.
                let said = |from: &Keys, text: &str, at: u64| {
                    let others: Vec<_> = team
                        .iter()
                        .copied()
                        .filter(|key| *key != from.public_key())
                        .collect();
                    let body = json!({"content": text, "type": "text", "id": format!("grp-{at}")});
                    let sent = wrap_group(from, &others, body.to_string(), "room", at).unwrap();
                    // Our own copy is the last wrap; Kai is first of the others.
                    let own = *from == kai;
                    let wrap = if own {
                        sent.wraps.last()
                    } else {
                        sent.wraps.first()
                    };
                    json!(["EVENT", "inbox", wrap.unwrap()])
                };
                let now = || crate::js::now_ms() as u64;
                let start = now();
                let answer = said(&lena, "@Kai approved", start);
                let go_on = said(&andrew, "@Kai go on", start + 3_600_000);
                let frames = [
                    json!(["EOSE", "inbox"]),
                    answer.clone(),
                    // Two deliveries fail, so the relay's repeats run.
                    answer.clone(),
                    // Clocks an hour behind and ahead: the arrival counts.
                    said(&andrew, "@Kai continue", start - 3_600_000),
                    // Over the budget when it came, so still after the refill.
                    answer,
                    said(&kai, "@Lena please review", start),
                    said(&lena, "@Kai one more", start + 1),
                    said(&lena, "@Kai and also", start + 2),
                    go_on.clone(),
                ];
                // Only once that refill's delivery failed. Lena speaks before
                // its repeat.
                let later = [
                    said(&lena, "@Kai meanwhile", start + 3),
                    go_on,
                    said(&lena, "@Kai and this", start + 4),
                ];
                // `n` handoffs of ours, sent at `at`.
                let spend = |root: &Path, n: u64, at: u64| {
                    let sent = json!({"group": "room", "text": "@Lena please review", "at": at});
                    for n in 0..n {
                        let file = root.join(format!("phantomchat-handoffs/{n}.json"));
                        std::fs::write(file, sent.to_string()).unwrap();
                    }
                };
                let (refill_failed, has_failed) = tokio::sync::oneshot::channel();
                let mut refill_failed = Some(refill_failed);
                let notes = root.clone();
                let relay_side = tokio::spawn(async move {
                    let (socket, _) = listener.accept().await.unwrap();
                    let mut inbox = tokio_tungstenite::accept_async(socket).await.unwrap();
                    assert!(inbox.next().await.unwrap().unwrap().is_text());
                    // The listener runs: we spend the whole budget now.
                    own_handoffs::note(&notes, "room", "@Lena please review");
                    spend(&notes, PHANTOM_HANDOFF_BUDGET - 1, start);
                    tokio::spawn(async move {
                        // Nobody has a profile here.
                        loop {
                            let (socket, _) = listener.accept().await.unwrap();
                            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
                            if let Some(Ok(asked)) = socket.next().await {
                                let asked: Value =
                                    serde_json::from_str(asked.to_text().unwrap()).unwrap();
                                let none = json!(["EOSE", asked[1]]).to_string();
                                let _ = socket.send(none.into()).await;
                            }
                        }
                    });
                    for frame in frames {
                        inbox.send(frame.to_string().into()).await.unwrap();
                    }
                    has_failed.await.unwrap();
                    for frame in later {
                        inbox.send(frame.to_string().into()).await.unwrap();
                    }
                    while inbox.next().await.is_some_and(|message| message.is_ok()) {}
                });
                let siblings = HashSet::from([team[1]]);
                let bots = BotProfiles::new(&hexes[0], &siblings, None);
                let (stop, stopped) = tokio::sync::oneshot::channel();
                let mut stop = Some(stop);
                let configured_names = ["Lena".to_owned()];
                let mut seen = Vec::new();
                let run = RelayTransport::run_configured_channel(
                    &root,
                    &config,
                    V2Context::new(kai.clone()),
                    0,
                    None,
                    async { stopped.await.unwrap() },
                    &siblings,
                    &bots,
                    "Kai",
                    &configured_names,
                    async |_, _| Ok(true),
                    async |inbound, delivery| {
                        let Inbound::Message { rumor, .. } = inbound else {
                            panic!("only messages here");
                        };
                        let what = match delivery.expect("a live delivery") {
                            LiveGroupDelivery::Wake { .. } => "wake",
                            LiveGroupDelivery::Quiet {
                                pause_notice: Some(_),
                            } => "paused",
                            LiveGroupDelivery::Quiet { pause_notice: None } => "quiet",
                        };
                        seen.push((message_text(&rumor.content).unwrap().to_string(), what));
                        match seen.len() {
                            1 | 2 => return Err(Error::Io),
                            // A background run spends all but one while two more
                            // messages already wait behind this delivery.
                            5 => {
                                tokio::time::sleep(Duration::from_millis(200)).await;
                                spend(&root, PHANTOM_HANDOFF_BUDGET - 1, now());
                            }
                            // Lena spends the last before the relay repeats
                            // this refill, which came before all of those.
                            7 => {
                                refill_failed.take().unwrap().send(()).unwrap();
                                return Err(Error::Io);
                            }
                            10 => stop.take().unwrap().send(()).unwrap(),
                            _ => {}
                        }
                        Ok(())
                    },
                    async |_| {},
                );
                tokio::time::timeout(Duration::from_secs(30), run)
                    .await
                    .unwrap()
                    .unwrap();
                relay_side.abort();
                let seen: Vec<_> = seen
                    .iter()
                    .map(|(text, what)| (text.as_str(), *what))
                    .collect();
                assert_eq!(
                    seen,
                    [
                        ("@Kai approved", "paused"),
                        ("@Kai approved", "paused"),
                        ("@Kai continue", "wake"),
                        ("@Kai approved", "quiet"),
                        ("@Kai one more", "wake"),
                        ("@Kai and also", "wake"),
                        ("@Kai go on", "wake"),
                        // The refill is not in yet, but this one outlives it.
                        ("@Kai meanwhile", "paused"),
                        ("@Kai go on", "wake"),
                        ("@Kai and this", "paused"),
                    ]
                );
                assert!(own_handoffs::pending(&root, "room").is_empty());
            });
    }

    #[test]
    fn pause_publication_waits_for_quiet_context_and_propagates_errors() {
        let rumor = super::super::crypto::Rumor {
            kind: 9,
            created_at: 1,
            tags: vec![],
            content: "handoff".into(),
            pubkey: "sender".into(),
            id: "message".into(),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        for record_succeeds in [false, true] {
            let recorded = std::cell::Cell::new(false);
            let published = std::cell::Cell::new(false);
            let result = runtime.block_on(
                LiveGroupDelivery::Quiet {
                    pause_notice: Some("handoff paused".into()),
                }
                .deliver(
                    &rumor,
                    async |_| panic!("quiet delivery woke the bot"),
                    async |message| {
                        assert_eq!(message.id, rumor.id);
                        recorded.set(record_succeeds);
                        if record_succeeds {
                            Ok(())
                        } else {
                            Err(Error::Io)
                        }
                    },
                    async |message, notice| {
                        assert!(recorded.get());
                        assert_eq!(message.id, rumor.id);
                        assert_eq!(notice, "handoff paused");
                        published.set(true);
                        Err(Error::Io)
                    },
                ),
            );
            assert!(matches!(result, Err(Error::Io)));
            assert_eq!(published.get(), record_succeeds);
        }
    }

    #[test]
    fn run_stops_and_disconnects_an_idle_reader() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let relay = format!("ws://{}", listener.local_addr().unwrap());
                let transport =
                    RelayTransport::start(Keys::generate(), vec![relay.clone()], vec![relay], 0)
                        .unwrap();
                let (stop, shutdown) = tokio::sync::oneshot::channel();
                let peer = tokio::spawn(async move {
                    use futures_util::StreamExt;
                    let (socket, _) = listener.accept().await.unwrap();
                    let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
                    assert!(socket.next().await.unwrap().unwrap().is_text());
                    stop.send(()).unwrap();
                    while let Some(Ok(message)) = socket.next().await {
                        if message.is_close() {
                            break;
                        }
                    }
                });
                let run = transport.run(
                    async { shutdown.await.unwrap() },
                    async |_| panic!("idle relay delivered an event"),
                    async |_| {},
                );
                tokio::time::timeout(Duration::from_secs(5), async {
                    run.await.unwrap();
                    peer.await.unwrap();
                })
                .await
                .unwrap();
            });
    }

    #[test]
    fn only_what_a_person_says_names_the_team() {
        use super::super::crypto::create_rumor;
        use serde_json::json;
        let sender = Keys::generate();
        let said = |content: &str| {
            is_chat_message(&create_rumor(&sender, content, Vec::new(), 1).unwrap())
        };
        let media = json!({"type": "image", "content": "look", "fileMetadata": {
            "url": "https://b.example/x", "sha256": "aa", "keyHex": "bb", "ivHex": "cc"
        }});
        assert!(said("hello"));
        assert!(said(r#"{"type":"text","content":"hello"}"#));
        assert!(said(&media.to_string()));
        for other in [
            " ",
            "/secret TOKEN value",
            r#"{"type":"text","content":"/secret TOKEN value"}"#,
            r#"{"type":"vault-secret","content":"{}"}"#,
            r#"{"type":"delete-notification","eventIds":["a"]}"#,
            r#"{"type":"presence-ping"}"#,
        ] {
            assert!(!said(other), "{other}");
        }
    }

    #[test]
    fn only_a_newer_message_from_a_person_reopens_a_deleted_group() {
        assert_membership_control_stops_delivery(false);
    }

    #[test]
    fn only_a_newer_message_from_a_person_reopens_a_group_we_were_removed_from() {
        assert_membership_control_stops_delivery(true);
    }

    fn assert_membership_control_stops_delivery(remove_member: bool) {
        use super::super::crypto::wrap_nip17;
        use futures_util::{SinkExt, StreamExt};
        use serde_json::{json, Value};

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let relay = format!("ws://{}", listener.local_addr().unwrap());
                let recipient = Keys::generate();
                let own_key = recipient.public_key().to_hex();
                let principal = Keys::generate();
                let principal_key = principal.public_key().to_hex();
                let (rejected, _) = wrap_nip17(
                    &principal,
                    &recipient.public_key(),
                    "rejected before deletion",
                    vec![vec!["group".into(), "room".into()]],
                    20_015,
                )
                .unwrap();
                let (quiet, _) = wrap_nip17(
                    &principal,
                    &recipient.public_key(),
                    "@Lena message",
                    vec![vec!["group".into(), "room".into()]],
                    20_014,
                )
                .unwrap();
                let (before, _) = wrap_nip17(
                    &principal,
                    &recipient.public_key(),
                    "@Kai message before deletion",
                    vec![vec!["group".into(), "room".into()]],
                    20_016,
                )
                .unwrap();
                let (followup, _) = wrap_nip17(
                    &principal,
                    &recipient.public_key(),
                    "one more detail",
                    vec![vec!["group".into(), "room".into()]],
                    20_016,
                )
                .unwrap();
                let (events, _) = wrap_nip17(
                    &principal,
                    &recipient.public_key(),
                    if remove_member {
                        json!({"type": "group_remove_member", "groupId": "room", "targetPubkey": own_key})
                    } else {
                        json!({"type": "group_delete", "groupId": "room"})
                    }
                    .to_string(),
                    vec![vec!["group".into(), "room".into()], vec!["control".into()]],
                    20_017,
                )
                .unwrap();
                let (later, _) = wrap_nip17(
                    &principal,
                    &recipient.public_key(),
                    "late message from before deletion",
                    vec![vec!["group".into(), "room".into()]],
                    20_017,
                )
                .unwrap();
                let (receipt, _) = wrap_nip17(
                    &principal,
                    &recipient.public_key(),
                    "",
                    vec![vec!["group".into(), "room".into()]],
                    20_018,
                )
                .unwrap();
                let (back, _) = wrap_nip17(
                    &principal,
                    &recipient.public_key(),
                    "@Kai welcome back",
                    vec![vec!["group".into(), "room".into()]],
                    20_019,
                )
                .unwrap();
                let (later_receipt, _) = wrap_nip17(
                    &principal,
                    &recipient.public_key(),
                    "",
                    vec![vec!["group".into(), "room".into()]],
                    20_020,
                )
                .unwrap();
                let profile_author = principal_key.clone();
                let listener = std::sync::Arc::new(listener);
                // Profiles are answered on their own connections while the
                // inbox stream runs; the shared sender profile is queried
                // once and then served from the profile cache.
                let (profiles_start, profiles_go) = tokio::sync::oneshot::channel::<()>();
                let profile_listener = listener.clone();
                let _profile_server = tokio::spawn(async move {
                    if profiles_go.await.is_err() {
                        return;
                    }
                    loop {
                        let (profile_socket, _) = profile_listener.accept().await.unwrap();
                        let mut profile_socket = tokio_tungstenite::accept_async(profile_socket)
                            .await
                            .unwrap();
                        let request: Value = serde_json::from_str(
                            profile_socket
                                .next()
                                .await
                                .unwrap()
                                .unwrap()
                                .to_text()
                                .unwrap(),
                        )
                        .unwrap();
                        assert_eq!(request[2]["authors"], json!([profile_author]));
                        assert_eq!(request[2]["kinds"], json!([0]));
                        profile_socket
                            .send(json!(["EOSE", request[1]]).to_string().into())
                            .await
                            .unwrap();
                    }
                });
                let peer_listener = listener.clone();
                let peer = tokio::spawn(async move {
                    let (socket, _) = peer_listener.accept().await.unwrap();
                    let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
                    assert!(socket.next().await.unwrap().unwrap().is_text());
                    let _ = profiles_start.send(());
                    for frame in [
                        json!(["EOSE", "inbox"]),
                        json!(["EVENT", "inbox", rejected[0]]),
                        json!(["EVENT", "inbox", quiet[0]]),
                        json!(["EVENT", "inbox", before[0]]),
                        json!(["EVENT", "inbox", followup[0]]),
                        json!(["EVENT", "inbox", before[0]]),
                        json!(["EVENT", "inbox", events[0]]),
                        json!(["EVENT", "inbox", later[0]]),
                        json!(["EVENT", "inbox", receipt[0]]),
                        json!(["EVENT", "inbox", back[0]]),
                        json!(["EVENT", "inbox", later_receipt[0]]),
                    ] {
                        socket.send(frame.to_string().into()).await.unwrap();
                    }
                    while let Some(Ok(message)) = socket.next().await {
                        if message.is_close() {
                            break;
                        }
                    }
                });
                let dir = tempfile::tempdir().unwrap();
                let config_path = dir.path().join("phantomchat.json");
                assert!(!configured_principal(dir.path(), &principal_key));
                let npub =
                    nostr::nips::nip19::ToBech32::to_bech32(&principal.public_key()).unwrap();
                std::fs::write(
                    &config_path,
                    json!({
                        "allowed_npubs": ["bad key", npub],
                        "relay_npubs": [principal_key.to_uppercase()]
                    })
                    .to_string(),
                )
                .unwrap();
                assert!(!configured_principal(dir.path(), &principal_key));
                std::fs::write(
                    config_path,
                    json!({
                        "allowed_npubs": [npub],
                        "relays": [relay],
                        "nsec": recipient.secret_key().to_secret_hex()
                    })
                    .to_string(),
                )
                .unwrap();
                let path = dir.path().join("phantomchat-groups.json");
                let (stop, shutdown) = tokio::sync::oneshot::channel();
                let mut stop = Some(stop);
                let siblings = HashSet::new();
                let mut reads = 0;
                let mut delivered = 0;
                let mut failed_wake = false;
                let mut admission_checks = 0;
                let configured_names = ["Lena".into()];
                let config = super::super::read_channel_config(dir.path()).unwrap().unwrap();
                let bots = BotProfiles::new(
                    &recipient.public_key().to_hex(),
                    &siblings,
                    RelayCatchUp::new(vec![relay.clone()], recipient.clone()).ok(),
                );
                let run = RelayTransport::run_configured_channel(
                    dir.path(),
                    &config,
                    V2Context::new(recipient.clone()),
                    0,
                    None,
                    async { shutdown.await.unwrap() },
                    &siblings,
                    &bots,
                    "Kai",
                    &configured_names,
                    async |group, rumor| {
                        assert_eq!(group, "room");
                        admission_checks += 1;
                        match rumor.content.as_str() {
                            "rejected before deletion" => Ok(false),
                            "@Lena message"
                            | "one more detail"
                            | "@Kai message before deletion"
                            | "@Kai welcome back"
 | "" => Ok(true),
                            other => panic!("unexpected admission check for {other}"),
                        }
                    },
                    async |inbound, decision| {
                        let Inbound::Message {
                            rumor, live: true, ..
                        } = inbound else {
                            panic!("expected a live group message");
                        };
                        let expected = match rumor.content.as_str() {
                            "rejected before deletion"
                            | "@Lena message"
                            | "one more detail" => {
                                LiveGroupDelivery::Quiet { pause_notice: None }
                            }
                            "@Kai message before deletion" | "@Kai welcome back" | "" => LiveGroupDelivery::Wake {
                                woken_by_phantom: false,
                            },
                            other => panic!("unexpected delivery for {other}"),
                        };
                        let decision = decision.expect("delivery obligation");
                        assert_eq!(decision, expected);
                        decision
                            .deliver(
                                &rumor,
                                async |_| {
                                    if !failed_wake {
                                        failed_wake = true;
                                        return Err(Error::Io);
                                    }
                                    Ok(())
                                },
                                async |message| {
                                    assert_ne!(message.content, "@Kai message before deletion");
                                    Ok(())
                                },
                                async |_, _| panic!("unexpected pause notice"),
                            )
                            .await?;
                        delivered += 1;
                        Ok(())
                    },
                    async |step| {
                        if let TransportStep::Read { result, .. } = step {
                            reads += 1;
                            if reads == 4 {
                                assert!(matches!(result, Err(Error::Io)));
                            } else {
                                result.unwrap();
                            }
                            let state = || -> Value {
                                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap()
                            };
                            // The control, an older message, then a receipt.
                            if (7..=9).contains(&reads) {
                                assert_eq!(state()["group:room"]["left"], true, "read {reads}");
                            }
                            if reads == 7 && remove_member {
                                assert_eq!(
                                    state()["group:room"]["removedAt"][&own_key],
                                    20_017
                                );
                            } else if reads == 7 {
                                assert_eq!(state()["group:room"]["deletedAt"], 20_017);
                            }
                            if reads == 11 {
                                stop.take().unwrap().send(()).unwrap();
                                std::future::pending::<()>().await;
                            }
                        }
                    },
                );
                tokio::time::timeout(Duration::from_secs(5), async {
                    run.await.unwrap();
                    peer.await.unwrap();
                })
                .await
                .unwrap();
                assert_eq!(admission_checks, 7);
                assert_eq!(delivered, 6);
                let state = load_membership(dir.path(), "room").unwrap().unwrap();
                assert!(!state.left);
                // The receipt that followed said nothing about the team.
                assert_eq!(state.roster_at, Some(20_019));
                assert!(state.on_roster(&own_key) && state.on_roster(&principal_key));
            });
    }

    #[test]
    fn fallback_uses_receipt_time_even_when_processing_is_delayed() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let relay = format!("ws://{}", listener.local_addr().unwrap());
                let mut transport =
                    RelayTransport::start(Keys::generate(), vec![relay.clone()], vec![relay], 0)
                        .unwrap();
                let fallback_at = transport.started + LIVE_FALLBACK;
                assert!(transport.live_at(fallback_at));
                assert!(!transport.live_at(fallback_at - Duration::from_millis(1)));
                transport.close().await;
            });
    }
}
