//! Run an admitted PhantomChat turn and deliver its reply before releasing its queue slot.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io,
    io::Write,
    path::Path,
    sync::Arc,
};

use nostr::{nips::nip19::ToBech32, PublicKey};

use serde_json::Value;
use tokio::sync::{mpsc, Mutex};

use crate::turn::{harness::AbortSignal, orchestrator::ReplyAudience};

use super::{
    daemon_interrupt::ActiveTurns,
    daemon_lifecycle::DaemonLifecycle,
    daemon_queue::drain_conversations,
    daemon_turn::{DaemonTurn, DaemonTurnOutcome, DaemonTurnRunner},
    group_catchup::{self, GroupChatState},
    phantomchat::{
        crypto::{self, Rumor, V2Context},
        envelope::{parse_envelope, Envelope},
        group_control::{in_any_roster, load_membership},
        ingress::Inbound,
        reactions::{parse_reaction_event, ReactionTracker},
        relay_pool::{OutboundRelayPool, Resend},
        relay_session::Error,
        transport::{
            group_id, message_text, DirectWraps, LiveGroupDelivery, RelayTransport, TransportStep,
        },
    },
    reactions::{ChannelReaction, RecentOutbound},
    turn_reply::{ChannelReply, ReplyChannel},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SenderTier {
    Principal,
    FirstPrincipal,
    Relay,
    Open,
    Drop,
}

struct SenderAdmission {
    principals: HashSet<String>,
    relays: HashSet<String>,
    tofu: bool,
}

impl SenderAdmission {
    fn new(config: &Value) -> Self {
        let keys = |field: &str| {
            config[field]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter_map(crate::persona::decode_npub_to_hex)
                .collect()
        };
        Self {
            principals: keys("allowed_npubs"),
            relays: keys("relay_npubs"),
            tofu: config["tofu"] == true,
        }
    }

    fn admit_message(
        &mut self,
        persona_dir: &Path,
        author: PublicKey,
        team_member: bool,
        live_direct: bool,
    ) -> SenderTier {
        let tier = self.admit(&author.to_hex(), team_member, live_direct);
        if tier == SenderTier::FirstPrincipal {
            if let Err(error) = persist_first_principal(persona_dir, author) {
                eprintln!("PhantomChat: could not persist first-use trust: {error}");
            }
        }
        tier
    }

    fn is_principal(&self, author: &str) -> bool {
        self.principals.contains(author)
    }

    /// The caller supplies the verified rumor author and an authenticated
    /// team-roster membership decision. Only a live direct message can claim
    /// a persona.
    fn admit(&mut self, author: &str, team_member: bool, live_direct: bool) -> SenderTier {
        if self.relays.contains(author) {
            return SenderTier::Relay;
        }
        if !self.principals.is_empty() {
            return if self.principals.contains(author) || team_member {
                SenderTier::Principal
            } else {
                SenderTier::Drop
            };
        }
        if !self.tofu {
            return SenderTier::Open;
        }
        if !live_direct {
            return SenderTier::Drop;
        }
        self.principals.insert(author.to_owned());
        SenderTier::FirstPrincipal
    }
}

fn roster_member(persona_dir: &Path, group: &str, author: &str) -> Result<bool, Error> {
    let membership = load_membership(persona_dir, group).map_err(|_| Error::Io)?;
    Ok(membership.is_some_and(|state| {
        !state.left
            && state
                .roster
                .is_some_and(|members| members.iter().any(|key| key.eq_ignore_ascii_case(author)))
    }))
}

/// Per-process delete-for-everyone tombstones (TS `deletedKeys`), bounded to
/// 10 000 entries with the oldest evicted first. Written synchronously when a
/// delete is routed so a quiet message that arrives afterwards stays out of
/// the catch-up buffer; the ledger tombstones cover the rest.
struct DeletedKeys {
    order: std::collections::VecDeque<(String, String)>,
    set: HashSet<(String, String)>,
}

impl DeletedKeys {
    const MAX: usize = 10_000;

    fn new() -> Self {
        Self {
            order: std::collections::VecDeque::new(),
            set: HashSet::new(),
        }
    }

    fn note(&mut self, sender: &str, ids: &[String]) {
        let who = sender.to_ascii_lowercase();
        for id in ids {
            let key = (who.clone(), id.clone());
            if self.set.remove(&key) {
                self.order.retain(|entry| entry != &key);
            }
            self.order.push_back(key.clone());
            self.set.insert(key);
        }
        while self.order.len() > Self::MAX {
            if let Some(oldest) = self.order.pop_front() {
                self.set.remove(&oldest);
            }
        }
    }

    fn has(&self, sender: &str, ids: &[String]) -> bool {
        let who = sender.to_ascii_lowercase();
        ids.iter()
            .any(|id| self.set.contains(&(who.clone(), id.clone())))
    }
}

/// Remove every catch-up line a delete-for-everyone names (TS
/// `dropDeletedFromBuffers`). Returns how many lines were dropped.
fn drop_deleted_from_buffers(
    states: &mut HashMap<String, GroupChatState>,
    sender: &str,
    message_ids: &[String],
) -> usize {
    let who = sender.to_ascii_lowercase();
    let mut dropped = 0;
    for state in states.values_mut() {
        let before = state.buffer.len();
        state.buffer.retain(|entry| {
            !(entry
                .sender
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(&who))
                && entry.ids.iter().any(|id| message_ids.contains(id)))
        });
        dropped += before - state.buffer.len();
    }
    dropped
}

/// The ids one message is recorded under in the ledger: the app message id
/// when the envelope carries one, then the rumor id (TS `ledgerIds`).
fn ledger_ids(rumor_id: &str, envelope: &Envelope) -> Vec<String> {
    let mut ids = Vec::new();
    let app_id = match envelope {
        Envelope::Text { id, .. } | Envelope::Media { id, .. } => id.as_deref(),
        _ => None,
    };
    if let Some(id) = app_id {
        ids.push(id.to_owned());
    }
    if !rumor_id.is_empty() && !ids.iter().any(|id| id == rumor_id) {
        ids.push(rumor_id.to_owned());
    }
    ids
}

/// Reactions are trusted-only (the turn writes memory) and, unlike a live
/// direct message, never claim first-use trust for a stranger.
fn admit_reaction(
    admission: &mut SenderAdmission,
    persona_dir: &Path,
    reaction: &ChannelReaction,
) -> SenderTier {
    let Ok(author) = PublicKey::from_hex(&reaction.sender_id) else {
        return SenderTier::Drop;
    };
    admission.admit_message(persona_dir, author, false, false)
}

