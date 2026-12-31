# Add a device

How a second phone or computer gets your account, without the 12 words. First the
design, then the rules with their tests. **Nothing here is built before a second
reader has approved it.**

"Old device" is the one that is signed in. "New device" is the one being added.

## What a person does

1. Old device: main menu, "Add a device". It shows a QR code, and below it: "Scan this in the app on your new device: I already have an account, Scan from my other device."
2. New device: scan it there.
3. Both screens show the same six digits.
4. Old device: "Add 'Firefox on Windows'? Only say yes if it shows 402 913 too." You press yes or no.
5. New device: it shows the name and picture of the account. You press "Open this account".
6. The old device says "added", and the new one fills itself.

Typing a code instead of scanning is **off** until it has had its own review, see "Typing a code". Until then a device without a camera uses the 12 words.

## What it protects against

| Someone who | gets |
|---|---|
| runs a relay, or records all traffic | times, sizes and network addresses, from which it may guess which account this is; not the key, the code or the names. It can also hold messages back, and then nothing is added |
| photographs the QR code | nothing without your yes. The photo is still sensitive: they can use the code up, and their device then asks for your yes |
| sits between both devices | nothing: the new device only listens to the key in the QR code, and the old one shows digits you do not see on the new one |
| finds an old code or an old recording later | nothing, as long as the temporary keys are really gone from both devices. Someone who gets one of those keys, for example from a memory dump, can read the recording |

It does **not** protect against:

- **Someone who talks you into it.** If you show a stranger the code and press yes for their device, they have your account.
- **Someone holding your open, unlocked old device without a PIN.** They can add a device, and can also read your 12 words there.
- **Someone holding the new device during the transfer, or a new device that is infected.** From step 4 of the exchange the account is on it.
- **A change of mind after your yes.** Once the account has been sent it cannot be called back. "This is not mine" on the new device makes our app throw it away, but nobody can check that from outside.
- **A lost device.** All devices share one account key, so a device that was added cannot be shut out from another one. Signing out on the device itself removes the key there. Shutting out a lost one needs a new account, or a key per device, which today's phantoms and apps do not support. The app says this before you press yes.

## The exchange

The order of steps is that of "numeric comparison" in Bluetooth, and the encryption is the same as for messages (NIP-44). Known parts put together are still a new whole, so this needs the review.

**The code.** For every code the old device makes a new random key pair `O` and a random 256-bit secret `c`. The QR code holds a version number, the public half of `O`, `c`, and at most three relay addresses. It holds no account, name, words or account key. Relays see the public half of `O`, because messages are addressed to it. They never see `c`.

The new device makes its own new key pair `N` and a random 256-bit value `rN`. The old device makes a random 256-bit value `rO`, and a random 256-bit pairing number `P` that is not worked out from any of the others. `P` is not a key: it only says which pairing a later note belongs to.

| Step | From, to | What is inside |
|---|---|---|
| 1 | new to old | `c`, and a seal: a hash over `O`, `N`, `c` and `rN` that does not show `rN`, but fixes it |
| 2 | old to new | `rO` and the hash of step 1 |
| 3 | new to old | `rN`, the name of the device, and the hash of steps 1 and 2 |
| - | both | work out `T`, the hash of everything in steps 1 to 3 with `O` and `N`, and from `T` the six digits. Show them |
| 4 | old to new, only after yes | `T`, `P`, the account key, the 12 words if there are any, the relay list |
| 5 | new to old | `T` and the result: added, not mine, or could not be saved. "Added" also has a signature made with the account key over `T` |
| 6 | old to new | `T`: result received |

Every step is encrypted from one temporary key to the other. The signature in step 5 is inside that encryption too, never on the outside of a message.

#### What the old device does

**One end time.** When the old device makes the code, it fixes the end: five minutes later. That one end time holds for the code, the exchange and your yes. No step moves it or starts it again. The shorter times below can only end things sooner.

It is in exactly one of these states. The part of the app that holds the keys keeps the state, not the screen.

| State | Goes on when | Ends when |
|---|---|---|
| **Showing the code** | the first valid step 1 arrives: right version, right `c`. That `N` is now fixed for this code | the end time is reached, or you close the page |
| **Exchanging** | a step 3 from that `N` fits the seal | the seal does not fit, 30 seconds pass, the end time is reached, or you close the page |
| **Asking** | you press yes | you press no, two minutes pass, the end time is reached, or you close the page |
| **Sent** | step 5 says "added", or the matching note arrives (PAR-012), whichever is first | step 5 says "not mine" or "could not be saved"; or two minutes pass, or the app restarts: **not confirmed** |
| **Not confirmed** | the matching note arrives (PAR-012) | you sign out |
| **Added** | - | final |

