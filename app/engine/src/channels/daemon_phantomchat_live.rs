//! One PhantomChat turn, from the finished prompt to the delivered reply
//! (`handle` in `src/channels/phantomchat/server.ts`). The turn runs on the
//! daemon's blocking worker; what it sends crosses to the listener's task,
//! which owns the relay connections.

use std::path::PathBuf;
use std::sync::{mpsc as sync_mpsc, Arc};

use nostr::PublicKey;
use serde_json::json;
use tokio::sync::mpsc;

use super::card_style;
use super::daemon_interrupt::ActiveTurns;
use super::daemon_phantomchat::{
    publish_reply, publish_unmatched_notice, publish_voice, reply_recipients, AdmittedMessage,
    SenderTier,
};
use super::daemon_phantomchat_intake::{BotProfiles, Intake};
use super::daemon_turn::{DaemonTurn, DaemonTurnRunner, PostDelivery};
use super::indicator::{ThreadTimers, Timers};
use super::live_reply::{ChatStatus, FinalReply, LiveChannel, LiveReply, LiveReplyOptions};
use super::phantomchat::blossom_upload::{
    upload_voice_note, BlossomPut, ReqwestBlossomPut, VoiceNote,
};
use super::phantomchat::crypto::{activity_event, typing_event, Rumor, V2Context};
use super::phantomchat::envelope::{parse_envelope, Envelope, MediaKind};
use super::phantomchat::group_control::load_membership;
use super::phantomchat::transport::group_id;
use super::prompts::{
    CHAT_REPLY_INSTRUCTION, PHANTOMCHAT_CARDS_INSTRUCTION, PHANTOMCHAT_INSTRUCTION,
    PHANTOMCHAT_TEAM_INSTRUCTION, PHANTOM_TEAM_HANDOFF_INSTRUCTION, VOICE_REPLY_INSTRUCTION,
};
use super::routing::{match_at_mentions, MAX_WHOLE_HANDOFF_BYTES};
use super::streaming::StreamingSettings;
use super::turn_reply::{ChannelReply, ReplyChannel};
use super::voice_turn::ReplyModality;
use crate::audio::{self, AudioHttp, ReqwestAudioHttp, SynthesizedAudio};
use crate::config::Config;
use crate::log;
use crate::reply_mode::Overrides;
use crate::turn::chattiness::resolve_narration_enabled;
use crate::turn::harness::{AbortSignal, HarnessChunk};
use crate::turn::orchestrator::ReplyAudience;

/// What every human reader's app can draw. Only a trusted text reply uses it.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ReaderApps {
    pub cards: bool,
    pub activity: bool,
}

/// The text of one turn and how it may be answered.
pub(super) struct ChatTurn {
    pub conversation: String,
    pub prompt: String,
    /// The group block of the channel context.
    pub detail: Option<String>,
    pub audience: ReplyAudience,
    pub apps: ReaderApps,
}

/// The outside services a spoken reply needs. Tests stand in for them.
#[derive(Clone)]
pub(super) struct Speech {
    pub audio: Arc<dyn AudioHttp + Send + Sync>,
    pub upload: Arc<dyn BlossomPut>,
    pub secret: fn(&Config, &str) -> Option<String>,
    /// Instead of the published Blossom list.
    pub servers: Option<Vec<String>>,
}

impl Default for Speech {
    fn default() -> Self {
        Self {
            audio: Arc::new(ReqwestAudioHttp),
            upload: Arc::new(ReqwestBlossomPut),
            secret: audio::persona_secret,
            servers: None,
        }
    }
}

/// What the worker asks the listener's task to send.
enum Outgoing {
    Text(String, sync_mpsc::Sender<Result<(), String>>),
    Voice(VoiceNote, sync_mpsc::Sender<Result<(), String>>),
    Status(ChatStatus),
    Activity(String),
}

/// Who the turn is talking to. A group is read again at every use: a teammate
/// added while the turn runs is a reader from then on (#829).
struct Room {
    persona_dir: PathBuf,
    v2: V2Context,
    inbound: Rumor,
    bots: Arc<BotProfiles>,
    self_name: String,
    /// Names configured for other phantoms on this host.
    other_names: Vec<String>,
}

