//! Telegram admission and reply delivery for the native daemon.

use serde_json::Value;
use tokio::sync::mpsc;

use crate::{
    telegram_send::{HttpTelegramSender, TelegramBody, TelegramHttp},
    turn::{harness::AbortSignal, orchestrator::ReplyAudience},
};

use super::{
    daemon_lifecycle::DaemonLifecycle,
    daemon_queue::drain_conversations,
    daemon_turn::{DaemonTurn, DaemonTurnOutcome, DaemonTurnRunner},
    prompts::CHAT_REPLY_INSTRUCTION,
    telegram_parse::{format_reply_to_context, TelegramMessage},
    telegram_poll::TelegramPoll,
    turn_reply::{ChannelReply, ReplyChannel},
};

use std::{sync::Arc, time::Duration};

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
    let poll =
        TelegramPoll::new(token).map_err(|error| format!("Telegram poll startup: {error:?}"))?;
    let (batches, mut incoming) = mpsc::unbounded_channel();
    let receive = async move {
        poll.run(
            timeout,
            one_shot,
            daemon.wait_for_shutdown(),
            |batch| {
                let _ = batches.send(batch.updates);
            },
            |error| eprintln!("Telegram poll failed: {error:?}"),
        )
        .await;
    };
    let turns = drain_conversations(
        &mut incoming,
        daemon.wait_for_shutdown(),
        |message| message.conversation_id.clone(),
        |message| dispatch(daemon, runner.clone(), allowed, token.to_owned(), message),
    );
    tokio::join!(receive, turns);
    Ok(())
}

/// Admit a message selected by the listener's conversation and command router.
pub(super) async fn dispatch(
    daemon: &DaemonLifecycle,
    runner: Arc<DaemonTurnRunner>,
    allowed: &[Value],
    token: String,
    message: TelegramMessage,
) -> Result<(), String> {
    let Some(trusted) = principal(allowed, &message.sender_id) else {
        return Ok(());
    };
    let conversation = format!("telegram:{}", message.conversation_id);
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

    let worker = daemon
        .workers
        .lock()
        .await
        .spawn(AbortSignal::new(), move |effective| {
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
    use std::cell::Cell;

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
                    |message| {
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
}