pub(super) struct AdmittedMessage {
    pub rumor: Rumor,
    pub live: bool,
    pub group_delivery: Option<LiveGroupDelivery>,
    pub tier: SenderTier,
    /// Catch-up preamble for a waking group turn: what this bot saw but did
    /// not answer since its last turn there.
    pub context: Option<String>,
}

impl AdmittedMessage {
    fn conversation(&self) -> String {
        match group_id(&self.rumor) {
            Some(group) => format!("phantomchat:group:{group}"),
            None => format!("phantomchat:{}", self.rumor.pubkey),
        }
    }

    /// Only a live group wake caused by a phantom handoff carries the
    /// phantom-wake prompt; a human addressing the bot does not.
    fn woken_by_phantom(&self) -> bool {
        self.live
            && matches!(
                self.group_delivery,
                Some(LiveGroupDelivery::Wake {
                    woken_by_phantom: true
                })
            )
    }

    fn reply_audience(&self) -> Option<ReplyAudience> {
        if !self.live || self.tier == SenderTier::Drop {
            return None;
        }
        if group_id(&self.rumor).is_some() {
            return matches!(self.group_delivery, Some(LiveGroupDelivery::Wake { .. }))
                .then_some(ReplyAudience::Shared);
        }
        Some(if self.tier == SenderTier::Relay {
            ReplyAudience::Shared
        } else {
            ReplyAudience::Private
        })
    }
}

/// Keep relay reception independent of turn execution. Replay, quiet messages,
/// and live turns share the conversation queue so context is recorded in order.
/// Reactions run off that queue and off the receive path, gated on trusted
/// senders, so a reaction turn never interrupts live turns.
#[allow(clippy::too_many_arguments)]
pub(super) async fn listen<
    Turn: Future<Output = Result<(), String>>,
    Reaction,
    TrustPublish,
    Deletion,
>(
    daemon: &DaemonLifecycle,
    persona_dir: &Path,
    v2: &V2Context,
    config: &Value,
    now_seconds: u64,
    own_hex: &str,
    direct: Option<DirectWraps>,
    siblings: &HashSet<PublicKey>,
    name: &str,
    configured_names: &[String],
    run: impl Fn(AdmittedMessage, AbortSignal) -> Turn,
    run_reaction: impl Fn(ChannelReaction) -> Reaction,
    on_first_principal: impl Fn(String) -> TrustPublish,
    on_deletion: impl Fn(String, Vec<String>) -> Deletion,
    report: impl AsyncFnMut(TransportStep),
) -> Result<(), Error>
where
    Reaction: Future<Output = Result<(), String>>,
    TrustPublish: Future<Output = Result<(), String>>,
    Deletion: Future<Output = Result<(), String>>,
{
    let (sender, mut incoming) = mpsc::unbounded_channel();
    let (reaction_sender, mut reactions) = mpsc::unbounded_channel();
    let (trust_sender, mut trust_requests) = mpsc::unbounded_channel::<String>();
    let receive_messages = async move {
        receive(
            persona_dir,
            v2,
            config,
            now_seconds,
            own_hex,
            direct,
            daemon.wait_for_shutdown(),
            siblings,
            name,
            configured_names,
            async |message| {
                // Shutdown may close the turn queue before the receiver exits.
                let _ = sender.send(vec![message]);
                Ok(())
            },
            async |reaction| {
                let _ = reaction_sender.send(reaction);
                Ok(())
            },
            async |hex| {
                let _ = trust_sender.send(hex);
                Ok(())
            },
            async |sender, ids| on_deletion(sender, ids).await.map_err(|_| Error::Io),
            report,
        )
        .await
    };
    let turns = async {
        drain_conversations(
            &mut incoming,
            daemon.wait_for_shutdown(),
            AdmittedMessage::conversation,
            Arc::new(ActiveTurns::new()),
            run,
        )
        .await;
        Ok(())
    };
    let reaction_turns = async {
        loop {
            tokio::select! {
                _ = daemon.wait_for_shutdown() => break,
                next = reactions.recv() => {
                    let Some(reaction) = next else { break };
                    if let Err(error) = run_reaction(reaction).await {
                        eprintln!("phantomchat[{name}]: reaction turn failed: {error}");
                    }
                }
            }
        }
        Ok(())
    };
    // A first-use trust commit is announced so the profile can be republished
    // with the now-known principal, off the receive path (best-effort).
    let trust_turns = async {
        while let Some(hex) = trust_requests.recv().await {
            if let Err(error) = on_first_principal(hex).await {
                eprintln!("phantomchat[{name}]: profile republish failed: {error}");
            }
        }
        Ok(())
    };
    tokio::try_join!(receive_messages, turns, reaction_turns, trust_turns)?;
    Ok(())
}

