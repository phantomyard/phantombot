# Messages: sending, receiving, ticks, unread and history

Status: checked by a second reader against the old code. Not run in the old app.
Files, voice notes, cards and the composer have their own parts. Group rules are in groups.md, and keeping your own devices equal is in sync.md.

"Message id" below means the id that both sides agree on. "Envelope" means the outer encrypted packet a relay stores: the same message can travel in many envelopes.

## Sending

### MSG-001 Your own message is on screen at once
The bubble appears the moment you press send. It never waits for the store, a background worker, a relay or a connection.
- Bug: while a phantom was streaming its reply, your own bubble took up to 25 seconds to appear.
- Test: block the store and the network, then send. The bubble is there within 100 ms.
- Sources: P28, R:agents-1, T:phantomchat/vmt-outgoing-dialog, R:virtual-mtproto-middleware-rules-10, T:e2e/e2e-contacts-and-sending

### MSG-002 A message is stored before it is sent
The message is saved as "sending" first and goes to the network after that. Leaving the chat or closing the app in between does not lose it.
- Bug: a sent message disappeared when you switched chats and came back seconds later, because it was only saved after sending.
- Test: hold the relay's answer, send, switch chats and back, then restart. The message is there every time.
- Sources: P38, T:phantomchat/chat-api

### MSG-003 One press sends one message
A second press, click or Enter while the first is still being handled does nothing.
- Bug: a double click on a freshly opened chat sent the message twice.
- Test: make sending slow and press send twice. One message is sent, and the next message can be sent normally.
- Sources: P21

### MSG-004 One message is one bubble
The copy shown at once, the stored copy, the copy that comes back from a relay and copies from several relays are all the same message. They are never shown twice, not even in an empty chat with a new contact.
- Bug: the first message to a new contact appeared twice, one with two ticks and one stuck on one tick.
- Test: with a new contact and slow relays, send a first message and let every relay return it. There is one bubble, and it gets the ticks.
- Sources: P446, C7309b9e, F:01e78a01, F:3786a35f, T:phantomchat/optimistic-send-bubble, T:phantomchat/bubbles-dup-mid, T:e2e/e2e-first-send-no-duplicate, T:phantomchat/vmt-group-send

### MSG-005 A text goes out as plain text
A text message carries only its text, in the standard private-message form, so that other Nostr apps can read it. It is shown exactly as typed, also when the text happens to be computer code.
- Bug: text used to be wrapped in our own format, which other apps showed as code.
- Test: send a text to a second Nostr app and back. Send `{"content":"x"}` as text: the other side sees all of it.
- Old app: the other side sees only the field called "content" and the rest is lost.
- Sources: P15, D:NIP17-ALIGNMENT

### MSG-006 Long texts are split, never cut
A text over 4,096 characters is sent as several messages, in order.
- Bug: none known; the limit is a choice of the old app.
- Test: send 10,000 characters. Three messages arrive in order, and together they are the whole text.
- Sources: T:splitString

### MSG-007 A failed send is visible
If a message cannot be saved or prepared, the person sees an error. It does not stay behind as a bubble or as the preview in the chat list.
- Bug: a refused message left a ghost in the chat list that could not be opened, and it came back after a restart.
- Test: make saving fail and send. An error shows, the chat and the list are as before, also after a restart.
- Sources: I333, F:57989db1, Ca7f957d, T:phantomchat/virtual-mtproto-server-errors, T:phantomchat/virtual-mtproto-server

### MSG-008 Sending works right after a restart
You can write to anyone whose chat is in the list, also if you only ever received messages from them.
- Bug: after a restart, sending to someone you had never added yourself silently did nothing.
- Test: receive from a contact, restart, and send without anything else. It arrives.
- Sources: P35, T:phantomchat/peer-mapping-backfill, T:fuzz/invariants/lifecycle, D:VERIFICATION_2A

