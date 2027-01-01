# Relays, direct connections, "online" and "is working"

Status: first draft, needs a second reader. Not yet run against the old app.
A relay is a server that keeps and passes on encrypted packets. A direct connection goes from device to device, without a relay in between.
Sending again, ticks and what happens to one message are in messages.md. Notifications while the app is closed are in the notifications part.

## The list of relays

### REL-001 One list for the app and the phantoms
The app and every phantom use the same published list. Changing that list needs no new version of the app: a running app takes over additions and removals by itself.
- Bug: two lists, kept by hand, would drift apart, and then messages do not meet.
- Test: publish a list with one relay added and one removed. The running app connects to the first and leaves the second, without losing a message.
- Sources: P6, I517, P528, Cbb24f32, T:phantomchat/relays-json

### REL-002 Starting never waits for that list
The app starts with the list it used last, or with the one that came with the app. Entries that are not secure relay addresses are ignored. A list from before an update does not win from the one in the update.
- Bug: with a dead connection the app hung before the chat list.
- Test: start with the list unreachable, empty, damaged and never answering. The app connects each time with the last good list.
- Sources: CODE, T:phantomchat/relays-json

### REL-003 A relay is only on the list if it keeps and delivers
Saying "received" is not enough. A relay must hand over the same kind of encrypted packet live and later, on a new connection. The list has at least four, so that one can fail.
- Bug: four of the seven relays said yes and threw every message away. Later two more did the same.
- Test: a check for the list sends ten packets to each relay, reads them live, and again on a new connection after some minutes. Less than all: the relay does not go on the list.
- Sources: P91, P133, P259, P530, P558, P559, I140

## Connecting

### REL-010 The app connects to every relay, one after the other
The connections start about a third of a second apart. One working relay is enough to use the app.
- Bug: opening all at once failed on a phone, and a limit of three left the app without any.
- Test: start on a slow phone network: all relays connect. Let all but one fail: sending and receiving work.
- Sources: T:phantomchat/nostr-relay-pool, T:phantomchat/relay-failover

### REL-011 One connection per relay
All parts of the app share it, and also share how long to wait after a failure. A fault in one part does not stop messages to the others.
- Bug: up to five connections to the same relay, each trying again on its own.
- Test: count connections at the relay during start, sync and a dropped network. There is never more than one per device.
- Sources: P261, I257, T:phantomchat/relay-shared-transport

### REL-012 Nothing is lost while a relay is still connecting
What you send in the first seconds goes out as soon as the connection is there. "Is working" signs are the exception: an old one has no value and is dropped.
- Bug: the first message after opening the app was gone, or gave an error.
- Test: send during the first second after a start and right after waking up. The message arrives once, and a later reader finds it on the relay.
- Old app: it waits at most 30 seconds. Direct messages have a waiting list behind that, groups do not (GRP-019).
- Sources: Cf951694, T:phantomchat/nostr-relay, T:e2e/e2e-relay-publish

### REL-013 A relay that asks who you are gets an answer
The app proves its identity to that relay only, and then repeats what was refused, both sending and reading. It repeats once, not for ever. After a new connection it proves itself again.
- Bug: such a relay said "received" and dropped the message. New messages did not come in until a restart.
- Test: use a relay that demands this. Send, receive and fetch history, then break the connection and do it again. With a relay that always refuses, there are only a few attempts.
- Sources: P131, P529, I130, T:phantomchat/nostr-relay-auth

### REL-014 "Received" from a relay is checked
After sending, the app looks whether the relay really has the message. A relay that fails five times in a row gets no messages for an hour, then longer, up to six. Reading from it goes on. One success ends it. There are always at least three relays to send to, even bad ones.
- Bug: the app kept sending to relays that threw everything away.
- Test: let one of five relays say yes and store nothing. After five messages it gets none. Let all five do it: three still get each message.
- Sources: P131, P132, T:phantomchat/relay-readback-quarantine

## When the connection breaks

### REL-020 Back from sleep, the app is connected within seconds
When you unlock the phone or open the laptop, the app replaces every connection, also those that look fine. You never have to close and open the app.
- Bug: "Reconnecting..." stayed until the app was closed. The phone had cut the connections without telling the app.
- Test: lock a phone for a minute, an hour and a night. After unlocking, a new message shows within a few seconds, every time.
- Sources: P163, I162, T:phantomchat/nostr-relay-pool

### REL-021 A dead connection that looks alive is found
In use, the app checks every 20 seconds whether a relay still answers. After two misses it connects again. After waking up or a network change one miss is enough.
- Bug: messages still came in, but "is working", reactions and deletes stopped until a restart.
- Test: block all traffic without closing the connection. Within a minute the app has a new one, and a sign and a reaction come through.
- Sources: P36, P49, T:phantomchat/nostr-relay

