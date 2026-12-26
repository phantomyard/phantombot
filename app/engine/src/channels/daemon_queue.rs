//! Serialize turns per conversation without blocking other conversations.
//!
//! A message arriving while its conversation is already running a turn
//! interrupts that turn and drops the messages queued behind it
//! (`daemon_interrupt`); the new message still waits for the interrupted turn
//! to unwind so the conversation history stays ordered. Messages that arrive
//! together before any turn has started are all kept and answered, matching
//! the TypeScript server (a multi-line thought is not an interrupt).
//!
//! A channel may let messages that are already waiting join the turn that is
//! about to start ([`Batching`]); by default every message gets its own.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    sync::Arc,
};

use futures_util::{stream::FuturesUnordered, StreamExt};
use tokio::sync::mpsc;

use crate::turn::harness::AbortSignal;

use super::daemon_interrupt::ActiveTurns;

struct Queued<Message> {
    message: Message,
    epoch: u64,
}

/// Which waiting messages join a turn that is about to start.
pub(super) trait Batching<Message> {
    /// How many messages from the front of `waiting` go along with `first`.
    fn take_along(&self, _first: &Message, _waiting: &[&Message]) -> usize {
        0
    }

    /// Make one message of `first` and the ones that go along, in order.
    fn fold(&self, first: Message, _along: Vec<Message>) -> Message {
        first
    }
}

/// Every message gets a turn of its own.
pub(super) struct OneByOne;

impl<Message> Batching<Message> for OneByOne {}

