//! What happens to an admitted PhantomChat message between the receive path
//! and its turn (`src/channels/phantomchat/server.ts`): a bare attachment waits
//! for its caption, slash commands and vault secrets leave the turn path, a
//! phantom's direct message is dropped, and the sender gets a delivery receipt.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    path::Path,
    rc::Rc,
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use nostr::PublicKey;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::{
    log,
    memory::{
        api::{AppendTurn, FactSource, Role, TurnOrigin, TurnStore},
        store,
    },
    turn::harness::AbortSignal,
    turn::hold_relay::{group_hold_line, hold_count, HoldThreadRelay},
};

use super::{
    backlog::FlushReason,
    commands::{slash_command_target, AfterSend},
    daemon_interrupt::ActiveTurns,
    daemon_lifecycle::DaemonLifecycle,
    daemon_phantomchat::{
        forget_quiet_line, publish_dm, publish_reply, roster_member, AdmittedMessage, Catchup,
        SenderTier,
    },
    daemon_phantomchat_live::Speech,
    daemon_queue::Batching,
    daemon_slash::{self, SlashRequest},
    daemon_turn::DaemonTurnRunner,
    group_catchup,
    media_caption_coalescer::{
        CoalescerMedia, CoalescerMessage, MediaCaptionCoalescer, MediaCaptionCoalescerOptions,
        MediaCaptionDispatchOptions,
    },
    openui::CardCapabilityTracker,
    phantomchat::{
        crypto::{self, Rumor, V2Context},
        envelope::{parse_envelope, Envelope, MediaKind},
        relay_catchup::{RelayCatchUp, RelayProfile},
        relay_pool::OutboundRelayPool,
        transport::{group_id, LiveGroupDelivery},
    },
    reactions::RecentOutbound,
    routing::{match_at_mentions, match_persona_names, sanitize_envelope_field, GROUP_BUFFER_MAX},
    vault_secret::{
        parse_secret_command, parse_secret_envelope, secret_name_refusal, secret_note_turns,
        secret_value_refusal, store_vault_secret, SecretVault, StoreVaultSecretResult,
        VaultSecretProblem, VaultSecretRequest, SECRET_ENVELOPE_TYPE, SECRET_GROUP_REFUSAL,
        SECRET_NOT_OWNER, SECRET_USAGE,
    },
};

const PROFILE_TTL: Duration = Duration::from_secs(5 * 60);
const GROUP_CONVERSATION: &str = "phantomchat:group:";

/// The app message id a delivery receipt names. The app tracks an envelope by
/// its own `id`, and a file or plain text without one by the rumor id.
fn app_message_id(rumor: &Rumor, envelope: &Envelope) -> Option<String> {
    match envelope {
        Envelope::Text { id, .. } => id.clone(),
        Envelope::Media { id, .. } => Some(id.clone().unwrap_or_else(|| rumor.id.clone())),
        Envelope::Plain(_) => Some(rumor.id.clone()),
        Envelope::Delete { .. } | Envelope::Ignored => None,
    }
}

/// The words of a message as sent: its text, or a file's caption, with any
/// card-action marker line still on it.
fn raw_words(envelope: &Envelope) -> &str {
    match envelope {
        Envelope::Plain(text) | Envelope::Text { content: text, .. } => text,
        Envelope::Media { caption, .. } => caption,
        Envelope::Delete { .. } | Envelope::Ignored => "",
    }
}

/// The words of a message: its text, or a file's caption, without any
/// card-action marker line (`channel.ts:702`).
fn words(envelope: &Envelope) -> &str {
    crate::channels::openui::strip_card_action(raw_words(envelope))
}

/// `isControlCommand`: any `/…` line in a direct chat; in a group only the
/// commands that act on the thread itself.
fn looks_like_command(text: &str, group: bool) -> bool {
    let text = crate::js::trim(text);
    if !text.starts_with('/') {
        return false;
    }
    let head = text.split_whitespace().next().unwrap_or("");
    let name = head.split('@').next().unwrap_or("").to_lowercase();
    !group || matches!(name.as_str(), "/reset" | "/stop")
}

/// Whether this message is a slash command for THIS phantom to answer off the
/// turn queue. In a group that takes the principal, and a command that reached
/// us the way any message to us does.
pub(super) fn is_command_for_us(
    rumor: &Rumor,
    live: bool,
    tier: SenderTier,
    delivery: Option<&LiveGroupDelivery>,
    self_name: &str,
) -> bool {
    let envelope = parse_envelope(&rumor.content);
    let (Envelope::Plain(text) | Envelope::Text { content: text, .. }) = &envelope else {
        return false;
    };
    let group = group_id(rumor).is_some();
    if !live || tier == SenderTier::Drop || !looks_like_command(text, group) {
        return false;
    }
    !group
        || (tier == SenderTier::Principal
            && matches!(
                delivery,
                Some(LiveGroupDelivery::Wake {
                    woken_by_phantom: false
                })
            )
            && slash_command_target(text)
                .is_none_or(|target| target.to_lowercase() == self_name.to_lowercase()))
}