1. **One device per code.** After the first valid step 1, any other `N` gets "this code has already been used" and changes nothing.
2. **Same message again:** the same answer again, and no change of state. **Different contents for a step that was already done, or a step out of order from the fixed `N`:** a step that comes too early is ignored; different contents stop the exchange. Starting again always needs a new code.
3. **Your yes belongs to one `T` and comes before the end time.** The screen hands back the `T` it showed. In one go, the key part checks that the state is still "asking", that `T` is the same, that the two minutes are not over, and that the end time of the code has not been reached; then it moves to "sent". It reads the clock itself in that same check, and does not trust a timer that should have gone off. Exactly at the end time is too late. If stop or the end came first, the yes does nothing. If the yes was first, stop comes too late, and the app says so.
4. **First the waiting record, then step 4.** After the yes, the old device stores `P`, the name it showed and the time, encrypted, on this device only. If that cannot be stored, nothing is sent and it says "not added". Only then it sends step 4. The record goes when the pairing is added, by step 5 or by the note, "not mine" or not saved. After a restart a waiting record means "not confirmed". The exchange itself is not taken up again and the account is not sent again.
5. **One owner.** All tabs and windows of the app share one key part and one code. A second tab that opens the page takes over and ends the first code.
6. The old device's own clock decides, never the time in a message. It must also count the time the device sleeps. If the app cannot tell how long it slept, the code has ended. Setting the date back never gives extra time.
7. A message that cannot be decrypted, or has a wrong signature, wrong `c` or an unknown step, is ignored and does not use up the code.
8. **The matching note in PAR-012 settles a waiting record in "sent" and in "not confirmed" alike.** From "not confirmed" it is the only way to "added", and that state never becomes "refused".
9. "Added" is final, whichever came first. A step 5 or a time limit that comes after it changes nothing, and a note that comes after step 5 only shows its message (PAR-012). If the note came first, the exchange ends there and the temporary keys are wiped. The new device then gets no step 6; it stops repeating after its two minutes, and nothing is wrong.

#### What the new device does

1. It only listens to the `O` from the QR code, in every step.
2. Everything from step 4 stays in memory only, in the part that holds keys, while it asks "Is this you?". It first checks that the key, the words and the shown address belong together. No answer in five minutes is "not mine".
3. **After your "Open this account" it saves everything in one go:** key, words, relay list and the note with `P` for your other devices (PAR-012). It goes into the protected account store (SEC-001) and nowhere else. All of it is stored, or nothing.
4. **Only after that has succeeded** it sends "added", and repeats it until step 6 arrives or two minutes have passed. Doing any of this twice has no further effect.
5. "Not mine", a failed save, or a restart before the save leaves nothing behind. This includes temporary files, drafts of the store and waiting lists. After a restart following the save, the device is signed in and the note does the confirming.

#### For both

1. **The order is the protection.** Without the seal, someone can keep trying until both sides show the same six digits. In five trials that took between 94,000 and 3 million guesses, less than four seconds each. With the seal there is one try per code, with one chance in a million, and it still needs your yes.
2. Every hash has its own label and the version number, and lengths are included, so nothing can be read as something else. The signature in step 5 has its own label, so it can never pass for a message or an event.
3. The private halves of `O` and `N`, and `c`, `rO` and `rN`, live in memory only, in the part of the app that holds keys (SEC-002). They are wiped at the end, at a stop and at a restart. Browsers cannot promise that wiped memory is empty at once; see the last row of the first table. Only the picture of the QR code reaches the screen, and it is removed when the code ends.
4. **What may be stored, and when:**

| What | Stored |
|---|---|
| The private halves of `O` and `N`, `c`, `rO`, `rN`, `T`, the digits and the messages of the exchange | never |
| Step 4 on the new device, before "Open this account" | never, not even encrypted |
| The key, the words and the relay list on the new device, after "Open this account" | only in the protected account store |
| `P` | after the yes in the waiting record of the old device; after "Open this account" in the note; on every device that got the note, in its list of notes already seen |

   None of these is ever in a web address, the browser history, a log, an error report or a count of use, before or after the yes.
