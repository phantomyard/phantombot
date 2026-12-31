//! Single-owner NIP-01 WebSocket session. All network waits share the caller's
//! deadline; no detached work survives close. Pool fan-out/backoff belongs above
//! this layer. What is said over the socket, and what a reply means, is the
//! shared [`Conversation`].
use std::collections::VecDeque;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use nostr::{Event, Filter, Keys, Timestamp};
pub use phantomyard_chat_protocol::relay::Incoming;
use phantomyard_chat_protocol::relay::{self, Connection, Conversation, Heard, Progress};
use serde_json::Value;
use tokio::{
    net::TcpStream,
    time::{timeout_at, Instant},
};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{protocol::WebSocketConfig, Message},
    MaybeTlsStream, WebSocketStream,
};

const MAX_FRAME: usize = 1024 * 1024;
const MAX_BUFFERED: usize = 256;
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
pub const OPERATION_TIMEOUT: Duration = Duration::from_secs(3);
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Errors intentionally carry no received payloads, challenges or credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    InvalidRequest,
    Connect,
    Io,
    Timeout,
    Closed,
    AuthRejected,
    PublishRejected,
    BufferFull,
}
pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    fn of(error: relay::Error) -> Self {
        match error {
            relay::Error::InvalidRequest => Self::InvalidRequest,
            relay::Error::AuthRejected => Self::AuthRejected,
        }
    }
}

/// An explicit reconnect preserves subscriptions, but never retries a publish:
/// the caller chooses fresh wrapping/retry semantics and health accounting.
pub struct RelaySession {
    conversation: Conversation,
    socket: Option<(Connection, Socket)>,
    buffered: VecDeque<Incoming>,
    closed: bool,
}
impl RelaySession {
    pub async fn connect(url: &str, keys: Keys) -> Result<Self> {
        let mut session = Self {
            conversation: Conversation::new(url, keys).map_err(Error::of)?,
            socket: None,
            buffered: VecDeque::new(),
            closed: false,
        };
        session.reconnect().await?;
        Ok(session)
    }

