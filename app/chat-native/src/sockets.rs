//! The connections with the relays, and fetching the list of relays. The core says
//! when to open and close; nothing here tries again.
use std::collections::HashMap;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use phantomyard_chat_core::{Input, Sockets};
use tokio::sync::mpsc::{unbounded_channel, Sender, UnboundedReceiver, UnboundedSender};
use tokio::task::AbortHandle;
use tokio_tungstenite::connect_async_with_config;
use tokio_tungstenite::tungstenite::{protocol::WebSocketConfig, Error, Message};

/// More than any relay on the list takes for one event.
const MAX_FRAME: usize = 1024 * 1024;
const MAX_LIST: usize = 64 * 1024;

/// What comes in, with the number of its connection. The list of relays has 0.
pub(crate) type Heard = (u64, Input);

struct Wire {
    number: u64,
    texts: UnboundedSender<String>,
    task: AbortHandle,
}

impl Drop for Wire {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(crate) struct Wires {
    open: HashMap<String, Wire>,
    numbers: u64,
    heard: Sender<Heard>,
}

impl Wires {
    pub(crate) fn new(heard: Sender<Heard>) -> Self {
        Self {
            open: HashMap::new(),
            numbers: 0,
            heard,
        }
    }

    /// Something may still be on its way from a connection that was closed.
    pub(crate) fn is_current(&self, number: u64) -> bool {
        number == 0 || self.open.values().any(|wire| wire.number == number)
    }
}

impl Sockets for Wires {
    fn open(&mut self, relay: &str) {
        self.numbers += 1;
        let (number, heard) = (self.numbers, self.heard.clone());
        let (texts, to_send) = unbounded_channel();
        let relay = relay.to_owned();
        let url = relay.clone();
        let task = tokio::spawn(async move {
            let why = talk(&relay, number, to_send, &heard).await;
            let _ = heard
                .send((number, Input::Disconnected { relay, why }))
                .await;
        });
        let task = task.abort_handle();
        let wire = Wire {
            number,
            texts,
            task,
        };
        self.open.insert(url, wire);
    }

    fn close(&mut self, relay: &str) {
        self.open.remove(relay);
    }

    fn send(&mut self, relay: &str, text: String) {
        if let Some(wire) = self.open.get(relay) {
            let _ = wire.texts.send(text);
        }
    }
}

/// Holds one connection until it ends, and says why it did. Never what was received.
async fn talk(
    relay: &str,
    number: u64,
    mut to_send: UnboundedReceiver<String>,
    heard: &Sender<Heard>,
) -> &'static str {
    // The relay in a test has no certificate.
    #[cfg(test)]
    let url = relay.replacen("wss://", "ws://", 1);
    #[cfg(not(test))]
    let url = relay;
    let limits = WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME))
        .max_frame_size(Some(MAX_FRAME));
    let mut socket = match connect_async_with_config(url, Some(limits), true).await {
        Ok((socket, _)) => socket,
        Err(Error::Http(_)) => return "it refuses the connection",
        Err(Error::Tls(_)) => return "it has no good certificate",
        Err(_) => return "no connection",
    };
    let connected = Input::Connected {
        relay: relay.into(),
    };
    if heard.send((number, connected)).await.is_err() {
        return "stopped";
    }
    loop {
        let message = tokio::select! {
            text = to_send.recv() => {
                let Some(text) = text else {
                    return "stopped";
                };
                if socket.send(Message::Text(text.into())).await.is_err() {
                    return "the connection broke";
                }
                continue;
            }
            message = socket.next() => message,
        };
        match message {
            Some(Ok(Message::Text(text))) => {
                let (relay, text) = (relay.into(), text.as_str().into());
                // Waits when the app cannot keep up, and then so does the relay.
                if heard
                    .send((number, Input::Heard { relay, text }))
                    .await
                    .is_err()
                {
                    return "stopped";
                }
            }
            // The answer is ready, but goes out only with the next text.
            Some(Ok(Message::Ping(_))) => {
                if socket.flush().await.is_err() {
                    return "the connection broke";
                }
            }
            Some(Ok(Message::Close(_))) | None => return "it closed the connection",
            Some(Ok(_)) => {}
            Some(Err(Error::Capacity(_))) => return "it sent too much at once",
            Some(Err(_)) => return "the connection broke",
        }
    }
}

/// Hands in the published list of relays, now and then every hour.
pub(crate) async fn follow_list(url: String, heard: Sender<Heard>) {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none());
    let Ok(client) = client.build() else {
        return;
    };
    loop {
        let minutes = match fetch(&client, &url).await {
            Some(text) => {
                if heard.send((0, Input::RelayList(text))).await.is_err() {
                    return;
                }
                60
            }
            None => 5,
        };
        tokio::time::sleep(Duration::from_secs(minutes * 60)).await;
    }
}

pub(crate) async fn fetch(client: &reqwest::Client, url: &str) -> Option<String> {
    let mut answer = client.get(url).send().await.ok()?;
    if answer.status() != reqwest::StatusCode::OK {
        return None;
    }
    let mut text = Vec::new();
    while let Some(part) = answer.chunk().await.ok()? {
        text.extend_from_slice(&part);
        if text.len() > MAX_LIST {
            return None;
        }
    }
    String::from_utf8(text).ok()
}
