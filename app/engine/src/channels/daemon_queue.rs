//! Serialize turns per conversation without blocking other conversations.

use std::{
    collections::{HashMap, VecDeque},
    future::Future,
};

use futures_util::{stream::FuturesUnordered, StreamExt};
use tokio::sync::mpsc;

pub(super) async fn drain_conversations<Message, Turn: Future<Output = Result<(), String>>>(
    incoming: &mut mpsc::UnboundedReceiver<Vec<Message>>,
    shutdown: impl Future<Output = ()>,
    conversation: impl Fn(&Message) -> String,
    run: impl Fn(Message) -> Turn,
) {
    let mut shutdown = std::pin::pin!(shutdown);
    let mut queues = HashMap::<String, VecDeque<Message>>::new();
    let mut active = FuturesUnordered::new();
    let mut input_open = true;
    let run_for_chat = |chat, message| {
        let turn = run(message);
        async move { (chat, turn.await) }
    };

    while input_open || !active.is_empty() {
        tokio::select! {
            biased;
            () = &mut shutdown => return,
            Some((chat, result)) = active.next(), if !active.is_empty() => {
                if let Err(error) = result {
                    eprintln!("Channel turn failed: {error}");
                }
                if let Some(message) = queues.get_mut(&chat).and_then(VecDeque::pop_front) {
                    active.push(run_for_chat(chat, message));
                } else {
                    queues.remove(&chat);
                }
            }
            batch = incoming.recv(), if input_open => {
                let Some(batch) = batch else {
                    input_open = false;
                    continue;
                };
                for message in batch {
                    let chat = conversation(&message);
                    match queues.entry(chat.clone()) {
                        std::collections::hash_map::Entry::Occupied(mut entry) => {
                            entry.get_mut().push_back(message);
                        }
                        std::collections::hash_map::Entry::Vacant(entry) => {
                            entry.insert(VecDeque::new());
                            active.push(run_for_chat(chat, message));
                        }
                    }
                }
            }
        }
    }
}