### MSG-009 A phantom's secret is never kept as readable text
`/secret NAME value` to a phantom goes to its vault. Your device stores and shows only a placeholder. The value is not put in the waiting list and not copied to your other devices. If it cannot be sent now, you are told to send it again.
- Bug: a password would stay readable in the chat, on disk and on other devices.
- Test: send a secret with and without a connection, then search all stored data on both devices for the value. It is nowhere. To a person the same text is an ordinary message.
- Sources: T:phantomchat/vault-secret, T:phantomchat/chat-api

## Delivery

### MSG-020 Offline messages wait and go out later
Without a connection, or when every relay refuses, the message waits on disk and is sent by itself when a relay is back, also after a restart. If it finally cannot be sent, it is marked as failed with "Try again".
- Bug: none reported.
- Test: go offline, write to three contacts, restart, go online and touch nothing. All three messages arrive. Let a message fail for good: it says so, and "Try again" sends it once.
- Old app: waiting messages go out only for the contact you last wrote to, and only when the connection changes. After a restart that is nobody. After 20 attempts it stops without telling you.
- Sources: T:phantomchat/offline-queue, T:phantomchat/chat-api, T:fuzz/invariants/queue

### MSG-021 Sending again never makes a second message
Every new attempt carries the same message id, in a new envelope. A relay passes a new envelope on, while it ignores one it has already delivered. The receiver sees the same id and shows it once.
- Bug: a retry with a new id made a phantom do the same task twice. A retry with the same envelope was never delivered.
- Test: send with a relay that keeps the first copy from the receiver. A later attempt arrives. Let all copies through: one message, one answer.
- Sources: P11, P26, P83, I84, I85, T:phantomchat/nip17-rumorid-contract, T:phantomchat/offline-queue, T:phantomchat/v2-crypto

### MSG-022 No confirmation means trying again
If the other device does not confirm, the message is sent again after about 8, 20 and 45 seconds. It stops at the first confirmation. This works whatever the read receipt setting is.
- Bug: a first message after a quiet period sometimes never arrived, and the second did.
- Test: hold back the confirmation: three more attempts at those times, then none. Confirm after the first: no more attempts.
- Sources: P11, T:phantomchat/delivery-tracker

### MSG-023 A message also reaches your own other devices
Every direct message you send is also addressed to yourself, so that your other devices show it as sent by you, in the right chat. The sending device recognises its own copy.
- Bug: the returning copy was saved a second time as a message from yourself, and that wrong copy took the ticks.
- Test: send from device A. Device B shows it on the right side within seconds; A still has one bubble with working ticks.
- Sources: R:message-receive-pipeline-3, F:4e18d35d, T:phantomchat/chat-api

### MSG-024 A direct connection is used first, relays always as well
If a proven direct connection to the other device is open, the message goes there first and to the relays right after. Its confirmation counts as delivered. If no relay is reachable, the direct copy is enough, and the relay copy follows later for the other devices.
- Bug: with all relays down, a message to someone who was directly connected was not even tried.
- Test: with a direct connection and no relays, send: two ticks. Reconnect the relays: the other person's second device gets it, nobody gets it twice.
- Sources: P141, P144, I143, T:phantomchat/chat-api

### MSG-025 A refusal does not beat a real confirmation
A refusal of the direct copy makes the app stop waiting quickly and rely on the relays. A refusal that came in too early waits a quarter of a second for a real confirmation. Only the person you wrote to can confirm or refuse.
- Bug: anyone who could guess an id could make the app give up on the direct connection.
- Test: send early refusal then confirmation: delivered. Refusal only: relays within half a second. Refusal from someone else: ignored.
- Sources: P145, P147, I142, I146, T:phantomchat/p2p-receipts

## Ticks

