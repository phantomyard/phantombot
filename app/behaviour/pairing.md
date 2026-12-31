# Add a device

How a second phone or computer gets your account, without the 12 words. First the
design, then the rules with their tests. Nothing here is built before a second
reader has reviewed it.

"Old device" is the one that is signed in. "New device" is the one being added.

## What a person does

1. Old device: main menu, "Add a device". It shows a QR code, and below it the same code as ten letters and digits.
2. New device: "I already have an account", then "Scan from my other device". Without a camera you type the ten characters.
3. Both screens show the same six digits.
4. Old device: "Add 'Firefox on Windows'? Only say yes if it shows 402 913 too." You press yes or no.
5. The new device opens your account and fills itself.

## What it protects against

| Someone who | gets |
|---|---|
| runs a relay, or records all traffic | times, sizes and network addresses, from which it may guess which account this is; not the key, the code or the names |
| photographs the QR code or hears the ten characters | nothing without your yes. At most they use the code up, and you make a new one |
| sits between both devices | different digits on the two screens, except for one chance in a million per try |
| finds an old code or an old recording later | nothing. The keys that could open it are gone |

It does **not** protect against:

- **Someone who talks you into it.** If you show a stranger the code and press yes for their device, they have your account.
- **Someone holding your open, unlocked device without a PIN.** They can also read your 12 words there.
- **A new device that is itself infected.**
- **A lost device.** All devices share one account key, so a device that was added cannot be shut out from another one. Signing out on the device itself removes the key there. Shutting out a lost one needs a new account, or a key per device, which today's phantoms and apps do not support. The app says this before you press yes.

## The exchange

Known building blocks only: the order of steps is that of "numeric comparison" in Bluetooth, and the encryption is the same as for messages (NIP-44). Nothing is invented here on purpose.

**The code.** For every code the old device makes a new random key pair `O` and a random 50-bit secret `c`, which is the ten characters. A temporary address `A` is worked out from `c`, so both sides can find each other. The QR code holds a version number, `c`, the public half of `O` and at most three relay addresses. It holds no account, name, words or account key.

The new device makes its own new key pair `N` and a random value `rN`. The old device makes a random value `rO`.

| Step | From, to | What | Encrypted for |
|---|---|---|---|
| 1 | new to `A` | a seal on `N` and `rN`: a hash that shows neither, but fixes both | `A` |
| 2 | old to new | `rO` | `N` |
| 3 | new to old | `rN` and the name of the device | `O` |
| - | both | compute six digits from `O`, `N`, `rO`, `rN` and `c`, and show them | |
| 4 | old to new, only after yes | the account key, the 12 words if there are any, the relay list | `N` |
| 5 | new to old | "it works", signed with the account key over the whole exchange | `O` |

Rules for the builder:

1. After step 1 the old device accepts only that `N`. Any other gets "this code has already been used".
2. The old device checks the seal in step 3. If it does not fit, everything stops.
3. With a scanned code, the new device accepts step 2 only from the `O` in the QR code. With a typed code it cannot know `O`; there the six digits carry the protection.
4. **The order is the protection.** Without the seal, someone in the middle can keep trying until both sides show the same six digits. In a trial that took 382,091 guesses, a moment's work. With the seal each try needs a new code and a new person pressing yes.
5. Every hash and derived key has its own label and the version number, and lengths are included, so nothing can be read as something else. Step 4 and 5 are bound to the hash of steps 1 to 3.
6. `O`, `N`, `c`, `rO` and `rN` live in memory only, in the part of the app that holds keys (SEC-002), and are wiped at the end, at a stop and at a restart. Never in storage, a log or the screens' code, except the code itself while it is shown.
7. The old device's own clock decides when a code has run out, not the time in a message.
8. A message that cannot be decrypted, or has a wrong signature or an unknown step, is ignored and does not use up the code.

**Over the relays.** The messages use kind 21050, the type for short-lived signals between devices. The old apps never see them, because they are addressed to temporary keys. Both sides listen on up to three relays and send on all of them, repeat until there is an answer, and ignore doubles. For a typed code both use the app's own standard relays.

Measured on 2026-12-31 with throwaway keys, on all four standard relays: the whole exchange arrives in about a second. Two things the design has to live with:

- Our own two relays want a login first, and refuse message types they do not know. A temporary key may log in, and kind 21050 passes. A new type would first need a change on the relays. **Never log in with the account key here:** that would tell the relay whose device it is.
- **All four relays still gave the messages back two seconds later, although this type is not meant to be stored.** Two of them still did after more than a minute. So safety may not depend on relays forgetting. It rests on the temporary keys being gone.

## What was considered and dropped

| Idea | Why not |
|---|---|
| The new device shows the code and the old one scans it, as Signal and WhatsApp do | A fake page can show its own code and get your account when you scan it. This has been done to Signal users. There you can remove a device again; here you cannot. |
| The account key in the QR code, locked with a password | A photo of it can be tried at leisure, for ever. |
| The 12 words in the QR code, as now | One photo is enough. |
| Only a yes, without six digits | Someone who was faster with a photo of the code could use the same device name. |
| The old device signs everything for the new one | Then the old device must always be on. |

## Rules

