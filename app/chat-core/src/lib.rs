//! The rules of the new chat app (#1283), without a screen, socket, file,
//! thread or clock. `README.md` says how it runs and how a new part plugs in.
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use nostr::secp256k1::rand::{CryptoRng, RngCore};
use nostr::{Event, Keys};
use phantomyard_chat_protocol::crypto::{Rumor, V2Context};

mod catch_up;
mod connect;
mod deletes;
mod group_news;
mod groups;
mod history;
mod marks;
mod messages;
mod people;
mod proofs;
mod reactions;
mod receiving;
pub mod records;
mod relays;
mod requests;
mod room;
mod search;
mod sending;
pub mod store;
mod unread;

pub use connect::{Network, RelayRow, RelayState};
use groups::How;
pub use marks::Mark;
pub use messages::{Chat, GroupInfo, Message, Page, Place, Quote, Reaction, State};
use people::People;
pub use people::{Person, Role};
use records::{Contact, Entry, Group};
use relays::{Packet, Relays};
use room::Room;
pub use search::{Kind, Search};
use sending::Act;
use store::{Answer, Statement, StoreError};

/// The database. It works off the batches in the order they came, each as a
/// whole or not at all, and hands every answer back as [`Input::Stored`].
pub trait Store {
    fn submit(&mut self, ticket: u64, batch: Vec<Statement>);
}

/// The connections. Nothing here waits.
pub trait Sockets {
    /// Answered with [`Input::Connected`] or [`Input::Disconnected`].
    fn open(&mut self, relay: &str);
    /// Also ends an attempt. After this, nothing of that connection is handed in
    /// any more, also not that it ended.
    fn close(&mut self, relay: &str);
    /// A text for a relay that has just gone away is lost.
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
    /// The connection ended, or there was none to be had.
    Disconnected {
        relay: String,
        /// For the log, so without anything that was received.
        why: &'static str,
    },
    /// The device has a network or not. Also when it has got another one.
    Network(bool),
    /// The app is on screen or not.
    Visible(bool),
    /// The app is about to be stopped until it wakes up.
    Sleep,
    Woke,
    /// Contacts and groups as another device of this account has them, also the deleted
    /// ones. Absence says nothing. Groups that belong together come together.
    Learned {
        contacts: Vec<Entry<Contact>>,
        groups: Vec<Entry<Group>>,
    },
    /// The list of relays, as it is published.
    RelayList(String),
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
        /// The id of the message it answers.
        reply_to: Option<String>,
    },
    /// "Try again" on a message that has failed.
    Retry {
        id: String,
    },
    /// Changes an own text.
    Edit {
        id: String,
        text: String,
    },
    /// Puts a reaction on a message, or takes the own one off.
    React {
        id: String,
        emoji: String,
        on: bool,
    },
    /// This chat is on screen now, and no other. Gives its newest messages.
    Open {
        chat: String,
    },
    /// No chat can be seen: back in the list, or the app is hidden.
    Leave,
    MarkRead {
        chat: String,
    },
    History {
        chat: String,
        page: Page,
    },
    Search(Search),
    /// "Show when I read, work and am online" (REL-075), so far for "read".
    ShowActivity(bool),
    /// A person by the address that was typed, pasted or scanned.
    AddContact {
        address: String,
        /// Empty: call them as they call themselves.
        name: String,
        role: Option<Role>,
        muted: bool,
    },
    /// Also blocks them.
    DeleteContact {
        id: String,
    },
    /// Of a contact or a group.
    Rename {
        chat: String,
        name: String,
    },
    /// The history only. For a group see [`Command::LeaveGroup`].
    DeleteChat {
        chat: String,
    },
    /// Some messages of one chat.
    DeleteMessages {
        ids: Vec<String>,
        for_everyone: bool,
    },
    NewGroup {
        name: String,
        members: Vec<String>,
    },
    NewTask {
        contact: String,
    },
    AddMembers {
        group: String,
        members: Vec<String>,
    },
    RemoveMember {
        group: String,
        member: String,
    },
    MakeAdmin {
        group: String,
        member: String,
    },
    /// Not for the admin.
    LeaveGroup {
        group: String,
    },
    /// For everyone, by the admin.
    DeleteGroup {
        group: String,
    },
    Mark {
        chat: String,
        mark: Mark,
    },
    /// Every relay and how it is. To be asked again while someone looks.
    Relays,
}