### MSG-030 What the ticks mean
A clock is "being sent". One tick is "a relay has it". Two ticks are "it is on the other device". Two coloured ticks are "read". The state only moves forward. This is for direct chats; in a group two ticks mean something else and there are no read ticks (GRP-009).
- Bug: a late "sent" turned two ticks back into one.
- Test: play all four events in every order. The bubble always shows the furthest state. Send without a connection: it shows the clock until a relay has it.
- Old app: a message that is still waiting on your device already shows one tick.
- Sources: Cb952e7f, Cab7cd81, F:9fa52e43, T:phantomchat/delivery-tracker, T:phantomchat/delivery-ui-bubble-state, T:e2e/e2e-persistence-status, I149

### MSG-031 Ticks stay
The state is saved with the message. It is the same after a new answer, a chat switch and a restart.
- Bug: the second tick flickered away when the other person answered, because only the picture had been changed.
- Test: get two ticks, let an answer come in, switch chats, restart. Two ticks every time.
- Sources: R:delivery-tracker-receipts-1, R:delivery-tracker-receipts-4, T:phantomchat/delivery-ui-bubble-state, T:fuzz/invariants/delivery

### MSG-032 A confirmation is never missed
The app can match a confirmation from the first moment, for a text, a file, a message that waited offline, and a message for a chat that is not open.
- Bug: ticks stayed at one for files, for messages sent offline, and after every restart.
- Test: confirm immediately after each kind of send, and once after a restart of the sender. All show two ticks.
- Sources: P88, R:delivery-tracker-receipts-2, T:phantomchat/offline-queue, T:phantomchat/delivery-tracker

### MSG-033 Confirmations are not confirmed
A confirmation never causes another confirmation, and never shows as a message.
- Bug: two devices could keep each other busy without end.
- Test: exchange one message between two devices and count the packets: one message and its confirmations, then silence.
- Sources: T:phantomchat/delivery-tracker

### MSG-034 Read receipts can be switched off, both ways
Opening a direct chat tells the other person what you have read, and so does a message that arrives while you are looking at it. With the setting off, you send none and see none. "Working", "recording" and "online" follow the same switch (REL-075). Delivery ticks keep working. Read receipts are on to start with. Groups have none.
- Bug: the switch in the settings once did nothing at all.
- Test: for both settings, on both sides, check read ticks and the "working" sign. The change works without a restart. Keep a chat open and let a message come in: the sender sees "read" at once.
- Old app: a message that arrives in the open chat is reported as read only when you open that chat again.
- Sources: P45, I43, R:delivery-tracker-receipts-3, T:phantomchat/phantomchat-read-receipts, T:phantomchat/typing-receive, T:e2e/e2e-read-receipts

## Receiving

### MSG-040 Messages arrive for every chat, not only the open one
The app listens for everything addressed to you from the start. Opening a chat does not restart the connection.
- Bug: only the open chat got messages, and switching chats cut the connection.
- Test: with chat A open, send to B's chat and switch quickly between chats during it. All messages arrive.
- Sources: R:message-receive-pipeline-1, R:message-receive-pipeline-2, R:virtual-mtproto-middleware-rules-7, T:e2e/e2e-bidirectional, T:e2e/e2e-p2p-messaging, T:e2e/e2e-p2p-full, T:phantomchat/phantomchat-pending-flush, R:bubble-rendering-4, T:e2e/e2e-bug-regression

### MSG-041 Received means stored
A message counts as received only after it is safely saved. Until then the app asks the relays for it again.
- Bug: the app noted "seen" before saving. Closed at the wrong moment, the message was gone for good.
- Test: close the app between receiving and saving. After a restart the message comes in.
- Sources: P112, T:phantomchat/receive-save-durability

### MSG-042 An old message sent again is recognised
Relays send stored messages again at every connection. One you already have is not shown, counted or notified again, also after a restart, in direct chats and in groups.
- Bug: every restart marked read messages as new, and showed notifications for them.
- Test: receive and read ten messages, restart, and let the relays send all of them again. Nothing changes on screen.
- Sources: P208, I207, Cd9c8c45, R:agents-16, T:phantomchat/group-207-replay-and-read-state, T:phantomchat/chat-api

