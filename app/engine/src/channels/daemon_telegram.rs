//! Telegram admission and reply delivery for the native daemon.

use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::{
    log,
    telegram_send::{HttpTelegramSender, TelegramBody, TelegramHttp},
    turn::{harness::AbortSignal, orchestrator::ReplyAudience},
};

use super::{
    backlog::FlushReason,
    daemon_interrupt::ActiveTurns,
    daemon_lifecycle::DaemonLifecycle,
    daemon_queue::drain_conversations,
    daemon_slash::{self, SlashRequest},
    daemon_turn::{DaemonTurn, DaemonTurnOutcome, DaemonTurnRunner},
    prompts::CHAT_REPLY_INSTRUCTION,
    telegram_parse::{format_reply_to_context, TelegramMessage},
    telegram_poll::TelegramPoll,
    turn_reply::{ChannelReply, ReplyChannel},
};

use std::{path::Path, sync::Arc, time::Duration};

/// Startup facts the Telegram command path carries into the shared slash
/// dispatcher: this bot's own `@username` (getMe) and the persona's
/// PhantomChat npub (shown on `/status`). Both stay `None` when unknown.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct StartupIdent {
    bot_username: Option<String>,
    phantomchat_npub: Option<String>,
}

/// One-time startup handshake, best-effort: learn our own `@username` so a
/// `/cmd@OtherBot` DM falls through to an ordinary turn instead of acting on
/// this bot. A refused or failed call leaves the username unknown.
async fn identify_self(poll: &TelegramPoll, persona: &str) -> Option<String> {
    match poll.get_me().await {
        Ok(Some(username)) => {
            log::info(
                "telegram: identified self",
                &[("username", json!(username)), ("persona", json!(persona))],
            );
            Some(username)
        }
        Ok(None) => None,
        Err(error) => {
            log::warn(
                "telegram: getMe failed at startup",
                &[("error", json!(format!("{error:?}")))],
            );
            None
        }
    }
}

/// This persona's PhantomChat npub (its `/status` address), read once at
/// startup through the same side-effect-free loader the channel uses: no
/// key creation, `None` when the persona has no PhantomChat identity.
fn phantomchat_npub(agent_dir: &Path) -> Option<String> {
    super::phantomchat::persona_store::load(agent_dir).map(|channel| channel.identity.npub)
}

/// The shared dispatcher request for one Telegram slash line. Every field the
/// dispatcher needs from this surface — including the channel-neutral
/// conversation key and the startup identity — is set here.
fn slash_request<'a>(
    ident: &'a StartupIdent,
    conversation: &'a str,
    chat_id: &'a str,
    text: &'a str,
    principal: bool,
    active_turn: Option<super::commands::ActiveTurnHandle>,
    flush_backlog: Option<&'a mut dyn FnMut() -> u64>,
) -> SlashRequest<'a> {
    SlashRequest {
        conversation,
        chat_id,
        text,
        principal,
        bot_username: ident.bot_username.as_deref(),
        phantomchat_npub: ident.phantomchat_npub.as_deref(),
        active_turn,
        flush_backlog,
        embedded: false,
    }
}

/// Open bots accept input without granting principal authority.
fn principal(allowed: &[Value], sender_id: &str) -> Option<bool> {
    let sender = sender_id.parse::<i64>().ok()?;
    if allowed.is_empty() {
        Some(false)
    } else {
        allowed
            .iter()
            .any(|id| id.as_i64() == Some(sender))
            .then_some(true)
    }
}