5. The name of a device is text from a stranger until you say yes: at most 40 characters, one line, no invisible or direction-changing characters.

#### What the QR code looks like

- Plain text with its own beginning: `phantomyard-pair-1.` and then the contents. It is **not a web address**, and no app or website of ours is registered to open it. So a page can never receive the code, not even after the `#`.
- An ordinary camera therefore cannot show a page of ours. The explanation stands next to the code on the old device instead.
- To measure on a real Android phone and iPhone before building: what the ordinary camera does with this text. Some offer to search the web for it. If you press that, the search company sees the code. It is then as sensitive as a photo of it.
- The contents have a fixed layout. Unknown versions, extra or missing parts, and relay addresses that are not `wss://` are refused.

#### Over the relays

The messages use kind 21050, the type for short-lived signals between devices. The old apps never see them, because they are addressed to temporary keys. Both sides listen on the relays in the code and send on all of them, repeat until there is an answer, and ignore doubles.

Tried on 2026-12-31 with throwaway keys on all four standard relays, with an earlier version of the steps: the messages arrive, in about a second altogether. **That shows delivery only, not that the design is safe.** Two things to live with:

- Our own two relays want a login first, and refuse message types they do not know. A temporary key may log in, and kind 21050 passes. A new type would first need a change on the relays. **Never log in with the account key here:** that would tell the relay whose device it is.
- **All four relays still gave the messages back two seconds later, although this type is not meant to be stored.** Two of them still did after more than a minute. So safety may not depend on relays forgetting.

## Typing a code

**Off, and not on any screen, until an independent reviewer has approved a construction for it.**

The first design worked out the meeting place on the relays from the ten typed characters. That was wrong: a relay sees the meeting place and can try codes against it at its own speed, and 50 bits is not enough to stop a strong attacker. Someone who knows the code can also pose as the old device, because a typed code cannot carry `O`. Then only the six digits are left.

What a new design needs:

1. A published way to build a strong key from a short code (a "PAKE", such as SPAKE2 in RFC 9382), from a maintained library, not our own version.
2. The code has two parts. The first is the meeting place and is public. The second is the secret, and nothing a relay sees can be used to test it.
3. One guess per code, after which it is dead. The six digits, the yes and everything after it stay as above.
4. A written answer to: what does a relay see, and what still holds when the code is known?
5. The characters: `0123456789ABCDEFGHJKMNPQRSTVWXYZ`, so 32 of them, 5 bits each. Before use: small letters become capitals, spaces and hyphens go, `O` becomes `0`, `I` and `L` become `1`. Anything else, including `U`, is refused.

## What was considered and dropped

| Idea | Why not |
|---|---|
| The new device shows the code and the old one scans it, as Signal and WhatsApp do | A fake page can show its own code and get your account when you scan it. This has been done to Signal users. There you can remove a device again; here you cannot. |
| The account key in the QR code, locked with a password | A photo of it can be tried at leisure, for ever. |
| The 12 words in the QR code, as now | One photo is enough. |
| The QR code as a web address, so an ordinary camera opens a page | The code would end up in the browser history, and possibly in logs. |
| Only a yes, without six digits | Someone who was faster with a photo of the code could use the same device name. |
| The old device signs everything for the new one | Then the old device must always be on. |

## Rules

### PAR-001 The code holds nothing of your account
The QR code does not contain your words, key, address or name. Two codes made after each other have nothing in common but the version and the relays.
- Bug: none reported.
- Test: take twenty codes apart. There are only the four agreed parts, and an extra one makes the check fail. Every code has a new key and a new secret, also after a restart and in a second tab.
- Old app: its QR code is the 12 words as plain text.
- Sources: P72, NEW

### PAR-002 A code works once, and for five minutes
You see how long it still works, also while the digits and the question are shown. A device that scans it late gets only the time that is left. After that, after a use, or when you leave the page, it is dead, also after a restart. A new one is one press away. There is never more than one code at a time.
- Bug: none reported.
- Test: on the state table, with a clock the test controls: two valid devices at the same moment, in both orders; the same message twice; steps in the wrong order; a second tab; a time that runs out just before and just after each step. Always exactly one device is fixed, and an ended code never comes back. Then the end time itself: a valid step 1 one second before it and a yes one second after it: the account is given out zero times. The same with a yes exactly at the end time, and with the timer held up so that only the check at the yes can stop it. A yes one second before it works. Let the old device sleep past the end time and press yes: nothing is sent. Set the date of either device back: the code does not live longer.
- Sources: NEW