### MSG-043 A message that failed once can still come in
If opening an envelope fails for a passing reason, it may be tried again later. An envelope with a wrong signature is dropped for good.
- Bug: one failed attempt marked the envelope as seen, and the message was lost.
- Test: let opening fail once and send again: the message appears once. With a bad signature it never appears and is not tried again.
- Sources: P77, P114, I78, T:phantomchat/wrap-dedup-release, T:phantomchat/message-loss-recovery

### MSG-044 Only a message that is really from the sender counts
The signature, the sender named inside and the message id must all agree. Otherwise it is dropped.
- Bug: someone could write in another person's name.
- Test: change each of the three in turn. None is shown.
- Sources: T:phantomchat/security-fixes, T:phantomchat/v2-crypto

### MSG-045 A date in the future cannot keep a chat on top
A message dated more than three days ahead is not shown. The app keeps it for a while and tries it again at every start, because its own clock may be the wrong one. A message from the past is always accepted, however old it is.
- Bug: a sender could pin a chat to the top for years.
- Test: send with a date a year ahead: not shown. Two days ahead: accepted. Set the clock of the receiver four days back, send, put it right and start the app again: the message is there. Stay offline for a month and come back: everything the relays still have comes in.
- Old app: it also drops everything more than three days old, so after a longer time offline messages are lost.
- Sources: T:phantomchat/security-fixes

### MSG-046 Strangers cannot write to you
Only contacts, your own devices and phantoms on this computer can open a chat or put you in a group. From others nothing is stored, shown or notified. Just after signing in, when contacts are still loading, unknown senders wait for at most a minute and 200 messages, and are then delivered or dropped.
- Bug: spam filled the chat list. Dropping at once would lose messages from real contacts on a new device.
- Test: write from a stranger: nothing. Sign in on a new device and let a contact's message come in before the contact list: it shows once the list is there.
- Sources: T:phantomchat/chat-api

### MSG-047 A failed check does not lose a message
If the app cannot look up whether a sender is blocked or known, the message is let through.
- Bug: a store problem would silently drop everything.
- Test: make the lookup fail and send from a contact. The message shows, and the log has the problem.
- Sources: P29, T:phantomchat/message-requests-cache

### MSG-048 Internal traffic is never a bubble
Requests between phantoms and apps, sync signals, confirmations and similar traffic never show as text. When a phantom pauses for an approval or a secret, a short neutral line shows instead of its control text. A person who only quotes such a text is left alone.
- Bug: a group saw raw text with internal addresses.
- Test: send each kind of internal message in a direct chat and a group, also as a caption: none shows as raw text. Quote one inside a sentence: it shows.
- Sources: P501, I498, T:phantomchat/gate-envelope-stripped

### MSG-049 A burst does not freeze the app
Hundreds of messages at once are shown in small steps, the open chat first, and in order per chat. Chats that are not open only update their row.
- Bug: after a long sleep the app was stuck or black for minutes.
- Test: receive 1,000 messages in 20 chats while typing in one. Typing stays smooth, each row ends with its newest message.
- Sources: P19, P30, P32, P119, P203, R:agents-2, R:agents-3, R:agents-4, R:agents-5, R:agents-8, T:phantomchat/phantomchat-incoming-scheduler, T:phantomchat/message-store-cache, T:verticalVirtualListBurst, T:yieldToMainThread

### MSG-050 Showing a message never waits for sync
What has arrived is shown at once. Sync runs beside it and fills gaps afterwards.
- Bug: a phantom's answer was on the relay and never appeared, because the screen waited for another device.
- Test: let your other device never answer sync. Incoming messages still appear at once.
- Sources: P74, P76

## Order