### PAR-001 The code holds nothing of your account
Neither the QR code nor the ten characters contain your words, key, address or name. Two codes made after each other have nothing in common but the relays.
- Bug: none reported.
- Test: read twenty codes with another app and search them for the words, the key and the address, in every spelling. Nothing is found.
- Old app: its QR code is the 12 words as plain text.
- Sources: P72, NEW

### PAR-002 A code works once, and for five minutes
You see how long it still works. After that, after a use, or when you leave the page, it is dead, also after a restart. A new one is one press away. There is never more than one code at a time.
- Bug: none reported.
- Test: use a code twice; use one after five minutes, with the clock of the new device wrong by an hour; close the page and use it; open the page in two tabs. Only the last code works, and only once.
- Sources: NEW

### PAR-003 With a PIN, the app asks for it before it shows a code
Someone who borrows your open app cannot add a device.
- Bug: none reported.
- Test: with a PIN, open the page and enter a wrong one: no code. Without a PIN the code is there at once.
- Sources: NEW

### PAR-004 Both screens show the same six digits
They appear on both sides before anything is sent. If they differ, you press no and nothing has left your device.
- Bug: none reported.
- Test: put a device in between that answers both sides itself. The digits differ. Do the exchange a hundred times without it: they are always equal.
- Sources: NEW

### PAR-005 Nothing is sent before your yes
The question names the new device and shows the six digits. No answer within two minutes means no. "No" is as easy to press as "yes", and closing the page is no.
- Bug: none reported.
- Test: record all traffic, and stop at the question, press no, wait, and close the page. The message with the account is never in it.
- Sources: NEW

### PAR-006 A photographed code is worth nothing
If someone else uses your code first, your own device says that the code has been used, and shows no digits. The question on the old device then has digits you do not see on your new device.
- Bug: none reported.
- Test: let a third device use a photo of the code first, and again second. In both cases it gets no account, and your own device works with a new code.
- Sources: NEW

### PAR-007 The page warns for the one real danger
Above the code it says: "Only do this with your own device next to you. Nobody from support will ever ask for this." Before the yes it says that you cannot shut out a device from here later.
- Bug: none reported.
- Test: both lines are there in every language, on the smallest phone, without scrolling.
- Sources: NEW

### PAR-008 A refused or dead code says so in plain words
Refused, run out, already used, and no network each have their own sentence and one button to go on. There is no endless waiting.
- Bug: none reported.
- Test: cause each of the four, on both sides. Within ten seconds there is the right sentence, and the button works.
- Sources: NEW

### PAR-009 A lost connection halfway does no harm
If the network returns in time, it goes on by itself. If not, both sides stop cleanly. The old device says "added" only when the new one has confirmed; otherwise it says that it does not know whether the account arrived.
- Bug: none reported.
- Test: cut the network at each of the five steps, on both sides, for ten seconds and for ten minutes. The new device has the whole account or nothing, and the old one never says "added" wrongly.
- Sources: NEW

### PAR-010 The new device says whose account it is
Before it opens, it shows the name and picture, with "this is not mine". Then nothing is kept.
- Bug: none reported.
- Test: scan the code of another account and choose "this is not mine". The device is as empty as before.
- Sources: NEW

### PAR-011 The new device is complete
It can do everything the old one can, including showing the 12 words as a backup. An account without words gets its key as a backup, as on the old device. What comes across after that is in `sync.md`.
- Bug: none reported.
- Test: add a device, wipe the old one, and add a third from the second. Do the same with an account made from a key.
- Sources: P14, P34, NEW

### PAR-012 Your other devices tell you
All your devices show once that a device was added, with its name and the time. If it was not you, the message explains what you can do.
- Bug: none reported.
- Test: add a third device. The first two both show it once, also one that was off at that moment.
- Sources: NEW

### PAR-013 It works without a camera
A computer without a camera takes the ten characters. Capitals, spaces and letters that look alike, such as O and 0, do not matter. Refusing the camera leads to the same field.
- Bug: none reported.
- Test: add a computer by typing, in small letters and with spaces. Refuse the camera on a phone.
- Sources: NEW

### PAR-014 The wrong code is recognised
Scanning a contact code here says that it is one, and where to use it. A device code scanned under "Add a contact" does the same. An ordinary camera app gets a page that explains where to scan.
- Bug: none reported.
- Test: scan each code in each place, and with the camera of an Android phone and an iPhone.
- Sources: NEW

### PAR-015 The code of the old app still works for signing in
As long as the old app is in use, its QR code with the 12 words is accepted on the sign-in screen, because the old app cannot make the new code. The new app never makes such a code.
- Bug: none reported.
- Test: scan the code of the old app in the new one. You are signed in to that account, and the words are in no log or history.
- Sources: P72, NEW

### PAR-016 The relays learn nothing about whose device it is
During the exchange the app uses only temporary keys, also to log in to a relay.
- Bug: none reported.
- Test: record everything a relay receives until step 5. Your address is not in it, and no relay is logged in to with your account on that connection.
- Sources: NEW

## Questions for the principal

None. The principal decided on 2026-12-31 that the code works once, runs out, is confirmed on the old device and never holds the 12 words.