impl Room {
    fn group(&self) -> Option<&str> {
        group_id(&self.inbound)
    }

    fn readers(&self) -> Vec<PublicKey> {
        reply_recipients(&self.persona_dir, &self.v2, &self.inbound).unwrap_or_else(|error| {
            log::warn(
                "phantomchat: group members unreadable",
                &[("error", json!(error))],
            );
            Vec::new()
        })
    }

    /// Everyone but us, when a person put this group together (`teamRosters`).
    fn teammates(&self) -> Option<Vec<PublicKey>> {
        let membership = load_membership(&self.persona_dir, self.group()?).ok()??;
        (!membership.left && membership.roster.is_some()).then(|| self.readers())
    }

    fn is_us(&self, name: &str) -> bool {
        name.to_lowercase() == self.self_name.to_lowercase()
    }

    /// `isHandoff` for our own text: does it wake another phantom here?
    fn is_handoff(&self, text: &str) -> bool {
        let Some(teammates) = self.teammates() else {
            return false;
        };
        let hexes = teammates.iter().map(PublicKey::to_hex);
        let phantoms = hexes
            .filter(|hex| self.bots.is_bot(hex))
            .filter_map(|hex| self.bots.name(&hex));
        let mut names: Vec<String> = self.other_names.iter().cloned().chain(phantoms).collect();
        names.retain(|name| !self.is_us(name));
        !match_at_mentions(text, &names).is_empty()
    }

    /// Everyone a mention in this reply could wake, except the one it answers.
    fn others(&self) -> Vec<String> {
        if self.group().is_none() {
            return Vec::new();
        }
        let asker = self.bots.name(&self.inbound.pubkey);
        let hexes = self.readers().into_iter().map(|key| key.to_hex());
        let members = hexes
            .filter(|hex| !hex.eq_ignore_ascii_case(&self.inbound.pubkey))
            .filter_map(|hex| self.bots.name(&hex));
        let mut names: Vec<String> = self.other_names.iter().cloned().chain(members).collect();
        names.retain(|name| {
            let is_asker = |asker: &String| asker.to_lowercase() == name.to_lowercase();
            !self.is_us(name) && !asker.as_ref().is_some_and(is_asker)
        });
        names
    }
}

/// The worker's end of the conversation.
struct PhantomChat {
    room: Arc<Room>,
    speech: Speech,
    signal: AbortSignal,
    outgoing: mpsc::UnboundedSender<Outgoing>,
    cards: bool,
    activity: bool,
}

impl PhantomChat {
    fn send<T>(
        &self,
        what: T,
        ask: fn(T, sync_mpsc::Sender<Result<(), String>>) -> Outgoing,
    ) -> Result<(), String> {
        let (sent, done) = sync_mpsc::channel();
        let gone = "the listener has stopped";
        self.outgoing.send(ask(what, sent)).map_err(|_| gone)?;
        done.recv().map_err(|_| gone)?
    }
}

impl LiveChannel for PhantomChat {
    fn name(&self) -> &'static str {
        "phantomchat"
    }

    fn send_text(&self, text: &str) -> Result<(), String> {
        self.send(text.to_owned(), Outgoing::Text)
    }

    fn send_voice(&self, audio: &SynthesizedAudio) -> Result<(), String> {
        // Nobody to reach means nothing worth storing.
        if self.room.group().is_some() && self.room.readers().is_empty() {
            return Ok(());
        }
        let Speech {
            upload, servers, ..
        } = &self.speech;
        let note = upload_voice_note(
            audio,
            self.room.v2.keys(),
            servers.as_deref(),
            &self.signal,
            &**upload,
        )?;
        self.send(note, Outgoing::Voice)
    }

    fn send_status(&self, status: ChatStatus) {
        let _ = self.outgoing.send(Outgoing::Status(status));
    }

    fn cards_allowed(&self) -> bool {
        self.cards
    }

    fn hold_final(&self) -> bool {
        // TS `holdFinal()`: the activity bubble holds every segment; a team
        // group with another phantom holds a potential handoff whole.
        self.activity
            || self.room.teammates().is_some_and(|teammates| {
                let mut teammates = teammates.iter();
                teammates.any(|key| self.room.bots.is_bot(&key.to_hex()))
            })
    }

    fn is_whole_handoff(&self, text: &str) -> bool {
        text.len() <= MAX_WHOLE_HANDOFF_BYTES && self.room.is_handoff(text)
    }

    fn handoff_names(&self) -> Vec<String> {
        self.room.others()
    }

    fn send_activity(&self, payload: &str) {
        let _ = self.outgoing.send(Outgoing::Activity(payload.to_owned()));
    }
}