/// A secret on its way to the vault. Never a turn: nothing here is logged but
/// the name.
pub(super) struct SecretMessage {
    pub sender: String,
    pub tier: SenderTier,
    pub group: bool,
    /// The app tracks every send by its rumor id, envelopes included.
    pub rumor_id: String,
    pub request: VaultSecretRequest,
}

/// The app's `vault-secret` envelope or a typed `/secret NAME value` line. A
/// file's caption is not a way to send a secret.
pub(super) fn secret_request(content: &str, envelope: &Envelope) -> Option<VaultSecretRequest> {
    match envelope {
        Envelope::Plain(text) | Envelope::Text { content: text, .. } => parse_secret_command(text),
        Envelope::Ignored => serde_json::from_str::<Value>(content)
            .ok()
            .filter(|raw| raw["type"] == SECRET_ENVELOPE_TYPE)
            .map(|raw| parse_secret_envelope(&raw["content"])),
        Envelope::Media { .. } | Envelope::Delete { .. } => None,
    }
}

/// One message ready for the turn queue.
pub(super) struct Queued {
    pub message: AdmittedMessage,
    /// The ids to acknowledge once the sender is known to be a person.
    pub receipts: Vec<String>,
    /// Whether it may stop the turn that is running.
    pub interrupt: bool,
}

type Dispatched = (
    CoalescerMessage,
    Option<Vec<String>>,
    Option<MediaCaptionDispatchOptions>,
);

/// Hold a bare attachment for the text sent right after it, so one turn gets
/// both. The rules live in [`MediaCaptionCoalescer`]; this keeps the admitted
/// messages it is deciding about.
pub(super) struct CaptionHold {
    coalescer: MediaCaptionCoalescer,
    dispatched: Rc<RefCell<Vec<Dispatched>>>,
    messages: HashMap<String, AdmittedMessage>,
    started: Instant,
}

