# Signing in, starting and updating

A new account, coming back with an existing one, starting the app, and getting a
newer version in the browser. The PIN is in `security.md`, log out and reset are
in `deletes.md`, and the desktop app's own updates are in `desktop.md`.

## A new account

### SGN-001 You can start without a phone number or email
The first screen has two choices: make a new account, or use one you already have. One press makes an account, and it works without a network. The network is only needed to send.
- Bug: none known.
- Test: open a clean app without a network and make an account. You arrive at an empty chat list. Switch the network on, and a contact can write to you.
- Sources: T:phantomchat/onboarding-npub, T:phantomchat/e2e-onboarding-integration, T:phantomchat/e2e-chat, Cbdc9106, P17

### SGN-002 A new account tells you to keep your 12 words
The app says plainly that the 12 words are the only way back if this device is lost. You can write them down at once or do it later. Until you have done it, a quiet line in the settings and above the chat list reminds you. The words are never on the screen without you asking for them.
- Bug: none reported.
- Test: make an account. The app offers the 12 words before the first chat. Choose "later", restart, and the reminder is there. Confirm you have them, and it is gone for good.
- Old app: it never mentions the 12 words when you make an account. Seen on the live app. Someone who loses the device has lost the account.
- Sources: CODE

### SGN-003 The account is only "ready" when it is really saved
If the account cannot be stored on this device, the app says so and stays on the same screen, with a button to try again.
- Bug: none reported.
- Test: let storing fail (private window, full disk) and finish the last step. There is an error, and no empty app.
- Old app: a failed save goes on as if it had worked, and the account is gone after a restart.
- Sources: CODE

### SGN-004 Your name is asked once and may stay empty
At the end you see your picture and can type a name of at most 50 letters, or skip it. Someone who signs in with an existing account is not asked again: name, text and picture come from the account.
- Bug: none known.
- Test: make an account with a name and one without. Sign in to the first on a second device: name and picture are there and nothing is asked.
- Old app: it also asks for a name when you sign in with an existing account.
- Sources: Cbdc9106, T:e2e/e2e-batch3, T:e2e/e2e-batch2, CODE

### SGN-005 A start never overwrites your profile
Your public profile changes only when you change it yourself. A device that knows only your name does not send that around as if it were everything.
- Bug: every start wiped picture, text and website from the profile that others see.
- Test: fill in all fields on device A. Sign in on device B and restart it a few times. All fields are still there for a contact.
- Sources: T:phantomchat/ui-integration, CODE

## An account you already have

### SGN-010 You can sign in with your 12 words
There are 12 numbered boxes. You can type them, with a space going to the next box, or paste all 12 at once, with capitals and extra spaces allowed. Backspace in an empty box goes back one.
- Bug: the boxes were hard to see, and the numbers were partly cut off.
- Test: sign in by typing, and again by pasting words with capitals, double spaces and line breaks. Both give the same address as before.
- Sources: C168a0d4, Cf5047ff, C3ac9620, T:e2e/e2e-seed-recovery, T:phantomchat/onboarding-npub, T:phantomchat/nostr-identity

### SGN-011 A typing mistake is pointed out
A word that is not on the list is marked in its own box. If all words exist but do not belong together, the app says that. Continuing is only possible with a valid set.
- Bug: none known.
- Test: change one letter: that box is marked. Swap two words: there is a message, and you cannot go on.
- Old app: it only says that the phrase is invalid, not which word.
- Sources: T:phantomchat/onboarding-npub, T:phantomchat/nostr-identity, CODE

### SGN-012 The same words give the same account everywhere
The 12 words lead to the same address in the old app, the new app and other apps that follow the same standard.
- Bug: none known.
- Test: use the published test words of the standard and compare the address. Then sign in to an account made in the old app.
- Sources: T:phantomchat/nostr-identity, T:phantomchat/migration

### SGN-013 You can also sign in with a private key
A key from another Nostr app is accepted, as text or as a QR code. Such an account has no 12 words. The app says that this key is then your backup, and never shows an empty list of words. It still works after a restart.
- Bug: an account made from a key could not be opened again after a restart.
- Test: sign in with a key and restart twice. The account opens, and the backup page shows the key and no words.
- Sources: P14, P34, T:phantomchat/nostr-identity

