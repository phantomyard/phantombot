//! The rules of the new chat app (#1283), without a screen, socket, file,
//! thread or clock. `README.md` says how it runs and how a new part plugs in.
use std::collections::BTreeMap;

use nostr::secp256k1::rand::{CryptoRng, RngCore};
use nostr::Keys;

mod messages;
pub mod records;
mod relays;
pub mod store;

pub use messages::{Chat, Message, Place, State};
use relays::Relays;
use store::{Answer, Statement, StoreError};

/// The database. It works off the batches in the order they came, each as a
/// whole or not at all, and hands every answer back as [`Input::Stored`].
pub trait Store {
    fn submit(&mut self, ticket: u64, batch: Vec<Statement>);
}

/// The open connections. Sending does not wait; a text for a relay that has just
/// gone away is lost.
pub trait Sockets {
    fn send(&mut self, relay: &str, text: String);
}

pub trait Clock {
    fn now_ms(&self) -> u64;
}

pub trait Random: RngCore + CryptoRng {}
impl<R: RngCore + CryptoRng> Random for R {}

/// Everything the core can reach.
pub struct Outside<'a> {
    pub store: &'a mut dyn Store,
    pub sockets: &'a mut dyn Sockets,
    pub clock: &'a dyn Clock,
    pub random: &'a mut dyn Random,
}

/// Everything that can happen to the core.
pub enum Input {
    /// The first one, and again when the person presses "try again".
    Start,
    Command(Command),
    Connected {
        relay: String,
    },
    Heard {
        relay: String,
        text: String,
    },
    Disconnected {
        relay: String,
    },
    Stored {
        ticket: u64,
        answer: Answer,
    },
    /// The time of [`Core::next_wake`] has come.
    Wake,
}

/// What a screen can ask.
pub enum Command {
    Send {
        chat: String,
        text: String,
    },
    /// The newest messages of a chat, or the ones before a place in it.
    History {
        chat: String,
        before: Option<Place>,
    },
}

/// What a screen has to show. Never holds a secret.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// The whole list, once, as this device knows it.
    Chats(Vec<Chat>),
    /// A new message, or a new state of one that is already on screen.
    Message(Message),
    /// An own message that is on screen got further.
    State { id: String, state: State },
    /// This message was not saved: take it away and say so.
    NotSent { id: String },
    /// Oldest first.
    History {
        chat: String,
        messages: Vec<Message>,
    },
    /// Something the person asked for did not work.
    Failed(String),
}

/// What to do when the store has answered.
enum After {
    Start,
    Message(messages::After),
    /// Nothing depends on it. If it failed, it is done again after a restart.
    Nothing,
}

pub struct Core {
    keys: Keys,
    relays: Relays,
    /// When the last own message was written: the next one is later.
    last_written: u64,
    waiting: BTreeMap<u64, After>,
    tickets: u64,
    started: bool,
    /// What came in before the store was read.
    early: Vec<Input>,
    changes: Vec<Change>,
}

impl Core {
    /// `keys` come from the keychain. Dropping the core forgets them.
    /// `None` when an address is not that of a relay.
    pub fn new(keys: Keys, relays: &[&str]) -> Option<Self> {
        Some(Self {
            relays: Relays::new(&keys, relays)?,
            keys,
            last_written: 0,
            waiting: BTreeMap::new(),
            tickets: 0,
            started: false,
            early: Vec::new(),
            changes: Vec::new(),
        })
    }

    /// Takes in one thing that happened and returns what to show for it. Never
    /// waits, and does a small piece of work at most.
    pub fn handle(&mut self, input: Input, out: &mut Outside) -> Vec<Change> {
        match input {
            Input::Start => self.start(out),
            Input::Stored { ticket, answer } => match self.waiting.remove(&ticket) {
                Some(After::Start) => self.read(answer, out),
                Some(After::Message(after)) => self.message_stored(after, answer, out),
                Some(After::Nothing) | None => {}
            },
            input if !self.started => self.early.push(input),
            Input::Command(Command::Send { chat, text }) => self.send(chat, text, out),
            Input::Command(Command::History { chat, before }) => self.history(chat, before, out),
            Input::Connected { relay } => self.relays.connected(&relay, out),
            Input::Disconnected { relay } => self.relays.disconnected(&relay),
            Input::Heard { relay, text } => {
                let heard = self.relays.heard(&relay, &text, out);
                for (id, reader) in heard.confirmed {
                    self.confirmed(id, reader, out);
                }
                if let Some(event) = heard.event {
                    self.envelope(event, out);
                }
            }
            Input::Wake => self.relays.wake(&self.keys, out),
        }
        std::mem::take(&mut self.changes)
    }

    /// When to call with [`Input::Wake`]. Ask again after every input. A time that
    /// has passed means "as soon as nothing else is waiting".
    pub fn next_wake(&self) -> Option<u64> {
        self.relays.next_wake()
    }

    fn submit(&mut self, batch: Vec<Statement>, after: After, out: &mut Outside) {
        self.tickets += 1;
        self.waiting.insert(self.tickets, after);
        out.store.submit(self.tickets, batch);
    }

    fn start(&mut self, out: &mut Outside) {
        if self.started {
            return;
        }
        let mut device = [0; 16];
        out.random.fill_bytes(&mut device);
        let batch = vec![
            store::open_account(&self.keys.public_key().to_hex(), device),
            store::account(),
            messages::chats(),
            relays::outgoing(),
        ];
        self.submit(batch, After::Start, out);
    }

    fn read(&mut self, answer: Answer, out: &mut Outside) {
        // Someone was quicker with "try again" than the store.
        if self.started {
            return;
        }
        let answer = answer.and_then(|rows| {
            if rows[1][0].text(0)? == self.keys.public_key().to_hex() {
                Ok(rows)
            } else {
                Err(StoreError("the file is of another account".into()))
            }
        });
        let rows = match answer {
            Ok(rows) => rows,
            Err(error) => return self.changes.push(Change::Failed(error.0)),
        };
        self.started = true;
        self.changes.push(messages::chat_list(&rows[2]));
        self.relays.read(&rows[3]);
        for input in std::mem::take(&mut self.early) {
            self.changes = self.handle(input, out);
        }
    }
}