/// Route verified relay messages through sender admission and existing group addressing.
#[allow(clippy::too_many_arguments)]
pub(super) async fn receive(
    persona_dir: &Path,
    v2: &V2Context,
    config: &Value,
    now_seconds: u64,
    own_hex: &str,
    direct: Option<DirectWraps>,
    shutdown: impl Future<Output = ()>,
    siblings: &HashSet<PublicKey>,
    name: &str,
    configured_names: &[String],
    mut sink: impl AsyncFnMut(AdmittedMessage) -> Result<(), Error>,
    mut on_reaction: impl AsyncFnMut(ChannelReaction) -> Result<(), Error>,
    mut on_first_principal: impl AsyncFnMut(String) -> Result<(), Error>,
    mut on_deletion: impl AsyncFnMut(String, Vec<String>) -> Result<(), Error>,
    report: impl AsyncFnMut(TransportStep),
) -> Result<(), Error> {
    // Transport callbacks run serially but share first-use admission state.
    let admission = std::sync::Mutex::new(SenderAdmission::new(config));
    // Per-conversation catch-up buffers, in-memory for this listener's lifetime.
    let catchup = std::sync::Mutex::new(HashMap::<String, GroupChatState>::new());
    // Delete-for-everyone tombstones, in-process for this listener's lifetime.
    let deleted = std::sync::Mutex::new(DeletedKeys::new());
    let mut tracker = ReactionTracker::new();
    RelayTransport::run_configured_channel(
        persona_dir,
        v2.clone(),
        now_seconds,
        direct,
        shutdown,
        siblings,
        name,
        configured_names,
        async |group, rumor| {
            let member = roster_member(persona_dir, group, &rumor.pubkey)?;
            let tier = admission
                .lock()
                .map_err(|_| Error::Io)?
                .admit(&rumor.pubkey, member, false);
            Ok(matches!(tier, SenderTier::Principal | SenderTier::Open))
        },
        async |inbound, group_delivery| {
            let (rumor, live) = match inbound {
                Inbound::Message { rumor, live } => (rumor, live),
                Inbound::Reaction { event, live } => {
                    // Arrival-time live gate: a reaction queued before EOSE
                    // must not wake a turn just because EOSE fired.
                    if !live {
                        return Ok(());
                    }
                    let parsed = parse_reaction_event(&event, &mut tracker);
                    for reaction in parsed {
                        let tier = {
                            let mut admission = admission.lock().map_err(|_| Error::Io)?;
                            admit_reaction(&mut admission, persona_dir, &reaction)
                        };
                        if matches!(tier, SenderTier::Principal | SenderTier::FirstPrincipal) {
                            on_reaction(reaction).await?;
                        }
                    }
                    return Ok(());
                }
            };
            let author = PublicKey::from_hex(&rumor.pubkey).map_err(|_| Error::InvalidRequest)?;
            let group = group_id(&rumor);
            let member = match group {
                Some(group) => roster_member(persona_dir, group, &rumor.pubkey)?,
                None => false,
            };
            let tier = admission.lock().map_err(|_| Error::Io)?.admit_message(
                persona_dir,
                author,
                member,
                live && group.is_none(),
            );
            if tier == SenderTier::FirstPrincipal {
                // Readable over v2 even when this turn sends nothing back.
                let _ = v2.warm(&author);
                on_first_principal(author.to_hex()).await?;
            }
            let envelope = parse_envelope(&rumor.content);
            if let Envelope::Delete { message_ids } = &envelope {
                // DELETE FOR EVERYONE. Runs off the turn queue, accepted from
                // backlog too (the sender may have deleted while we were
                // offline), and never produces a turn or a reply. Any sender
                // the gate admits may delete; a current team-roster member is
                // admitted even behind a locked allowlist.
                let roster = in_any_roster(persona_dir, &rumor.pubkey).map_err(|_| Error::Io)?;
                if tier != SenderTier::Drop || roster {
                    deleted
                        .lock()
                        .map_err(|_| Error::Io)?
                        .note(&rumor.pubkey, message_ids);
                    {
                        let mut states = catchup.lock().map_err(|_| Error::Io)?;
                        drop_deleted_from_buffers(&mut states, &rumor.pubkey, message_ids);
                    }
                    on_deletion(rumor.pubkey.clone(), message_ids.clone()).await?;
                }
                return Ok(());
            }
            if envelope == Envelope::Ignored {
                return Ok(());
            }
            if tier == SenderTier::Drop || (live && group.is_some() && group_delivery.is_none()) {
                return Ok(());
            }
            let ids = ledger_ids(&rumor.id, &envelope);
            if deleted
                .lock()
                .map_err(|_| Error::Io)?
                .has(&rumor.pubkey, &ids)
            {
                return Ok(());
            }
            let context = match group {
                Some(group) => {
                    let conversation = format!("phantomchat:group:{group}");
                    let allowed = admission
                        .lock()
                        .map_err(|_| Error::Io)?
                        .is_principal(&rumor.pubkey);
                    let mut states = catchup.lock().map_err(|_| Error::Io)?;
                    observe_group(
                        &mut states,
                        &conversation,
                        live,
                        own_hex.eq_ignore_ascii_case(&rumor.pubkey),
                        allowed,
                        &rumor.pubkey,
                        &rumor.content,
                        &ids,
                        group_delivery.as_ref(),
                    )
                }
                None => None,
            };
            sink(AdmittedMessage {
                rumor,
                live,
                group_delivery,
                tier,
                context,
            })
            .await
        },
        report,
    )
    .await
}

/// Keep the catch-up buffer for one group conversation in step with what the
/// listener observes, mirroring TS `recordGroupHistory` and the group
/// addressing gate. Returns the preamble for a waking turn.
#[allow(clippy::too_many_arguments)]
fn observe_group(
    states: &mut HashMap<String, GroupChatState>,
    conversation: &str,
    live: bool,
    own: bool,
    allowed: bool,
    sender: &str,
    content: &str,
    ids: &[String],
    delivery: Option<&LiveGroupDelivery>,
) -> Option<String> {
    let text = group_catchup::buffer_text(content);
    let label = group_catchup::sender_label(sender);
    let sender_key = sender.to_ascii_lowercase();
    if live {
        match delivery {
            Some(LiveGroupDelivery::Quiet { .. }) => {
                let state = states.entry(conversation.to_owned()).or_default();
                state.record_quiet(label, text, Some(&sender_key), ids);
                None
            }
            Some(LiveGroupDelivery::Wake { .. }) => {
                let state = states.entry(conversation.to_owned()).or_default();
                let context = state.take_context();
                state.record_replied(label, text);
                context
            }
            None => None,
        }
    } else if own {
        // Our own replayed message marks everything before it as answered.
        if let Some(state) = states.get_mut(conversation) {
            state.mark_delivered();
        }
        None
    } else {
        // Only an allow-listed sender opens a group's buffer on replay;
        // everyone else is buffered only into a group that already has one.
        if allowed && !states.contains_key(conversation) {
            states.insert(conversation.to_owned(), GroupChatState::default());
        }
        if let Some(state) = states.get_mut(conversation) {
            state.record_quiet(label, text, Some(&sender_key), ids);
        }
        None
    }
}

fn persist_first_principal(persona_dir: &Path, author: PublicKey) -> io::Result<()> {
    let path = persona_dir.join("phantomchat.json");
    let mut config: serde_json::Map<String, Value> =
        serde_json::from_slice(&std::fs::read(&path)?)?;
    let admission = SenderAdmission::new(&Value::Object(config.clone()));
    if !admission.tofu || !admission.principals.is_empty() {
        return Ok(());
    }

    let npub = author.to_bech32().map_err(io::Error::other)?;
    config.insert("allowed_npubs".into(), serde_json::json!([npub]));
    config.remove("tofu");

    let mut pending = tempfile::NamedTempFile::new_in(persona_dir)?;
    serde_json::to_writer_pretty(pending.as_file_mut(), &config)?;
    pending.write_all(b"\n")?;
    pending.as_file().sync_all()?;
    pending.persist(path)?;
    Ok(())
}