impl CaptionHold {
    pub fn new() -> Self {
        let dispatched = Rc::new(RefCell::new(Vec::new()));
        let out = dispatched.clone();
        let mut options =
            MediaCaptionCoalescerOptions::new(Box::new(move |message, receipts, options| {
                out.borrow_mut().push((message, receipts, options));
            }));
        options.can_carry_caption = Box::new(|message| {
            let group = message.conversation_id.starts_with(GROUP_CONVERSATION);
            !crate::js::trim(&message.text).is_empty() && !looks_like_command(&message.text, group)
        });
        Self {
            coalescer: MediaCaptionCoalescer::new(options),
            dispatched,
            messages: HashMap::new(),
            started: Instant::now(),
        }
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// When the oldest attachment stops waiting.
    pub fn due(&self) -> Option<Instant> {
        self.coalescer
            .next_deadline_ms()
            .map(|at| self.started + Duration::from_millis(at))
    }

    /// Route one live message. Returns what may go to the queue now, in order,
    /// as one arrival.
    pub fn accept(&mut self, message: AdmittedMessage) -> Vec<Queued> {
        let envelope = parse_envelope(&message.rumor.content);
        let media = match &envelope {
            Envelope::Media { media, .. } => Some(CoalescerMedia {
                kind: if media.kind == MediaKind::Voice {
                    "voice".into()
                } else {
                    "file".into()
                },
                ..CoalescerMedia::default()
            }),
            _ => None,
        };
        let view = CoalescerMessage {
            conversation_id: message.conversation(),
            sender_id: message.rumor.pubkey.clone(),
            text: words(&envelope).to_owned(),
            media,
            message_id: app_message_id(&message.rumor, &envelope),
            rumor_id: Some(message.rumor.id.clone()),
            ..CoalescerMessage::default()
        };
        self.messages.insert(message.rumor.id.clone(), message);
        let now = self.now_ms();
        self.coalescer.accept(view, now);
        self.take_dispatched()
    }

    pub fn release_due(&mut self) -> Vec<Queued> {
        let now = self.now_ms();
        self.coalescer.release_due(now);
        self.take_dispatched()
    }

    /// Its sender deleted it while it was waiting: it never reaches a turn.
    pub fn withdraw(&mut self, sender: &str, ids: &[String]) {
        self.messages.retain(|rumor_id, message| {
            let envelope = parse_envelope(&message.rumor.content);
            let app_id = app_message_id(&message.rumor, &envelope);
            !(message.rumor.pubkey.eq_ignore_ascii_case(sender)
                && ids
                    .iter()
                    .any(|id| id == rumor_id || Some(id) == app_id.as_ref()))
        });
    }

    fn take_dispatched(&mut self) -> Vec<Queued> {
        let dispatched = std::mem::take(&mut *self.dispatched.borrow_mut());
        let mut queued = Vec::new();
        // The first message of an arrival interrupts. If it was withdrawn, the
        // next one takes its place.
        let mut head_withdrawn = false;
        for (view, also, options) in dispatched {
            let mut take = |id: &String| self.messages.remove(id);
            let attachment = view.absorbed_rumor_ids.first().map(&mut take);
            let Some(mut message) = view.rumor_id.as_ref().and_then(&mut take) else {
                head_withdrawn |= options.is_none();
                continue;
            };
            let mut receipts: Vec<String> = view.message_id.into_iter().collect();
            if let Some(Some(attachment)) = attachment {
                receipts.extend(also.into_iter().flatten());
                // The caption is the carrier's own raw text, marker included:
                // TS keeps `cardAction` as a field across the merge, so
                // `prepared_text` still has to see the marker here
                // (`channel.ts:702`, `server.ts:1591`).
                let caption = raw_words(&parse_envelope(&message.rumor.content)).to_owned();
                message = with_attachment(message, attachment, &caption);
            }
            let follower = options.is_some_and(|options| !options.interrupt);
            queued.push(Queued {
                message,
                receipts,
                interrupt: !follower || std::mem::take(&mut head_withdrawn),
            });
        }
        queued
    }
}

/// One message carrying the file and the text sent after it, in the envelope
/// shape a client that sends both together already uses.
fn with_attachment(
    mut text: AdmittedMessage,
    attachment: AdmittedMessage,
    caption: &str,
) -> AdmittedMessage {
    let Ok(mut file) = serde_json::from_str::<Value>(&attachment.rumor.content) else {
        return text;
    };
    if file["fileMetadata"].is_object() {
        file["content"] = json!(caption);
    } else {
        let mut metadata = file["content"]
            .as_str()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .unwrap_or_default();
        metadata["caption"] = json!(caption);
        file["content"] = json!(metadata.to_string());
    }
    file["id"] = match app_message_id(&text.rumor, &parse_envelope(&text.rumor.content)) {
        Some(id) => json!(id),
        None => Value::Null,
    };
    text.absorbed_ids = attachment.ledger_ids();
    text.rumor.content = file.to_string();
    // The preamble is taken at turn start, so only any carried line sources
    // ride along; the attachment's lines are handled by the same take.
    text.context_sources.extend(attachment.context_sources);
    text
}

/// Handoffs that pile up behind a running turn are answered in one turn, or a
/// busy phantom works through requests that a later message already settled.
pub(super) struct WaitingHandoffs<'a>(pub &'a Intake<'a>);

pub(super) const WAITING_HANDOFFS: &str = "[Queued phantom handoffs, oldest first. Act on the current state: a later message may settle an earlier one. Preserve every distinct request.]";

impl Batching<Queued> for WaitingHandoffs<'_> {
    /// Everything up to the last waiting handoff. A person's message, a file
    /// for us and a handoff over the budget end the run. What teammates said
    /// after the last handoff stays: it may introduce the next one.
    fn take_along(&self, first: &Queued, waiting: &[&Queued]) -> usize {
        if !is_text_handoff(&first.message) {
            return 0;
        }
        let mut take = 0;
        for (index, queued) in waiting.iter().enumerate() {
            if is_text_handoff(&queued.message) {
                take = index + 1;
            } else if !self.0.is_phantom_chatter(&queued.message) {
                break;
            }
        }
        take
    }

    fn fold(&self, first: Queued, along: Vec<Queued>) -> Queued {
        let messages = along.into_iter().map(|queued| queued.message).collect();
        Queued {
            message: with_handoffs(first.message, messages, &self.0.bots, &self.0.catchup),
            ..first
        }
    }
}

/// A teammate phantom's request to us that may run. One carrying a file is
/// answered alone.
fn is_text_handoff(message: &AdmittedMessage) -> bool {
    message.live
        && message.tier == SenderTier::Principal
        && matches!(
            message.group_delivery,
            Some(LiveGroupDelivery::Wake {
                woken_by_phantom: true
            })
        )
        && !matches!(
            parse_envelope(&message.rumor.content),
            Envelope::Media { .. }
        )
}