/// Keep polling while independent conversations are running. Each chat has
/// one active turn so its history stays ordered even when batches overlap.
pub(super) async fn listen(
    daemon: &DaemonLifecycle,
    runner: Arc<DaemonTurnRunner>,
    account: &Value,
    one_shot: bool,
) -> Result<(), String> {
    let token = account["token"].as_str().ok_or("Telegram token missing")?;
    let allowed = account["allowedUserIds"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let timeout = account["pollTimeoutS"]
        .as_u64()
        .and_then(|seconds| u32::try_from(seconds).ok())
        .unwrap_or(30);
    let poll = Arc::new(
        TelegramPoll::new(token).map_err(|error| format!("Telegram poll startup: {error:?}"))?,
    );
    let ident = Arc::new(StartupIdent {
        bot_username: identify_self(&poll, runner.persona()).await,
        phantomchat_npub: phantomchat_npub(&runner.persona_dir()),
    });
    let (batches, mut incoming) = mpsc::unbounded_channel();
    let (commands_tx, mut commands_rx) = mpsc::unbounded_channel::<TelegramCommand>();
    let token_owned = token.to_owned();
    let poll_for_receive = poll.clone();
    let requeue = batches.clone();
    let receive = async move {
        poll_for_receive
            .run(
                timeout,
                one_shot,
                daemon.wait_for_shutdown(),
                |batch| {
                    let offset = batch.next_offset.0;
                    let mut queued = Vec::with_capacity(batch.updates.len());
                    for message in batch.updates {
                        // Slash commands are answered ahead of the turn queue
                        // so `/stop` can abort a turn that is still hung.
                        if slash_line(&message) {
                            let _ = commands_tx.send(TelegramCommand {
                                message,
                                offset,
                                token: token_owned.clone(),
                            });
                        } else {
                            queued.push(message);
                        }
                    }
                    if !queued.is_empty() {
                        let _ = batches.send(queued);
                    }
                },
                |error| eprintln!("Telegram poll failed: {error:?}"),
            )
            .await;
    };
    let active_turns = Arc::new(ActiveTurns::new());
    let command_turns = active_turns.clone();
    let turns = drain_conversations(
        &mut incoming,
        daemon.wait_for_shutdown(),
        conversation_key,
        active_turns,
        |message, signal| {
            dispatch(
                daemon,
                runner.clone(),
                allowed,
                token.to_owned(),
                message,
                signal,
            )
        },
    );
    let commands = handle_commands(
        daemon,
        runner.clone(),
        allowed,
        &mut commands_rx,
        poll,
        command_turns,
        requeue,
        ident,
    );
    tokio::join!(receive, turns, commands);
    Ok(())
}

/// One command-shaped Telegram message, with the poll offset to acknowledge
/// before a restart-triggering command.
struct TelegramCommand {
    message: TelegramMessage,
    offset: f64,
    token: String,
}

/// Channel-neutral conversation key shared by the turn queue, the interrupt
/// bookkeeping and the slash dispatcher (`telegram:42`), matching the
/// TypeScript daemon's key.
fn conversation_key(message: &TelegramMessage) -> String {
    format!("telegram:{}", message.conversation_id)
}

/// True for a text line the daemon answers as a slash command before the
/// turn queue. Voice notes are never commands, and a group line waits for
/// Telegram group addressing (a `/cmd@bot` or the sticky thread), which lands
/// with group routing — until then it stays an ordinary message.
fn slash_line(message: &TelegramMessage) -> bool {
    message.voice.is_none()
        && message.text.starts_with('/')
        && !matches!(message.chat_type, Some("group" | "supergroup"))
}

/// Answer slash commands off the turn queue. A line the shared dispatcher
/// does not own (`Ok(None)`) is re-queued as an ordinary turn, matching the
/// TypeScript fall-through.
#[allow(clippy::too_many_arguments)]
async fn handle_commands(
    daemon: &DaemonLifecycle,
    runner: Arc<DaemonTurnRunner>,
    allowed: &[Value],
    commands: &mut mpsc::UnboundedReceiver<TelegramCommand>,
    poll: Arc<TelegramPoll>,
    active_turns: Arc<ActiveTurns>,
    requeue: mpsc::UnboundedSender<Vec<TelegramMessage>>,
    ident: Arc<StartupIdent>,
) {
    while let Some(command) = commands.recv().await {
        let Some(trusted) = principal(allowed, &command.message.sender_id) else {
            continue;
        };
        let conversation = conversation_key(&command.message);
        let chat_id = command.message.conversation_id.clone();
        let runner = runner.clone();
        let poll = poll.clone();
        let turns = active_turns.clone();
        let requeue = requeue.clone();
        let ident = ident.clone();
        let worker = daemon
            .workers
            .lock()
            .await
            .spawn(AbortSignal::new(), move |effective| {
                let mut flush = || turns.flush(&conversation, FlushReason::Stop);
                let text = command.message.text.clone();
                let active_turn = turns.active_handle(&conversation);
                let mut request = slash_request(
                    &ident,
                    &conversation,
                    &chat_id,
                    &text,
                    trusted,
                    active_turn,
                    Some(&mut flush),
                );
                match daemon_slash::handle(&runner, &mut request) {
                    Ok(Some(reply)) => {
                        let delivered = deliver(
                            &effective,
                            command.token,
                            &chat_id,
                            ChannelReply::Completed(reply.text),
                            &crate::telegram_send::ReqwestTelegramHttp,
                        );
                        if let Err(error) = delivered {
                            eprintln!("Telegram slash reply failed: {error}");
                        }
                        if let Some(after) = reply.after_send {
                            // Ack the handled command first so a restart does
                            // not leave it on the wire for the next process.
                            if let Err(error) = ack_offset(&poll, command.offset) {
                                eprintln!("Telegram slash ack failed: {error:?}");
                            }
                            daemon_slash::run_after(&runner, &mut request, after);
                        }
                    }
                    // Not a command this surface owns: run it as a turn.
                    Ok(None) => {
                        let _ = requeue.send(vec![command.message]);
                    }
                    Err(error) => eprintln!("Telegram slash command failed: {error}"),
                }
            });
        if let Some((_, outcome)) = worker {
            let _ = outcome.await;
        }
    }
}

/// Acknowledge the handled command's offset (`ackUpdates`) on this blocking
/// worker, matching the TypeScript daemon's pre-restart ack.
fn ack_offset(poll: &TelegramPoll, offset: f64) -> Result<(), super::telegram_poll::PollError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| super::telegram_poll::PollError::Transport)?;
    runtime.block_on(poll.ack_updates(offset))
}