/// Run an addressed live message with the same guarded delivery for normal
/// output and recovery. Replay and quiet messages belong to the context path.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_live_message(
    daemon: &DaemonLifecycle,
    runner: Arc<DaemonTurnRunner>,
    persona_dir: &Path,
    v2: &V2Context,
    outbound: &Mutex<OutboundRelayPool>,
    recent: &Mutex<RecentOutbound>,
    message: &AdmittedMessage,
    turn: AbortSignal,
) -> Result<(), String> {
    let Some(audience) = message.reply_audience() else {
        return Ok(());
    };
    let Some(text) = message_text(&message.rumor.content) else {
        return Ok(());
    };
    // Catch-up context goes at the very top of the turn input so the harness
    // reads the room before the message it is answering.
    let prompt = match message.context.as_deref() {
        Some(context) if !crate::js::trim(&text).is_empty() => format!("{context}\n\n{text}"),
        Some(context) => context.to_owned(),
        None => text.to_string(),
    };
    let conversation = message.conversation();
    let woken_by_phantom = message.woken_by_phantom();
    let prompt_suffix = live_prompt_suffix(woken_by_phantom);
    dispatch(
        daemon,
        runner,
        turn,
        DaemonTurn {
            channel: ReplyChannel::PhantomChat { woken_by_phantom },
            conversation: &conversation,
            text: &prompt,
            detail: None,
            audience,
            trusted: matches!(
                message.tier,
                SenderTier::Principal | SenderTier::FirstPrincipal
            ),
            tool_narration: false,
            prompt_suffix,
        },
        |text, effective| {
            publish_reply(
                persona_dir,
                v2,
                outbound,
                recent,
                &message.rumor,
                text,
                effective,
            )
        },
    )
    .await
}

/// Run a trusted reaction turn off the conversation queue and deliver any
/// material reply through the same shutdown-guarded DM path as normal output.
pub(super) async fn run_reaction(
    daemon: &DaemonLifecycle,
    runner: Arc<DaemonTurnRunner>,
    v2: &V2Context,
    outbound: &Mutex<OutboundRelayPool>,
    recent: &Mutex<RecentOutbound>,
    reaction: ChannelReaction,
) -> Result<(), String> {
    let target_text = recent
        .lock()
        .await
        .lookup(&reaction.conversation_id, &reaction.target_message_id)
        .map(str::to_owned);
    let conversation = format!("phantomchat:{}", reaction.conversation_id);
    let peer = reaction.conversation_id.clone();
    dispatch_reaction(
        daemon,
        move |effective| {
            runner.run_reaction(&reaction, target_text.as_deref(), &conversation, &effective)
        },
        |text, effective| {
            let peer = peer.clone();
            async move { publish_dm(v2, outbound, recent, &peer, &text, effective).await }
        },
    )
    .await
}

/// Spawn one reaction turn on the blocking worker and publish its material
/// reply only while the effective signal is live.
async fn dispatch_reaction<R, P, F>(
    daemon: &DaemonLifecycle,
    run: R,
    publish: P,
) -> Result<(), String>
where
    R: FnOnce(AbortSignal) -> Result<Option<String>, String> + Send + 'static,
    P: FnOnce(String, AbortSignal) -> F,
    F: Future<Output = Result<(), String>>,
{
    let worker = daemon.workers.lock().await.spawn(AbortSignal::new(), run);
    let Some((effective, result)) = worker else {
        return Ok(());
    };
    let material = result
        .await
        .map_err(|error| format!("reaction worker exited: {error}"))??;
    let Some(text) = material else {
        return Ok(());
    };
    if effective.is_aborted() {
        return Ok(());
    }
    publish(text, effective).await
}

/// A phantom-woken team turn carries the handoff suffix on top of the shared
/// reply style; a human-addressed turn does not.
fn live_prompt_suffix(woken_by_phantom: bool) -> String {
    if woken_by_phantom {
        super::prompts::PHANTOM_TEAM_HANDOFF_INSTRUCTION.to_owned()
    } else {
        String::new()
    }
}

async fn publish_reply(
    persona_dir: &Path,
    v2: &V2Context,
    outbound: &Mutex<OutboundRelayPool>,
    recent: &Mutex<RecentOutbound>,
    inbound: &Rumor,
    text: String,
    effective: AbortSignal,
) -> Result<(), String> {
    if effective.is_aborted() {
        return Ok(());
    }
    let now = crate::js::now_ms() as u64;
    let group = if let Some(group) = group_id(inbound) {
        let Some(membership) = load_membership(persona_dir, group)
            .map_err(|error| error.to_string())?
            .filter(|membership| !membership.left)
        else {
            return Ok(());
        };
        let mut recipients = Vec::new();
        for member in membership.live_members() {
            let member = PublicKey::from_hex(member).map_err(|error| error.to_string())?;
            if member != v2.keys().public_key() && !recipients.contains(&member) {
                recipients.push(member);
            }
        }
        if recipients.is_empty() {
            return Ok(());
        }
        let payload = serde_json::json!({
            "content": text, "type": "text",
            "id": format!("grp-{now}-{:06x}", rand::random::<u32>() & 0x00ff_ffff),
            "timestamp": now,
        });
        crypto::wrap_group(v2.keys(), &recipients, payload.to_string(), group, now)
            .map_err(|error| format!("{error:?}"))?
    } else {
        let sender = PublicKey::from_hex(&inbound.pubkey).map_err(|error| error.to_string())?;
        return publish_dm(v2, outbound, recent, &sender.to_hex(), &text, effective).await;
    };
    let mut outbound = outbound.lock().await;
    // The last wrap is the persona's own copy: losing it loses no message.
    let mut seals = group.member_seals.into_iter();
    for event in group.wraps {
        if effective.is_aborted() {
            break;
        }
        outbound.make_room().await;
        let sent = match seals.next() {
            Some((member, seal)) => {
                let resend = Resend {
                    label: "group",
                    rewrap: Box::new(move || {
                        crypto::create_gift_wrap(&seal, &member, crate::js::now_ms() as u64)
                    }),
                };
                outbound
                    .publish_message(event, effective.clone(), resend)
                    .await
            }
            None => outbound.publish_guarded(event, effective.clone()).await,
        };
        sent.map_err(|error| format!("{error:?}"))?;
    }
    Ok(())
}

/// Send one direct reply, remembering the rumor id it goes out under so an
/// inbound kind-7 reaction can be correlated back to the text it targets.
async fn publish_dm(
    v2: &V2Context,
    outbound: &Mutex<OutboundRelayPool>,
    recent: &Mutex<RecentOutbound>,
    peer_hex: &str,
    text: &str,
    effective: AbortSignal,
) -> Result<(), String> {
    if effective.is_aborted() {
        return Ok(());
    }
    let peer = PublicKey::from_hex(peer_hex).map_err(|error| format!("{error:?}"))?;
    let now = crate::js::now_ms() as u64;
    let (event, rumor) = v2
        .wrap(&peer, text, None, now)
        .map_err(|error| format!("{error:?}"))?;
    recent.lock().await.record(&peer.to_hex(), &rumor.id, text);
    if effective.is_aborted() {
        return Ok(());
    }
    let resend = Resend::dm(v2.clone(), peer, rumor);
    let mut outbound = outbound.lock().await;
    outbound.make_room().await;
    outbound
        .publish_message(event, effective, resend)
        .await
        .map(|_| ())
        .map_err(|error| format!("{error:?}"))
}