/// The text of a turn that also answers the handoffs waiting behind it. Goes
/// around the first message and its speaker line, below the catch-up lines.
fn with_handoffs(
    mut first: AdmittedMessage,
    along: Vec<AdmittedMessage>,
    bots: &BotProfiles,
    catchup: &Catchup,
) -> AdmittedMessage {
    let chatter = along.iter().filter(|also| !is_text_handoff(also)).count();
    // The same bound the catch-up lines have. A handoff is never dropped.
    let mut excess = chatter.saturating_sub(GROUP_BUFFER_MAX);
    let conversation = first.conversation();
    for also in along {
        let short = group_catchup::sender_label(&also.rumor.pubkey);
        // Only trusted members of this group's roster share a turn, so the
        // sender may be named.
        let label = bots
            .name(&also.rumor.pubkey)
            .unwrap_or_else(|| short.clone());
        let from = sanitize_envelope_field(&label);
        // A person may still delete this message while the turn runs.
        first
            .context_sources
            .push((also.rumor.pubkey.clone(), also.ledger_ids()));
        if is_text_handoff(&also) {
            let envelope = parse_envelope(&also.rumor.content);
            first.also_waiting += &format!(
                "\n\n[From {from}, a phantom member of this team group (not your principal).]\n\n{}",
                words(&envelope)
            );
            continue;
        }
        let text = group_catchup::buffer_text(&also.rumor.content);
        // A chatter message buffered as a quiet line would repeat in the
        // preamble taken at turn start: it is named here instead.
        forget_quiet_line(
            catchup,
            &conversation,
            &also.rumor.pubkey,
            &also.ledger_ids(),
        );
        if excess > 0 {
            excess -= 1;
            continue;
        }
        first.also_waiting += &format!(
            "\n\n[{from}, a phantom member of this team group, also said without mentioning you. Context: it may be part of a handoff around it.]\n\n{text}"
        );
    }
    first
}

/// Public profiles: what senders are called, and which are phantoms (configured
/// siblings, and anyone whose profile carries the bot flag). Lookups are cached for five minutes.
pub(super) struct BotProfiles {
    own: String,
    siblings: HashSet<String>,
    lookup: Option<RelayCatchUp>,
    fetched: StdMutex<HashMap<String, (Instant, Option<RelayProfile>)>>,
}

impl BotProfiles {
    pub fn new(own: &str, siblings: &HashSet<PublicKey>, lookup: Option<RelayCatchUp>) -> Self {
        Self {
            own: own.to_lowercase(),
            siblings: siblings.iter().map(PublicKey::to_hex).collect(),
            lookup,
            fetched: StdMutex::default(),
        }
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, HashMap<String, (Instant, Option<RelayProfile>)>> {
        self.fetched
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn is_bot(&self, hex: &str) -> bool {
        let hex = hex.to_lowercase();
        hex == self.own
            || self.siblings.contains(&hex)
            || self
                .cache()
                .get(&hex)
                .is_some_and(|(_, profile)| profile.as_ref().is_some_and(|profile| profile.bot))
    }

    /// What a profile calls its owner. Self-asserted: for vouched keys only.
    pub fn name(&self, hex: &str) -> Option<String> {
        let cache = self.cache();
        let (_, profile) = cache.get(&hex.to_lowercase())?;
        let name = profile.as_ref()?.name.as_deref()?;
        let name = crate::js::trim(name);
        (!name.is_empty()).then(|| name.to_owned())
    }

    /// The cached kind-0 profile for a hex, when a relay returned one. `None`
    /// also covers a lookup that found no profile: a member with no profile is
    /// described as unknown, never as a human or the principal.
    pub fn profile(&self, hex: &str) -> Option<RelayProfile> {
        self.cache().get(&hex.to_lowercase())?.1.clone()
    }

    pub async fn resolve(&self, hexes: impl IntoIterator<Item = String>) {
        let Some(lookup) = &self.lookup else { return };
        let due: Vec<PublicKey> = {
            let cache = self.cache();
            hexes
                .into_iter()
                .filter(|hex| *hex != self.own)
                .filter(|hex| {
                    cache
                        .get(hex)
                        .is_none_or(|(at, _)| at.elapsed() >= PROFILE_TTL)
                })
                .filter_map(|hex| PublicKey::from_hex(&hex).ok())
                .collect()
        };
        if due.is_empty() {
            return;
        }
        let mut found = lookup.profiles(due.iter().copied()).await;
        let mut cache = self.cache();
        for key in due {
            let hex = key.to_hex();
            // A profile no relay returned keeps the answer we had (`None`
            // when there never was one, so the member stays unknown).
            let profile = found
                .remove(&key)
                .or_else(|| cache.get(&hex).and_then(|(_, profile)| profile.clone()));
            cache.insert(hex, (Instant::now(), profile));
        }
    }
}

pub(super) fn group_members(rumor: &Rumor) -> impl Iterator<Item = String> + '_ {
    rumor.tags.iter().filter_map(|tag| match tag.as_slice() {
        [kind, key, ..] if kind == "p" => Some(key.to_lowercase()),
        _ => None,
    })
}

/// A group the owner was active in lately, as the rumor listed its members
/// plus the sender (`holdGroups`, server.ts:974-975).
pub(super) struct HoldGroup {
    pub group_id: String,
    pub members: Vec<String>,
}

/// Open groups for hold notices (#768): who the owner was active with, and
/// the shared notice cursor (`holdRelay` / `holdGroups`, server.ts:974-975).
pub(super) struct HoldNotices {
    relay: StdMutex<HoldThreadRelay>,
    groups: StdMutex<HashMap<String, HoldGroup>>,
}

impl Default for HoldNotices {
    fn default() -> Self {
        Self::new(None)
    }
}

impl HoldNotices {
    pub fn new(persona_dir: Option<&str>) -> Self {
        Self {
            relay: StdMutex::new(HoldThreadRelay::new(persona_dir, None, None)),
            groups: StdMutex::new(HashMap::new()),
        }
    }