/// What a screen has to show. Never holds a secret.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// The whole list, as this device knows it: first what is pinned, and the newest on
    /// top.
    Chats(Vec<Chat>),
    /// A new row, or what has become of one.
    Chat(Chat),
    /// Everything in this chat is read: its number goes.
    Read {
        chat: String,
    },
    /// An own message, or any message in the open chat: new, or what has become of
    /// one that is on screen.
    Message(Message),
    /// Everyone who is a contact or in a group with us.
    People(Vec<Person>),
    /// The person made this chat: go there.
    Added {
        chat: String,
    },
    /// This chat is not there any more. Say so if the admin of the group did it.
    Gone {
        chat: String,
        by_admin: bool,
    },
    /// These messages are not there any more.
    Deleted {
        ids: Vec<String>,
    },
    /// This message was not saved: take it away and say so.
    NotSent {
        id: String,
    },
    /// Oldest first.
    History {
        chat: String,
        messages: Vec<Message>,
        /// The times of the oldest and the newest message that is stored.
        span: Option<(i64, i64)>,
        /// The message to go to, for [`Page::Around`].
        at: Option<String>,
    },
    /// The answer to the last search only: how many there are, and the next of them,
    /// newest first.
    Found {
        count: i64,
        messages: Vec<Message>,
    },
    /// What the search box says.
    Network(Network),
    Relays(Vec<RelayRow>),
    /// A line for the log: no message, name, key or full address.
    Log(String),
    /// Nothing is stored any more, so the app has to start again.
    Stopped,
    /// Something the person asked for did not work.
    Failed(String),
}

impl Command {
    /// The contact or group it is about, if it cannot be done while that is being saved.
    fn about(&self) -> Option<&str> {
        match self {
            Self::Send { chat, .. }
            | Self::Rename { chat, .. }
            | Self::DeleteChat { chat }
            | Self::Mark { chat, .. } => Some(chat),
            Self::DeleteContact { id } => Some(id),
            Self::AddMembers { group, .. }
            | Self::RemoveMember { group, .. }
            | Self::MakeAdmin { group, .. }
            | Self::LeaveGroup { group }
            | Self::DeleteGroup { group } => Some(group),
            _ => None,
        }
    }
}

/// What to do when the store has answered.
enum After {
    Start,
    Message(messages::After),
    Kept(Write),
    Contact(Box<people::After>),
    Delete(deletes::After),
    /// What new members will see of this group was looked up.
    Adding(String, Vec<String>, groups::How),
    Room(Box<groups::After>),
    /// What there is for a new member was looked up: the number of the packet, and the packet.
    Older(u64, Packet),
    Marked(String),
}

/// Something that waits until a contact or group is saved.
enum Held {
    Command(Command),
    Act(String, Act),
    Envelope(Box<Event>, Rumor),
}

/// What to do when a [`Write`] is done.
enum Then {
    Nothing,
    /// A relay has this now. The other device did not confirm it yet if the first
    /// statement returned a row.
    Repeat(Packet),
    /// The message it is for was looked up.
    Tick(receiving::Tick),
    /// These envelopes could not be read before. Those of one chat, or all.
    Open(Option<String>),
    Profile,
    /// What waits about a message that is here now.
    Back,
    /// The ids of messages that are gone. Who deleted them did not know these members of this
    /// group.
    Deleted(String, Vec<nostr::PublicKey>),
    Room(Box<groups::After>),
}