### REL-022 A relay that stops passing things on is asked again
If the connection stays open but the relay ends the live feed, the app asks for it again after five seconds, then less and less often, at least every five minutes.
- Bug: the "is working" sign disappeared at random.
- Test: let a relay end the feed on an open connection, with several reasons. New messages and signs come in again without a restart.
- Sources: P535, T:phantomchat/nostr-relay-auth

### REL-023 A network problem is not blamed on the relays
If three or more relays drop or fail within ten seconds, and no relay said anything for 20 seconds, your own network is the cause. None of them is put aside. When the network is back or the app is opened again, all start with a clean record.
- Bug: one short dropout put every relay aside for minutes, while all of them were fine.
- Test: switch between wifi and mobile data ten times. The app is connected again within seconds each time. Let one relay fail alone: only that one is put aside.
- Sources: P93, P96, I92, I94, I95, T:phantomchat/relay-cooldown

### REL-024 A bad relay is left alone longer and longer
First a few quick attempts, then every ten seconds, and after six failures a pause of one, two, five and at most fifteen minutes. A connection that breaks within 30 seconds does not count as a success. At most three relays pause at the same time, and the app always keeps trying some.
- Bug: a failing relay was tried 16 times a minute, all day. With longer pauses for all, the app had no relay left.
- Test: use a relay that never answers and one that accepts and hangs up at once. Count attempts for two hours: about fifteen each. With all relays down, one that returns is used within a minute.
- Sources: P104, P256, P260, I253, R:message-receive-pipeline-4, T:phantomchat/relay-cooldown, T:phantomchat/nostr-relay-backoff-escalation

### REL-025 Without a network the app waits
As long as the device says it is offline, there are no attempts, only a look every 30 seconds. When the network returns, all relays are tried once, together.
- Bug: 300 attempts a minute during a wifi failure.
- Test: go offline for half an hour: no attempts. Go online, also when the device does not report it: connected within 30 seconds, in one round.
- Sources: P212, T:phantomchat/relay-offline-gate

### REL-026 You can go on using the app while it reconnects
Typing, scrolling and switching chats stay quick, however often the connection comes and goes. Catching up runs once at a time and not again within 30 seconds.
- Bug: every change of any relay started the whole catch-up again, and the app froze.
- Test: let seven relays come and go for five minutes while you type. No key press takes longer than usual.
- Sources: P98, I97, T:phantomchat/nostr-relay-pool

### REL-027 A long night away does not block the app
Opening envelopes happens in the background. If that background part has died during sleep, the app notices within seconds and starts it again. Anything else in the background that never answers ends with an error, so the screen does not wait for ever.
- Bug: the phone had stopped that part without telling, and messages came in at one per three seconds: minutes of an app that looked dead.
- Test: stop the background part, then let 100 messages come in. All show within a few seconds, and the app responds meanwhile.
- Sources: P122, P129, P205, I204, T:phantomchat/nostr-unwrap-client, T:phantomchat/nostr-unwrap-client-silent-death, T:phantomchat/nostr-unwrap-worker-warm, T:superMessagePort

### REL-028 In the background the app closes its connections
A minute after you leave the app, or at once when the phone puts it to sleep, the connections close. The app then only looks now and then for new messages: after 10 seconds, and slower up to every 2 minutes. A visible app stays connected, however long you do nothing. Sending something connects it at once.
- Bug: connections kept open in the background were cut by the phone, and the app came back slow and confused.
- Test: hide the app for 30 seconds: the connection stays. Hide it for two minutes: no open connection, and a new message still comes in. Return at the moment it is looking: the connection stays open.
- Sources: P128, I124, I125, I81, P90, T:phantomchat/transport-idle-controller, T:phantomchat/idle-transport-pool

### REL-029 The log shows what happened to the connection
It names the relay, the attempt, the pause, and how long it took from waking up to the first connection and the first message. It says a thing once and not on every attempt.
- Bug: a night of errors without saying which relay, so the cause could not be found.
- Test: repeat the tests above and read the log. Each one can be explained from it, and an hour offline takes only a few lines.
- Sources: P206, I253, T:phantomchat/resume-breadcrumbs, T:phantomchat/unhandled-rejection-diagnostics

## Catching up

### REL-040 The app also asks, it does not only wait
Every 15 seconds the app asks the relays for what is new. So a message that a relay forgot to pass on still arrives. A message that could not be opened is asked for again by its id.
- Bug: relays sometimes keep a message without passing it on, and it only came after a restart.
- Test: let a relay store a message and not announce it. It shows within 15 seconds. Let opening it fail once: it still comes.
- Sources: P11, P79, T:phantomchat/message-loss-recovery

