//! The conversation with one relay (NIP-01, sign-in by NIP-42), without a
//! socket. The caller owns the connection, its deadlines and its clock: it hands
//! in each text it received and sends the frames it gets back, in order.
//!
//! What is easy to get wrong is kept here for a phantom and for the chat app
//! alike: signing in, repeating the subscriptions on a new connection, one retry
//! after `auth-required`, and passing on only events that are really signed and
//! really asked for.
use std::collections::{BTreeMap, BTreeSet};

use nostr::filter::MatchEventOptions;
use nostr::{Event, EventBuilder, Filter, Keys, RelayUrl, Timestamp};
use serde_json::{json, Value};

const MAX_SUBSCRIPTIONS: usize = 256;

/// Fixed errors carry no received payloads, challenges or credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    InvalidRequest,
    /// The relay refused our sign-in; nothing more will come on this connection.
    AuthRejected,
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

/// What one received text means to the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Heard {
    Incoming(Incoming),
    /// The relay's answer to a published event.
    Answer {
        event_id: String,
        accepted: bool,
        auth_required: bool,
    },
    SignedIn,
    /// Nothing to act on, or not for us.
    Nothing,
}

/// A connection's number. A text that still arrives from an earlier connection
/// says so and is ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Connection(u64);

/// A checked subscription, not yet part of the conversation.
pub struct Request {
    id: String,
    filters: Vec<Filter>,
}

impl Request {
    pub fn frame(&self) -> Value {
        request_frame(&self.id, &self.filters)
    }
}

fn request_frame(id: &str, filters: &[Filter]) -> Value {
    let filters = filters
        .iter()
        .map(|filter| serde_json::to_value(filter).expect("serializable filter"));
    [json!("REQ"), json!(id)]
        .into_iter()
        .chain(filters)
        .collect()
}

pub struct Conversation {
    url: RelayUrl,
    keys: Keys,
    connection: u64,
    subscriptions: BTreeMap<String, Vec<Filter>>,
    auth_id: Option<String>,
    challenge: Option<String>,
    authenticated: bool,
    closed_retries: BTreeSet<String>,
}

impl Conversation {
    pub fn new(url: &str, keys: Keys) -> Result<Self> {
        Ok(Self {
            url: RelayUrl::parse(url).map_err(|_| Error::InvalidRequest)?,
            keys,
            connection: 0,
            subscriptions: BTreeMap::new(),
            auth_id: None,
            challenge: None,
            authenticated: false,
            closed_retries: BTreeSet::new(),
        })
    }

    pub fn url(&self) -> &str {
        self.url.as_str()
    }

    /// The old connection is gone and a new one is about to be made. From here
    /// on texts from the old one count for nothing.
    pub fn reset(&mut self) -> Connection {
        self.connection += 1;
        self.auth_id = None;
        self.challenge = None;
        self.authenticated = false;
        self.closed_retries.clear();
        Connection(self.connection)
    }

    /// Every live subscription, to send once on a new connection.
    pub fn replay(&self) -> Vec<Value> {
        let subscriptions = self.subscriptions.iter();
        subscriptions
            .map(|(id, filters)| request_frame(id, filters))
            .collect()
    }

    /// Checks a subscription. Send its frame, then [`Self::subscribed`]: one that
    /// was never sent must not come back on the next connection.
    pub fn request(&self, id: &str, filters: Vec<Filter>) -> Result<Request> {
        if id.is_empty()
            || id.len() > 64
            || filters.is_empty()
            || filters.len() > 32
            || !self.has_room(id)
        {
            return Err(Error::InvalidRequest);
        }
        let id = id.to_owned();
        Ok(Request { id, filters })
    }

    /// Records a subscription that was sent. Several may have been checked before
    /// the first was recorded, so the limit is held here too. One refused here is
    /// unknown to us but open at the relay: send [`Self::unsubscribe`]'s frame.
    pub fn subscribed(&mut self, request: Request) -> Result<()> {
        if !self.has_room(&request.id) {
            return Err(Error::InvalidRequest);
        }
        self.closed_retries.remove(&request.id);
        self.subscriptions.insert(request.id, request.filters);
        Ok(())
    }

    /// Replacing a subscription takes no extra room.
    fn has_room(&self, id: &str) -> bool {
        self.subscriptions.contains_key(id) || self.subscriptions.len() < MAX_SUBSCRIPTIONS
    }

    /// Ends a subscription, also when the returned frame never gets out.
    pub fn unsubscribe(&mut self, id: &str) -> Value {
        self.subscriptions.remove(id);
        self.closed_retries.remove(id);
        json!(["CLOSE", id])
    }

    /// Forgets every subscription: nothing is repeated or passed on any more.
    pub fn end(&mut self) {
        self.subscriptions.clear();
    }

    /// An idle reader must distinguish silence from an unanswered sign-in.
    pub fn authentication_pending(&self) -> bool {
        self.auth_id.is_some()
    }