    /// The owner was active in this group: it stays an open thread for hold
    /// notices for an hour, addressed by the group and its member set.
    pub fn touch(&self, conversation: &str, group: &str, members: Vec<String>) {
        self.groups
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                conversation.to_owned(),
                HoldGroup {
                    group_id: group.to_owned(),
                    members,
                },
            );
        self.relay
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .touch(conversation, None);
    }

    /// Each open group due the notices since the last poll, with the one line
    /// it gets: a count, never what was held. A thread without a group is
    /// skipped, and the cursor still advances.
    pub fn due(&self) -> Vec<(HoldGroup, String)> {
        let due = self
            .relay
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .due(None);
        let groups = self.groups.lock().unwrap_or_else(|e| e.into_inner());
        due.into_iter()
            .filter_map(|(thread, notices)| {
                groups.get(&thread).map(|group| {
                    (
                        HoldGroup {
                            group_id: group.group_id.clone(),
                            members: group.members.clone(),
                        },
                        group_hold_line(hold_count(&notices)),
                    )
                })
            })
            .collect()
    }
}

struct PersonaVault(crate::vault::store::Vault);

impl SecretVault for PersonaVault {
    fn list(&self) -> Result<Vec<String>, String> {
        self.0.list().map_err(|error| error.to_string())
    }

    fn set(&mut self, name: &str, value: &str) -> Result<(), String> {
        self.0.set(name, value).map_err(|error| error.to_string())
    }

    fn get(&self, name: &str) -> Result<Option<String>, String> {
        match self.0.get(name).map_err(|error| error.to_string())? {
            Some(Ok(value)) => Ok(Some(value)),
            Some(Err(_)) => Err(crate::vault::store::UNDECRYPTABLE.to_string()),
            None => Ok(None),
        }
    }
}

/// One listener's side of the intake: what it answers and acknowledges with.
pub(super) struct Intake<'a> {
    pub daemon: &'a DaemonLifecycle,
    pub runner: Arc<DaemonTurnRunner>,
    pub persona_dir: &'a Path,
    pub v2: &'a V2Context,
    pub outbound: &'a Mutex<OutboundRelayPool>,
    pub recent: &'a Mutex<RecentOutbound>,
    pub bots: Arc<BotProfiles>,
    /// The turns that are running, which commands and new messages act on.
    pub turns: Arc<ActiveTurns>,
    pub speech: Speech,
    /// Requests this phantom made to teammates, per group, that the group's
    /// handoff budget has not counted yet.
    pub own_handoffs: StdMutex<HashMap<String, u64>>,
    /// Names this phantom's last reply in a team group @mentioned in vain,
    /// told to its next turn there (`unmatched`, server.ts:581).
    pub unmatched: StdMutex<HashMap<String, Vec<String>>>,
    pub self_name: &'a str,
    /// Names configured for other phantoms on this host.
    pub other_names: &'a [String],
    /// Our own address, for `/status`.
    pub npub: Option<String>,
    /// Per-conversation catch-up buffers, shared with every turn: a waking
    /// message takes its preamble at turn start.
    pub catchup: Catchup,
    /// What each sender's app can draw, by their latest message
    /// (`cardCaps` / `activityCaps`, server.ts:403-405).
    pub card_caps: StdMutex<CardCapabilityTracker>,
    pub activity_caps: StdMutex<CardCapabilityTracker>,
    /// Open groups for hold notices (#768), keyed by conversationId.
    pub hold: HoldNotices,
}

impl Intake<'_> {
    /// Whether an allow-listed PERSON wrote this group message: the only one
    /// whose words or card press can decide something for a job.
    pub fn is_from_principal(&self, message: &AdmittedMessage) -> bool {
        message.live
            && message.allowed
            && matches!(
                message.tier,
                SenderTier::Principal | SenderTier::FirstPrincipal
            )
            && !message.woken_by_phantom()
            && !self.bots.is_bot(&message.rumor.pubkey)
    }

    /// Record a press on a job's card, and what to tell its turn. Runs when
    /// the press arrives and again when its turn starts; the second time
    /// changes nothing (invariant 108).
    pub fn job_press(&self, message: &AdmittedMessage) -> Option<String> {
        if !message.live || message.tier == SenderTier::Drop {
            return None;
        }
        let envelope = parse_envelope(&message.rumor.content);
        let action = crate::channels::openui::extract_card_action(raw_words(&envelope)).1?;
        crate::jobs::press(
            &self.runner.config().memory_db_path,
            self.runner.persona(),
            &message.conversation(),
            &action,
            self.is_from_principal(message),
            &message.rumor.id,
        )
    }
}

