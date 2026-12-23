//! Single-owner NIP-01 WebSocket session. All network waits share the caller's
//! deadline; no detached work survives close. Pool fan-out/backoff belongs above
//! this layer. Inbound events are verified and matched before leaving the socket.
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use nostr::filter::MatchEventOptions;
use nostr::{Event, EventBuilder, Filter, Keys, RelayUrl};
use serde_json::{json, Value};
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
const MAX_SUBSCRIPTIONS: usize = 256;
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Incoming {
    Event {
        subscription: String,
        event: Box<Event>,
    },
    Eose(String),
    Closed(String),
}

enum Frame {
    Incoming(Incoming),
    Ok(String, bool, bool),
    Authenticated,
    Ignore,
}

/// An explicit reconnect preserves subscriptions, but never retries a publish:
/// the caller chooses fresh wrapping/retry semantics and health accounting.
pub struct RelaySession {
    url: RelayUrl,
    keys: Keys,
    socket: Option<Socket>,
    subscriptions: BTreeMap<String, Vec<Filter>>,
    buffered: VecDeque<Incoming>,
    auth_id: Option<String>,
    challenge: Option<String>,
    authenticated: bool,
    closed_retries: BTreeSet<String>,
    closed: bool,
}
impl RelaySession {
    pub async fn connect(url: &str, keys: Keys) -> Result<Self> {
        let url = RelayUrl::parse(url).map_err(|_| Error::InvalidRequest)?;
        let mut session = Self {
            url,
            keys,
            socket: None,
            subscriptions: BTreeMap::new(),
            buffered: VecDeque::new(),
            auth_id: None,
            challenge: None,
            authenticated: false,
            closed_retries: BTreeSet::new(),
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
        self.auth_id = None;
        self.challenge = None;
        self.authenticated = false;
        self.closed_retries.clear();
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_FRAME))
            .max_frame_size(Some(MAX_FRAME));
        let (socket, _) = timeout_at(
            deadline,
            connect_async_with_config(self.url.as_str(), Some(config), false),
        )
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(|_| Error::Connect)?;
        self.socket = Some(socket);
        self.replay(deadline).await
    }

    async fn send(&mut self, value: Value, deadline: Instant) -> Result<()> {
        if Instant::now() >= deadline {
            return Err(Error::Timeout);
        }
        let socket = self.socket.as_mut().ok_or(Error::Closed)?;
        timeout_at(
            deadline,
            socket.send(Message::Text(value.to_string().into())),
        )
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(|_| Error::Io)
    }

    fn request(id: &str, filters: &[Filter]) -> Value {
        let mut frame = vec![json!("REQ"), json!(id)];
        frame.extend(
            filters
                .iter()
                .map(|filter| serde_json::to_value(filter).expect("serializable filter")),
        );
        Value::Array(frame)
    }

    async fn replay(&mut self, deadline: Instant) -> Result<()> {
        let requests: Vec<_> = self
            .subscriptions
            .iter()
            .map(|(id, filters)| Self::request(id, filters))
            .collect();
        for request in requests {
            self.send(request, deadline).await?;
        }
        Ok(())
    }

    pub async fn subscribe(&mut self, id: &str, filters: Vec<Filter>) -> Result<()> {
        if id.is_empty()
            || id.len() > 64
            || filters.is_empty()
            || filters.len() > 32
            || (!self.subscriptions.contains_key(id)
                && self.subscriptions.len() >= MAX_SUBSCRIPTIONS)
        {
            return Err(Error::InvalidRequest);
        }
        self.send(
            Self::request(id, &filters),
            Instant::now() + OPERATION_TIMEOUT,
        )
        .await?;
        self.subscriptions.insert(id.to_owned(), filters);
        self.closed_retries.remove(id);
        Ok(())
    }

    pub async fn unsubscribe(&mut self, id: &str) -> Result<()> {
        self.subscriptions.remove(id);
        self.closed_retries.remove(id);
        self.buffered.retain(|incoming| match incoming {
            Incoming::Event { subscription, .. } => subscription != id,
            Incoming::Eose(sub) | Incoming::Closed(sub) => sub != id,
        });
        self.send(json!(["CLOSE", id]), Instant::now() + OPERATION_TIMEOUT)
            .await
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
        event.verify().map_err(|_| Error::InvalidRequest)?;
        let deadline = Instant::now() + OPERATION_TIMEOUT;
        let id = event.id.to_hex();
        self.send_publication(event, deadline, &allowed).await?;
        let mut retried = false;
        let mut waiting_auth = false;
        loop {
            match self.frame(deadline).await? {
                Frame::Ok(event_id, accepted, auth_required) if event_id == id => {
                    if accepted {
                        return Ok(());
                    }
                    if !auth_required || retried {
                        return Err(Error::PublishRejected);
                    }
                    retried = true;
                    if self.authenticated {
                        self.send_publication(event, deadline, &allowed).await?;
                    } else {
                        waiting_auth = true;
                    }
                }
                Frame::Authenticated if waiting_auth => {
                    waiting_auth = false;
                    self.send_publication(event, deadline, &allowed).await?;
                }
                Frame::Incoming(incoming) => {
                    if self.buffered.len() >= MAX_BUFFERED {
                        return Err(Error::BufferFull);
                    }
                    self.buffered.push_back(incoming);
                }
                _ => {}
            }
        }
    }

    async fn send_publication(
        &mut self,
        event: &Event,
        deadline: Instant,
        allowed: &impl Fn() -> bool,
    ) -> Result<()> {
        if !allowed() {
            return Err(Error::Closed);
        }
        self.send(json!(["EVENT", event]), deadline).await
    }

    pub async fn next(&mut self, timeout: Duration) -> Result<Incoming> {
        if let Some(incoming) = self.buffered.pop_front() {
            return Ok(incoming);
        }
        let deadline = Instant::now() + timeout;
        loop {
            if let Frame::Incoming(incoming) = self.frame(deadline).await? {
                return Ok(incoming);
            }
        }
    }

    /// An idle reader must distinguish silence from an unanswered AUTH.
    pub fn authentication_pending(&self) -> bool {
        self.auth_id.is_some()
    }

    async fn frame(&mut self, deadline: Instant) -> Result<Frame> {
        if Instant::now() >= deadline {
            return Err(Error::Timeout);
        }
        let socket = self.socket.as_mut().ok_or(Error::Closed)?;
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
                return Ok(Frame::Ignore);
            }
            _ => return Ok(Frame::Ignore),
        };
        let Ok(Value::Array(values)) = serde_json::from_str::<Value>(&text) else {
            return Ok(Frame::Ignore);
        };
        let string = |index: usize| values.get(index).and_then(Value::as_str);
        match string(0) {
            Some("AUTH") => {
                let Some(challenge) = string(1) else {
                    return Ok(Frame::Ignore);
                };
                if self.challenge.as_deref() == Some(challenge) {
                    return Ok(Frame::Ignore);
                }
                let event = EventBuilder::auth(challenge, self.url.clone())
                    .sign_with_keys(&self.keys)
                    .map_err(|_| Error::InvalidRequest)?;
                self.authenticated = false;
                self.closed_retries.clear();
                self.auth_id = Some(event.id.to_hex());
                self.challenge = Some(challenge.to_owned());
                self.send(json!(["AUTH", event]), deadline).await?;
                Ok(Frame::Ignore)
            }
            Some("OK") => {
                let (Some(id), Some(accepted)) =
                    (string(1), values.get(2).and_then(Value::as_bool))
                else {
                    return Ok(Frame::Ignore);
                };
                if self.auth_id.as_deref() == Some(id) {
                    self.auth_id = None;
                    if !accepted {
                        return Err(Error::AuthRejected);
                    }
                    self.authenticated = true;
                    self.replay(deadline).await?;
                    return Ok(Frame::Authenticated);
                }
                Ok(Frame::Ok(
                    id.to_owned(),
                    accepted,
                    string(3).is_some_and(|reason| reason.starts_with("auth-required:")),
                ))
            }
            Some("EVENT") => {
                let Some(id) = string(1) else {
                    return Ok(Frame::Ignore);
                };
                let Some(filters) = self.subscriptions.get(id) else {
                    return Ok(Frame::Ignore);
                };
                let Some(value) = values.get(2) else {
                    return Ok(Frame::Ignore);
                };
                let Ok(event) = serde_json::from_value::<Event>(value.clone()) else {
                    return Ok(Frame::Ignore);
                };
                if event.verify().is_err()
                    || !filters
                        .iter()
                        .any(|filter| filter.match_event(&event, MatchEventOptions::default()))
                {
                    return Ok(Frame::Ignore);
                }
                Ok(Frame::Incoming(Incoming::Event {
                    subscription: id.to_owned(),
                    event: Box::new(event),
                }))
            }
            Some("EOSE") => Ok(string(1)
                .filter(|id| self.subscriptions.contains_key(*id))
                .map(|id| Frame::Incoming(Incoming::Eose(id.to_owned())))
                .unwrap_or(Frame::Ignore)),
            Some("CLOSED") => {
                let Some(id) = string(1).filter(|id| self.subscriptions.contains_key(*id)) else {
                    return Ok(Frame::Ignore);
                };
                if string(2).is_some_and(|reason| reason.starts_with("auth-required:"))
                    && self.authenticated
                    && self.closed_retries.insert(id.to_owned())
                {
                    let filters = self.subscriptions.get(id).expect("present").clone();
                    self.send(Self::request(id, &filters), deadline).await?;
                    return Ok(Frame::Ignore);
                }
                // Pending authentication replays all REQs when acknowledged.
                Ok(Frame::Incoming(Incoming::Closed(id.to_owned())))
            }
            _ => Ok(Frame::Ignore),
        }
    }

    pub async fn close(&mut self) {
        self.closed = true;
        self.subscriptions.clear();
        self.buffered.clear();
        if let Some(mut socket) = self.socket.take() {
            let _ = timeout_at(Instant::now() + OPERATION_TIMEOUT, socket.close(None)).await;
        }
    }
}

#[cfg(test)]
mod tests;