/// The next message to run, with whatever joins it. Superseded messages are
/// skipped.
fn next_message<Message>(
    chat: &str,
    queue: &mut VecDeque<Queued<Message>>,
    turns: &ActiveTurns,
    batching: &impl Batching<Message>,
) -> Option<Message> {
    while let Some(queued) = queue.pop_front() {
        if !turns.claim(chat, queued.epoch) {
            continue;
        }
        let waiting: Vec<&Message> = queue.iter().map(|queued| &queued.message).collect();
        let count = batching.take_along(&queued.message, &waiting);
        if count == 0 {
            return Some(queued.message);
        }
        let along = queue
            .drain(..count)
            .filter(|queued| turns.claim(chat, queued.epoch))
            .map(|queued| queued.message)
            .collect();
        return Some(batching.fold(queued.message, along));
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn drain_conversations<Message, Turn: Future<Output = Result<(), String>>>(
    incoming: &mut mpsc::UnboundedReceiver<Vec<Message>>,
    shutdown: impl Future<Output = ()>,
    conversation: impl Fn(&Message) -> String,
    interrupts: impl Fn(&Message) -> bool,
    batching: impl Batching<Message>,
    turns: Arc<ActiveTurns>,
    run: impl Fn(Message, AbortSignal) -> Turn,
) {
    let mut shutdown = std::pin::pin!(shutdown);
    let mut queues = HashMap::<String, VecDeque<Queued<Message>>>::new();
    let mut running = HashSet::<String>::new();
    let mut active = FuturesUnordered::new();
    let mut input_open = true;
    let run_for_chat = |chat: String, message: Message, token: u64, signal: AbortSignal| {
        let turn = run(message, signal);
        async move { (chat, token, turn.await) }
    };

    while input_open || !active.is_empty() {
        tokio::select! {
            biased;
            () = &mut shutdown => return,
            Some(completed) = active.next(), if !active.is_empty() => {
                let completed: (String, u64, Result<(), String>) = completed;
                let (chat, token, result) = completed;
                if let Err(error) = result {
                    eprintln!("Channel turn failed: {error}");
                }
                turns.finish_turn(&chat, token);
                running.remove(&chat);
                let next = queues
                    .get_mut(&chat)
                    .and_then(|queue| next_message(&chat, queue, &turns, &batching));
                if let Some(message) = next {
                    let (token, signal) = turns.start_turn(&chat);
                    running.insert(chat.clone());
                    active.push(run_for_chat(chat, message, token, signal));
                } else {
                    queues.remove(&chat);
                    turns.release(&chat);
                }
            }
            batch = incoming.recv(), if input_open => {
                let Some(batch) = batch else {
                    input_open = false;
                    continue;
                };
                let mut touched = Vec::new();
                for message in batch {
                    let chat = conversation(&message);
                    let epoch = if interrupts(&message) {
                        turns.begin_message(&chat)
                    } else {
                        turns.queue_message(&chat)
                    };
                    queues
                        .entry(chat.clone())
                        .or_default()
                        .push_back(Queued { message, epoch });
                    if !touched.contains(&chat) {
                        touched.push(chat);
                    }
                }
                // Start one turn per conversation that has nothing running
                // yet. A batch arrived together, so none of these messages
                // interrupted each other.
                for chat in touched {
                    if running.contains(&chat) {
                        continue;
                    }
                    let next = queues
                        .get_mut(&chat)
                        .and_then(|queue| next_message(&chat, queue, &turns, &batching));
                    if let Some(message) = next {
                        let (token, signal) = turns.start_turn(&chat);
                        running.insert(chat.clone());
                        active.push(run_for_chat(chat, message, token, signal));
                    } else {
                        queues.remove(&chat);
                        turns.release(&chat);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;
    use tokio::sync::Notify;

    #[test]
    fn new_message_interrupts_active_turn_and_drops_queued_backlog() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (send, mut receive) = mpsc::unbounded_channel::<Vec<&'static str>>();
            let turns = Arc::new(ActiveTurns::new());
            let events = Arc::new(StdMutex::new(Vec::<String>::new()));
            let started = Arc::new(Notify::new());
            let events_run = events.clone();
            let started_run = started.clone();
            let drain = drain_conversations(
                &mut receive,
                std::future::pending::<()>(),
                |_: &&'static str| "chat".to_string(),
                |_| true,
                OneByOne,
                turns,
                move |message, signal| {
                    let events = events_run.clone();
                    let started = started_run.clone();
                    async move {
                        match message {
                            "first" => {
                                events.lock().unwrap().push("first-start".into());
                                started.notify_one();
                                while !signal.is_aborted() {
                                    tokio::time::sleep(Duration::from_millis(1)).await;
                                }
                                let reason = signal.abort_reason().unwrap_or_default();
                                events.lock().unwrap().push(format!("first-{reason}"));
                            }
                            other => events.lock().unwrap().push(other.to_string()),
                        }
                        Ok(())
                    }
                },
            );
            let driver = async {
                send.send(vec!["first", "second"]).unwrap();
                started.notified().await;
                send.send(vec!["third"]).unwrap();
                for _ in 0..200 {
                    if events.lock().unwrap().iter().any(|e| e == "third") {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                drop(send);
            };
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(drain, driver);
            })
            .await
            .unwrap();
            let seen = events.lock().unwrap().clone();
            assert!(seen.contains(&"first-interrupt".to_string()), "{seen:?}");
            assert!(!seen.contains(&"second".to_string()), "{seen:?}");
            assert!(seen.contains(&"third".to_string()), "{seen:?}");
        });
    }

    #[test]
    fn one_chat_stays_in_order_without_blocking_another() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (send, mut receive) = mpsc::unbounded_channel();
            send.send(vec![("a", "first"), ("a", "second"), ("b", "other")])
                .unwrap();
            drop(send);
            let other_ran = Notify::new();
            let order = StdMutex::new(Vec::new());
            let drain = drain_conversations(
                &mut receive,
                std::future::pending::<()>(),
                |(chat, _)| chat.to_string(),
                |_| true,
                OneByOne,
                Arc::new(ActiveTurns::new()),
                |(_, text), _| {
                    let (other_ran, order) = (&other_ran, &order);
                    async move {
                        match text {
                            "first" => other_ran.notified().await,
                            "other" => other_ran.notify_one(),
                            _ => {}
                        }
                        order.lock().unwrap().push(text);
                        Ok(())
                    }
                },
            );
            tokio::time::timeout(Duration::from_secs(5), drain)
                .await
                .unwrap();
            assert_eq!(*order.lock().unwrap(), ["other", "first", "second"]);
        });
    }
}