### MSG-060 Messages are in the order they were written
The order is by the time of writing, to the millisecond, and is the same on every device. An answer stands below its question, also within one second.
- Bug: half of the quick answers appeared above the question, because the time was only known in seconds.
- Test: exchange 20 messages within two seconds. Both sides show the same order, also after a restart.
- Sources: C1254190, F:c0046153, F:eef9f130, F:cfd24d69, R:agents-9, R:virtual-mtproto-middleware-rules-9, T:e2e/e2e-back-and-forth, T:e2e/e2e-stress-1to1, T:fuzz/invariants/bubbles, D:VERIFICATION_2B2A, T:slicedArray

### MSG-061 The time shown is the real time of sending
The date in the envelope is not blurred. Messages can be fetched by time because of that. A message that waited gets the date of the attempt on its envelope; the time shown stays that of writing.
- Bug: a standard privacy trick put the date up to two days back, so new messages fell outside the search and were missed.
- Test: compare the date inside and outside for 100 messages: at most a second apart.
- Sources: P11

### MSG-062 A message keeps its identity for ever
Id, place in the order and sender are set once. A later update with missing or empty fields never erases them.
- Bug: an incomplete update from another device wiped the sender, so a group message appeared to come from the group itself.
- Test: save a message, then save it again with fields missing and with fields empty. The first values stay.
- Sources: P139, F:e49755c1, R:virtual-mtproto-middleware-rules-6, T:phantomchat/message-identity-triple, T:phantomchat/mirror-idb-coherent, T:phantomchat/phantomchat-bridge

## History

### MSG-070 All history stays on the device
Every stored message is kept, without a limit per chat. The app asks the browser not to clean it up. A chat with 100,000 messages opens as fast as a small one.
- Bug: chats were cut at 500 messages for a while. Older ones were only on the relays, and those do not keep them.
- Test: store 100,000 messages in one chat, open it, and scroll to the first. Opening stays under a second.
- Sources: P490, P113, I107, R:agents-6, T:phantomchat/message-store-uncapped, T:phantomchat/message-store-retention, T:phantomchat/persistent-storage, T:phantomchat/storage-single-store, T:e2e/e2e-final-batch

### MSG-071 You can scroll back to the first message
Older pages load from the device while scrolling. No message is skipped or shown twice, also when many have the same second. An unknown starting point gives the nearest messages, not the newest page.
- Bug: scrolling stopped after the first page. A wrong starting point gave the newest page again and made voice notes play in an endless loop.
- Test: scroll through 1,131 messages, with 60 in one second, up and down. Every message is seen once, in order.
- Sources: P75, P109, P110, P336, P232, I63, I295, T:phantomchat/message-store, T:phantomchat/history-storages

### MSG-072 At the oldest stored message the app looks further
If the relays may still have older messages, scrolling to the top fetches them, at a limited pace.
- Bug: on a new device older history came in only by chance.
- Test: on a new device, scroll to the top while the relays have more. Older messages appear above, and your place on the screen does not jump.
- Sources: P522, T:phantomchat/fast-restore-streaming

### MSG-073 A chat shows everything that is stored
After switching chats, coming back from the background, a restart or a return with the browser's Back, no stored message is missing. A smaller answer never replaces a fuller screen.
- Bug: own messages vanished after "send, go to another chat, come back". It was repaired again and again, because the screen worked from a second list that could differ from the store.
- Test: send, switch, receive in the closed chat, come back, sleep and wake, 100 times in random order. The screen always equals the store.
- Sources: P106, P116, P118, P467, P472, I99, I117, T:phantomchat/history-mirror-union, T:phantomchat/history-self-heal, T:phantomchat/bubble-disk-reconcile, T:phantomchat/append-local-history-message, T:e2e/e2e-bubble-disk-reconcile, T:e2e/e2e-reload-test, T:fuzz/invariants/state, T:phantomchat/api-proxy-p2p-cache, T:phantomchat/e2e-expanded, R:bubble-rendering-3

### MSG-074 The first chat after a restart opens complete
It shows its full last page at once, with quotes filled in.
- Bug: only the newest message showed, and a quoted message said "Deleted message" although it existed.
- Test: restart and open a chat whose last message is an answer. The page is full and the quote is right, the first time.
- Sources: P398, I325, T:phantomchat/dialog-restore-full-mid, T:e2e/e2e-first-open-history