#[cfg(test)]
impl<'a> Intake<'a> {
    /// The listener of the phantom "kai", which knows nobody.
    pub fn for_tests(
        daemon: &'a DaemonLifecycle,
        runner: Arc<DaemonTurnRunner>,
        persona_dir: &'a Path,
        v2: &'a V2Context,
        outbound: &'a Mutex<OutboundRelayPool>,
        recent: &'a Mutex<RecentOutbound>,
    ) -> Self {
        let own = v2.keys().public_key().to_hex();
        Self {
            daemon,
            runner,
            persona_dir,
            v2,
            outbound,
            recent,
            bots: Arc::new(BotProfiles::new(&own, &HashSet::new(), None)),
            turns: Arc::default(),
            speech: Speech::default(),
            own_handoffs: StdMutex::default(),
            unmatched: StdMutex::default(),
            self_name: "kai",
            other_names: &[],
            npub: None,
            catchup: Catchup::default(),
            card_caps: StdMutex::default(),
            activity_caps: StdMutex::default(),
            hold: HoldNotices::default(),
        }
    }
}

impl Intake<'_> {
    pub fn count_own_handoff(&self, group: &str) {
        let mut sent = self.own_handoffs.lock().unwrap_or_else(|e| e.into_inner());
        *sent.entry(group.to_owned()).or_default() += 1;
    }

    pub fn take_own_handoffs(&self, group: &str) -> u64 {
        let mut sent = self.own_handoffs.lock().unwrap_or_else(|e| e.into_inner());
        sent.remove(group).unwrap_or_default()
    }

    /// Remember the names a reply just @mentioned in vain, for this
    /// conversation's next turn (`unmatched.set`, server.ts:2381).
    pub fn note_unmatched(&self, conversation: &str, names: Vec<String>) {
        let mut unmatched = self.unmatched.lock().unwrap_or_else(|e| e.into_inner());
        unmatched.insert(conversation.to_owned(), names);
    }

    /// Take them for the turn now starting (`unmatched.get` then `delete`).
    pub fn take_unmatched(&self, conversation: &str) -> Option<Vec<String>> {
        let mut unmatched = self.unmatched.lock().unwrap_or_else(|e| e.into_inner());
        unmatched.remove(conversation)
    }

    pub fn is_command(&self, message: &AdmittedMessage) -> bool {
        is_command_for_us(
            &message.rumor,
            message.live,
            message.tier,
            message.group_delivery.as_ref(),
            self.self_name,
        )
    }

    /// Whether this message says "stop and listen to me". A message for a
    /// teammate, a phantom's message and replayed history never do. With other
    /// phantoms in the group it has to name us: "and also Z" waits its turn.
    pub fn interrupts(&self, message: &AdmittedMessage) -> bool {
        let rumor = &message.rumor;
        if !message.live || self.bots.is_bot(&rumor.pubkey) {
            return false;
        }
        if group_id(rumor).is_none() {
            return true;
        }
        if !matches!(
            message.group_delivery,
            Some(LiveGroupDelivery::Wake {
                woken_by_phantom: false
            })
        ) {
            return false;
        }
        let own_name = self.self_name.to_lowercase();
        let shared = self
            .other_names
            .iter()
            .any(|name| name.to_lowercase() != own_name)
            || group_members(rumor).any(|member| {
                member != self.v2.keys().public_key().to_hex() && self.bots.is_bot(&member)
            });
        let envelope = parse_envelope(&rumor.content);
        !shared || !match_persona_names(words(&envelope), &[self.self_name.to_owned()]).is_empty()
    }

    /// A teammate phantom talking past us: narration, or a handoff to someone
    /// else. It can never wake us.
    fn is_phantom_chatter(&self, message: &AdmittedMessage) -> bool {
        let envelope = parse_envelope(&message.rumor.content);
        message.live
            && message.tier == SenderTier::Principal
            && matches!(
                message.group_delivery,
                Some(LiveGroupDelivery::Quiet { .. })
            )
            && self.bots.is_bot(&message.rumor.pubkey)
            && group_id(&message.rumor).is_some_and(|group| {
                roster_member(self.persona_dir, group, &message.rumor.pubkey).unwrap_or(false)
            })
            && match_at_mentions(words(&envelope), &[self.self_name.to_owned()]).is_empty()
    }

    /// The last gate before a direct message's turn: a phantom never answers a
    /// phantom one to one, or the two would never stop.
    pub async fn is_from_phantom(&self, message: &AdmittedMessage) -> bool {
        if !message.live || group_id(&message.rumor).is_some() {
            return false;
        }
        let sender = &message.rumor.pubkey;
        self.bots.resolve([sender.clone()]).await;
        let phantom = self.bots.is_bot(sender);
        if phantom {
            log::info(
                "phantomchat: ignoring message from a bot",
                &[
                    ("persona", json!(self.runner.persona())),
                    ("sender", json!(short(sender))),
                ],
            );
        }
        phantom
    }

    /// Learn who in this group is a phantom, for the next message's interrupt.
    pub async fn learn_group(&self, rumor: &Rumor) {
        let sender = rumor.pubkey.clone();
        self.bots
            .resolve(group_members(rumor).chain([sender]))
            .await;
    }

    /// Tell the sender's app the message arrived (its second tick), so it
    /// stops sending it again. Best effort.
    pub async fn acknowledge(&self, sender: &str, message_id: &str) {
        let publish = async {
            let reader = PublicKey::from_hex(sender).map_err(|error| error.to_string())?;
            let event = delivery_receipt(self.v2, &reader, message_id)
                .map_err(|error| format!("{error:?}"))?;
            let mut outbound = self.outbound.lock().await;
            outbound.make_room().await;
            outbound
                .publish_guarded(event, self.daemon.shutdown_signal())
                .await
                .map_err(|error| format!("{error:?}"))
        };
        if let Err(error) = publish.await {
            log::debug(
                "phantomchat: sendDeliveryReceipt failed",
                &[("error", json!(error))],
            );
        }
    }

    /// Answer a slash command. False means it is not one of ours, so it runs as
    /// an ordinary turn.
    pub async fn answer_command(
        &self,
        turns: &Arc<ActiveTurns>,
        message: &AdmittedMessage,
    ) -> bool {
        let line = CommandLine {
            conversation: message.conversation(),
            chat: match group_id(&message.rumor) {
                Some(group) => format!("group:{group}"),
                None => message.rumor.pubkey.clone(),
            },
            text: words(&parse_envelope(&message.rumor.content)).to_owned(),
            principal: matches!(
                message.tier,
                SenderTier::Principal | SenderTier::FirstPrincipal
            ),
            // The persona name plays the part of a @username in a group.
            username: group_id(&message.rumor).map(|_| self.self_name.to_owned()),
            npub: self.npub.clone(),
        };
        let (runner, active, asked) = (self.runner.clone(), turns.clone(), line.clone());
        let embedded = self.daemon.is_hosted();
        let handled = self
            .work(move || {
                let mut flush = || active.flush(&asked.conversation, FlushReason::Stop);
                let mut request = asked.request(embedded);
                request.active_turn = active.active_handle(&asked.conversation);
                request.flush_backlog = Some(&mut flush);
                daemon_slash::handle(&runner, &mut request)
                    .map(|reply| reply.map(|reply| (reply.text, reply.after_send)))
            })
            .await;
        let (text, after): (String, Option<AfterSend>) = match handled {
            Some(Ok(Some(reply))) => reply,
            Some(Ok(None)) => return false,
            Some(Err(error)) => {
                eprintln!("PhantomChat slash command failed: {error}");
                return true;
            }
            None => return true,
        };
        let sent = publish_reply(
            self.persona_dir,
            self.v2,
            self.outbound,
            self.recent,
            &message.rumor,
            text,
            self.daemon.shutdown_signal(),
        )
        .await;
        if let Err(error) = sent {
            eprintln!("PhantomChat slash reply failed: {error}");
            return true;
        }
        if let Some(after) = after {
            let runner = self.runner.clone();
            self.work(move || daemon_slash::run_after(&runner, &mut line.request(embedded), after))
                .await;
        }
        true
    }

    async fn work<T: Send + 'static>(&self, run: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        let worker = self
            .daemon
            .workers
            .lock()
            .await
            .spawn(AbortSignal::new(), move |_| run());
        worker?.1.await.ok()
    }

    /// Put one secret in the vault and tell the sender. The value goes nowhere
    /// else: not to a turn, the history or the log. Only the owner may write,
    /// and only from a direct chat; every answer goes to the sender alone.
    pub async fn store_secret(&self, secret: SecretMessage) {
        let SecretMessage {
            sender,
            tier,
            group,
            rumor_id,
            request,
        } = secret;
        let outcome = |result: &str| {
            let name: String = request.name.chars().take(128).collect();
            log::info(
                "phantomchat: vault secret",
                &[
                    ("persona", json!(self.runner.persona())),
                    ("sender", json!(short(&sender))),
                    ("name", json!(name)),
                    ("result", json!(result)),
                ],
            );
        };
        if tier == SenderTier::Drop {
            return;
        }
        self.bots.resolve([sender.clone()]).await;
        if self.bots.is_bot(&sender) {
            outcome("dropped-bot");
            return;
        }
        if !group {
            self.acknowledge(&sender, &rumor_id).await;
        }
        let owner = matches!(tier, SenderTier::Principal | SenderTier::FirstPrincipal);
        let answer = if group || request.problem == Some(VaultSecretProblem::Group) {
            outcome("refused-group");
            SECRET_GROUP_REFUSAL.to_owned()
        } else if !owner {
            outcome("refused-not-owner");
            SECRET_NOT_OWNER.to_owned()
        } else {
            match &request.value {
                Some(value) if request.problem.is_none() => {
                    if let Some(refusal) = secret_name_refusal(&request.name) {
                        outcome("refused-name");
                        format!("Not saved. {refusal}")
                    } else if let Some(refusal) = secret_value_refusal(value) {
                        outcome("refused-value");
                        format!("Not saved. {refusal}")
                    } else {
                        let (saved, answer) =
                            self.write_secret(&sender, &request.name, value).await;
                        outcome(saved);
                        answer
                    }
                }
                _ => {
                    outcome("usage");
                    SECRET_USAGE.to_owned()
                }
            }
        };
        let sent = publish_dm(
            self.v2,
            self.outbound,
            self.recent,
            &sender,
            &answer,
            AbortSignal::new(),
        )
        .await;
        if let Err(error) = sent {
            log::warn(
                "phantomchat: vault secret reply failed",
                &[("error", json!(error))],
            );
        }
    }

    async fn write_secret(&self, sender: &str, name: &str, value: &str) -> (&'static str, String) {
        let (persona, dir) = (self.runner.persona().to_owned(), self.runner.persona_dir());
        let memory_db = self.runner.config().memory_db_path;
        let conversation = format!("phantomchat:{sender}");
        let (key, secret) = (name.to_owned(), value.to_owned());
        // Not a turn worker: a stop must not lose a secret already taken in.
        let written = tokio::task::spawn_blocking(move || {
            let stored = match crate::vault::resolve::open_or_create(&dir) {
                Ok(vault) => store_vault_secret(&mut PersonaVault(vault), &key, &secret),
                Err(error) => StoreVaultSecretResult {
                    ok: false,
                    replaced: None,
                    error: Some(error.replace(&secret, "[value]")),
                },
            };
            if stored.ok {
                let note = secret_note_turns(&key, stored.replaced == Some(true));
                if let Err(error) = note_secret(&memory_db, &persona, &conversation, note) {
                    log::debug(
                        "phantomchat: vault secret note failed",
                        &[("error", json!(error))],
                    );
                }
            }
            stored
        })
        .await;
        let error = match written {
            Ok(stored) if stored.ok => {
                let replaced = stored.replaced == Some(true);
                let result = if replaced { "replaced" } else { "saved" };
                return (result, secret_note_turns(name, replaced).1);
            }
            Ok(stored) => stored.error.unwrap_or_default(),
            Err(_) => "the vault worker stopped".to_owned(),
        };
        log::warn(
            "phantomchat: vault secret write failed",
            &[
                ("persona", json!(self.runner.persona())),
                ("name", json!(name)),
                ("error", json!(error)),
            ],
        );
        let answer =
            format!("Not saved. The vault write for {name} failed. Check the phantombot log.");
        ("failed", answer)
    }
}