/// `systemPromptSuffix`.
fn prompt_suffix(
    woken_by_phantom: bool,
    voice: bool,
    trusted: bool,
    group: bool,
    apps: ReaderApps,
) -> String {
    [
        (woken_by_phantom, PHANTOM_TEAM_HANDOFF_INSTRUCTION),
        (true, CHAT_REPLY_INSTRUCTION),
        (voice, VOICE_REPLY_INSTRUCTION),
        (trusted, PHANTOMCHAT_INSTRUCTION),
        (trusted && group, PHANTOMCHAT_TEAM_INSTRUCTION),
        (apps.cards, PHANTOMCHAT_CARDS_INSTRUCTION),
        (apps.activity, super::activity::ACTIVITY_INSTRUCTION),
    ]
    .into_iter()
    .filter_map(|(applies, text)| applies.then_some(text))
    .collect::<Vec<_>>()
    .join("\n\n")
}

/// Everything one turn takes along to its worker.
struct Worker {
    runner: Arc<DaemonTurnRunner>,
    turns: Arc<ActiveTurns>,
    timers: Arc<dyn Timers>,
    speech: Speech,
    room: Arc<Room>,
    turn: ChatTurn,
    outgoing: mpsc::UnboundedSender<Outgoing>,
    trusted: bool,
    by_principal: bool,
    woken_by_phantom: bool,
    input_is_voice: bool,
}

#[derive(Default)]
struct Finished {
    /// The answer, to check for an @name that matches nobody.
    check_mentions: Option<String>,
    after_delivery: Option<PostDelivery>,
}