/// A write of something that nobody will tell us again. It is repeated until the
/// store has done it.
struct Write {
    /// What it is about. There is one write at a time with a name, and of two that
    /// wait the later one stays, because it has all that the earlier one had:
    /// - an envelope: `in_hand` lets no second one come this far;
    /// - `<id> <reader>` and `<id> failed`: the same statements every time;
    /// - `older <chat> <reader>`: a second one comes only if they were added again, or a
    ///   read crossed the first. What the first was about is gone then, or is found again;
    /// - `read <chat>`: made from all that is unread in the store, and an earlier
    ///   write that is not done left its messages unread there;
    /// - `unread` and `unread <chat>`: a second one while one is not done begins at the start;
    /// - `profile <id>`: of one event;
    /// - `withdrawn <id>`: each packet is withdrawn once;
    /// - `relay <address>` and a list of relays: the whole of what is known now.
    name: String,
    /// Ends as [`Core::show`] wants it, if there is something to show or send.
    batch: Vec<Statement>,
    /// To send, if the batch saved them.
    packets: Vec<Packet>,
    then: Then,
    attempts: u32,
    next_at: u64,
}

impl Write {
    fn new(name: String, batch: Vec<Statement>) -> Self {
        Self {
            name,
            batch,
            packets: Vec::new(),
            then: Then::Nothing,
            attempts: 0,
            next_at: 0,
        }
    }
}

pub struct Core {
    keys: Keys,
    relays: Relays,
    /// Opens the envelopes of today's app.
    v2: V2Context,
    people: People,
    /// The groups and tasks, also those that are gone.
    rooms: BTreeMap<String, Room>,
    /// The contacts and groups that are being saved. One thing at a time happens to each
    /// of them, so what is in memory is always what the next change is made from. All else
    /// that is about them waits in `held`, by their ids.
    changing: BTreeSet<String>,
    held: Vec<(String, Held)>,
    /// What phantoms asked for since the start.
    requests: BTreeSet<String>,
    /// The chat on screen.
    open: Option<String>,
    /// Whether read receipts may go out.
    shows_activity: bool,
    /// The first start on this device.
    began: u64,
    /// The time for everything that waits, in milliseconds. Unlike the clock it
    /// never goes back; `behind` is how far the clock is behind it.
    now: u64,
    behind: u64,
    /// When the last own message was written: the next one is later.
    last_written: u64,
    /// The envelopes that are being handled, by id.
    in_hand: BTreeSet<String>,
    /// Opened envelopes for chats that are not on screen. They have time.
    later: VecDeque<(Box<Event>, Rumor)>,
    /// Open the envelopes in `unread` with a higher number than this again: those that
    /// wait for one chat, or all.
    again: BTreeMap<Option<String>, i64>,
    /// How many searches there were.
    searches: u64,
    waiting: BTreeMap<u64, After>,
    /// The names of the writes the store has now, each with the one to do next.
    writing: BTreeMap<String, Option<Write>>,
    /// Writes that failed, by name.
    failed: BTreeMap<String, Write>,
    tickets: u64,
    started: bool,
    /// What came in before the store was read.
    early: Vec<Input>,
    changes: Vec<Change>,
}

impl Core {
    /// `keys` come from the keychain. Dropping the core forgets them.
    /// `None` when no address is that of a secure relay.
    pub fn new(keys: Keys, relays: &[&str]) -> Option<Self> {
        Some(Self {
            relays: Relays::new(&keys, relays)?,
            v2: V2Context::new(keys.clone()),
            keys,
            people: People::default(),
            rooms: BTreeMap::new(),
            changing: BTreeSet::new(),
            held: Vec::new(),
            requests: BTreeSet::new(),
            open: None,
            shows_activity: true,
            began: 0,
            now: 0,
            behind: 0,
            last_written: 0,
            in_hand: BTreeSet::new(),
            later: VecDeque::new(),
            again: BTreeMap::new(),
            searches: 0,
            waiting: BTreeMap::new(),
            writing: BTreeMap::new(),
            failed: BTreeMap::new(),
            tickets: 0,
            started: false,
            early: Vec::new(),
            changes: Vec::new(),
        })
    }