/// Leave the later turns a line that the secret arrived, without its value.
fn note_secret(
    memory_db: &Path,
    persona: &str,
    conversation: &str,
    (user, assistant): (String, String),
) -> Result<(), String> {
    let turn = |role, text, source| AppendTurn {
        persona: persona.to_owned(),
        conversation: conversation.to_owned(),
        role,
        text,
        source,
        origin: Some(TurnOrigin::Channel),
        embeddable: None,
    };
    store::open(memory_db)
        .and_then(|memory| {
            memory.append_turn_pair(
                &turn(Role::User, user, Some(FactSource::Principal)),
                &turn(Role::Assistant, assistant, None),
            )
        })
        .map_err(|error| error.to_string())
}

#[derive(Clone)]
struct CommandLine {
    conversation: String,
    chat: String,
    text: String,
    principal: bool,
    username: Option<String>,
    npub: Option<String>,
}

impl CommandLine {
    /// `embedded`: the application hosts us, so its process is not ours to
    /// restart, update or switch to another model.
    fn request(&self, embedded: bool) -> SlashRequest<'_> {
        SlashRequest {
            conversation: &self.conversation,
            chat_id: &self.chat,
            text: &self.text,
            principal: self.principal,
            bot_username: self.username.as_deref(),
            phantomchat_npub: self.npub.as_deref(),
            active_turn: None,
            flush_backlog: None,
            embedded,
        }
    }
}

fn short(hex: &str) -> String {
    format!("{}…", hex.chars().take(12).collect::<String>())
}

/// `sendDeliveryReceipt`: an empty message naming the one received, sealed to
/// its sender only.
fn delivery_receipt(
    v2: &V2Context,
    reader: &PublicKey,
    message_id: &str,
) -> crypto::Result<nostr::Event> {
    let now = crate::js::now_ms() as u64;
    let tags = [
        ["e", message_id],
        ["receipt-type", "delivery"],
        ["p", &reader.to_hex()],
    ]
    .map(|tag| tag.map(str::to_owned).to_vec());
    let rumor = crypto::create_rumor(v2.keys(), "", tags.to_vec(), now)?;
    let seal = crypto::create_seal(&rumor, v2.keys(), reader, now)?;
    crypto::create_gift_wrap(&seal, reader, now)
}

#[cfg(test)]
#[path = "daemon_phantomchat_intake_tests.rs"]
pub(super) mod tests;