/// Admit a message selected by the listener's conversation and command router.
pub(super) async fn dispatch(
    daemon: &DaemonLifecycle,
    runner: Arc<DaemonTurnRunner>,
    allowed: &[Value],
    token: String,
    message: TelegramMessage,
    turn: AbortSignal,
) -> Result<(), String> {
    let Some(trusted) = principal(allowed, &message.sender_id) else {
        return Ok(());
    };
    let conversation = conversation_key(&message);
    let text = match &message.reply_to {
        Some(quote) if message.text.is_empty() => format_reply_to_context(quote),
        Some(quote) => format!("{}\n\n{}", format_reply_to_context(quote), message.text),
        None => message.text,
    };
    let audience = if matches!(message.chat_type, Some("group" | "supergroup")) {
        ReplyAudience::Shared
    } else {
        ReplyAudience::Private
    };

    let worker = daemon.workers.lock().await.spawn(turn, move |effective| {
        let DaemonTurnOutcome {
            reply,
            after_delivery,
        } = runner.run(
            DaemonTurn {
                channel: ReplyChannel::Telegram,
                conversation: &conversation,
                text: &text,
                detail: None,
                audience,
                trusted,
                tool_narration: true,
                prompt_suffix: CHAT_REPLY_INSTRUCTION.into(),
            },
            &effective,
            &|_| {},
        )?;
        deliver(
            &effective,
            token,
            &message.conversation_id,
            reply,
            &crate::telegram_send::ReqwestTelegramHttp,
        )?;
        // Durable-fact extraction starts only after the reply is sent,
        // off the reply path, with the shutdown signal.
        if let Some(job) = after_delivery {
            let _ = job.spawn();
        }
        Ok(())
    });
    let Some((_, result)) = worker else {
        return Ok(());
    };
    result.await.map_err(|error| error.to_string())?
}

fn deliver(
    effective: &AbortSignal,
    token: String,
    chat: &str,
    reply: ChannelReply,
    http: &dyn TelegramHttp,
) -> Result<(), String> {
    let text = match reply {
        ChannelReply::Silent => return Ok(()),
        ChannelReply::Completed(text) | ChannelReply::Recovered(text) => text,
    };
    let guarded = GuardedSend { effective, http };
    HttpTelegramSender {
        token,
        http: &guarded,
    }
    .send_message(chat, &text)
    .map_err(|_| "Telegram reply delivery failed".to_string())
}

struct GuardedSend<'a> {
    effective: &'a AbortSignal,
    http: &'a dyn TelegramHttp,
}