### MSG-075 Opening a chat looks for missed messages
The stored messages show at once. In the background the app asks the relays for newer ones, at most once a minute per chat. An attempt that failed does not count, so the next opening tries again.
- Bug: a missed message stayed missing until the next restart.
- Test: let a message be missed, open the chat: it appears. With relays that give no answer, open again: it asks again.
- Sources: P148, T:phantomchat/chat-api

### MSG-076 One damaged message does not hide a chat
A stored message that cannot be read is skipped and logged. The rest shows.
- Bug: one bad row emptied the whole chat.
- Test: damage one of 50 stored messages. The other 49 show.
- Sources: P111, P112, T:phantomchat/message-store

### MSG-077 The app works while an older tab is open
If a second window blocks an update of the store, the app says so and goes on when that window lets go. It does not wait for ever.
- Bug: an old tab kept the new version on a blank screen.
- Test: open the old version in one tab and the new one in another. The new one starts, or shows why not.
- Sources: P211, I209, T:phantomchat/group-209-migration-hardening

### MSG-078 Going back to a chat is instant
A chat you had open before is there at once, at the place where you left it, with what came in since. The app does not build it up again from nothing.
- Bug: every switch between two chats took a moment and showed the chat being built up.
- Test: scroll up in chat A, open B, and go back to A. It is there within a tenth of a second, at the same place, also with a new message in it.
- Sources: R:agents-7, P25

## Unread

### MSG-080 The number is what you have not read
The count is the number of messages from others after the last one you read. Your own messages and system lines do not count. It is right after a restart, and every place that shows it agrees.
- Bug: numbers came back after a restart, and the row and the folder showed different ones.
- Test: receive five messages, read, restart, receive two. The row and folder show 5, 0, 0 and 2.
- Sources: C5ea149f, Cae4cdfb, C04f100b, T:phantomchat/read-cursor, T:phantomchat/message-store-uncapped, T:e2e/e2e-read-cursor

### MSG-081 "Read" never goes backwards
The place up to which you have read only moves forward, on any device.
- Bug: a device that had read less made messages unread again.
- Test: mark up to message 10, then let an older signal say 5. It stays 10.
- Sources: P218, T:phantomchat/read-cursor

### MSG-082 The open chat is read
Opening a chat clears its number at once, wherever you are in the list of messages. New messages stay read as long as that chat is on screen.
- Bug: the number waited for the store, or stayed until you had scrolled down.
- Test: open a chat with 30 unread with a slow store: the number is gone at once. Receive three more: it stays gone.
- Sources: P305, T:phantomchat/phantomchat-message-handler, T:e2e/e2e-selected-chat

### MSG-083 A chat you cannot see is not read
On a phone, going back to the list ends reading, also when a message is being processed at that moment.
- Bug: after Back, messages in the last chat were counted as read although nobody saw them.
- Test: on a phone size, open a chat, go back, receive two. The number is 2. Repeat with Back during processing.
- Sources: P308, T:phantomchat/phantomchat-message-handler

### MSG-084 Read on another device is quiet here
A message that you have already read elsewhere gives no number and no notification when it arrives here.
- Bug: opening the laptop repeated everything read on the phone.
- Test: read ten messages on A, then start B. B shows no number and no notification.
- Sources: P218, P227, I221, I222, T:phantomchat/read-cursor-boot, T:phantomchat/phantomchat-message-handler

### MSG-086 A slow clock does not hide a message
Whether a message is new depends on what you have seen, not on the date the sender's clock gave it.
- Bug: a new message from someone whose clock was behind counted as read, without a number or a notification.
- Test: read a chat, then receive a message dated an hour earlier that was never here before. It gives a number and a notification. Receive one again that you had read: nothing.
- Sources: I221

