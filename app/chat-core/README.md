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
- **Contacts, groups, tasks, deletes** (4): the section "People and groups". **Own devices** (5): a file of its own. It hands
  the entries it got in with `Input::Learned`, and fills `read_position.elsewhere`: new messages up to that position are
  not unread. To send, it finds every entry ready in `contact`, `group_chat` and `catalog`. Three things are left for it to do or decide:
  - "Delete for me" of a message does not reach the own other devices yet.
  - A direct chat cannot be archived: the records of today's app have no place for it.
  - A contact learned from another device has no row in the list until somebody writes, so it cannot be muted or pinned before that.
    What does the list show then?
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

## People and groups

| File | |
|---|---|
| `people.rs` | contacts, what people say about themselves (profiles), what everyone is called |
| `groups.rs` | what a person does with a group or task, and how it is saved with all that follows from it |
| `group_news.rs` | what comes in about a group, and groups from another device of this account |
| `room.rs` | what a group is, worked out from its changes |
| `proofs.rs` | the signatures that say who is admin |
| `history.rs` | what a new member gets to see |
| `requests.rs` | what a phantom may ask |
| `marks.rs` | archive, pin, "marked as unread", mute |
| `deletes.rs` | how chats and messages go |

**One thing at a time.** While a contact or group is being saved, its id is in `Core::changing`, and everything else about it
(a command, an envelope) waits in `Core::held` until the store has answered: `Core::free`. So what is in memory is always what the
next change starts from, and a press sees what the press before it did. A change to one of them must put its id there and
end in `free`, also when it fails.

**Who may write** is decided in `Core::take_in`, and for groups in `Core::take_in_group` (MSG-046, GRP-013). Besides that, triggers
in the schema look again at the moment of writing: for a write that failed before a delete and is repeated after it, and for a second window.

| Table | Takes only |
|---|---|
| `message`, `reaction`, `early` | what is for a live contact or group; a tick also from a member |
| `message` in a group | not what somebody wrote while they were not in the group, and no older message that somebody sent on who was not admin then: that goes into `outside` |
| `outside` | that, unless it is from a deleted contact |
| `unconfirmed` | who is or was in the group |
| `profile` | live contacts and members of live groups. When somebody is neither any more, it goes (`contact_written`, `group_written`) |

`People` has the same profiles in memory, and `Core::people_changed` takes out the same ones. An envelope that waits in `unread` may be
written after its sender was deleted; so after a delete all of those are looked at again, and `Core::take_in` throws away what a deleted contact sent. What stays is a change
to a shared group that waits: they may be its admin by then.

**A group is the sum of its changes.** `group_chat.facts` has every change that counted, by whom and when, in the form in which it is
sent. `Facts` goes through them by date, whatever order they came in, and knows at each moment who was admin: so all members end
up with the same group, and a change from someone who was not admin at that moment does not count. The entry is made from that.

- A removal wins over an addition in the same second (DEL-065). So when this app invites someone again, it dates that a second later.
- **Who went, and may come back.** What somebody wrote counts if they were in the group at that time, and not by when we hear of it (DEL-065,
  GRP-045). News can come late, so with every change to a group `groups::sort_out` moves messages: what now counts as written outside goes from
  `message` to `outside`, and what does count goes back, as read or unread as it was. `group_chat.absent` has the times for it. So nothing in
  `outside` is ever shown, counted, found in a search or sent to a new member.
  - What is kept: the text with its writer and time, in the same file as all messages.
  - How long: until 30 days after the next start of the app. It goes at once with the group, with the contact who wrote it, and when the message is deleted.
  - How much: 1,000,000 characters of each person in each group, where a message counts as 200 more than its text. The newest stay.
  - What waits to be sent about it, such as the message itself, an edit, a reaction or a receipt, stays in `outgoing` and is not sent: `relays::outgoing` leaves it out, also at a start.
    When the message comes back, the same batch hands it to `Relays` again, for who did not get it yet. So it goes out by itself and not by "try again": the store has
    all that is needed, and the person never saw that it was stopped. Only what had failed before comes back as failed. When the message goes for good, a trigger takes the rows.
    A delete for everyone is about no message in there, and always goes out: others may have what it deletes.
  - **What waits for somebody who went stays too**, for 30 days after a start: they may turn out to have been there (`outgoing`, `older`, `unconfirmed`, and their ticks in `early`). `kept_since` is the
    first start at which it could not go, and is cleared when it can, so each time out gets its own 30 days. It is
    only not sent and not counted. `awaits` and `older_ready` have it without them, and when they come back the batch hands over what waits, as above.
  - Ticks go when a message goes, and an edit stays in the text. A reaction stays where it is. The last ten of one person with one emoji are kept, and
    the last one counts that was made while they were a member.