    /// Takes in one text and returns what it means and what to send back.
    pub fn receive(
        &mut self,
        from: Connection,
        text: &str,
        now: Timestamp,
    ) -> Result<(Heard, Vec<Value>)> {
        let nothing = Ok((Heard::Nothing, Vec::new()));
        if from.0 != self.connection {
            return nothing;
        }
        let Ok(Value::Array(values)) = serde_json::from_str::<Value>(text) else {
            return nothing;
        };
        let string = |index: usize| values.get(index).and_then(Value::as_str);
        let known = |id: &&str| self.subscriptions.contains_key(*id);
        match string(0) {
            Some("AUTH") => {
                let Some(challenge) = string(1) else {
                    return nothing;
                };
                if self.challenge.as_deref() == Some(challenge) {
                    return nothing;
                }
                let event = EventBuilder::auth(challenge, self.url.clone())
                    .custom_created_at(now)
                    .sign_with_keys(&self.keys)
                    .map_err(|_| Error::InvalidRequest)?;
                self.authenticated = false;
                self.closed_retries.clear();
                self.auth_id = Some(event.id.to_hex());
                self.challenge = Some(challenge.to_owned());
                Ok((Heard::Nothing, vec![json!(["AUTH", event])]))
            }
            Some("OK") => {
                let (Some(id), Some(accepted)) =
                    (string(1), values.get(2).and_then(Value::as_bool))
                else {
                    return nothing;
                };
                if self.auth_id.as_deref() == Some(id) {
                    self.auth_id = None;
                    if !accepted {
                        return Err(Error::AuthRejected);
                    }
                    self.authenticated = true;
                    return Ok((Heard::SignedIn, self.replay()));
                }
                let heard = Heard::Answer {
                    event_id: id.to_owned(),
                    accepted,
                    auth_required: asks_sign_in(string(3)),
                };
                Ok((heard, Vec::new()))
            }
            Some("EVENT") => {
                let (Some(id), Some(value)) = (string(1), values.get(2)) else {
                    return nothing;
                };
                let Some(filters) = self.subscriptions.get(id) else {
                    return nothing;
                };
                let Ok(event) = serde_json::from_value::<Event>(value.clone()) else {
                    return nothing;
                };
                let options = MatchEventOptions::default();
                let asked_for = |filter: &Filter| filter.match_event(&event, options);
                if event.verify().is_err() || !filters.iter().any(asked_for) {
                    return nothing;
                }
                let incoming = Incoming::Event {
                    subscription: id.to_owned(),
                    event: Box::new(event),
                };
                Ok((Heard::Incoming(incoming), Vec::new()))
            }
            Some("EOSE") => match string(1).filter(known) {
                Some(id) => {
                    let incoming = Incoming::Eose(id.to_owned());
                    Ok((Heard::Incoming(incoming), Vec::new()))
                }
                None => nothing,
            },
            Some("CLOSED") => {
                let Some(id) = string(1).filter(known) else {
                    return nothing;
                };
                if asks_sign_in(string(2))
                    && self.authenticated
                    && self.closed_retries.insert(id.to_owned())
                {
                    let again = request_frame(id, &self.subscriptions[id]);
                    return Ok((Heard::Nothing, vec![again]));
                }
                // A pending sign-in repeats every subscription when it is accepted.
                let incoming = Incoming::Closed(id.to_owned());
                Ok((Heard::Incoming(incoming), Vec::new()))
            }
            _ => nothing,
        }
    }

    /// Starts publishing `event`: send [`Publication::frame`], then pass on
    /// everything heard until it is decided.
    pub fn publish(&self, event: &Event) -> Result<Publication> {
        event.verify().map_err(|_| Error::InvalidRequest)?;
        Ok(Publication {
            id: event.id.to_hex(),
            frame: json!(["EVENT", event]),
            retried: false,
            waiting_auth: false,
        })
    }
}

fn asks_sign_in(reason: Option<&str>) -> bool {
    reason.is_some_and(|reason| reason.starts_with("auth-required:"))
}

/// One event on its way to a relay. It is sent a second time only when the relay
/// wanted a sign-in first.
pub struct Publication {
    id: String,
    frame: Value,
    retried: bool,
    waiting_auth: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Waiting,
    SendAgain,
    /// The relay took it. Whether it keeps it is a separate question.
    Accepted,
    Rejected,
}

impl Publication {
    pub fn frame(&self) -> &Value {
        &self.frame
    }

    pub fn heard(&mut self, heard: &Heard, conversation: &Conversation) -> Progress {
        match heard {
            Heard::Answer {
                event_id,
                accepted,
                auth_required,
            } if *event_id == self.id => {
                if *accepted {
                    return Progress::Accepted;
                }
                if !auth_required || self.retried {
                    return Progress::Rejected;
                }
                self.retried = true;
                self.waiting_auth = !conversation.authenticated;
                if self.waiting_auth {
                    Progress::Waiting
                } else {
                    Progress::SendAgain
                }
            }
            Heard::SignedIn if self.waiting_auth => {
                self.waiting_auth = false;
                Progress::SendAgain
            }
            _ => Progress::Waiting,
        }
    }
}

#[cfg(test)]
mod tests;