    /// Takes in one thing that happened and returns what to show for it. Never
    /// waits, and does a small piece of work at most.
    pub fn handle(&mut self, input: Input, out: &mut Outside) -> Vec<Change> {
        self.look_at_the_clock(out);
        self.happened(input, out);
        if self.started {
            self.relays.settle(&self.in_hand, self.now, out);
            self.read_again(out);
        }
        for (name, batch) in std::mem::take(&mut self.relays.saves) {
            self.keep(Write::new(name, batch), out);
        }
        self.changes.append(&mut self.relays.changes);
        std::mem::take(&mut self.changes)
    }

    fn look_at_the_clock(&mut self, out: &Outside) {
        let clock = out.clock.now_ms();
        let back = self.now.saturating_sub(clock + self.behind);
        self.behind += back;
        self.now = clock + self.behind;
        // Less is a clock that is being put right, which happens all the time.
        if back > 1_000 {
            self.relays.clock_went_back(back, self.now);
            for write in self.failed.values_mut() {
                write.next_at = self.now;
            }
        }
    }

    fn happened(&mut self, input: Input, out: &mut Outside) {
        let now = self.now;
        match input {
            Input::Start => self.start(out),
            Input::Stored { ticket, answer } => match self.waiting.remove(&ticket) {
                Some(After::Start) => self.read(answer, out),
                Some(After::Message(after)) => self.message_stored(after, answer, out),
                Some(After::Kept(write)) => self.written(write, answer, out),
                Some(After::Contact(after)) => self.contact_saved(*after, answer, out),
                Some(After::Delete(after)) => self.delete_stored(after, answer, out),
                Some(After::Adding(group, members, how)) => {
                    self.add_with_history((group, members, how), answer, out);
                }
                Some(After::Room(after)) => self.room_saved(*after, answer, out),
                Some(After::Older(number, packet)) => {
                    self.older_found((number, packet), answer, out);
                }
                Some(After::Marked(chat)) => self.marked(chat, answer, out),
                None => {}
            },
            input if !self.started => self.early.push(input),
            Input::Command(command) => self.command(command, out),
            Input::Connected { relay } => self.relays.connected(&relay, now, out),
            Input::Disconnected { relay, why } => self.relays.lost(&relay, why, now),
            Input::Network(online) => self.relays.network(online, now, out),
            Input::Visible(visible) => self.relays.visible(visible, now),
            Input::Sleep => self.relays.sleep(now, out),
            Input::Woke => self.relays.woke(now, out),
            Input::Learned { contacts, groups } => {
                for entry in contacts {
                    self.learn_contact(entry, out);
                }
                self.learn_groups(groups, out);
            }
            Input::RelayList(text) => self.relays.new_list(&text, out),
            Input::Heard { relay, text } => {
                let heard = self.relays.heard(&relay, &text, now, out);
                for packet in heard.confirmed {
                    self.confirmed(packet, out);
                }
                match heard.event {
                    Some(event) if event.kind == nostr::Kind::Metadata => self.profile(&event, out),
                    Some(event) => self.envelope(event, out),
                    None => {}
                }
            }
            Input::Wake => {
                self.write_again(out);
                for packet in self.relays.wake(now, out) {
                    self.gave_up(&packet, out);
                }
                self.read_older(out);
                let some = self.later.len().min(relays::AT_ONCE);
                for (event, rumor) in self.later.drain(..some).collect::<Vec<_>>() {
                    self.take_in(event, rumor, out);
                }
            }
        }
    }