impl Worker {
    fn run(self, signal: &AbortSignal) -> Result<Finished, String> {
        let Self {
            trusted,
            woken_by_phantom,
            turn,
            ..
        } = &self;
        let conversation = turn.conversation.as_str();
        let config = self.runner.config();
        let persona = self.runner.persona();
        let secret = |config: &Config, name: &str| (self.speech.secret)(config, name);
        let overrides = Overrides::new(persona, conversation);
        let can_speak = audio::tts_support(&config, &secret).is_ok();
        let modality = ReplyModality::new(self.input_is_voice, can_speak);
        let voice = modality.begin(&overrides)?;
        let narration =
            resolve_narration_enabled(persona, conversation, config.chattiness.unwrap_or(true))
                .map_err(|e| e.to_string())?;
        let apps = ReaderApps {
            cards: turn.apps.cards && *trusted && !voice,
            activity: turn.apps.activity && *trusted && !voice && !woken_by_phantom,
        };
        let chat = Arc::new(PhantomChat {
            room: self.room.clone(),
            speech: self.speech.clone(),
            signal: signal.clone(),
            outgoing: self.outgoing.clone(),
            cards: apps.cards,
            activity: apps.activity,
        });
        let live = LiveReply::start(
            chat.clone(),
            LiveReplyOptions {
                streaming: StreamingSettings::from_config(config.telegram_streaming.as_ref()),
                narration,
                voice,
                woken_by_phantom: *woken_by_phantom,
                steady_indicator: true,
                activity: apps.activity,
                empty_reply: None,
            },
            self.timers.clone(),
        );
        let group = self.room.group().is_some();
        let outcome = self.runner.run(
            DaemonTurn {
                channel: ReplyChannel::PhantomChat {
                    woken_by_phantom: *woken_by_phantom,
                },
                conversation,
                text: &turn.prompt,
                detail: turn.detail.clone(),
                audience: turn.audience,
                trusted: *trusted,
                by_principal: self.by_principal,
                tool_narration: !voice && !apps.activity,
                prompt_suffix: prompt_suffix(*woken_by_phantom, voice, *trusted, group, apps),
            },
            signal,
            &|chunk| {
                if let HarnessChunk::Progress { note, .. } | HarnessChunk::Replay(note) = chunk {
                    self.turns.note_progress(conversation, note);
                }
                live.on_chunk(chunk);
            },
        )?;
        if let (ChannelReply::Completed(full), true) = (&outcome.reply, apps.cards) {
            if live.requested_mode().is_none() {
                // Before `end_turn`, so the reader still sees that we are busy.
                // A new message or `/stop` ends the rewrite, not the answer.
                let rewriting = self.turns.start_finishing(conversation);
                let signal = AbortSignal::any([signal.clone(), rewriting]);
                live.rewrite(full, |text| {
                    // A handoff too long for one bubble keeps its words as well.
                    if !card_style::needs_card(text) || self.room.is_handoff(text) {
                        return None;
                    }
                    let harnesses = self.runner.harnesses_snapshot();
                    let dir = self.runner.persona_dir();
                    let wakes = |text: &str| self.room.is_handoff(text);
                    card_style::as_card(&harnesses, &dir, &turn.prompt, text, &wakes, &signal)
                });
            }
        }
        self.turns.set_interruptible(conversation, false);
        live.end_turn();
        let mut finished = Finished {
            after_delivery: outcome.after_delivery,
            ..Finished::default()
        };
        let reply = match &outcome.reply {
            _ if signal.is_aborted() => return Ok(finished),
            ChannelReply::Silent => return Ok(finished),
            ChannelReply::Completed(text) => FinalReply::Completed(text),
            ChannelReply::Recovered(text) => FinalReply::Recovered(text),
        };
        let voice = modality.settle(&overrides, live.requested_mode(), live.text_sent())?;
        let speak = |text: &str| audio::synthesize(&config, text, &*self.speech.audio, &secret);
        let delivered = live.deliver(reply, voice.then_some(&speak));
        if matches!(reply, FinalReply::Completed(_)) && chat.hold_final() {
            finished.check_mentions = Some(delivered.text).filter(|text| !text.is_empty());
        }
        Ok(finished)
    }
}

/// Runs the turn and sends its reply as it is written. Returns once everything
/// is out.
pub(super) async fn answer(
    intake: &Intake<'_>,
    message: &AdmittedMessage,
    turn: ChatTurn,
    signal: AbortSignal,
) -> Result<(), String> {
    let (outgoing, mut waiting) = mpsc::unbounded_channel();
    let worker = Worker {
        runner: intake.runner.clone(),
        turns: intake.turns.clone(),
        timers: Arc::new(ThreadTimers),
        speech: intake.speech.clone(),
        room: Arc::new(Room {
            persona_dir: intake.persona_dir.to_owned(),
            v2: intake.v2.clone(),
            inbound: message.rumor.clone(),
            bots: intake.bots.clone(),
            self_name: intake.self_name.to_owned(),
            other_names: intake.other_names.to_vec(),
        }),
        turn,
        outgoing,
        trusted: matches!(
            message.tier,
            SenderTier::Principal | SenderTier::FirstPrincipal
        ),
        by_principal: intake.is_from_principal(message),
        woken_by_phantom: message.woken_by_phantom(),
        input_is_voice: matches!(
            parse_envelope(&message.rumor.content),
            Envelope::Media { media, .. } if media.kind == MediaKind::Voice
        ),
    };
    let room = worker.room.clone();
    let spawned = intake
        .daemon
        .workers
        .lock()
        .await
        .spawn(signal, move |signal| worker.run(&signal));
    let Some((signal, result)) = spawned else {
        return Ok(());
    };
    let mut indicator = Indicator::default();
    // Ends when the worker and its timers have let go of the conversation, so
    // the dots are always cleared.
    while let Some(outgoing) = waiting.recv().await {
        match outgoing {
            Outgoing::Text(text, sent) => {
                let handoff = room.group().filter(|_| room.is_handoff(&text));
                let result = publish_reply(
                    intake.persona_dir,
                    intake.v2,
                    intake.outbound,
                    intake.recent,
                    &message.rumor,
                    text,
                    signal.clone(),
                );
                let result = result.await;
                if let (Some(group), Ok(())) = (handoff, &result) {
                    intake.count_own_handoff(group);
                }
                let _ = sent.send(result);
            }
            Outgoing::Voice(note, sent) => {
                let result = publish_voice(
                    intake.persona_dir,
                    intake.v2,
                    intake.outbound,
                    &message.rumor,
                    &note,
                    signal.clone(),
                );
                let _ = sent.send(result.await);
            }
            Outgoing::Status(status) => indicator.show(intake, &room, status).await,
            Outgoing::Activity(payload) => show_activity(intake, &room, &payload).await,
        }
    }
    let finished = result.await.map_err(|error| error.to_string())??;
    if let Some(text) = finished.check_mentions {
        publish_unmatched_notice(intake, &message.rumor, &text, signal).await;
    }
    // Off the reply path: extraction never delays an answer.
    if let Some(job) = finished.after_delivery {
        let _ = job.spawn();
    }
    Ok(())
}

