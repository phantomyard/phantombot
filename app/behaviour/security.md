# Security and privacy

The key of your account, the PIN, what is encrypted, and what others can see.
Strangers are also in `messages.md` and `relays.md`, tools on your computer in
`desktop.md`. "Add a device" is in `pairing.md`.

## Your key

### SEC-001 Your key is never stored as readable text
On disk your key and your 12 words are always encrypted, in every place where the app keeps them. That includes waiting lists for files, copies for another device, and logs.
- Bug: none reported.
- Test: use every function, also a voice note that fails to upload, and then search all storage and the log for the key and the words. Nothing is found.
- Old app: a file or voice note that waits for a second try is stored with your readable key beside it.
- Sources: T:phantomchat/key-storage, T:fuzz/invariants/regression, CODE

### SEC-002 The key stays in one part of the app
Screens, cards, links and files from others never get at the key. The part that signs and decrypts gives back results only. Signing out removes it from memory too.
- Bug: none known.
- Test: from a screen, ask for the key: there is no way to get it. Sign out, and nothing in the app can still sign.
- Sources: T:phantomchat/key-storage, R:logout-data-cleanup-2, CODE

### SEC-003 The backup is only shown when you ask
The 12 words or the key appear after an extra press, and after the PIN if there is one. They disappear after a minute and when you leave the page or the app goes to the background. Copying says that it worked, or that it did not.
- Bug: in the desktop app copying the words did nothing, without saying so.
- Test: show them, wait a minute, and look again: gone. Do it with a PIN and with a wrong PIN. Refuse the clipboard: there is a message.
- Sources: C71d98f5, P14, P72, I215

## PIN

### SEC-010 With a PIN, the app asks for it at every start
You choose a PIN of 4 to 6 digits or a longer password, and type it twice. From then on nothing of your account is on the screen before you have entered it. With the right one you are in, at every start, also after an update.
- Bug: none reported.
- Test: set a PIN and restart. The app asks for it, the right one opens your chats, and a wrong one does not. Do the same with a password, and after an update.
- Old app: **setting a PIN locks you out.** At the next start the app hangs and then stays empty, and never asks for the PIN. Proven on the live app (1.0.603) with a test account. Only clearing the browser's data and entering the 12 words helps.
- Sources: T:phantomchat/lock-screen, CODE

### SEC-011 Before a PIN, the app makes sure you have your 12 words
Turning on a PIN first asks whether you have your backup, with a button to see it.
- Bug: none reported.
- Test: set a PIN on an account whose backup was never confirmed. The question comes first.
- Sources: CODE

### SEC-012 Forgotten is not lost
The screen that asks for the PIN has "forgotten". With the 12 words, or the key for an account without words, you set a new one and keep your chats. Words of another account are refused.
- Bug: none reported.
- Test: use it with the right words, with those of another account, and for an account with a key only.
- Old app: the screen that asks for the PIN has such a button, but it does nothing, and that screen never appears (SEC-010). The recovery that works is inside the settings, where you cannot come without the PIN, and it accepts only the words, not a key.
- Sources: T:phantomchat/lock-screen, CODE

### SEC-013 The PIN can be changed or removed
Both ask for the current one first. If saving fails, the old one keeps working.
- Bug: none known.
- Test: change it, remove it and restart after each. Cut off the save halfway: the old PIN still opens the app.
- Sources: T:phantomchat/lock-screen, T:phantomchat/key-storage

### SEC-014 Guessing is slow
After five wrong tries you wait, longer each time, also after a restart. Nothing is ever deleted because of wrong tries.
- Bug: none reported.
- Test: enter six wrong codes, restart, and try again. You still have to wait.
- Old app: the PIN that protects the key has no limit. A second, older passcode screen makes you wait 60 seconds after more than five wrong tries, also after a restart, but that screen cannot be reached (SEC-015).
- Sources: CODE

### SEC-015 You can lock the app while it runs
With a PIN there is a button to lock it, and it can lock itself when you have not used it for a while: off, 5 minutes or 1 hour. While locked it stays connected and shows only that there is a new message (see NTF-013).
- Bug: none reported.
- Test: lock by hand and by waiting, with each of the three choices, also when the computer slept in between. Nothing can be read, new messages are there after opening, and all tabs lock together.
- Old app: that screen exists, but cannot be reached.
- Sources: CODE

## What others can see

### SEC-020 Only you and the other side can read a message
Messages, answers, changes, files, reactions, ticks and "is working" are all encrypted. A relay sees for whom something is, but not from whom, nor what it is.
- Bug: none known.
- Test: record everything a relay receives while you use every function. No text, emoji, name or address of the sender can be found.
- Old app: reactions in a direct chat are readable, with both addresses and the emoji.
- Sources: T:phantomchat/nip17-giftwrap, T:phantomchat/nip17-messaging, T:phantomchat/nip44-crypto, T:fuzz/invariants/regression, CODE

### SEC-021 Nobody can pretend to be someone else
Who sent a message, change, delete, reaction or tick follows from the signature and never from a name in the text. Something with a wrong signature disappears silently.
- Bug: none known.
- Test: send each of these with another sender in the text, and with a damaged signature. Nothing changes on the screen or on disk.
- Sources: T:phantomchat/nip44-crypto, T:fuzz/invariants/regression, CODE

### SEC-022 It works with phantoms and other apps of the same standard
The way of encrypting stays the public one. The app puts the real time of sending on the outside, because phantoms and the old app count on that. It also takes in messages from apps that put a random time there, up to two days back, as the standard advises. They stand in the chat at their real time.
- Bug: none known.
- Test: exchange messages with a phantom, the old app and one other app, in both directions. Then send messages with an outside time of one and two days ago to an app that is up to date. They arrive at once and only one time.
- Old app: such messages do not arrive, not even after a restart. Seen on the live app (1.0.603): three were sent and none came, while the same three with the real time did.
- Sources: T:phantomchat/nip17-giftwrap, T:phantomchat/nip17-messaging, P14

### SEC-023 What a message contains cannot take over the app
Text, names, cards, links and pictures from others are only shown. They never run anything, and nothing is fetched from an unknown place without you asking.
- Bug: none known.
- Test: send texts, names, file names and cards with code in them, and links to pictures elsewhere. They are plain text, and nothing is fetched.
- Sources: CODE

### SEC-024 A log is safe to share
The log and a problem report contain no messages, names, keys or full addresses.
- Bug: none known.
- Test: use every function, make a report and search it.
- Sources: CODE

## Questions for the principal

None. The principal decided on 2026-12-31: the app can lock itself while it runs, in the first version (SEC-015).