    fn command(&mut self, command: Command, out: &mut Outside) {
        if let Some(chat) = command.about().filter(|chat| self.changing.contains(*chat)) {
            return self.held.push((chat.into(), Held::Command(command)));
        }
        match command {
            Command::Send {
                chat,
                text,
                reply_to,
            } => self.send(chat, text, reply_to, out),
            Command::Retry { id } => self.act(id, Act::Retry, out),
            Command::Edit { id, text } => self.act(id, Act::Edit(text), out),
            Command::React { id, emoji, on } => self.act(id, Act::React { emoji, on }, out),
            Command::Open { chat } => {
                self.open = Some(chat.clone());
                self.history(chat.clone(), None, out);
                self.read_chat(chat.clone(), false, out);
                // A group says itself whether it is marked.
                let room = self.rooms.get(&chat);
                if room.is_none_or(|room| room.number("unreadMarkAt") > 0) {
                    let mark = Mark::Unread(false);
                    self.command(Command::Mark { chat, mark }, out);
                }
            }
            Command::Leave => self.open = None,
            Command::MarkRead { chat } => self.read_chat(chat, true, out),
            Command::History { chat, page } => self.history(chat, Some(page), out),
            Command::Search(search) => self.search(search, out),
            Command::ShowActivity(on) => self.show_activity(on, out),
            Command::AddContact {
                address,
                name,
                role,
                muted,
            } => self.add_contact(&address, &name, role, muted, out),
            Command::DeleteContact { id } => self.delete_contact(&id, out),
            Command::Rename { chat, name } if self.rooms.contains_key(&chat) => {
                self.rename_group(&chat, &name, (false, How::Asked), out);
            }
            Command::Rename { chat, name } => self.rename_contact(&chat, &name, out),
            Command::DeleteChat { chat } => self.delete_chat(chat, out),
            Command::DeleteMessages { ids, for_everyone } => {
                self.delete_messages(ids, for_everyone, out);
            }
            Command::NewGroup { name, members } => self.new_group(&name, &members, false, out),
            Command::NewTask { contact } => self.new_group("", &[contact], true, out),
            Command::AddMembers { group, members } => {
                self.add_members(&group, members, How::Asked, out);
            }
            Command::RemoveMember { group, member } => {
                self.remove_member(&group, &member, How::Asked, out);
            }
            Command::MakeAdmin { group, member } => self.make_admin(&group, &member, out),
            Command::LeaveGroup { group } => self.end_group(&group, false, out),
            Command::DeleteGroup { group } => self.end_group(&group, true, out),
            Command::Mark { chat, mark } => self.mark(chat, mark, out),
            Command::Relays => self.changes.push(self.relays.rows()),
        }
    }

    /// The contact or group is saved, or is not: now comes what waited for that.
    fn free(&mut self, id: &str, out: &mut Outside) {
        self.changing.remove(id);
        let held = std::mem::take(&mut self.held).into_iter();
        let (now, later): (Vec<_>, _) = held.partition(|(about, _)| about == id);
        self.held = later;
        for (_, held) in now {
            match held {
                Held::Command(command) => self.command(command, out),
                Held::Act(id, act) => self.act(id, act, out),
                Held::Envelope(event, rumor) => self.later.push_back((event, rumor)),
            }
        }
    }

    /// When to call with [`Input::Wake`]. Ask again after every input. A time that
    /// has passed means "as soon as nothing else is waiting".
    pub fn next_wake(&self) -> Option<u64> {
        let writes = self.failed.values().map(|write| write.next_at);
        let later = self.later.front().map(|_| 0);
        let relays = self.relays.next_wake().filter(|_| self.started);
        let next = writes.chain(relays).chain(later).min()?;
        Some(next.saturating_sub(self.behind))
    }

    fn submit(&mut self, batch: Vec<Statement>, after: After, out: &mut Outside) {
        self.tickets += 1;
        self.waiting.insert(self.tickets, after);
        out.store.submit(self.tickets, batch);
    }

