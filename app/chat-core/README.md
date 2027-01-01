# The chat core

Everything the new chat app (#1283) decides, in one library for desktop, phone and browser: what to
store, send and show. The rules it follows are in `../behaviour/`.

## How it runs

`Core::handle` takes in one thing that happened and returns what to show for it. It never waits and
starts nothing by itself.

| In (`Input`) | Out |
|---|---|
| a command from a screen | changes for the screen: the return value |
| a relay connected, said something or went away | open, close, and texts for a relay: `Sockets` |
| the network, sleep, the app hidden or visible, a new list of relays | |
| the store answered a batch | batches for the store: `Store::submit` |
| the time of `next_wake` has come | the next time to wake up: `next_wake` |

The platform owns the loop: hand in what happens, show the changes, sleep until `next_wake`. Time and
random numbers come from `Clock` and `Random`. Everything that waits uses `Core::now` and not the clock:
that time never goes back, so a clock that is set back holds nothing up. The account key is a value given to `Core::new`, not a
trait: the keychain is asked once, before there is a core, and dropping the core forgets the key.

**Why this and not async code or a thread.** Everything runs in the order it came in, so a test needs
no real time and always gives the same result. A browser worker, where storage answers later, looks the
same as a computer. A stuck disk cannot hold up your own message, because nothing in here can wait for
it. The price: code that needs an answer from the store goes on in another function, named by a variant
of `After`.

**The store runs SQL that the core wrote.** A batch is done as a whole or not at all, in the order it was
submitted. So a crash never leaves half of something, and "was it deleted?" and "save it" are one step.
A platform only has to run statements; the queries exist once.

**Nothing big at once.** Messages stay in the store and are read by the page. At most 10 envelopes are
made, and 10 received ones stored, per wake-up, so that a key press gets its turn; the chat on screen goes first. What waits for a relay is saved without its
envelope, and gets a new one at every attempt (MSG-021).

## How a part plugs in

- **Messages** (2): `src/messages.rs` has the form, the storing and the reading of a message; sending, receiving,
  unread, reactions and search have a file each. A new thing to do is a `Command`, something to show is a `Change`,
  a store answer is a variant of `After`.
- **Connections** (3): `src/relays.rs` has the conversation with each relay and the list of them,
  `src/connect.rs` when there is a connection, `src/catch_up.rs` what is fetched. The sockets, the loop and
  the keychain are in `../chat-native`. The section "Connections" says more.
- **Contacts, groups, tasks, deletes** (4) and **own devices** (5): a file each, with its own `After`.
  - Who may write is decided in `Core::is_admitted`, and only there (MSG-046).
  - After every change to the contacts, run `receiving::people()` and hand the rows to `Core::read_people`: today's app writes
    in envelopes that open only with the sender's key, and what a contact is decides what `/secret` does.
    This also opens everything in `unread` again, so what a new contact wrote earlier comes in without a restart.
  - Group and control messages wait in `unread` until part 4 can read them; then the next start brings them. When
    something else than a contact makes more readable, such as an invitation to a group, set `Core::again` to `Some(0)`.
  - What `is_admitted` refuses waits in `unread` too, as `spare`. Something that is refused for good belongs in `handled`.
  - Anybody can also write an envelope that our key opens. When part 4 knows who may write, those of strangers
    must be `spare` as well, or go into `handled`: now a flood of them can push out older group messages.
  - Deleting is one row in `deleted`, plus removing the message itself. Triggers clear ticks, edits, reactions and what
    still waits in `outgoing`. `Relays` has a copy of what waits, so a delete must take it out there too, with `Relays::withdraw`:
    after that no relay gets it again, also not after a late sign-in.
  - The time of a delete comes from `Core::next_time`. Then a text that is typed right after it is later, and is not refused.
  - Part 5 fills `read_position.elsewhere`. New messages up to that position are not unread.
- **To write and send in one step**: a batch whose first statement returns a row if it did anything, then a
  `Packet::save` for each packet, then `views`. `Core::show` reads the answer: it sends what was saved and tells
  the screen. A packet is saved only if the message it is about is there.
- **The store answers later.** What was true at the press may be over by then. So a condition stands in the batch itself, or
  is looked at again when the answer comes: is the chat still on screen, is the switch still on, is it still the same connection.
- **A write that failed.** What a relay told us is written with `Core::keep`, which repeats a failed write by itself, with
  growing waits: the relay may never say it again. What a person asked for is not repeated; the screen says that it failed.
- **Two writes with one name** never run at once. The later one takes the place of one that waits, and keeps its waiting time.
  So a new kind of name is only right if the later write has everything the earlier one had; `Write::name` says why for each.
- Tests: `tests/rules/`, one file per part. `world.rs` has the relays, the clock and the devices.

## Connections

The core says when to open and close, the platform does it and reports. After `Sockets::close` it must not
report anything of that connection any more. There is one place for everything that decides about waiting,
`Relays::attempts`: the time since the last attempt, how many failed in a row, and whether other relays work.

- **What counts as our own network failing** (REL-023): three relays that fail within ten seconds, while no
  relay at all has said anything for 20 seconds. Without that second part, three dead relays beside four
  good ones would be tried every ten seconds for ever.
- **Does the relay still answer?** (REL-021) The question what is new (REL-040), every 15 seconds, is also
  that check. Two in a row without an answer, or one on a new connection, and the connection is replaced.
- **Does it keep what it took?** (REL-014) Two seconds after its yes we ask for the event by its id, but only
  for our own copy of the message. Some relays show an envelope to its reader only, and would look
  bad for the other one.
- The log is a `Change::Log`, because the core has no other way out. A line names a relay by its host.

### Where a look starts

For each relay the table `relay` has the moment `reached`. A question starts two
minutes before it, because clocks differ. It moves to the start of the question when all of the answer is
stored, never before. Fetching a lot goes in pages, newest first, and after each page the store knows
how far back it came, so a stop halfway costs one page. A page with fewer than 20 is the last one.
The next page starts at the date of the last envelope of this one.

That is not enough for the apps that put a date of up to two days back on the envelope (SEC-022): what
came in while we were away can have a date before any such moment. So a *wide* look starts 50 hours before
it: at every start of the app, and after an interruption, but not more than once an hour. The live feed has no
start date and brings such envelopes at once. So an interruption is every time without the feed: a new connection, and a
relay that ends only the feed. It counts from the moment the feed is back. After it, the wide look may come up to an
hour later, which is why it goes back two hours more than two days.

What it costs, with about 2.5 KB for an envelope (measured on the recordings), per relay:

| When | What comes again |
|---|---|
| every 15 seconds | the question and its end, about 0.3 KB, and the envelopes of the last two minutes. So one message comes about eight times |
| a new connection | the same |
| a start, and at most once an hour after an interruption | the envelopes of the last two days: with 200 a day that is 1 MB |

What is known already is not opened again; it costs one look in the store. The table is written every five
minutes at most, so a crash can make this five minutes more.

"Stored" means that its envelope is not in `Core::in_hand` any more. It is in there while it is looked up, opened, waiting
in `later` or waiting for a store that failed. An envelope from the live feed may have an older date than anything in
the look, so the moment is only written while nothing at all is in hand.

### A second that does not fit in a page

Questions to a relay know no finer step than a second. When one second fills a whole page, the next page would be the
same again. What counts is how many the relay gives, which may be only 40. Then we ask once for everything up to that second
with a larger limit: 2,000, or in the looks every 15 seconds four times what came. If something older
comes along, the whole second is in, and the look goes on from the last one that came. If not, nothing tells whether there
was more. How many came says nothing here: a relay that gives 40 to a question for 500 may give 10, or none, to one for 2,000. So:

- The second goes into `relay.full`. The moment up to which everything is in (`relay.complete`) does not pass the oldest of
  those. The store works it out from the list, so it is right after a restart too.
- The look goes on below it. Later looks ask around the seconds in `full` and do not fetch them again.
- Each look for blurred dates ends with the large question for one of them: so at every start, and at most once an hour
  after an interruption. That brings 2,000 envelopes at most.
- It has room for 100. Then the oldest goes and is not tried any more, and `complete` stays at it for good (`given_up`).
- A relay that refuses the large question, ignores it, hangs up at it or gives an empty answer is not asked again before the
  next try, and the second stays in `full`. That is also so when the relay has thrown that second away in the meantime: an empty answer does not
  tell the difference. It costs one question at each try.

**What stays impossible:** when more envelopes have one date than the relay gives at once (often 500, and we never ask
for more than 2,000, for which some relays give even less), we get the same ones every time, and no question brings the others. They only come by the live feed if
we are connected when they are sent, or from another relay. A stranger can do this on purpose, and so hide a message
of exactly that second from a device that was away. Exactly a full page looks the same as more than that, unless
the relay gives something older with it. Nothing is shown about it: `complete` is only behind.

What a stranger can make it cost: a new second that does not fit is fetched with two pages and the large question, and then not again but for the tries.
A poll has one more question for each that it passes.

### What cannot be read yet

| What | What happens |
|---|---|
| no key fits: perhaps from someone who becomes a contact later | the whole envelope goes into `unread` |
| a group or control message, or a form we do not know | the same |
| dated more than three days ahead (MSG-045): this clock may be wrong | the same. It is read at the first start after the date is less far away |
| wrong signature, or damaged (MSG-043) | into `handled`: dropped for good |
| the store fails, also while it looks for the message of a tick | not "unreadable": it is repeated until it works, and the look waits for it |

`unread` holds up no look. It has the envelope and not only its id, so nothing has to be fetched
again and the relay may have forgotten it. That takes about 2.5 KB each. It is opened again, ten at a time while
nothing else is in hand, at every start and after every `Core::read_people`. What can be read then leaves the table by a trigger.

**The limit.** `unread` has at most 64 MB: about 25,000 group messages, or four months with 200 a day. What no key opens and
what is dated ahead is `spare`, because anybody can send that. It has at most 8 MB of the 64, or 3,000 to 6,000 envelopes, because
opening one takes nearly a millisecond, at every start. Beyond a limit, room is made for a tenth: first all that is `spare`,
the oldest first, and then the oldest of the rest. That is lost, unless a relay still has it and a look goes
back that far. So lost are: the oldest messages of a new contact when a stranger sent a flood, and the oldest messages of a
group if months of them came before there was a version that can read them.

### Two clocks

- `Core::now` is for everything that waits: attempts, the repeats after 8, 20 and 45 seconds, failed writes, connections.
- The clock is for everything that is written into an envelope, a message or the store. "A day old" (MSG-020) compares
  the date of the message with the clock.

### What waits for a relay

| | a message, edit or reaction | a receipt | a repeat (MSG-022) | a secret |
|---|---|---|---|---|
| when a relay connects | due at once | due at once | keeps its own time | was refused without a connection |
| no connection: offline, relays put aside, in the background | no attempt; the count starts again | the same | waits | it never goes out |
| in the background | connects, and stays connected until a relay has it | goes out in a look, which waits 10 seconds for the answer at most | goes out in a look, which does not wait | as a message |

`Relays::count_losses` notices that the last connection has gone, whatever ended it, and is the only place that does. A
secret goes out in the moment its placeholder is stored, if no such loss came in between, and only to relays that get
messages now (REL-014). `Relays::withdraw` is the only place where something is taken back.

A message that has failed is not in memory any more; only "try again" brings it back. Going to sleep closes everything at once.

## Known limits

- After a restart, a message that a relay took is not sent again when the other device never confirmed it (MSG-022).

## Search

It reads every text with `LIKE`. SQLite's full text index (FTS5, trigram) was tried with 100,000 messages: it cannot find
a word of two characters, which most Chinese words are, it took 14 seconds to build and made the file three times
as large. Reading everything takes 0.04 to 0.1 seconds. SQLite knows small and capital letters only for A to Z, so
`message.folded` has the text in small letters where that matters.

## What is stored

One SQLite file per account: `schema/1.sql`. Contacts and groups keep their sync entry as it is on the
relay, so a field we do not know survives, and a deleted one stays as a deleted entry.

| Table | For |
|---|---|
| `account` | whose file it is (SYN-048), this device's place in the catalog (SYN-047), the switch of REL-075 |
| `contact` | CNT-006, CNT-074, SYN-001, SYN-016, DEL-020 to DEL-022, DEL-040 to DEL-043 |
| `group_chat` | GRP-004, GRP-025, GRP-040, GRP-084, DEL-060 to DEL-065, SYN-014, SYN-015 |
| `chat` | DEL-008, DEL-009, SYN-001, SYN-002, LST-032, LST-043 |
| `message` | MSG-002, MSG-004, MSG-031, MSG-060 to MSG-062, MSG-070, MSG-071, MSG-080, MSG-100, MSG-101, FIL-015, SRC-003 to SRC-005 |
| `early` | ticks and edits that came before their message: MSG-030, MSG-034, MSG-100 |
| `reaction` | CMP-040 to CMP-046 |
| `deleted` | DEL-001 to DEL-005, DEL-010, DEL-029, DEL-041, DEL-080, DEL-082 |
| `read_position` | MSG-081, MSG-084, MSG-086, SYN-020. `chat` is the chat's own id, as in `chat.id` and `message.chat`; part 5 converts the keys of the read-state record where it reads and writes it |
| `catalog` | SYN-010 to SYN-012, SYN-050, SYN-052, LST-001, LST-010 |
| `outgoing` | MSG-020, MSG-021, GRP-019, DEL-044 |
| `handled` | MSG-041 to MSG-043, SYN-030 |
| `unread` | REL-040, MSG-043 |
| `relay` | REL-041, SEC-022 |
| `relay_list` | REL-001, REL-002 |

A chat has no column for direct, group or task. The id and the group's entry say so, and then a task
cannot stand in the wrong place (GRP-025).

To change the schema, add `2.sql` and name it in `src/store.rs`. Until the first release, change `1.sql`.