### PAR-003 With a PIN, the app asks for it before it shows a code
Someone who borrows your open app cannot add a device. One right PIN is good for one code.
- Bug: none reported.
- Test: a wrong PIN: no code is made and nothing is sent to a relay. The right one: one code. A new code asks again. Without a PIN the code is there at once.
- Sources: NEW

### PAR-004 Both screens show the same six digits
They appear on both sides before the account is sent. If they differ, you press no and your account has not left your device.
- Bug: none reported.
- Test: fixed examples of all steps give fixed digits on both sides. Change any single part, and `T` differs. Change `rN` after step 1: everything stops, without a question. A second device that answers with its own keys never gets the new device to show digits.
- Sources: NEW

### PAR-005 Nothing is sent before your yes
The question names the new device and shows the six digits. No answer within two minutes means no. "No" is as easy to press as "yes", and closing the page is no. After the yes it cannot be stopped any more, and the app says so.
- Bug: none reported.
- Test: count how often the key part gives out the account. It is zero for no, no answer, closing, a seal that does not fit, a restart, and a yes for another `T`. Let stop and yes, and the end of the time and yes, arrive in both orders: the first one wins, and it is given out once at most. A recording of the traffic is not enough here, because it cannot be read.
- Sources: NEW

### PAR-006 Someone with a photo of the code does not get in unnoticed
If someone else uses your code first, your own device says that the code has been used, and shows no digits. The old device then asks about digits you do not see on your new device, and says: "Does your new device show no digits? Then press no."
- Bug: none reported.
- Test: let a third device use a photo of the code first, and again second. First: your own device shows no digits, and after no the account was given out zero times. Second: the third device is refused, and yours goes on undisturbed.
- Sources: NEW

### PAR-007 The page warns for the real dangers
Above the code it says: "Only do this with your own device next to you. Nobody from support will ever ask for this." With the question, before you can press yes, it says that the new device gets your whole account, and that you cannot take that back or shut the device out from here.
- Bug: none reported.
- Test: the first line is there together with the code, the second together with the yes button, in every language, on the smallest phone, without scrolling.
- Sources: NEW

### PAR-008 A refused or dead code says so in plain words
A device only says what it knows. Refused, already used and run out are said when the other side told it, or its own clock did. If the other side just goes quiet, it says "No answer from your other device", not why. Each has one button to go on, and there is no endless waiting.
- Bug: none reported.
- Test: cause each one with a working connection: the right sentence within ten seconds. Then cause it while the other side is cut off: "No answer" when the time for that step is over, and never "refused".
- Sources: NEW

### PAR-009 "Added" is only said when the account is really saved
The new device saves first and confirms after that. A lost connection goes on by itself if it returns in time. The old device ends with one of these: added, not added, or "We don't know whether it arrived. Look at your new device."
- Bug: none reported.
- Test: let the save fail at every part of it: nothing is left on the new device, and the old one says "not added". Restart the new device just before and just after the save: it has nothing, or everything. Lose step 5, and then step 6: repeating does not save twice, and the old device never says "added" too early or "refused" when it does not know. Cut each side off at every step, for ten seconds and for ten minutes.
- Sources: NEW

### PAR-010 The new device says whose account it is
Before anything is saved it shows the name and picture, with "Open this account" and "This is not mine". After "not mine" nothing is kept, and the old device says that it was not added.
- Bug: none reported.
- Test: choose "not mine", close the app at the question, and wait until the time is over. Storage is the same as before each time, looked at while the question is open too, with every file, database and waiting list searched for the key, the words, the relay list and `P`, also in encrypted form by counting what was written. After "Open this account" they are in the protected account store only. In all cases they are in no log, error report, web address or count of use. And "added" was never sent. Without a network for the picture, the address is shown and the choice still works.
- Sources: NEW

### PAR-011 The new device is complete
It can do everything the old one can, including showing the 12 words as a backup. An account without words gets its key as a backup, as on the old device. What comes across after that is in `sync.md`.
- Bug: none reported.
- Test: add a device, wipe the old one, and add a third from the second. Do the same with an account made from a key. Send words that do not belong to the key: nothing is saved.
- Sources: P14, P34, NEW