### SGN-014 A second device is added with one code
"Add a device" shows one code that works once and for a short time. The code never contains the 12 words or the key. The 12 words are for backup only. How it works is in `pairing.md`.
- Bug: typing 12 words on a phone was too much work, so a QR code with the words in it was added.
- Test: add a phone with the code. Scan the same code again, or after it has run out: it is refused. Read the code with another app: there are no words and no key in it.
- Old app: the QR code holds the 12 words themselves, and there is a second, confusing QR code beside it.
- Sources: P72, CODE

### SGN-015 A new device fills itself
After signing in you see that your chats are being fetched, and they appear as they come in. What comes across is in `sync.md`. An empty list is only called empty when fetching is finished.
- Bug: none known.
- Test: sign in on a new device with an account with many chats, on a slow network. There is a sign that it is working, and never "no chats yet" in between.
- Sources: T:phantomchat/e2e-ui-flow, CODE

### SGN-016 An account from the old app comes along
The first time the new app starts where the old one was used, it takes over the account, chats, contacts, groups and settings. If that fails, nothing in the old place is removed and the app says so. It never starts as if you were new.
- Bug: a failed move looked like a new, empty account.
- Test: use data of a real old app, including one with a private key only and one with a PIN. All arrive. Break the move halfway: the old data is whole, there is a clear message, and the next start tries again.
- Sources: T:phantomchat/desktop-switch, T:phantomchat/migration, P560, I554, P555, P557, I556

## Starting

### SGN-020 The list is there at once, network or not
Someone who comes back sees the chat list with its last lines from this device. No relay, server list or sync may hold that up. On an average phone it takes less than two seconds.
- Bug: the start waited for the relays, up to ten seconds without a network.
- Test: start with a full account, on a fast network, a very slow one and none. The time to a list you can use is the same.
- Sources: D:PERF-STARTUP, P25, T:phantomchat/onboarding-ready-gate-wiring, T:phantomchat/phantomchat-ready-gate, T:phantomchat/chat-list-paint

### SGN-021 There is never a black or empty screen
The start screen stays until there is something to use: the list, the first screen, the code question or an error. It goes away at once then. After sleep you keep seeing your messages while new ones are fetched.
- Bug: between the start screen and the list there were 10 to 15 seconds of black. After sleep it was black too.
- Test: record a cold start and a return after an hour of sleep. No frame is empty.
- Sources: P120, P134, Cd28eff0, C6afe81f, T:phantomchat/e2e-ui-flow, T:e2e/e2e-dev-boot-smoke

### SGN-022 The start screen is honest
It shows the logo, the name and movement. If it shows progress, that follows what is really happening, and it is only full when the app is ready.
- Bug: the bar was full after a moment and then stood still for seconds.
- Test: make one step slow on purpose. The bar waits there and says what it is doing, and is not full before the list is there.
- Sources: P228, Ce911631, P123, Cf34df2e

### SGN-023 A start that fails says so
If the account cannot be opened or the storage does not answer, there is a screen within ten seconds that says what is wrong, with "try again" and "report a problem". It never removes data by itself.
- Bug: a start that got stuck showed the start screen for two minutes and then an empty page.
- Test: damage the stored account, let the storage hang, and stop the part that works in the background. Each gives that screen, and trying again works after the cause is gone.
- Sources: I246, C35d7b04, T:phantomchat/invoke-manager-method, CODE, Cb971273

### SGN-024 If the working part of the app stops, you notice it and it comes back
When the part that stores and fetches no longer answers, the app restarts it. If that does not help, it says so. What you were typing stays.
- Bug: after a while the desktop app was a white window that no longer did anything.
- Test: stop that part while the app is open. Within ten seconds everything works again, or there is a message. The reason is in the log.
- Sources: I246, I243, I244, P245

### SGN-025 Starting does not reshuffle
Rows that are already right stay in place while the rest comes in. An archived chat stays archived, a deleted contact stays away, and one you added again stays.
- Bug: chats came back or moved from the archive at a start.
- Test: archive a chat, delete a contact, add another one again, and restart three times, with and without a network.
- Sources: T:phantomchat/phantomchat-launch-reconcile-wiring, T:phantomchat/dialog-index-keys, T:phantomchat/isarchivedpeer-loud-failure, P331, I293

