//! The Telegram listener of the native daemon (`runTelegramServer` in
//! `src/channels/core/engine.ts`): one poll loop, and the work it hands out.
//!
//! The poll loop only routes, so a slow turn never delays the next poll. Turns
//! queue per chat; slash commands, reactions and hold notices run beside them.

use std::{future::Future, path::Path, sync::Arc, time::Duration};

use futures_util::{stream::FuturesUnordered, StreamExt};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use super::{
    backlog::FlushReason,
    daemon_interrupt::ActiveTurns,
    daemon_lifecycle::DaemonLifecycle,
    daemon_queue::{drain_conversations, OneByOne},
    daemon_slash::{self, SlashRequest},
    daemon_turn::DaemonTurnRunner,
    telegram_admission::{Admission, Admitted, Route},
    telegram_bot::TelegramBot,
    telegram_poll::TelegramPoll,
    telegram_turn::{conversation_key, TelegramTurns},
};
use crate::{
    log,
    telegram_send::ReqwestTelegramHttp,
    turn::{harness::AbortSignal, hold_relay::HOLD_RELAY_POLL_MS},
};

/// Startup facts the Telegram command path carries into the shared slash
/// dispatcher: this bot's own `@username` (getMe) and the persona's
/// PhantomChat npub (shown on `/status`). Both stay `None` when unknown.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct StartupIdent {
    bot_username: Option<String>,
    phantomchat_npub: Option<String>,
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

/// Keep polling while independent conversations are running. Each chat has
/// one active turn so its history stays ordered even when batches overlap.
pub(super) async fn listen(
    daemon: &DaemonLifecycle,
    runner: Arc<DaemonTurnRunner>,
    account: &Value,
    one_shot: bool,
) -> Result<(), String> {
    let token = account["token"].as_str().ok_or("Telegram token missing")?;
    let timeout = account["pollTimeoutS"]
        .as_u64()
        .and_then(|seconds| u32::try_from(seconds).ok())
        .unwrap_or(30);
    let poll = Arc::new(
        TelegramPoll::new(token).map_err(|error| format!("Telegram poll startup: {error:?}"))?,
    );
    let bot = Arc::new(TelegramBot::new(token, Arc::new(ReqwestTelegramHttp)));
    let Some(bot_username) = introduce(daemon, bot.clone()).await else {
        return Ok(());
    };
    let persona_dir = runner.persona_dir();
    let admission = Arc::new(Admission::new(
        runner.persona(),
        account,
        bot_username.clone(),
        &persona_dir,
    ));
    if admission.is_open() {
        log::warn(
            "telegram: no allowed_user_ids configured — anyone who DMs the bot is answered",
            &[],
        );
    }
    let ident = Arc::new(StartupIdent {
        bot_username: bot_username.clone(),
        phantomchat_npub: phantomchat_npub(&persona_dir),
    });
    let active = Arc::new(ActiveTurns::new());
    let turns = Arc::new(TelegramTurns::new(
        runner,
        bot.clone(),
        active.clone(),
        bot_username,
    ));

    let (messages_tx, mut messages) = mpsc::unbounded_channel();
    let (commands_tx, mut commands) = mpsc::unbounded_channel();
    let (reactions_tx, mut reactions) = mpsc::unbounded_channel();
    let requeue = messages_tx.clone();
    let (poll_loop, routing) = (poll.clone(), admission.clone());
    let receive = async move {
        poll_loop
            .run(
                timeout,
                one_shot,
                daemon.wait_for_shutdown(),
                |batch| {
                    let offset = batch.next_offset.0;
                    for reaction in batch.reactions {
                        if let Some(reaction) = routing.reaction(reaction) {
                            let _ = reactions_tx.send(reaction);
                        }
                    }
                    let mut queued = Vec::new();
                    for message in batch.updates {
                        match routing.message(message) {
                            Some(Route::Command(command)) => {
                                let _ = commands_tx.send((command, offset));
                            }
                            Some(Route::Turn(turn)) => queued.push(turn),
                            None => {}
                        }
                    }
                    if !queued.is_empty() {
                        let _ = messages_tx.send(queued);
                    }
                },
                |error| eprintln!("Telegram poll failed: {error:?}"),
            )
            .await;
    };
    let answer = drain_conversations(
        &mut messages,
        daemon.wait_for_shutdown(),
        |admitted: &Admitted| conversation_key(&admitted.message.conversation_id),
        |_| true,
        OneByOne,
        active,
        |admitted, signal| {
            let turns = turns.clone();
            if admitted.message.voice.is_some() || admitted.message.attachment.is_some() {
                let conversation = conversation_key(&admitted.message.conversation_id);
                turns.active.set_interruptible(&conversation, false);
            }
            async move {
                work(daemon, signal, move |signal| turns.answer(admitted, signal))
                    .await
                    .unwrap_or(Ok(()))
            }
        },
    );
    let commands = handle_commands(
        daemon,
        &turns,
        &admission,
        ident,
        &mut commands,
        poll,
        requeue,
    );
    let react = each(&mut reactions, daemon.wait_for_shutdown(), |reaction| {
        let turns = turns.clone();
        async move {
            let run = move |signal: &AbortSignal| turns.react(&reaction, signal);
            if let Some(Err(error)) = work(daemon, AbortSignal::new(), run).await {
                log::warn("telegram: reaction turn failed", &[("error", json!(error))]);
            }
        }
    });
    let hold = async {
        if !one_shot {
            relay_hold_notices(daemon, &admission, &bot).await;
        }
    };
    tokio::join!(receive, answer, commands, react, hold);
    Ok(())
}