pub(super) async fn dispatch<Publish: Future<Output = Result<(), String>>>(
    daemon: &DaemonLifecycle,
    runner: Arc<DaemonTurnRunner>,
    turn: AbortSignal,
    request: DaemonTurn<'_>,
    publish: impl FnOnce(String, AbortSignal) -> Publish,
) -> Result<(), String> {
    let conversation = request.conversation.to_owned();
    let text = request.text.to_owned();
    let DaemonTurn {
        channel,
        detail,
        audience,
        trusted,
        tool_narration,
        prompt_suffix,
        ..
    } = request;
    let worker = daemon.workers.lock().await.spawn(turn, move |effective| {
        runner.run(
            DaemonTurn {
                channel,
                conversation: &conversation,
                text: &text,
                detail,
                audience,
                trusted,
                tool_narration,
                prompt_suffix,
            },
            &effective,
            &|_| {},
        )
    });
    let Some((effective, result)) = worker else {
        return Ok(());
    };
    let DaemonTurnOutcome {
        reply,
        after_delivery,
    } = result.await.map_err(|error| error.to_string())??;
    deliver(effective, reply, publish).await?;
    // Durable-fact extraction starts only after the reply is published,
    // off the reply path, with the shutdown signal.
    if let Some(job) = after_delivery {
        let _ = job.spawn();
    }
    Ok(())
}