    pub async fn reconnect(&mut self) -> Result<()> {
        if self.closed {
            return Err(Error::Closed);
        }
        // Drop the previous connection before starting another. Buffered events
        // remain available: reconnect must not erase already received messages.
        self.socket = None;
        let connection = self.conversation.reset();
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_FRAME))
            .max_frame_size(Some(MAX_FRAME));
        let (socket, _) = timeout_at(
            deadline,
            connect_async_with_config(self.conversation.url(), Some(config), false),
        )
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(|_| Error::Connect)?;
        self.socket = Some((connection, socket));
        self.send_all(self.conversation.replay(), deadline).await
    }

    async fn send(&mut self, frame: &Value, deadline: Instant) -> Result<()> {
        if Instant::now() >= deadline {
            return Err(Error::Timeout);
        }
        let (_, socket) = self.socket.as_mut().ok_or(Error::Closed)?;
        timeout_at(
            deadline,
            socket.send(Message::Text(frame.to_string().into())),
        )
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(|_| Error::Io)
    }

    async fn send_all(&mut self, frames: Vec<Value>, deadline: Instant) -> Result<()> {
        for frame in frames {
            self.send(&frame, deadline).await?;
        }
        Ok(())
    }

    /// Prepared, sent and recorded under one `&mut self`, so the limit cannot be
    /// reached in between. A caller that stages several requests must close the
    /// ones `subscribed` refuses.
    pub async fn subscribe(&mut self, id: &str, filters: Vec<Filter>) -> Result<()> {
        let request = self.conversation.request(id, filters).map_err(Error::of)?;
        self.send(&request.frame(), Instant::now() + OPERATION_TIMEOUT)
            .await?;
        self.conversation.subscribed(request).map_err(Error::of)
    }

    pub async fn unsubscribe(&mut self, id: &str) -> Result<()> {
        let close = self.conversation.unsubscribe(id);
        self.buffered.retain(|incoming| match incoming {
            Incoming::Event { subscription, .. } => subscription != id,
            Incoming::Eose(sub) | Incoming::Closed(sub) => sub != id,
        });
        self.send(&close, Instant::now() + OPERATION_TIMEOUT).await
    }

    /// OK:true is only an acknowledgement. Storage verification remains a
    /// separate relay-specific query; ephemeral events must not be read back.
    pub async fn publish(&mut self, event: &Event) -> Result<()> {
        self.publish_when(event, || true).await
    }

    pub(super) async fn publish_when(
        &mut self,
        event: &Event,
        allowed: impl Fn() -> bool,
    ) -> Result<()> {
        let mut publication = self.conversation.publish(event).map_err(Error::of)?;
        let deadline = Instant::now() + OPERATION_TIMEOUT;
        self.send_publication(publication.frame(), deadline, &allowed)
            .await?;
        loop {
            let heard = self.frame(deadline).await?;
            match publication.heard(&heard, &self.conversation) {
                Progress::Accepted => return Ok(()),
                Progress::Rejected => return Err(Error::PublishRejected),
                Progress::SendAgain => {
                    self.send_publication(publication.frame(), deadline, &allowed)
                        .await?;
                }
                Progress::Waiting => {}
            }
            if let Heard::Incoming(incoming) = heard {
                if self.buffered.len() >= MAX_BUFFERED {
                    return Err(Error::BufferFull);
                }
                self.buffered.push_back(incoming);
            }
        }
    }

    async fn send_publication(
        &mut self,
        frame: &Value,
        deadline: Instant,
        allowed: &impl Fn() -> bool,
    ) -> Result<()> {
        if !allowed() {
            return Err(Error::Closed);
        }
        self.send(frame, deadline).await
    }

    pub async fn next(&mut self, timeout: Duration) -> Result<Incoming> {
        if let Some(incoming) = self.buffered.pop_front() {
            return Ok(incoming);
        }
        let deadline = Instant::now() + timeout;
        loop {
            if let Heard::Incoming(incoming) = self.frame(deadline).await? {
                return Ok(incoming);
            }
        }
    }

    /// An idle reader must distinguish silence from an unanswered AUTH.
    pub fn authentication_pending(&self) -> bool {
        self.conversation.authentication_pending()
    }

    async fn frame(&mut self, deadline: Instant) -> Result<Heard> {
        if Instant::now() >= deadline {
            return Err(Error::Timeout);
        }
        let (connection, socket) = self.socket.as_mut().ok_or(Error::Closed)?;
        let message = timeout_at(deadline, socket.next())
            .await
            .map_err(|_| Error::Timeout)?
            .ok_or(Error::Closed)?
            .map_err(|_| Error::Io)?;
        let text = match message {
            Message::Text(text) => text,
            Message::Close(_) => {
                self.socket = None;
                return Err(Error::Closed);
            }
            // tungstenite queues automatic pong replies; flush within this same
            // deadline so quiet inbound-only connections still answer pings.
            Message::Ping(_) => {
                timeout_at(deadline, socket.flush())
                    .await
                    .map_err(|_| Error::Timeout)?
                    .map_err(|_| Error::Io)?;
                return Ok(Heard::Nothing);
            }
            _ => return Ok(Heard::Nothing),
        };
        let (heard, replies) = self
            .conversation
            .receive(*connection, &text, Timestamp::now())
            .map_err(Error::of)?;
        self.send_all(replies, deadline).await?;
        Ok(heard)
    }

    pub async fn close(&mut self) {
        self.closed = true;
        self.conversation.end();
        self.buffered.clear();
        if let Some((_, mut socket)) = self.socket.take() {
            let _ = timeout_at(Instant::now() + OPERATION_TIMEOUT, socket.close(None)).await;
        }
    }
}

#[cfg(test)]
mod tests;