/// Run blocking work on the daemon's workers. `None` once it is shutting down.
async fn work<T: Send + 'static>(
    daemon: &DaemonLifecycle,
    signal: AbortSignal,
    run: impl FnOnce(&AbortSignal) -> T + Send + 'static,
) -> Option<T> {
    let worker = daemon
        .workers
        .lock()
        .await
        .spawn(signal, move |signal| run(&signal));
    let (_, result) = worker?;
    result.await.ok()
}

/// Learn the bot's own `@username` and publish the command menu. Neither may
/// keep the listener from starting. `None` when the daemon is shutting down.
async fn introduce(daemon: &DaemonLifecycle, bot: Arc<TelegramBot>) -> Option<Option<String>> {
    let hello = work(daemon, AbortSignal::new(), move |signal| {
        let failed = |what: &str, error: String| {
            log::warn(
                &format!("telegram: {what} failed at startup"),
                &[("error", json!(error))],
            );
        };
        let username = bot.username(signal);
        if let Err(error) = bot.register_commands(signal) {
            failed("setMyCommands", error);
        }
        username.map_err(|error| failed("getMe", error)).ok()
    });
    tokio::select! {
        () = daemon.wait_for_shutdown() => None,
        username = hello => username,
    }
}

/// Handle each item as it comes, side by side, until the sender is gone and the
/// last one is done.
async fn each<Item, Work: Future<Output = ()>>(
    items: &mut mpsc::UnboundedReceiver<Item>,
    shutdown: impl Future<Output = ()>,
    run: impl Fn(Item) -> Work,
) {
    let mut shutdown = std::pin::pin!(shutdown);
    let mut running = FuturesUnordered::new();
    let mut open = true;
    while open || !running.is_empty() {
        tokio::select! {
            biased;
            () = &mut shutdown => return,
            Some(()) = running.next(), if !running.is_empty() => {}
            item = items.recv(), if open => match item {
                Some(item) => running.push(run(item)),
                None => open = false,
            },
        }
    }
}