### REL-041 Only what is missing is fetched
At a new connection the app asks from the last moment it had everything, and a few minutes before that, not for the whole past. That moment only moves when everything up to it is really in, also after closing the app halfway.
- Bug: every reconnect fetched all history again, thousands of messages a minute.
- Test: reconnect ten times with 5,000 old messages on the relay: at most a few hundred are sent again. Close the app halfway a long catch-up: after the restart it goes on, and nothing is missing.
- Sources: P51, I50, T:phantomchat/nostr-relay-pool

### REL-042 Another account starts clean
After signing out, nothing listens for the old account any more, and its key is gone from memory. After signing in with another one, only messages for that one come in. If reading the key fails, neither works.
- Bug: none known in use; the old key could stay in use after a change.
- Test: sign out and in with another key without closing the app. The relay sees requests for the new account only.
- Sources: P264, I262, I263, T:phantomchat/nostr-relay-identity-reload

## What you see of it

### REL-050 The search box tells how the connection is
It says "Waiting for network...", "Reconnecting..." or, just after opening the app again, "Syncing...". With one working relay it simply says "Search". Short dropouts are not shown.
- Bug: the text flickered, or said "Reconnecting..." while everything worked.
- Test: take relays away one by one: nothing changes until the last one. Bring one back: the text is gone within a second.
- Sources: P163, T:phantomchat/connection-status-relay, T:e2e/e2e-remaining-bugs, T:e2e/e2e-remaining

### REL-051 A page shows each relay and its speed
For every relay in use it shows connected, connecting or not connected, and the time it takes to answer, up to date while you look. It also shows the version of the app.
- Bug: the page showed "connected" while nothing was.
- Test: stop one relay: only that one changes, within seconds. Add a relay to the list: it is on the page.
- Old app: the names come from the list in the app and the states from the list in use, so after a change of the list a name can stand next to the state of another relay. The time it shows is of the last check.
- Sources: P167, C01889f6, Ca74dee5, Cc70e746, T:phantomchat/phantomchat-status-about, T:e2e/e2e-relay-status, T:e2e/e2e-status-ui

### REL-052 There is nothing to set about relays
The app uses the shared list (REL-001). You can see the state of each relay (REL-051), but not add, remove or switch one off. Two people need a relay in common, or their messages never meet.
- Bug: see below.
- Test: sign in with an account that had own relays in the old app: the new one uses the shared list. No screen offers a change.
- Old app: a relay you add, remove or switch off is back to normal after a restart. "Use only my relays" is saved and never looked at. "Restore defaults" uses the list in the app, not the published one.
- Sources: CODE, T:phantomchat/relay-failover, T:phantomchat/nip65

## Direct connections

### REL-060 A direct connection is an extra, never a condition
Messages go directly when that is possible, and always over the relays too. Trying it costs no time you can notice: after one and a half seconds the app stops waiting for it.
- Bug: none known in use; without this, a failed direct connection would delay or lose messages.
- Test: write to a phantom on the same network, on another network, and one that has just been switched off. Each message arrives once, and no message waits for the direct way.
- Sources: P62, P68, I61, T:phantomchat/transport-selector, T:phantomchat/mesh-signaling

### REL-061 Only with contacts who offer it
A phantom says that it can do this, and the app looks every ten minutes. An offer older than a week does not count. With anyone else the app does not try and does not answer, because a direct connection shows your network address.
- Bug: the app first tried every contact, or nobody at all.
- Test: let a stranger ask for a connection in every possible way: no answer, no traffic to him. Do the same with a contact who does not offer it.
- Old app: an offer from someone unknown is refused, but a request to start one is not checked. For about half of all strangers (it depends on the two keys) the app then sends an offer with your network address.
- Sources: P64, P67, T:phantomchat/transport-capability, T:phantomchat/transport-capability-ingest

### REL-062 It comes back by itself
After a restart, after sleep, and after a change of network the app makes the connection again within seconds. If the other side stops answering, it is closed after at most a minute and a half, and tried again. A late or repeated answer does not break a good connection.
- Bug: after a change from wifi to mobile the direct way was dead for up to 90 seconds.
- Test: change network during a chat: direct again within seconds, no message lost. Restart the app: the connection is there before you write.
- Old app: after a restart or sleep the app does not connect by itself, because the list of contacts it reads for that is never filled. It waits until you write, or until the phantom starts it.
- Sources: I82, P212, T:phantomchat/mesh-manager