impl TelegramHttp for GuardedSend<'_> {
    fn post(&self, url: &str, body: &TelegramBody, timeout: Duration) -> Result<u16, String> {
        if self.effective.is_aborted() {
            // Suppress delivery and any format fallback after shutdown.
            return Ok(200);
        }
        self.http.post(url, body, timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[test]
    fn chat_queue_serializes_one_chat_without_blocking_another() {
        use tokio::sync::Notify;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (send, mut receive) = mpsc::unbounded_channel();
            let message = |chat: i64, text: &str| {
                let updates = [serde_json::json!({
                    "update_id": 1,
                    "message": {"chat": {"id": chat, "type": "private"},
                                "from": {"id": 42}, "text": text}
                })];
                super::super::telegram_parse::parse_get_updates_result(&updates, 0.0)
                    .updates
                    .remove(0)
            };
            send.send(vec![
                message(1, "first"),
                message(1, "second"),
                message(2, "other"),
            ])
            .unwrap();
            drop(send);

            let other_started = Notify::new();
            let first_finished = Cell::new(false);
            let observed = Cell::new(false);
            tokio::time::timeout(
                Duration::from_secs(2),
                drain_conversations(
                    &mut receive,
                    std::future::pending(),
                    |message| message.conversation_id.clone(),
                    Arc::new(ActiveTurns::new()),
                    |message, _signal| {
                        let other_started = &other_started;
                        let first_finished = &first_finished;
                        let observed = &observed;
                        async move {
                            match message.text.as_str() {
                                "first" => {
                                    other_started.notified().await;
                                    first_finished.set(true);
                                }
                                "other" => {
                                    assert!(!first_finished.get());
                                    other_started.notify_one();
                                }
                                "second" => {
                                    assert!(first_finished.get());
                                    observed.set(true);
                                }
                                _ => unreachable!(),
                            }
                            Ok(())
                        }
                    },
                ),
            )
            .await
            .unwrap();
            assert!(observed.get());
        });
    }

    #[test]
    fn slash_request_carries_startup_identity_and_channel_neutral_key() {
        let parse = |update: Value| {
            super::super::telegram_parse::parse_get_updates_result(&[update], 0.0)
                .updates
                .remove(0)
        };
        let stop = parse(serde_json::json!({
            "update_id": 1,
            "message": {"chat": {"id": 42, "type": "private"},
                        "from": {"id": 42}, "text": "/status@kai_bot"}
        }));
        let ident = StartupIdent {
            bot_username: Some("kai_bot".into()),
            phantomchat_npub: Some("npub1example".into()),
        };
        let conversation = conversation_key(&stop);
        let request = slash_request(
            &ident,
            &conversation,
            &stop.conversation_id,
            &stop.text,
            true,
            None,
            None,
        );
        assert_eq!(request.conversation, "telegram:42");
        assert_eq!(request.bot_username, Some("kai_bot"));
        assert_eq!(request.phantomchat_npub, Some("npub1example"));
    }

    #[test]
    fn phantomchat_npub_is_read_without_creating_a_key() {
        use nostr::nips::nip19::ToBech32;
        let dir = std::env::temp_dir().join(format!("kai-tg-npub-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(phantomchat_npub(&dir), None, "no key is created");
        assert!(!dir.join("identity.json").exists());
        assert!(!dir.join("phantomchat.json").exists());
        // A persona with an identity gets its npub from the same loader.
        let keys = nostr::Keys::generate();
        let nsec = crate::vault::identity::encode_nsec(&keys.secret_key().to_secret_bytes());
        std::fs::write(
            dir.join("phantomchat.json"),
            serde_json::json!({ "nsec": nsec }).to_string(),
        )
        .unwrap();
        let npub = phantomchat_npub(&dir).expect("npub from phantomchat.json");
        assert_eq!(npub, keys.public_key().to_bech32().unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_bot_admission_never_grants_principal_authority() {
        let allowed = [Value::from(42)];
        assert_eq!(principal(&[], "42"), Some(false));
        assert_eq!(principal(&allowed, "42"), Some(true));
        assert_eq!(principal(&allowed, "7"), None);
    }

    #[test]
    fn shutdown_suppresses_recovery_and_html_fallback() {
        struct Http<'a> {
            shutdown: &'a AbortSignal,
            calls: Cell<usize>,
        }

        impl TelegramHttp for Http<'_> {
            fn post(&self, _: &str, _: &TelegramBody, _: Duration) -> Result<u16, String> {
                self.calls.set(self.calls.get() + 1);
                self.shutdown.abort();
                Ok(400)
            }
        }

        let shutdown = AbortSignal::new();
        let effective = AbortSignal::any([AbortSignal::new(), shutdown.clone()]);
        let http = Http {
            shutdown: &shutdown,
            calls: Cell::new(0),
        };
        let send = || {
            deliver(
                &effective,
                "test".into(),
                "42",
                ChannelReply::Recovered("reply".into()),
                &http,
            )
        };
        send().unwrap();
        assert_eq!(http.calls.get(), 1);
        send().unwrap();
        assert_eq!(http.calls.get(), 1);
    }

    #[test]
    fn slash_lines_are_private_text_commands_only() {
        let parse = |update: Value| {
            super::super::telegram_parse::parse_get_updates_result(&[update], 0.0)
                .updates
                .remove(0)
        };
        let dm = parse(serde_json::json!({
            "update_id": 1,
            "message": {"chat": {"id": 7, "type": "private"},
                        "from": {"id": 42}, "text": "/help"}
        }));
        assert!(slash_line(&dm));
        let group = parse(serde_json::json!({
            "update_id": 2,
            "message": {"chat": {"id": 8, "type": "group"},
                        "from": {"id": 42}, "text": "/stop"}
        }));
        assert!(
            !slash_line(&group),
            "group slash waits for group addressing"
        );
        let voice = parse(serde_json::json!({
            "update_id": 3,
            "message": {"chat": {"id": 7, "type": "private"},
                        "from": {"id": 42}, "voice": {"file_id": "v", "duration": 1}}
        }));
        assert!(!slash_line(&voice), "a voice note is never a command");
    }

    #[test]
    fn slash_stop_looks_up_the_same_conversation_key_the_queue_stores() {
        use tokio::sync::Notify;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let parse = |chat: i64, text: &str| {
                let updates = [serde_json::json!({
                    "update_id": 1,
                    "message": {"chat": {"id": chat, "type": "private"},
                                "from": {"id": 42}, "text": text}
                })];
                super::super::telegram_parse::parse_get_updates_result(&updates, 0.0)
                    .updates
                    .remove(0)
            };
            let first = parse(42, "hello");
            let stop_line = parse(42, "/stop");
            let queued_second = parse(42, "later");

            let (send, mut receive) = mpsc::unbounded_channel();
            send.send(vec![first, queued_second]).unwrap();
            drop(send);

            let turns = Arc::new(ActiveTurns::new());
            let turns_run = turns.clone();
            let started = Notify::new();
            let started_run = &started;
            let reason = RefCell::new(None);
            let second_ran = Cell::new(false);

            let drain = drain_conversations(
                &mut receive,
                std::future::pending(),
                conversation_key,
                turns_run,
                |message, signal| {
                    let reason = &reason;
                    let second_ran = &second_ran;
                    async move {
                        match message.text.as_str() {
                            "hello" => {
                                started_run.notify_one();
                                while !signal.is_aborted() {
                                    tokio::time::sleep(Duration::from_millis(1)).await;
                                }
                                *reason.borrow_mut() = signal.abort_reason();
                            }
                            _ => second_ran.set(true),
                        }
                        Ok(())
                    }
                },
            );
            let driver = async {
                started.notified().await;
                // The slash handler builds its key from the same /stop line;
                // it must be the key the queue stored the active turn under.
                let key = conversation_key(&stop_line);
                let dropped = turns.flush(&key, FlushReason::Stop);
                assert_eq!(dropped, 1, "backlog key must match the queue key");
                let handle = turns
                    .active_handle(&key)
                    .expect("active turn must be found under the slash key");
                handle.signal.abort_with_reason("stop");
            };
            tokio::time::timeout(Duration::from_secs(2), async {
                tokio::join!(drain, driver);
            })
            .await
            .unwrap();
            assert_eq!(reason.borrow().as_deref(), Some("stop"));
            assert!(!second_ran.get(), "flushed backlog must not run");
        });
    }
}