### MSG-085 "Mark as read" really does it
It stays read after new repaints and a restart, and the folder's number changes at once. In a topic, only that topic is marked.
- Bug: the number came back a moment later.
- Test: mark as read while messages come in elsewhere, then restart. The chat stays read, the folder is right.
- Sources: P346, P350, P353, P361, I347, I348, I351, I355, T:phantomchat/dialogs-context-menu-read, T:phantomchat/read-max-id-modulo, T:phantomchat/read-history-full-mid

## The row in the chat list

### MSG-090 The row shows the newest message
The text, the time and the place in the list follow the newest real message, sent or received, and sent files too. A placeholder that only says "contact added" never hides a real message.
- Bug: rows were empty on a new device, after a restart, and after sending in a group.
- Test: on a new device, wait until history is in: every row has text. Send in a group, let a phantom work and stop: the row keeps your message.
- Sources: P234, P236, P310, P328, I233, I235, Ca92b9b7, R:bubble-rendering-6, T:phantomchat/settle-dialog-top-after-send, T:phantomchat/settle-dialog-top-callsites, T:phantomchat/vmt-outgoing-dialog, T:e2e/e2e-group-preview-typing

### MSG-091 A new message moves the chat up
Sending or receiving puts the chat on top, below pinned chats. An older message that comes in late does not move it, and does not replace the text of a newer one.
- Bug: the row changed its text but stayed at its old place.
- Test: receive in the bottom chat: it moves up. Let an old message come in late: nothing moves.
- Sources: C1254190, T:phantomchat/phantomchat-message-handler, T:e2e/e2e-receive-reorder

## Edit, reply and forward

### MSG-100 You can change your own text
Within 48 hours, everyone in the chat sees the new text, marked as edited, at the same place. Only the author can do it. An edit works offline as well and is sent later. If two edits come in the wrong order, the newest wins. An edit that arrives before its message is kept and used when the message comes. An edit changes a message only in the chat in which the edit was sent.
- Bug: none reported.
- Test: edit a text in a direct chat and in a group, online and offline, and swap the order of two edits. All devices end with the newest text. An edit from someone else is ignored, and so is one that names a message in another chat, whichever of the two comes first.
- Old app: an edit of a direct message changes only the copy on that device. It does not reach the other person or your other devices, an edit made offline is never sent, and an older edit can replace a newer one.
- Sources: Cd61c9fe, Cb931de4, C840dd45, F:fcfcdec0, R:virtual-mtproto-middleware-rules-11, R:virtual-mtproto-middleware-rules-12, T:phantomchat/edit-message, T:e2e/e2e-p2p-edit

### MSG-101 An answer shows what it answers
Both sides see the quoted message above the answer, and a tap goes to it. If the quoted message is not on this device yet, the quote is filled in when it comes.
- Bug: quotes were lost in groups. In the old app the quote stays away if the first message comes later than the answer.
- Test: answer in a direct chat and a group, restart, and let the answer come in before its question. The quote is right each time.
- Sources: C398db7b, F:16af771a, F:fcfcdec0, T:phantomchat/edit-message

### MSG-102 Forward sends a new message
You choose a chat, and the selected messages arrive there in order, with their files and captions. It does not say who wrote them. Files are encrypted again for the new chat. A card arrives without working buttons. A comment you type is sent first, and the messages follow.
- Bug: forward did nothing. Later, typing a comment made the forwarded messages disappear.
- Test: forward a text, a photo with caption, a voice note and a card, with and without a comment. All arrive in order and play or show.
- Sources: P450, P516, T:phantomchat/forward-messages, T:phantomchat/forward-comment-send, T:e2e/e2e-forward-messages

### MSG-103 A half-finished forward says how far it got
If it stops after some messages, the person sees how many were sent. It does not offer to send all of them again.
- Bug: trying again sent the first messages twice.
- Test: let the third of five fail. The message says 2 of 5 were sent.
- Sources: T:phantomchat/forward-messages

## Questions for the principal

None. The faults found are written down as "Old app" lines.