/// Tell the groups the owner is active in that something was held (#768).
async fn relay_hold_notices(
    daemon: &DaemonLifecycle,
    admission: &Admission,
    bot: &Arc<TelegramBot>,
) {
    loop {
        tokio::select! {
            () = daemon.wait_for_shutdown() => return,
            () = tokio::time::sleep(Duration::from_millis(HOLD_RELAY_POLL_MS as u64)) => {}
        }
        for (chat, line) in admission.hold_notices() {
            let bot = bot.clone();
            // A chat that is gone just misses it.
            let _ = work(daemon, AbortSignal::new(), move |signal| {
                bot.send_text(signal, &chat, &line)
            })
            .await;
        }
    }
}

/// Answer slash commands off the turn queue. A line the shared dispatcher
/// does not own (`Ok(None)`) is re-queued as an ordinary turn, matching the
/// TypeScript fall-through.
async fn handle_commands(
    daemon: &DaemonLifecycle,
    turns: &Arc<TelegramTurns>,
    admission: &Arc<Admission>,
    ident: Arc<StartupIdent>,
    commands: &mut mpsc::UnboundedReceiver<(Admitted, f64)>,
    poll: Arc<TelegramPoll>,
    requeue: mpsc::UnboundedSender<Vec<Admitted>>,
) {
    while let Some((command, offset)) = commands.recv().await {
        let turns = turns.clone();
        let admission = admission.clone();
        let ident = ident.clone();
        let poll = poll.clone();
        let requeue = requeue.clone();
        work(daemon, AbortSignal::new(), move |signal| {
            let chat = command.message.conversation_id.clone();
            let conversation = conversation_key(&chat);
            let mut flush = || turns.active.flush(&conversation, FlushReason::Stop);
            let active_turn = turns.active.active_handle(&conversation);
            let mut request = slash_request(
                &ident,
                &conversation,
                &chat,
                &command.message.text,
                command.trusted,
                active_turn,
                Some(&mut flush),
            );
            match daemon_slash::handle(&turns.runner, &mut request) {
                Ok(Some(reply)) => {
                    if let Err(error) = turns.bot.send_text(signal, &chat, &reply.text) {
                        eprintln!("Telegram slash reply failed: {error}");
                    }
                    if let Some(after) = reply.after_send {
                        // Ack the handled command first so a restart does
                        // not leave it on the wire for the next process.
                        if let Err(error) = ack_offset(&poll, offset) {
                            eprintln!("Telegram slash ack failed: {error:?}");
                        }
                        daemon_slash::run_after(&turns.runner, &mut request, after);
                    }
                }
                // Not a command this surface owns: run it as a turn.
                Ok(None) => {
                    if let Some(turn) = admission.turn(command) {
                        let _ = requeue.send(vec![turn]);
                    }
                }
                Err(error) => eprintln!("Telegram slash command failed: {error}"),
            }
        })
        .await;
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

#[cfg(test)]
mod tests {
    use super::super::telegram_parse::TelegramMessage;
    use super::*;
    use std::cell::{Cell, RefCell};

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
        let conversation = conversation_key(&stop.conversation_id);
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
    fn side_work_overlaps_and_is_finished_before_the_listener_ends() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (send, mut receive) = mpsc::unbounded_channel();
        for item in ["slow", "quick"] {
            send.send(item).unwrap();
        }
        drop(send);
        let quick_ran = tokio::sync::Notify::new();
        let finished = RefCell::new(Vec::new());
        runtime.block_on(each(&mut receive, std::future::pending(), |item| {
            let (quick_ran, finished) = (&quick_ran, &finished);
            async move {
                if item == "slow" {
                    quick_ran.notified().await;
                } else {
                    quick_ran.notify_one();
                }
                finished.borrow_mut().push(item);
            }
        }));
        assert_eq!(*finished.borrow(), ["quick", "slow"]);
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
                |message: &TelegramMessage| conversation_key(&message.conversation_id),
                |_| true,
                OneByOne,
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
                let key = conversation_key(&stop_line.conversation_id);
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