### SGN-026 A phone starts with the list, a computer with a chat
On a phone you start in the list. On a computer the top chat is open. If a link or a notification asked for a chat, that one opens.
- Bug: none known.
- Test: start on both, and once through a notification for the third chat.
- Sources: T:phantomchat/phantomchat-launch-reconcile-wiring, CODE

### SGN-027 Your data is not cleared by the browser
The app asks the browser to keep its storage. If the browser refuses, the app says at a quiet moment that installing it helps.
- Bug: none known.
- Test: let the browser refuse. There is one hint and no repeat at every start.
- Sources: CODE

### SGN-028 The app works in more than one tab
Two tabs of one account show the same and send nothing twice. If one tab has a newer version, the older one asks to be reloaded.
- Bug: after an update the message "another tab is newer" came back at every start, although there was no other tab.
- Test: open two tabs, send in one and see it in the other. Update one: the other asks once, and is then up to date.
- Sources: I223, P225, T:phantomchat/version-overlay-hard-reload, T:cacheStorageKeys

## Installing and a newer version, in the browser

### SGN-040 You can install the app
Where the browser can install with one press, the app offers it once per visit, and there is always a button in the menu. Elsewhere the button explains how to do it. Someone who has installed it does not see it any more.
- Bug: none known.
- Test: on Android, iPhone and Firefox: the button works or explains. After installing it is gone.
- Sources: P4, Ce889310

### SGN-041 The icon looks right
The installed icon fills its shape, without a white ring, on a dark background.
- Bug: Android put a small logo on a white circle.
- Test: install on Android with round and square icons.
- Sources: P5, P16

### SGN-042 It starts without a network
An installed app opens without a network, with everything you have seen before. A missing extra, such as one emoji, does not stop the installation of the app.
- Bug: one file that failed made the whole installation fail, or the app opened with an error.
- Test: install, close, switch the network off and open every screen. Block one emoji during installation: the app still works.
- Sources: C71ece8b, C90368d1, Ca212e1e, C854a605, C60e16c2, Cde7d25b, C3e8c3ee, C6fe4bd6, I357, I356, Cfa11cc0, Cfb56a9d, R:service-worker-install-precache-1, R:service-worker-install-precache-3

### SGN-043 You hear about a new version and choose when
A quiet message says that there is a new version. One press gives it to you, and you land in the same chat with your unsent text. The app never reloads by itself while you are using it.
- Bug: people used an old version for days without knowing.
- Test: put a new version online while a chat is open with half a message. The message comes within ten minutes, nothing reloads, and after the press you have the new version and your text.
- Sources: P2, T:e2e/e2e-update-consent-flow, T:e2e/e2e-update-popup, C431b59e, CODE

### SGN-044 "Update" really updates
After the press you have the new version, at once and every time. Old copies in the browser cannot bring the old one back. Account, chats and settings stay.
- Bug: the button loaded the old version again, and the message came back without end.
- Test: update with an old copy still in the browser's memory. One press is enough, the message does not return, and everything is still there.
- Sources: P225, I223, T:phantomchat/version-overlay-hard-reload, C3d7e5dd

### SGN-045 A button still works after an update online
If you open a screen whose files were replaced online, the app fetches the new version and opens that screen. If that does not help, it says so and does not keep reloading.
- Bug: after an update some buttons did nothing until you reloaded by hand.
- Test: open the app, put a new version online, and open a screen you have not used. It opens, or there is a message. Break the new version: there is at most one reload.
- Old app: still wrong, the button does nothing.
- Sources: I534, CODE

### SGN-046 Stable and Preview use the same account
You can choose the tested version or the newest one, in one place. The choice is remembered, and account and chats are the same in both. Going back never damages data, and a cancelled choice changes nothing.
- Bug: there were two settings for this, which could disagree.
- Test: switch to Preview and back, and cancel once. The chats are the same, and the choice is right after a restart.
- Sources: P269, P288, I270, I290, T:applicationChannelShell, T:phantomchat/updates-single-control, T:phantomchat/channel-smoke-locator

## Questions for the principal

None. The 12 words at the start (SGN-002) can be put off, so they do not make starting harder.