async fn deliver<Publish: Future<Output = Result<(), String>>>(
    effective: AbortSignal,
    reply: ChannelReply,
    publish: impl FnOnce(String, AbortSignal) -> Publish,
) -> Result<(), String> {
    let text = match reply {
        ChannelReply::Silent => return Ok(()),
        ChannelReply::Completed(text) | ChannelReply::Recovered(text) => text,
    };
    if effective.is_aborted() {
        return Ok(());
    }
    publish(text, effective).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::Keys;
    use std::{cell::RefCell, future::ready};

    #[test]
    fn text_dispatch_accepts_plain_and_legacy_messages() {
        assert_eq!(message_text("hello").as_deref(), Some("hello"));
        assert_eq!(
            message_text(r#"{"type":"text","content":"hello"}"#).as_deref(),
            Some("hello")
        );
        assert_eq!(message_text(r#"{"type":"presence-ping"}"#), None);
    }

    #[test]
    fn only_addressed_live_messages_can_dispatch_a_reply() {
        let mut message = AdmittedMessage {
            rumor: Rumor {
                kind: 14,
                created_at: 1,
                tags: Vec::new(),
                content: "hello".into(),
                pubkey: "alice".into(),
                id: "message".into(),
            },
            live: false,
            group_delivery: None,
            tier: SenderTier::Principal,
            context: None,
        };
        assert_eq!(message.reply_audience(), None);
        message.live = true;
        assert_eq!(message.reply_audience(), Some(ReplyAudience::Private));
        message.tier = SenderTier::Relay;
        assert_eq!(message.reply_audience(), Some(ReplyAudience::Shared));
        message.rumor.tags.push(vec!["group".into(), "room".into()]);
        message.group_delivery = Some(LiveGroupDelivery::Quiet { pause_notice: None });
        assert_eq!(message.reply_audience(), None);
        message.group_delivery = Some(LiveGroupDelivery::Wake {
            woken_by_phantom: false,
        });
        assert_eq!(message.reply_audience(), Some(ReplyAudience::Shared));
        message.tier = SenderTier::Drop;
        assert_eq!(message.reply_audience(), None);
    }

    #[test]
    fn replay_and_live_group_messages_use_the_same_thread_as_legacy_turns() {
        let mut message = AdmittedMessage {
            rumor: Rumor {
                kind: 14,
                created_at: 1,
                tags: Vec::new(),
                content: "hello".into(),
                pubkey: "alice".into(),
                id: "message".into(),
            },
            live: false,
            group_delivery: None,
            tier: SenderTier::Principal,
            context: None,
        };
        assert_eq!(message.conversation(), "phantomchat:alice");
        message
            .rumor
            .tags
            .push(vec!["group".into(), "alice".into()]);
        assert_eq!(message.conversation(), "phantomchat:group:alice");
        message.live = true;
        message.group_delivery = Some(LiveGroupDelivery::Wake {
            woken_by_phantom: true,
        });
        message.rumor.pubkey = "bob".into();
        assert_eq!(message.conversation(), "phantomchat:group:alice");
    }

    #[test]
    fn only_a_current_authoritative_roster_confers_group_trust() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("phantomchat-groups.json"),
            r#"{
                "group:current":{"roster":["AABB"],"seen":["ccdd"]},
                "group:observed":{"seen":["aabb"]},
                "group:left":{"roster":["aabb"],"left":true}
            }"#,
        )
        .unwrap();

        assert!(roster_member(dir.path(), "current", "aabb").unwrap());
        assert!(!roster_member(dir.path(), "current", "ccdd").unwrap());
        assert!(!roster_member(dir.path(), "observed", "aabb").unwrap());
        assert!(!roster_member(dir.path(), "left", "aabb").unwrap());
        assert!(!roster_member(dir.path(), "unknown", "aabb").unwrap());
    }

    #[test]
    fn relay_tier_precedes_principal_and_team_membership() {
        let principal = "11".repeat(32);
        let relay = "22".repeat(32);
        let teammate = "33".repeat(32);
        let mut access = SenderAdmission::new(&serde_json::json!({
            "allowed_npubs": [principal, relay],
            "relay_npubs": [relay],
        }));
        assert_eq!(access.admit(&principal, false, true), SenderTier::Principal);
        assert_eq!(access.admit(&relay, true, true), SenderTier::Relay);
        assert_eq!(access.admit(&teammate, true, true), SenderTier::Principal);
        assert_eq!(access.admit(&teammate, false, true), SenderTier::Drop);
    }

    #[test]
    fn tofu_requires_a_live_dm_and_open_has_no_authority() {
        let first = "11".repeat(32);
        let second = "22".repeat(32);
        let relay = "33".repeat(32);
        let mut open = SenderAdmission::new(&serde_json::json!({}));
        assert_eq!(open.admit(&first, true, true), SenderTier::Open);
        let mut access = SenderAdmission::new(&serde_json::json!({
            "tofu": true,
            "relay_npubs": [relay],
        }));
        assert_eq!(access.admit(&relay, false, true), SenderTier::Relay);
        assert_eq!(access.admit(&first, false, false), SenderTier::Drop);
        assert_eq!(access.admit(&first, true, false), SenderTier::Drop);
        assert_eq!(
            access.admit(&second, false, true),
            SenderTier::FirstPrincipal
        );
        assert_eq!(access.admit(&second, false, true), SenderTier::Principal);
        assert_eq!(access.admit(&first, false, true), SenderTier::Drop);
    }

    fn v2_dm(from: &Keys, to: &Keys, text: &str) -> nostr::Event {
        let now = crate::js::now_ms() as u64;
        let sender = V2Context::new(from.clone());
        sender.wrap(&to.public_key(), text, None, now).unwrap().0
    }

    #[test]
    fn whoever_claims_first_use_trust_can_send_v2_direct_messages() {
        use futures_util::{SinkExt, StreamExt};
        use serde_json::json;

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let (own, sender) = (Keys::generate(), Keys::generate());
                let now = crate::js::now_ms() as u64;
                let (first, _) =
                    crypto::wrap_nip17(&sender, &own.public_key(), "first", vec![], now).unwrap();
                let second = v2_dm(&sender, &own, "second");
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let relay = format!("ws://{}", listener.local_addr().unwrap());
                tokio::spawn(async move {
                    let (socket, _) = listener.accept().await.unwrap();
                    let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
                    socket.next().await.unwrap().unwrap();
                    for frame in [
                        json!(["EOSE", "inbox"]),
                        json!(["EVENT", "inbox", first[0]]),
                        json!(["EVENT", "inbox", second]),
                    ] {
                        socket.send(frame.to_string().into()).await.unwrap();
                    }
                    while let Some(Ok(_)) = socket.next().await {}
                });

                let dir = tempfile::tempdir().unwrap();
                let config = json!({
                    "nsec": own.secret_key().to_secret_hex(),
                    "relays": [relay],
                    "tofu": true,
                });
                std::fs::write(dir.path().join("phantomchat.json"), config.to_string()).unwrap();
                let (stop, stopped) = tokio::sync::oneshot::channel();
                let mut stop = Some(stop);
                let mut seen = Vec::new();
                let v2 = V2Context::new(own.clone());
                let (own_hex, siblings) = (own.public_key().to_hex(), HashSet::new());
                let run = receive(
                    dir.path(),
                    &v2,
                    &config,
                    now / 1000,
                    &own_hex,
                    None,
                    async { stopped.await.unwrap() },
                    &siblings,
                    "Kai",
                    &[],
                    async |message| {
                        seen.push((message.rumor.content, message.tier));
                        if seen.len() == 2 {
                            let _ = stop.take().unwrap().send(());
                        }
                        Ok(())
                    },
                    async |_| Ok(()),
                    async |_| Ok(()),
                    async |_, _| Ok(()),
                    async |_| {},
                );
                let finished = tokio::time::timeout(std::time::Duration::from_secs(5), run).await;
                assert!(matches!(finished, Ok(Ok(()))), "seen: {seen:?}");
                assert_eq!(
                    seen,
                    [
                        ("first".into(), SenderTier::FirstPrincipal),
                        ("second".into(), SenderTier::Principal),
                    ]
                );
            });
    }

    #[test]
    fn a_group_reply_no_relay_kept_is_sent_again_to_that_member_only() {
        use super::super::phantomchat::relay_pool::{tests::recording_relay, ReadbackTiming};

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let [own, kept, lost] = [(); 3].map(|()| Keys::generate());
                let keeps = kept.public_key();
                // The relay drops everything for `lost`, and the persona's own copy.
                let (relay, sent) = recording_relay(move |_, wrap| {
                    wrap.tags.public_keys().any(|reader| *reader == keeps)
                })
                .await;
                let dir = tempfile::tempdir().unwrap();
                let hex = |keys: &Keys| keys.public_key().to_hex();
                let roster = [hex(&own), hex(&kept), hex(&lost)];
                std::fs::write(
                    dir.path().join("phantomchat-groups.json"),
                    serde_json::json!({ "group:room": { "roster": roster } }).to_string(),
                )
                .unwrap();
                let timing = ReadbackTiming {
                    settle: std::time::Duration::ZERO,
                    timeout: std::time::Duration::from_secs(1),
                };
                let mut pool = OutboundRelayPool::new(vec![relay], own.clone(), timing).unwrap();
                pool.hurry_retries(dir.path());
                let outbound = Mutex::new(pool);
                let inbound = Rumor {
                    kind: 14,
                    created_at: 1,
                    tags: vec![vec!["group".into(), "room".into()]],
                    content: "hello".into(),
                    pubkey: hex(&kept),
                    id: "message".into(),
                };
                publish_reply(
                    dir.path(),
                    &V2Context::new(own.clone()),
                    &outbound,
                    &Mutex::new(RecentOutbound::new()),
                    &inbound,
                    "reply".into(),
                    AbortSignal::new(),
                )
                .await
                .unwrap();
                let mut pool = outbound.into_inner();
                pool.flush().await.unwrap();
                pool.finish_retries().await;

                let sent = sent.lock().unwrap();
                let to = |reader: &Keys| {
                    let mut wraps = Vec::new();
                    for wrap in sent.iter() {
                        if wrap
                            .tags
                            .public_keys()
                            .any(|key| *key == reader.public_key())
                        {
                            wraps.push(crypto::unwrap_nip17(wrap, reader).unwrap().id);
                        }
                    }
                    wraps
                };
                assert_eq!(
                    [to(&kept).len(), to(&own).len(), to(&lost).len()],
                    [1, 1, 4]
                );
                assert!(to(&lost).iter().all(|id| *id == to(&kept)[0]));
            });
    }

    #[test]
    fn whoever_the_persona_writes_to_can_answer_over_v2() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let (own, peer) = (Keys::generate(), Keys::generate());
                let v2 = V2Context::new(own.clone());
                let reader = v2.clone();
                let answer = v2_dm(&peer, &own, "answer");
                assert!(reader.unwrap(&answer).is_err());

                let relays = vec!["ws://127.0.0.1:1".to_owned()];
                let timing = super::super::phantomchat::relay_pool::ReadbackTiming::default();
                let outbound =
                    Mutex::new(OutboundRelayPool::new(relays, own.clone(), timing).unwrap());
                let recent = Mutex::new(RecentOutbound::new());
                let peer = peer.public_key().to_hex();
                publish_dm(&v2, &outbound, &recent, &peer, "hi", AbortSignal::new())
                    .await
                    .unwrap();
                assert_eq!(reader.unwrap(&answer).unwrap().content, "answer");
            });
    }

    #[test]
    fn first_principal_survives_restart_without_overwriting_other_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("phantomchat.json");
        let config = serde_json::json!({"tofu": true, "custom": {"keep": true}});
        std::fs::write(&path, config.to_string()).unwrap();
        let first = PublicKey::from_hex(&"11".repeat(32)).unwrap();
        let second = PublicKey::from_hex(&"22".repeat(32)).unwrap();
        let mut access = SenderAdmission::new(&config);
        assert_eq!(
            access.admit_message(dir.path(), first, false, true),
            SenderTier::FirstPrincipal
        );
        persist_first_principal(dir.path(), second).unwrap();

        let stored: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(stored["custom"], config["custom"]);
        assert!(stored.get("tofu").is_none());
        assert_eq!(
            stored["allowed_npubs"],
            serde_json::json!([first.to_bech32().unwrap()])
        );
        let mut restarted = SenderAdmission::new(&stored);
        assert_eq!(
            restarted.admit_message(dir.path(), first, false, true),
            SenderTier::Principal
        );
        assert_eq!(
            restarted.admit_message(dir.path(), second, false, true),
            SenderTier::Drop
        );
    }

    #[test]
    fn group_bots_join_the_name_roster_and_skip_malformed_or_duplicate_entries() {
        let sibling = PublicKey::from_hex(&"44".repeat(32)).unwrap();
        let other = PublicKey::from_hex(&"55".repeat(32)).unwrap();
        let channel = serde_json::json!({
            "group_bots": [
                {"name": "Lena", "npub": sibling.to_bech32().unwrap()},
                {"name": "Omar", "npub": "not-a-key"},
                {"name": "", "npub": sibling.to_bech32().unwrap()},
                {"name": "duplicate", "npub": "44".repeat(32).to_uppercase()},
                {"name": "Robbie", "npub": "55".repeat(32)},
                "junk",
            ]
        });
        let roster = super::super::phantomchat::group_roster(&channel);
        assert_eq!(roster.names, vec!["Lena", "Robbie"]);
        assert_eq!(roster.siblings.len(), 2);
        assert!(roster.siblings.contains(&sibling));
        assert!(roster.siblings.contains(&other));
        assert!(
            super::super::phantomchat::group_roster(&serde_json::json!({}))
                .names
                .is_empty()
        );
    }

    #[test]
    fn only_a_phantom_handoff_wake_carries_the_phantom_wake_prompt() {
        let mut message = AdmittedMessage {
            rumor: Rumor {
                kind: 14,
                created_at: 1,
                tags: vec![vec!["group".into(), "room".into()]],
                content: "hello".into(),
                pubkey: "alice".into(),
                id: "message".into(),
            },
            live: true,
            group_delivery: Some(LiveGroupDelivery::Wake {
                woken_by_phantom: false,
            }),
            tier: SenderTier::Principal,
            context: None,
        };
        assert!(!message.woken_by_phantom());
        message.group_delivery = Some(LiveGroupDelivery::Wake {
            woken_by_phantom: true,
        });
        assert!(message.woken_by_phantom());
        message.group_delivery = Some(LiveGroupDelivery::Quiet { pause_notice: None });
        assert!(!message.woken_by_phantom());
        message.group_delivery = Some(LiveGroupDelivery::Wake {
            woken_by_phantom: true,
        });
        message.live = false;
        assert!(!message.woken_by_phantom());
        assert_eq!(message.reply_audience(), None);
    }

    #[test]
    fn phantom_handoff_wake_gets_the_silent_handoff_prompt() {
        use super::super::prompts::PHANTOM_TEAM_HANDOFF_INSTRUCTION;
        assert_eq!(live_prompt_suffix(true), PHANTOM_TEAM_HANDOFF_INSTRUCTION);
        assert!(live_prompt_suffix(false).is_empty());
    }

    #[test]
    fn effective_shutdown_suppresses_recovered_phantomchat_reply() {
        let shutdown = AbortSignal::new();
        let effective = AbortSignal::any([AbortSignal::new(), shutdown.clone()]);
        let sent = RefCell::new(Vec::new());
        let publish = |text, signal: AbortSignal| {
            assert!(!signal.is_aborted());
            sent.borrow_mut().push(text);
            ready(Ok(()))
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime
            .block_on(deliver(
                effective.clone(),
                ChannelReply::Recovered("before shutdown".into()),
                publish,
            ))
            .unwrap();
        shutdown.abort();
        runtime
            .block_on(deliver(
                effective,
                ChannelReply::Recovered("during shutdown".into()),
                publish,
            ))
            .unwrap();
        assert_eq!(*sent.borrow(), ["before shutdown"]);
    }

    #[test]
    fn reactions_require_a_listed_principal_and_never_claim_first_use_trust() {
        use crate::channels::reactions::ReactionAction;

        let dir = tempfile::tempdir().unwrap();
        let principal = "11".repeat(32);
        let stranger = "22".repeat(32);
        let relay = "33".repeat(32);
        let reaction = |sender: &str| ChannelReaction {
            conversation_id: sender.into(),
            sender_id: sender.into(),
            from_username: None,
            target_message_id: "m1".into(),
            emoji: "👍".into(),
            action: ReactionAction::Added,
        };
        let mut listed = SenderAdmission::new(&serde_json::json!({"allowed_npubs": [principal]}));
        assert_eq!(
            admit_reaction(&mut listed, dir.path(), &reaction(&principal)),
            SenderTier::Principal
        );
        assert_eq!(
            admit_reaction(&mut listed, dir.path(), &reaction(&stranger)),
            SenderTier::Drop
        );
        let mut with_relay = SenderAdmission::new(&serde_json::json!({
            "allowed_npubs": [principal, relay],
            "relay_npubs": [relay],
        }));
        assert_eq!(
            admit_reaction(&mut with_relay, dir.path(), &reaction(&relay)),
            SenderTier::Relay
        );
        let mut tofu = SenderAdmission::new(&serde_json::json!({"tofu": true}));
        assert_eq!(
            admit_reaction(&mut tofu, dir.path(), &reaction(&stranger)),
            SenderTier::Drop
        );
        assert!(!dir.path().join("phantomchat.json").exists());
    }

    #[test]
    fn reaction_dispatch_publishes_only_material_text_and_obeys_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = DaemonLifecycle::acquire(&dir.path().join("run.lock")).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let sent = RefCell::new(Vec::<String>::new());
        runtime.block_on(async {
            dispatch_reaction(&daemon, |_| Ok(None), |_, _| ready(Ok(())))
                .await
                .unwrap();
            dispatch_reaction(
                &daemon,
                |_| Ok(Some("material".into())),
                |text: String, effective: AbortSignal| {
                    assert!(!effective.is_aborted());
                    sent.borrow_mut().push(text);
                    ready(Ok(()))
                },
            )
            .await
            .unwrap();
            dispatch_reaction(
                &daemon,
                |effective| {
                    effective.abort_with_reason("shutdown");
                    Ok(Some("aborted material".into()))
                },
                |_, _| async { Err::<(), String>("aborted material reply was published".into()) },
            )
            .await
            .unwrap();
        });
        assert_eq!(*sent.borrow(), ["material"]);
        daemon
            .shutdown_signal()
            .abort_with_reason("daemon shutdown");
        runtime.block_on(async {
            dispatch_reaction(
                &daemon,
                |_| panic!("reaction worker ran during shutdown"),
                |_, _| ready(Ok(())),
            )
            .await
            .unwrap();
        });
    }

    #[test]
    fn quiet_group_messages_become_the_next_wakes_context_once() {
        let mut states = HashMap::new();
        let conversation = "phantomchat:group:room";
        let quiet = LiveGroupDelivery::Quiet { pause_notice: None };
        assert_eq!(
            observe_group(
                &mut states,
                conversation,
                true,
                false,
                true,
                "aabbccddeeff",
                "hello Kai",
                &[],
                Some(&quiet),
            ),
            None
        );
        assert_eq!(
            observe_group(
                &mut states,
                conversation,
                true,
                false,
                true,
                "aabbccddeeff",
                r#"{"type":"voice"}"#,
                &[],
                Some(&quiet),
            ),
            None
        );
        let wake = LiveGroupDelivery::Wake {
            woken_by_phantom: false,
        };
        let context = observe_group(
            &mut states,
            conversation,
            true,
            false,
            true,
            "112233445566",
            "@Kai hi",
            &[],
            Some(&wake),
        );
        assert_eq!(
            context.as_deref(),
            Some("[Recent group messages you saw but didn't reply to, for context:\naabbccdd…: hello Kai\naabbccdd…: ［voice］\n]")
        );
        assert_eq!(
            observe_group(
                &mut states,
                conversation,
                true,
                false,
                true,
                "112233445566",
                "@Kai again",
                &[],
                Some(&wake),
            ),
            None
        );
    }

    #[test]
    fn replay_refills_the_buffer_only_into_an_opened_group() {
        let mut states = HashMap::new();
        let conversation = "phantomchat:group:room";
        // A stranger's replay never opens a group buffer.
        observe_group(
            &mut states,
            conversation,
            false,
            false,
            false,
            "aabbccddeeff",
            "stranger",
            &[],
            None,
        );
        assert!(!states.contains_key(conversation));
        // An allow-listed sender's replay opens it and is buffered as context.
        observe_group(
            &mut states,
            conversation,
            false,
            false,
            true,
            "aabbccddeeff",
            "from history",
            &[],
            None,
        );
        assert_eq!(states[conversation].buffer.len(), 1);
        // Our own replayed message marks what came before it as delivered.
        observe_group(
            &mut states,
            conversation,
            false,
            true,
            false,
            "001122334455",
            "our earlier reply",
            &[],
            None,
        );
        assert!(states[conversation]
            .buffer
            .iter()
            .all(|entry| entry.delivered));
        let wake = LiveGroupDelivery::Wake {
            woken_by_phantom: true,
        };
        assert_eq!(
            observe_group(
                &mut states,
                conversation,
                true,
                false,
                true,
                "aabbccddeeff",
                "@Kai",
                &[],
                Some(&wake),
            ),
            None
        );
    }

    #[test]
    fn a_delete_takes_matching_catchup_lines_out_and_blocks_later_ids() {
        let mut states = HashMap::new();
        let conversation = "phantomchat:group:room";
        let quiet = LiveGroupDelivery::Quiet { pause_notice: None };
        let ids = vec!["app-1".to_string(), "rumor-1".to_string()];
        observe_group(
            &mut states,
            conversation,
            true,
            false,
            true,
            "aabbccdd",
            "hello Kai",
            &ids,
            Some(&quiet),
        );
        assert_eq!(
            drop_deleted_from_buffers(&mut states, "AABBCCDD", &["app-1".to_string()]),
            1
        );
        assert!(states[conversation].buffer.is_empty());

        let mut deleted = DeletedKeys::new();
        deleted.note("AABB", &["app-2".to_string()]);
        assert!(deleted.has("aabb", &["other".to_string(), "app-2".to_string()]));
        assert!(!deleted.has("ccdd", &["app-2".to_string()]));
    }

    #[test]
    fn delete_for_everyone_purges_without_dispatching_a_turn() {
        use futures_util::{SinkExt, StreamExt};
        use serde_json::json;

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let (own, sender) = (Keys::generate(), Keys::generate());
                let sender_hex = sender.public_key().to_hex();
                let now = crate::js::now_ms() as u64;
                let delete = v2_dm(
                    &sender,
                    &own,
                    &json!({"type": "delete-notification", "eventIds": ["app-1", "app-2"]})
                        .to_string(),
                );
                let plain = v2_dm(&sender, &own, "hello");
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let relay = format!("ws://{}", listener.local_addr().unwrap());
                tokio::spawn(async move {
                    let (socket, _) = listener.accept().await.unwrap();
                    let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
                    socket.next().await.unwrap().unwrap();
                    for frame in [
                        json!(["EOSE", "inbox"]),
                        json!(["EVENT", "inbox", delete]),
                        json!(["EVENT", "inbox", plain]),
                    ] {
                        socket.send(frame.to_string().into()).await.unwrap();
                    }
                    while let Some(Ok(_)) = socket.next().await {}
                });

                let dir = tempfile::tempdir().unwrap();
                let config = json!({
                    "nsec": own.secret_key().to_secret_hex(),
                    "relays": [relay],
                    "allowed_npubs": [sender_hex],
                });
                std::fs::write(dir.path().join("phantomchat.json"), config.to_string()).unwrap();
                let (stop, stopped) = tokio::sync::oneshot::channel();
                let mut stop = Some(stop);
                let mut seen = Vec::new();
                let mut deletions = Vec::new();
                let v2 = V2Context::new(own.clone());
                let (own_hex, siblings) = (own.public_key().to_hex(), HashSet::new());
                let run = receive(
                    dir.path(),
                    &v2,
                    &config,
                    now / 1000,
                    &own_hex,
                    None,
                    async { stopped.await.unwrap() },
                    &siblings,
                    "Kai",
                    &[],
                    async |message| {
                        seen.push(message.rumor.content);
                        let _ = stop.take().unwrap().send(());
                        Ok(())
                    },
                    async |_| Ok(()),
                    async |_| Ok(()),
                    async |who, ids| {
                        deletions.push((who, ids));
                        Ok(())
                    },
                    async |_| {},
                );
                let finished = tokio::time::timeout(std::time::Duration::from_secs(5), run).await;
                assert!(matches!(finished, Ok(Ok(()))), "seen: {seen:?}");
                assert_eq!(seen, ["hello"]);
                assert_eq!(
                    deletions,
                    [(sender_hex, vec!["app-1".to_string(), "app-2".to_string()])]
                );
            });
    }
}