### REL-063 The sign "P2P" is only there when it is true
The green sign next to a name in the chat list means: there is a direct connection now, and the other side has just answered over it. It goes away at once when the connection ends.
- Bug: the sign meant "possible" or "it once worked", so it was green while messages went over relays.
- Test: connect: green after the first answer. Unplug the other side: the sign goes, and stays away after a message over the relays.
- Sources: P65, P67, P68, T:phantomchat/transport-status

## "Online" and "last seen"

### REL-070 "Online" means the other side answered
In an open direct chat the app asks the other device for a sign of life, at once and then every minute. An answer, or a new message, makes the contact "online". It is not enough that the other side says so on its own.
- Bug: a phantom that could no longer receive anything was still "online".
- Test: open a chat with a running phantom: "online" within seconds. Let the phantom send but not receive: not "online".
- Sources: P10, P65, I52, T:phantomchat/presence-receive

### REL-071 After three minutes of silence it becomes "last seen"
The time shown is that of the last sign of life. It survives switching chats. Without any sign yet, nothing is shown. With the switch of REL-075 off you see no "last seen" of anyone, and your app sends no signs of life. A message you send still shows others that you were there at that time.
- Bug: it said "last seen a long time ago" for someone who had just been added, and it jumped between two texts.
- Test: stop the phantom: within four minutes "last seen" with the right time. Switch chats and return: the same text. Switch REL-075 off: the text goes away at once, and comes back when it is on again.
- Sources: P10, T:phantomchat/presence-receive

### REL-072 Only a fresh sign counts
A message or a question from hours ago, fetched at start-up, does not make someone "online" now. It can only set "last seen" to the time it was sent. Old questions are not answered.
- Bug: see below.
- Test: let a contact write and switch off. Open the app an hour later: "last seen an hour ago".
- Old app: every incoming message or question sets the contact to "online" at this moment, whatever its age.
- Sources: CODE

### REL-073 It works for a contact you have just added
"Online" shows in the first chat with that contact, without visiting another screen or a restart.
- Bug: see below.
- Test: add a running phantom and wait in its chat: "online" within seconds.
- Old app: the app learns whom to follow only at start-up and when you open the contact list.
- Sources: CODE

### REL-075 One switch hides what you do
"Show when I read, work and am online" is one switch, on to start with. Off: contacts get no read receipts, no "working", no "recording" and no "online" from you, also no answer to a sign-of-life question, and you do not see theirs. "Last seen" goes with "online" (REL-071). Messages and delivery ticks go on as normal.
- Bug: none reported.
- Test: on both sides, switch it off and on without a restart. With it off, the other side sees none of these signs and you see none of theirs, also with a direct connection; two ticks still come.
- Old app: the switch covers read receipts and "working"; "online" cannot be hidden.
- Sources: CODE

### REL-074 Strangers do not learn whether you are there
Only contacts get an answer to a sign-of-life question.
- Bug: see below.
- Test: let a stranger ask: no answer. Do it from a contact you deleted or blocked: no answer.
- Old app: everyone who knows your address gets an answer.
- Sources: CODE

## "Is working"

### REL-080 You see it when someone types or a phantom works
In a direct chat it says "working", with the name in a group, and "recording" for a voice message. It appears within a second or two in the row and at the top of the chat, also for a contact you have not opened since the start.
- Bug: it only worked for contacts whose chat had been opened before.
- Test: restart, open nothing, and let a phantom work: its row shows it. Do the same with a voice answer.
- Sources: P33, P306, T:phantomchat/typing-receive, T:phantomchat/vmt-typing-emit

### REL-081 It is right after switching chats
Each chat shows only its own sign, at once when you open it, however quickly you switch.
- Bug: only the first chat you opened showed the sign, and switching gave an error.
- Test: let two phantoms work and switch between five chats quickly. The right two show it.
- Sources: P71

### REL-082 It ends when the work ends
A "stop" removes it at once. Without one it goes after six seconds, unless a new sign came. It is not kept on relays. A sign older than 30 seconds, not meant for you, from yourself, or with a wrong signature is ignored.
- Bug: the way it was sent was changed twice in the search for lost signs; once none showed at all.
- Test: cut off a phantom while it works: the sign is gone within seconds. Restart the app: no old sign. Send a forged one: nothing.
- Sources: P55, P56, T:phantomchat/typing-receive

### REL-083 Your own typing is sent only to that chat
The people in that chat see that you type or record. Sending a file is not reported. With read receipts off, nothing is sent and nothing is shown (MSG-034).
- Bug: the sign never left your own device.
- Test: type in a group of three: both others see it, nobody else gets anything.
- Sources: T:phantomchat/vmt-typing-emit

## Questions for the principal

None. The principal decided on 2026-12-31: the state of the relays is shown, managing them is left out (REL-052); one switch covers read receipts, "is working" and "online" (REL-075).