### PAR-012 Your other devices tell you
All your devices show once that a device was added, with its name and the time. If it was not you, the message explains what you can do. The new device saves this note together with the account, and sends it through the normal sync until it has arrived.

If the old device did not know whether it worked, this note tells it, but only if both are true: the note came through the normal sync, encrypted and signed with your account key, and its `P` is the same as in the waiting record on this device. The name and the time are only for you to read and never decide anything. It does so whether the old device is still waiting for step 5 or has already given up. A note with another `P` is shown as a device that was added, and leaves the waiting record as it is.

Three things are stored in one go, all or nothing: the `P` is marked as seen, the message is put ready to show, and a waiting record with that `P` becomes "added". Until that has succeeded the note counts as not received, and is handled again. So a note can never be marked as seen while its pairing keeps waiting. A `P` already seen does nothing more, also after a restart.

The note shows that a device with your account key knows this `P`. It does not prove which machine that is: nothing in the app can, because all devices share one key.
- Bug: none reported.
- Test: add a third device. The first two both show it once, also one that was off at that moment, also when the note is sent five times or after a restart. Lose step 5: the old device goes from "we don't know" to "added" when the matching note arrives.
- Test: with a pairing waiting, send a valid note of another pairing, a late note of an earlier one, one with the same name and time but another `P`, and one with the right `P` but a wrong signature or from a stranger: it stays "we don't know". Let two devices with the same name wait at once: each note confirms only its own. Send the matching one twice: one message, one change.
- Test: the note before step 5. Let the matching note arrive while the old device is in "sent", and drop every step 5: it says "added" at once, and still does after the two minutes and after a restart. Then let step 5 arrive after the note, and the note after step 5: each time one message and one change. Let the note arrive just before, exactly at and just after the two minutes: always "added". Let storing it fail, or stop the app in the middle: after a restart the same note is handled again and the pairing becomes "added".
- Test: restart the old device after the yes and before the note, and the new one after the save and before the note is sent, and then both: the matching note still confirms. Stop the old device between storing the record and sending step 4: it says "we don't know", never "added". Let storing the record fail: nothing is sent. After "not mine" there is no note, and signing out removes the waiting record.
- Sources: NEW

### PAR-013 Without a camera you are not stuck
Without a camera, or if you refuse it, the app says so and offers the 12 words. Typing a code is not offered before it has been reviewed; from then on it is offered here first.
- Bug: none reported.
- Test: refuse the camera on a phone, and use a computer without one: you can go on with the 12 words. No screen, address or hidden setting opens typing a code. Once it is on: test each of the 32 characters, small letters, spaces, hyphens, `O`, `I`, `L`, and that `U` and other characters are refused.
- Sources: NEW

### PAR-014 The code never ends up in a web address
The wrong code is recognised: scanning a contact code here says that it is one, and where to use it. A device code scanned under "Add a contact" does the same. A device code is never opened as a link, and is never sent to a search, a contact lookup or a log.
- Bug: none reported.
- Test: scan each kind of code in each place, and broken ones. Afterwards the browser history, the address bar, storage, logs, error reports and all web requests hold no part of the code. Scan it with the ordinary camera of an Android phone and an iPhone and write down what happens: none of our pages or apps opens.
- Sources: NEW

### PAR-015 The code of the old app still works, only for signing in
As long as the old app is in use, its QR code with the 12 words is accepted on the sign-in screen, because the old app cannot make the new code. This is a separate way in, that shares nothing with the exchange above. The new app never makes such a code.
- Bug: none reported.
- Test: scan the code of the old app on the sign-in screen: you are signed in to that account. Scan it under "Add a contact" or in any other place: it says what it is and that nobody may see it, and does nothing more. In both cases the words are in no log, history, web request, search or contact.
- Sources: P72, NEW

### PAR-016 The pairing connection does not name your account
During the exchange the app uses only temporary keys, also to log in to a relay, on a connection that is used for nothing else. This does not make you invisible: a relay sees your network address, and can connect the pairing to the normal sync that starts right after it.
- Bug: none reported.
- Test: record everything both devices send and ask for on the pairing connections: whole messages with all their labels, the login and the requests. Your address, name and account signature are not in it. Do the same until the normal sync has started: that uses another connection, and the pairing connection is never logged in to with your account.
- Sources: NEW

## Questions for the principal

None. The principal decided on 2026-12-31 that the code works once, runs out, is confirmed on the old device and never holds the 12 words.