- **Older messages for a new member** (GRP-043) wait without their text: `older` says who still has to get which message. `Core::read_older` reads the text when an
  attempt is due, and sends it in the step in which the store answers. So what was edited goes out as it is then, and what was deleted or is out of sight does not go out.
  What comes back does, also when the others are out. Triggers take the rows when the message or the group goes for good. `Relays` has one
  packet for each new member and group; a relay that has one envelope makes room for the next. It never sends an old copy again: after a sign-in it reads again.
  The view `older_ready` has those that can go now: not what is out of sight, and not an own message that failed, which goes when somebody has it. `views`, at the end of every
  batch that changes a message, looks there, so whatever makes one ready also sends it. If no relay takes them, they do not fail: while the app is visible there is, after ten attempts,
  one each hour and one when a relay connects. What is too large for any envelope (only from somebody else's program, see "Known limits") stays until it is edited to a shorter one. Taken out of `older` is, at a start, what is neither in `message` nor in `outside` any more.
  A yes counts only for what was in that envelope: each note has a number (`older.number`) that is never used again, and what changes or is deleted while the text is on its way gets a new note, if that did not name the new member.
- **What a member missed** because its writer, or the admin, did not know then that they are a member goes the same way, by `older`. The tags of a message say who got it (`messages::named`; of a change by today's app nobody knows): `Core::note_behind`
  notes the others when it comes in, and also who got it and was invited again after that: their app has thrown it away. That may also be another device of our own (`Room::may_miss`). `Core::note_given` does that for what an earlier admin sent on, but not for the one it came from. So nothing goes round, among however many: with the date of now only the admin gives, and everybody else only to the admin (`Room::can_only`). A way round would pass through the admin and back to the admin, and who has it from the admin does not give it back. An earlier admin may get a message only after handing over, and may not send it on then. So whoever becomes admin gives the last part again to all who were invited, up to four envelopes of 77 KB for each of them at a hand-over, and also all that they noted as missed while another one was admin: such a note gets the date of now. Who has a message sees nothing of it. A note that cannot go out is kept for 30 days after the next start. The one who became admin gets such a late message from who made them that (`Room::can_only`), as of when that was still the admin. `State::behind` finds those who turn out to have been members, or back, when something was written. The admin also notes what was written before somebody was added and comes in after that, as long as it is among the newest 400
  messages and 32 KB of then (GRP-043). `history::counts` says for both which messages take part in that: not one that failed and nobody has, until it goes out, and not one by
  somebody who was out when the new member came. Who was invited again after losing the group gets what would fit in either of the two invitations. A new device of the admin finds old messages on the relays that another one dealt with long ago: so of what is from before its own first start (`account.began`) it notes only the last 24 hours.
  Every member notes it, because they may turn out to be admin, and only who was admin at that time sends it. A delete for everyone that somebody missed is noted there too (`history::note_deletes`), and `deletes_ready` says which of them can go. `deleted.told` keeps for 30 days who was told, so who turns out later to be a member is noted too. They are in that list when it has gone out to them, so each gets it once. Who was not told is noted also if they came after the delete: who invited them may not have known of it. Only whom we invited ourselves, knowing it, is not. The same goes for what we deleted for everyone ourselves.
- **Who leaves a group** while no relay takes anything still gives all that (`Core::leave_behind`): what `older_ready` and `deletes_ready` have at that moment goes into `outgoing` with the leaving, in one step. After that nobody else could give it.
  Nothing that can be read stays of a group that we left. So these are whole envelopes, each for one person, which `Packet::sealed` sends as they are. The key that closed the envelope is never stored, so this device cannot open it either. What was deleted before is not in them, and an edited text only
  with its new words. They are as large as what `older` sends at any other time. Who was offline asks a relay only for the dates of the last 50 hours. So the same envelope is signed at once for 31 dates, one for each day, before its key is gone: one content, and for each date an id and a signature (about 7 KB for all). An attempt takes the last date that is not after now.
  They go when a relay has one of them, or at the first start that is more than a day after the last date, so after a month, or with everything else at Log out, Reset Local Data and Delete Account (DEL-101, DEL-102): they are in the same file. An envelope for our own other devices is never kept so, because our key opens it.
  Who deletes a group for everyone gives nothing, because nobody has the group any more, and who is taken out gives nothing either, because then the one who did that is there and has the conversation.
- **Older messages and deletes by the admin** count if they are from who was admin at the time of sending (GRP-044, DEL-082), also when we hear of a
  hand-over later. `message.given_by` and `given_at` say who sent an older message on, and `group_chat.admins` who was admin when. If it is sent on again, those two change, so it outlasts an older removal that we hear last. The words change too, unless they say that they are older, and if another admin sends it, only if they say that they were edited later. The
  other copy stays in `outside`, one for each time that somebody sent it (the last ten of each): whoever sent the later one may turn out not to have been admin then, and then the other copy counts. So a copy that counts is never lost to one that does not. After an edit that counts, each of them gets the new words at once (`sending::no_old_words`). `sort_out` takes those back one after the other, as if they came in again, so it is the same rule in sight and out of sight. It moves
  such messages in the same way, and its limit counts them for who sent them on. If we do not know a writer yet, the others are taken in and the
  envelope waits in `unread` too. What the writer sends directly takes the place of such a one, in either
  table. An older message says when it was edited, so the
  edit is there for the writer's own copy too, if that is from before we were invited and no edit by the writer is here (`message_first_hand` puts it in `early` in that moment). An edit or a tick for such a one is carried out and also stays in `early`, for the writer's own copy: so an edit by the writer survives, and a false
  text does not. Reactions and answers hang on the id and stay. The own copy counts as read if the same text, or one that its writer had changed, was there. A delete by
  somebody who was not admin then, as far as we know, waits in `early` and is carried out when that changes.
- When we leave, are removed, or the group is deleted, the changes go and only their date stays, in `facts.gone`. A change that is not later
  than that second is old, and a message that is not later than that millisecond. An invitation that is later brings the group back, whatever came first: what waits for the group is opened again when it goes, and
  messages from after that second go into `outside`, where they count again with the invitation (DEL-061). The earlier conversation comes from the admin again, as for any new member: what counts
  against the record of the chat is when it was sent on, and not when it was written (GRP-043). It may come before we hear of the removal, and bring what we have from the writer already. Then that copy gets
  the date (`given_at`), so it outlasts the removal.
- **Who is admin is proven by signatures** (`proofs.rs`, GRP-046, GRP-047). The key in the group's id says who the first one was. Each hand-over and each leaving has an event, signed by who
  does it (kind 78, never sent by itself), and an invitation has those that made somebody admin. The form is in `../behaviour/sync-format.md`.
  - Each names the one before it, so a hand-over that comes before the one it follows waits, and no date can put another one in its place. Whoever knows one keeps to it (`proofs::is_taken`).
    Who is invited reads from them who was admin before, and until when. That may be themselves, if they were out since: then it is for them to tell what comes in for that time.
  - What is signed wins from what is only said: a change with an older date that would end the group, or take out who handed it over or got it, counts for nothing (`Facts::is_denied`). A leaving by the admin says the same of the one it names as the next. Who had handed over before they left names somebody too, but that says nothing.
  - Who leaves as admin in an older app signs nothing. The member with the lowest key becomes admin, and there is no proof of that. Who is not in the group believes the one who invites them,
    if that is a contact (`State::is_said`). What the group is then goes, as if it had never been, when somebody invites them who can prove that they are admin (`State::gives_way`). `Facts::said_gone`
    keeps the end of such a group, so it does not keep the real one out. Who is a member goes by what they know.
  - Who hears of a hand-over only from the list of a later admin takes it from the date in its signature (`Facts::unheard`), not from that of the list. So what the new admin changed in between counts, and what somebody else changed then does not.
  - What an admin deleted only by that right has their key in `deleted.by`. If they turn out not to have been admin, the message can come again.
- **Someone who changes a group may not know all its members yet** (GRP-046). The app of who was admin at that time tells the others.
  - `Core::pass_on`: a change that came in now. It goes to all whom its writer did not name, and to those we invited after it and so without it, also after we handed the group over.
    Any other change by another own device is that device's to tell.
  - `State::tells`: who leaves may not know the newest admin. Then the last admin whom they told passes it on. The later admins believe that one only for the time
    in which they were admin, so it is dated at the end of that time, and `asOf` has the real date.
    Who it says has left is out of the list as of the date of the news. But what they wrote counts until `asOf`, unless the later admin decided something else before that.
    An `asOf` more than a minute after the envelope was made is not believed, and then the date of the news counts. One that is ahead of this clock waits, as GRP-049 says.
  - If the admin of now passes such news on, `saidAt` has its date. So it undoes nothing that was changed after that, as if it came from the earlier admin.
  - `Core::catch_up`: what came in says that we were admin earlier than we knew, or that somebody was a member earlier. Then the changes after it that were ours to tell go to
    those who may have missed them, with their own date. `Leave.told` keeps whom the one who left has told.
  - Only news that was not here yet does this, so nothing is told again after a restart or at a later change.
  - `Core::pass_signed`: a hand-over and a leaving are signed, so every member can pass them on (`group_signed`), and it counts as if the signer had sent it. `told` in the change has who knows of it. If the admin is not
    among them, everyone who has it tells the others who were members then: nobody knows who of them will be there. Each does that once. So a leaving that the admin does not hear of costs one envelope from each
    member who was told. Otherwise only the admin does it. A member who is back keeps their place, because it says when they left, and not that they are out now.
  - `Core::pass_missed`: a name, an addition or a removal is not signed. `Facts::missed` has who may not have heard of it. Its writer tells them, and if they are not in the group any more, the admin of now does. A name from before our last invitation that who invited us did not know is for another device of ours too: that one may have had it, and have thrown it away with the group (DEL-060). As the admin we tell it ourselves.
  - `Core::invite_again`: an earlier admin who did not know it has removed somebody or deleted the group. It counts for nothing, but who heard it before the hand-over has lost the group. So the
    admin invites those again, once for each such change, and for ten of them at most: otherwise somebody who was admin could make others write for ever.
    That may also be another device of the admin, or of who deleted it: that account has handed over and is still in it. A delete from before the admin was invited again is answered too, so it waits while they are out, or do not know yet that they are the admin. If they lost the group to it themselves and are back, `Room::lost_to` still says so. The invitation has the date right after the removal that did not count, or the start of our time as admin if that is later, so it undoes nothing that was changed since.
    `Facts::answered` keeps whom it was for. If it turns out later that somebody else was there too, they are invited as well, each once for each of the ten. What we hear after that of an older change was not in that invitation, so `pass_on` tells them, as it does for anybody we invited. If it turns out that one of them had really gone before that, only they hear it (`Core::take_back`): nobody else has them in the group.
  - **A group that we deleted for everyone or left** (`Core::tell_end`): if we hear after that of somebody who was added, we did not know them and nobody else may be there who can tell them. So we do, once. If we left with another device that has today's app, there is no signature to pass on, and we say it in our own name: a plain `group_leave` with the date of then.
    A leaving may be from before that person was invited. An invitation says when each member was added last (`addedAt`), and who left after that is out (`State::ends`). A signature in the list counts as such a date too: who hands over, or gets it, was in the group then. In the same way a signature in any invitation that we hear later says that an older removal of them did not count. Without it, as from today's app, such a leaving counts for nothing: they may have been added again.
    The same goes for a second invitation. So when we are taken out of a group or leave it, the change that took each of the others out stays in `Facts::list`, the last one for each person, with their key and the date, until somebody deletes the group or they are in it again. Who was taken out was in it before that, so what they wrote then counts if they are back. Nothing else of the
    group stays. What comes in of that while we are out waits in `unread` for the invitation. A removal by who was admin then counts in the same way, and so does a name that is newer than the one in the invitation (`State::lacks`). The signatures in the invitation say who was admin then.
  - **A date of its own for what is passed on.** The admin of now cannot sign for the time before, so `pass_on` sends the news with a later date, and `asOf` says when it was changed.
    Every app compares by `asOf`. So it undoes nothing that was changed in between, also if that comes later. Today's app does not know `asOf` and goes by the later date.
  - **From when messages count** is `asOf` too, for a leaving and for an addition, whoever passes it on. A leaving ends the stay of that time and no later one (`State::left_before`): that begins
    when somebody is added again. A list in an invitation is no such addition, because its writer may not have known of the leaving, except for the one who is invited: they came in at that moment (`Facts::me`). An older addition that comes late says that they were
    there from then, and takes back neither a later addition nor a later removal. Who was added again is not told of the older removal (`catch_up`): their own device would leave. An `asOf`
    from before 2020, or from before the group was made, is damaged: then the date of the news counts. The admin also passes on a leaving that they hear of after they removed that person.
- **An old-style id** (GRP-084) has no key in it, so nobody can prove to be admin. Such a group can be read and deleted on the own
  devices, and every change to it is ignored. If its record is deleted while a live group of the same admin names it in
  `supersededGroupIds`, it was replaced and stays.
- **What a phantom asks** (GRP-070 to GRP-074) is done as the admin's own change, and answered when it is saved. Adding someone looks for the
  history first, so `Core::still_allowed` looks again after that: is the one who asked still a contact and a member, and the one to add still
  a contact? An answer that no relay has yet is taken back when the contact is deleted.
- Ticks (GRP-009): `unconfirmed` has the members who have not confirmed a message. Nothing is sent again because of it, and nobody
  tells a group that they read.

**Who names a message by its id changes nothing in another chat.** An edit, a reaction and a delete count only in the chat in which they were sent, also when they
wait: `early`, `reaction` and `deleted` have the chat in their key. A tick has no chat, and counts by who sent it: the other person, or a member who has to confirm. An id that
comes with the message itself is a hash, which is checked. An older message that the admin sends on has only the word of the admin for its id: so it takes the place of none
(trigger `message_given`), and deleting it says nothing about another chat.

**A delete** writes its record first, in the same step as the data goes: `deletes::wipe` and `deletes::delete`. Triggers on `deleted`
clear ticks, edits, reactions and what waits in `outgoing`. `Relays` has a copy of that, so a delete takes it out there with
`Relays::withdraw`: after that no relay gets it again, also not after a late sign-in. The time of a delete comes from
`Core::next_time`, so a text that is typed right after it is later and is not refused. Because it is one step, no cleanup can be
left over (DEL-024, DEL-028).

**Log out, reset, delete account**: `wipe` in `../chat-native`. It closes everything, with a time limit, removes the files and then the
key. Call it once more at the next start if it says that something did not work.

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
| for a group that we do not know, or a change that the sender may not make: what makes it right may still be on its way | the same |
| a form we do not know | the same |
| from someone who was deleted (DEL-020), or older than the end of a group (DEL-060) | into `handled` |
| dated more than three days ahead (MSG-045): this clock may be wrong | the same. It is read at the first start after the date is less far away |
| wrong signature, or damaged (MSG-043) | into `handled`: dropped for good |
| the store fails, also while it looks for the message of a tick | not "unreadable": it is repeated until it works, and the look waits for it |

`unread` holds up no look. It has the envelope and not only its id, so nothing has to be fetched
again and the relay may have forgotten it. That takes about 2.5 KB each. It is opened again, ten at a time while
nothing else is in hand, at every start and when there is a new contact; after a change to a group only what waits for that group
(`unread.chat`). What can be read then leaves the table by a trigger.

**The limit.** `unread` has at most 64 MB: about 25,000 messages. What no key opens, what is dated ahead, and what
is from someone who is no contact and no member of that group, or was removed from it, is `spare`, because anybody can send that. It has at most 8 MB of the 64, or 3,000 to 6,000 envelopes, because
opening one takes nearly a millisecond, at every start. Beyond a limit, room is made for a tenth: first all that is `spare`,
the oldest first, and then the oldest of the rest. That is lost, unless a relay still has it and a look goes
back that far. So lost are, when a stranger sent a flood: the oldest messages of a new contact,
and of a member of a group who is no contact and of whom we did not know yet that they are a member. What contacts and known members
write is not touched by a flood. Of changes to groups at most 100 wait from one sender (DEL-064).

### Two clocks

- A message in a direct chat stays in `outgoing` until the other device has confirmed it or it was repeated three times (MSG-022). So the repeats go on after a restart.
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

**These cannot be done:** nobody has what is needed to know better.

- If late news changes who was admin, the group can have another admin for a moment, because nobody can know of news that is still to come. Whom the admin added is out of it then, and comes back with the rest of the news.
- Somebody who was admin can still send a name, an addition or a removal with a date from that time. It looks the same as real news that is late. The admin of now can put it right.
  If it is an addition from before our own invitation, and that does not name them, we leave it out: they may have been removed since. Who invited us tells us if they hear of it and are still there.
  If they left with today's app, without a signature, that also goes for a hand-over and for a removal of the next admin.
- Nobody signs a leaving in today's app, so there is nothing that a third person could pass on as proven:
  - Somebody leaves with it, and is made admin by one who has not heard of it: who hears of the leaving only from that one still has them as admin, because the hand-over is signed and the leaving is not.
    The same if they have another device that goes on as the admin before it hears that they left.
  - **Who stays in the list of the newest admin:** somebody leaves with it and does not know the newest admin, and those who were admin before have left too or never hear of it: the newest admin and whom they invite
    still have them as a member until they remove them. If they have another device with this app that hears only after the leaving who was added, it tells that person. But if it knew them all the time, it is silent: it cannot see whom the old app told. To tell everybody
    once more would double the envelopes of every such leaving, and today's app would take out somebody who was added again since. The same if the newest admin had removed and added them again just before they left: what an earlier admin then says about it is from after their time.
  - Somebody leaves with it and is added again before the admin hears of the leaving: who was not told of it by themselves may still see what they wrote in between. Today's app
    would take a word of the admin about it as a new removal.
- Somebody who was admin can sign two things that do not go together: two hand-overs to different people, or that they left and a hand-over dated after it. Two devices of theirs that do not know of each other can do that without
  meaning to. Each member keeps the one they heard of first, so they may end up with different admins for good. Nobody can tell which one is true: the signatures and the dates are all by the same person. Any rule that
  chooses one could be used by somebody who was admin to take the group back or to give it away.
- Who was invited later cannot know when the group was made, or when the others came. If a wrong `asOf` of a leaving is from before that, everything that person wrote goes out of sight there. This app never sends one.
- Today's app does not say who got an edit, a delete, a name, an addition or a removal in a group. If its writer did not know a new member, that member does not hear of it, and nobody knows that.
- What a new member has got of the earlier conversation stays there when it goes out of sight for the admin later, until the new member hears the same news: that news goes to all members, and nobody can look into the device of another.

**These are choices:** they could be done, and would cost more than they give.

- A deleted text, and the old text of an edited message, is really gone at once. No hidden copy is kept, also not for the case that a later fact would give it back:
  - **The first words of an own message that no relay has yet** stay in `outgoing` when it is edited: until a relay has it, or in a direct chat until the other device has it or it was repeated three times (MSG-022). It goes out
    with them, and the edit right behind it. A delete takes them at once.
  - **An edit that waits for its message:** only the writer can say that their own words are old. If their edit came before their message, and an admin says that there was a later one, the edit waits with its words in `early`: until the message, a
    later edit by the writer or a delete comes, and at most as long as we are in the group.
  - **False words in the writer's own message:** somebody hands over, and after that sends a text from before our invitation on with words that its writer never said. If we hear that first, then get the text from its writer, and hear
    of the hand-over last, the writer's message has the false words: the right ones were thrown away as the old words of an edit. It stays so until the writer edits or deletes the message. In every other order the right words are there.
  - Somebody who was admin and does not know of the hand-over deletes a message of somebody else for everyone: who hears of the delete first has lost the
    message, and who hears of the hand-over first keeps it. It is the same with somebody who had left and was made admin by one who did not know it.
  - The same goes for a group that they delete, and for us if they remove us: the content is gone. The admin of now invites again whoever lost it. But if the admin of now has lost it on all devices, nobody can,
    and the others have a group without its admin, until they leave it. For that the name and the members of a deleted group would have to be kept.
  - An edit or a reaction by somebody who was removed, about a message that is gone with the group: when they are added again, an edit of an own message that waits goes out, and a reaction to a message of somebody else does not.
  - Someone who is removed and edits an older message of their own before they hear of it: who hears of the edit first keeps the new text, and
    who hears of the removal first keeps the old one.
- Who wrote a message does not sign it, so that nobody can prove to others what somebody wrote. So a new member has to trust the admin for the earlier conversation (GRP-043, GRP-044): the copy that
  the admin sends could be changed or made up, also in the name of the new member.
- A task gets its name from its first text (GRP-022). That is the name of the group then: it is sent, and stays, also if the message is deleted. It can be given another name.
- A message of more than 32 KB does not go to a new member, unless it is edited to a shorter one. That is the limit of GRP-043 for all of the earlier conversation together. No app lets somebody write one: both split a text after 4,096
  characters (MSG-006), and that always fits.
- A device that knows a group only from the record of the account has who is in it now, and no dates. So nothing is shown of who left before, and all of who came back. The record has the form of today's app; with dates it would
  grow with every change.
- Somebody is invited, and becomes admin after that. A message from before the invitation was not in it, because it reached the admin of then too late. That one gives it to them, even after handing over. If that one has left by then, or has
  today's app, the new admin does not get it: others may have it, but older messages count only from who was admin (GRP-044). Otherwise any member could make up what others wrote.
  Whoever else was out when it came misses it then too, also if they are no admin: only the admin could give it to them.
- Somebody writes to a member, and changes that on another device that does not know this member yet. The admin passes the change on, but who has the message from its writer does not take it: otherwise an admin could change what others wrote, at
  those who have read it. A change by the writer that names them counts, and so does a delete by the admin.
- An admin who sends on a false older message with the id of a real one in another group: the real one is missing there, until its writer sends it directly. They have to know that id. If they delete the false one, ticks for it that came before the message itself are lost, if the one who confirmed it is in that group too.
  To end that, every table would need the group beside the id of a message.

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
| `contact` | CNT-001, CNT-006, CNT-074, SYN-001, SYN-016, DEL-020 to DEL-022, DEL-040 to DEL-043 |
| `profile` | CNT-006, CNT-073, CNT-074, GRP-011, DEL-020, DEL-022 |
| `group_chat` | GRP-004, GRP-025, GRP-040 to GRP-049, GRP-061, GRP-084, DEL-060 to DEL-065, SYN-014, SYN-015 |
| `chat` | DEL-008, DEL-009, NTF-002, SYN-001, SYN-002, LST-032, LST-043 |
| `message` | MSG-002, MSG-004, MSG-031, MSG-060 to MSG-062, MSG-070, MSG-071, MSG-080, MSG-100, MSG-101, FIL-015, SRC-003 to SRC-005 |
| `outside` | DEL-065, GRP-013, GRP-044, GRP-045 |
| `unconfirmed` | GRP-009 |
| `older` | GRP-043, DEL-065, DEL-080 |
| `early` | ticks, edits and deletes that came before their message: MSG-030, MSG-034, MSG-100, DEL-081, DEL-082 |
| `reaction` | CMP-040 to CMP-046 |
| `deleted` | DEL-001 to DEL-005, DEL-010, DEL-029, DEL-041, DEL-080, DEL-082 |
| `read_position` | MSG-081, MSG-084, MSG-086, SYN-020. `chat` is the chat's own id, as in `chat.id` and `message.chat`; part 5 converts the keys of the read-state record where it reads and writes it |
| `catalog` | GRP-060, SYN-010 to SYN-012, SYN-050, SYN-052, LST-001, LST-010 |
| `outgoing` | MSG-020, MSG-021, GRP-019, DEL-044, DEL-065 |
| `handled` | MSG-041 to MSG-043, SYN-030 |
| `unread` | REL-040, MSG-043, MSG-046, GRP-042, DEL-063, DEL-064 |
| `relay` | REL-041, SEC-022 |
| `relay_list` | REL-001, REL-002 |

A chat has no column for direct, group or task. The id and the group's entry say so, and then a task
cannot stand in the wrong place (GRP-025).

To change the schema, add `2.sql` and name it in `src/store.rs`. Until the first Preview, change `1.sql`.