/// Best effort, and never waited for. Not tied to the turn's signal: a stopped
/// turn must still clear its dots.
async fn cast(
    intake: &Intake<'_>,
    what: &str,
    event: super::phantomchat::crypto::Result<nostr::Event>,
    signal: AbortSignal,
) {
    let sent = match event {
        Ok(event) => {
            let mut outbound = intake.outbound.lock().await;
            outbound.cast(event, signal).map_err(|e| format!("{e:?}"))
        }
        Err(error) => Err(format!("{error:?}")),
    };
    if let Err(error) = sent {
        log::debug(
            &format!("phantomchat: {what} publish failed"),
            &[("error", json!(error))],
        );
    }
}

/// The dots of one turn.
#[derive(Default)]
struct Indicator {
    /// Stops the last tick where it has not gone out yet: each relay gets its
    /// own connection per event, so it could otherwise land after the stop and
    /// leave the dots running.
    last: Option<AbortSignal>,
}

impl Indicator {
    async fn show(&mut self, intake: &Intake<'_>, room: &Room, status: ChatStatus) {
        let group = room.group();
        let readers = room.readers();
        if readers.is_empty() {
            return;
        }
        let marker = match status {
            ChatStatus::Typing => "",
            // The app only knows this one for a direct chat.
            ChatStatus::Recording if group.is_some() => "",
            ChatStatus::Recording => "recording",
            ChatStatus::Stopped => "stop",
        };
        let mut signal = intake.daemon.shutdown_signal();
        if let Some(last) = self.last.take() {
            if status == ChatStatus::Stopped {
                last.abort();
            }
        }
        if status != ChatStatus::Stopped {
            let tick = AbortSignal::new();
            signal = AbortSignal::any([signal, tick.clone()]);
            self.last = Some(tick);
        }
        let now = crate::js::now_ms() as u64;
        let event = typing_event(intake.v2.keys(), group, &readers, marker, now);
        cast(intake, "sendTyping", event, signal).await;
    }
}

/// One event per person reading along, each encrypted to them.
async fn show_activity(intake: &Intake<'_>, room: &Room, payload: &str) {
    let now = crate::js::now_ms() as u64;
    for reader in room.readers() {
        if room.bots.is_bot(&reader.to_hex()) {
            continue;
        }
        let event = activity_event(intake.v2.keys(), room.group(), &reader, payload, now);
        cast(
            intake,
            "sendActivity",
            event,
            intake.daemon.shutdown_signal(),
        )
        .await;
    }
}

#[cfg(test)]
#[path = "daemon_phantomchat_live_tests.rs"]
mod tests;