    /// Submits a write that must not get lost when the store fails. While another
    /// with its name is not done, it waits for that one, and no longer than that one.
    fn keep(&mut self, mut write: Write, out: &mut Outside) {
        if let Some(failed) = self.failed.get_mut(&write.name) {
            (write.attempts, write.next_at) = (failed.attempts, failed.next_at);
            *failed = write;
        } else if let Some(next) = self.writing.get_mut(&write.name) {
            *next = Some(write);
        } else {
            self.writing.insert(write.name.clone(), None);
            self.submit(write.batch.clone(), After::Kept(write), out);
        }
    }

    fn written(&mut self, write: Write, answer: Answer, out: &mut Outside) {
        let next = self.writing.remove(&write.name).flatten();
        match answer {
            Ok(rows) => {
                if let Then::Tick(tick) = write.then {
                    return self.tick_found(write.name, tick, &rows[0], out);
                }
                self.in_hand.remove(&write.name);
                if let Then::Room(after) = write.then {
                    return self.room_saved(*after, Ok(rows), out);
                }
                let did = self.show(&rows, write.packets, out);
                match write.then {
                    Then::Repeat(packet) if did => {
                        self.relays.add(vec![packet.repeat(self.now)], self.now);
                    }
                    Then::Back => self.relays.read_packets(&rows[1], self.now),
                    Then::Open(chat) => self.open_again(chat, &rows[0], out),
                    Then::Profile => self.profile_saved(&rows[0]),
                    Then::Deleted(chat, missed) => {
                        self.messages_gone(&rows[0]);
                        self.pass_delete(&chat, &missed, &rows[0], out);
                    }
                    _ => {}
                }
                if let Some(next) = next {
                    self.keep(next, out);
                }
            }
            Err(_) => {
                let failed = Write {
                    next_at: self.now + relays::wait_ms(write.attempts),
                    attempts: write.attempts + 1,
                    ..next.unwrap_or(write)
                };
                self.failed.insert(failed.name.clone(), failed);
            }
        }
    }

    fn write_again(&mut self, out: &mut Outside) {
        let due = self
            .failed
            .values()
            .filter(|write| write.next_at <= self.now);
        let names = due.take(relays::AT_ONCE).map(|write| write.name.clone());
        for name in names.collect::<Vec<_>>() {
            if let Some(write) = self.failed.remove(&name) {
                self.keep(write, out);
            }
        }
    }

    fn start(&mut self, out: &mut Outside) {
        if self.started {
            return;
        }
        let mut device = [0; 16];
        out.random.fill_bytes(&mut device);
        let mut batch = vec![
            store::open_account(&self.keys.public_key().to_hex(), device, out.clock.now_ms()),
            store::account(),
            relays::without_receipts(),
            // The app stopped while a secret was on its way, and nobody has it now.
            Statement::new(
                "UPDATE message SET state = -1 WHERE state = 0
                     AND NOT EXISTS (SELECT 1 FROM outgoing WHERE outgoing.id = message.id)",
                [],
            ),
        ];
        batch.extend(deletes::repair());
        batch.push(messages::chats());
        batch.extend(people::stored());
        batch.push(room::stored());
        batch.extend(self.relays.stored());
        batch.push(history::waiting());
        batch.extend(deletes::forget_outside(out.clock.now_ms()));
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
        self.shows_activity = rows[1][0].integer(1) != Ok(0);
        self.began = rows[1][0].integer(2).unwrap_or_default() as u64;
        self.changes.push(messages::chat_list(&rows[6]));
        self.people.read(&rows[7], &rows[8]);
        self.read_rooms(&rows[9]);
        self.people_changed(out);
        self.read_waiting(None);
        self.relays.read(&rows[10..], self.now);
        self.older_waits(&rows[13]);
        for input in std::mem::take(&mut self.early) {
            self.happened(input, out);
        }
    }
}
