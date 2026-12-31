# Settings and your profile

What each setting does, and whether the new app needs it. Where it
goes is in "The new menu" below, which follows "Simpler settings" in issue #1283. Relay
settings are in `relays.md`, notification settings in `notifications.md`, log out,
reset and delete account in `deletes.md`.

## How settings behave

### SET-001 A setting does what it says, at once
It works as soon as you change it, without starting again, and is the same after a restart and an update. If it cannot be stored, the app says so and shows the old value.
- Bug: one choice looked saved, but was never stored and changed nothing.
- Test: change every setting, look at the effect, restart, look again. Make storing fail once.
- Old app: changing the theme starts the app again, and a choice that cannot be stored is silently lost.
- Sources: P322, Cd0e65cf, T:e2e/e2e-ui-theme, CODE

### SET-002 Every row opens something, on a phone too
No row, page or button leads to nothing, to an empty page or to something this app does not have.
- Bug: the page for the PIN was empty. Settings closed again right after it opened. There were rows of the Telegram app that could not work.
- Test: open every row on a phone, on a computer and with a narrow list. Each page has content, and Back returns to where you were.
- Sources: P13, P341, Ce54c3ad, Ca4e938d, T:phantomchat/phantomchat-security-tab, T:e2e/e2e-pin-passphrase-tab

### SET-003 A slow part does not hold up a page
Menus and pages open at once with what the app knows, and fill in the rest later.
- Bug: a menu waited for an answer that never came.
- Test: block the network and make storage slow. Every settings page opens within a moment.
- Sources: C2e67aaa, CODE

### SET-004 Settings belong to this device
Theme, text size, keys and notifications can differ on your phone and computer. Your profile is the same everywhere.
- Bug: none known.
- Test: choose another theme and text size on one device. The other keeps its own.
- Sources: P322, CODE

## Your profile

### SET-010 You see who you are signed in as
Settings and the main menu show your picture, name and short address. A press copies the whole address and says so.
- Bug: after a restart the menu showed a drawing instead of your picture.
- Test: set a picture, restart twice and open the menu. Press the address and paste it.
- Sources: C0475a1b, C2e67aaa, T:e2e/e2e-hamburger-avatar-reload, T:e2e/e2e-profile-blossom, R:ui-components-4

### SET-011 You can change your name, text, website and picture on one page
A name has at most 70 characters, a text 255. Limits show while you type. "Save" is there when something has changed. There is one name, not a first and a last name.
- Bug: none known.
- Test: change each field alone and all together, restart, and look from a contact's app.
- Sources: C2e67aaa, Ccbe9b37, Ca1246d3, T:fuzz/actions/profile, T:e2e/e2e-profile-blossom, CODE

### SET-012 A change reaches your contacts and other devices
Without a connection it is kept and sent later. The page says "Saved" only when that is true, and your contacts see it without starting again.
- Bug: after a restart the app sent out a profile with only the name, and so wiped your picture and text everywhere.
- Test: change your name offline, connect, and look at a contact and your second device. Restart three times: nothing is lost.
- Old app: it goes to one relay. If that fails it says so, but does not try again.
- Sources: T:fuzz/invariants/profile, T:e2e/e2e-hamburger-avatar-reload, R:bubble-rendering-1, CODE

### SET-013 A picture that cannot be uploaded is not lost
You keep the page with your choice and can try again. The rest can be saved without it. It works whatever protection your account has, and tries another server if one fails.
- Bug: people with a PIN or an imported account lost each new picture without a word.
- Test: with no protection, a PIN and an imported key, upload with the first server down and with all of them down.
- Old app: it saves the rest, closes the page and drops your picture.
- Sources: C2e67aaa, T:e2e/e2e-profile-blossom, CODE

### SET-014 You can also take your picture away
Then the drawing comes back, for your contacts too.
- Bug: none reported.
- Test: remove your picture and look on another device and at a contact.
- Old app: you can only replace it.
- Sources: CODE

### SET-015 A readable address is checked before it says "verified"
You can link an address such as name@site. The app shows what to put on that site, checks it when you ask, and gives the reason if it fails. Capitals do not matter. It is stored only after a good check.
- Bug: none known.
- Test: check a right one, one of somebody else, a missing one and a site that is down. Reopen the page.
- Old app: when you come back it says "verified" without checking.
- Sources: T:phantomchat/nip05, T:e2e/e2e-profile-blossom, T:fuzz/actions/profile, CODE

## Text, time and movement

### SET-020 You choose the size of the text in messages
From 12 to 20, and 15 to begin with. It changes while you slide. Cards, code and time go along, and nothing falls out of its bubble.
- Bug: the first size was too large. People who had never chosen one kept the old size.
- Test: set 12 and 20 and look at text, code, a table and a card on a phone.
- Sources: P561, T:phantomchat/text-size-default, CODE

### SET-021 Time is shown in 24 hours unless you choose otherwise
The choice for 12 or 24 hours holds for messages, the list and dates everywhere.
- Bug: the first setting was not the one people here use.
- Test: change it and look at the list, a message and a day.
- Sources: Ca121e12, CODE

### SET-022 Less movement in one switch
It stops animations and films that play by themselves. The app stays complete: nothing disappears with it.
- Bug: none known.
- Test: switch it on. Open, close, send and receive: no movement, all functions.
- Old app: there are fourteen switches, several for things that do not exist here.
- Sources: P341, CODE

### SET-023 The app speaks one language well
No code names, empty labels or half-translated words, also after an update changed a text.
- Bug: new texts showed as code names after an update, because the old list was kept. Some counts stayed empty.
- Test: update from an older version and open every page.
- Sources: Cabd8895, Ce7dce00

## Help

### SET-030 You can see the version and what is new
Settings shows the version that really runs, with a link to its notes. It can be copied for a report.
- Bug: the version was fixed in the text and out of date. The link led to a page that did not exist.
- Test: update and compare the number. Press the link.
- Sources: C7a56f43, Cc58dc61, P210, T:e2e/e2e-branding, T:phantomchat/install-app-electron-and-report-bug

### SET-031 You can report a problem from the app
In public on our site, or as a private message to the makers. The report has the version, system and screen size, and you see that before it goes. It never has your key, names or messages. An empty report is refused, and a failed one keeps your words.
- Bug: the link for a public report led to a page that did not exist.
- Test: send both kinds, once without a connection. Read what is in them.
- Old app: you do not see what is added.
- Sources: C9e5318f, C3b929fd, Ca4e938d, P210, T:phantomchat/install-app-electron-and-report-bug, CODE

### SET-032 There is a log you can hand over
It keeps the last errors of this device and stays there until you save it to a file. The app warns that names can be in it. Keeping it never slows the app or blocks anything.
- Bug: after a freeze nobody could see what had happened. The first log was copied completely every two seconds, and one failed write stopped it for good.
- Test: cause an error, restart, save the log and find it. Fill the storage: the app keeps working.
- Sources: P250, P255, I254, P249, T:phantomchat/diagnostics-log, CODE

## Finding your way

### SET-040 Everyday things take two presses at most
From the chat list, "Add a device", "Add a contact" and "My contact code" are one or two presses away. Every other setting is on a page that opens straight from Settings, except what is under "Advanced".
- Bug: none reported.
- Test: count the presses to each row of "The new menu", on a phone and a computer.
- Old app: the code for a second device is five steps deep, under the recovery words.
- Sources: P72, CODE

### SET-041 The codes cannot be mixed up
"Add a device" and "My contact code" are never on one page, and each says in one line what it is for. Scanning the wrong one names it and says where to find the right one.
- Bug: none reported.
- Test: scan each code in the place meant for the other, and a code from another app. Each gives a clear line, and nothing is added or signed in.
- Old app: one page shows two codes that look alike, with a third one elsewhere in the menu.
- Sources: P72, CODE

### SET-042 Technical words stay under "Advanced"
Everywhere else the app uses ordinary words, and no "npub", "nsec", "seed" or "relay".
- Bug: none reported.
- Test: search the texts of all other screens for these words.
- Sources: CODE

## The new menu

**Proposal, waiting for the principal's yes.** No settings screen is built before that.

The main menu, at your own picture above the chat list:

| Row | What it opens |
|---|---|
| Your picture and name | Profile |
| Add a contact | CNT-001 |
| My contact code | the code others scan to add you, with copy and share |
| Add a device | SGN-014 |
| Settings | the pages below |
| Lock now | only when you have a PIN |

Settings, in this order:

| Page | What is on it |
|---|---|
| Add a device | the same page as in the main menu |
| Profile | picture, name, text, website |
| Notifications | on or off, what they show, sound, also when the app is closed |
| Appearance | light, dark or system; text size; less movement; 12 or 24 hours; which folder opens first. On a computer also: folders at the left or on top, and which key sends |
| Privacy and security | show when I read, work and am online; PIN; back up my account |
| Phantom models | desktop only: decision, voice and memory (DSK-040) |
| This computer | desktop only: start with the computer, keep running when closed, what the app may use, updates |
| Help | version and what is new, report a problem, save the log, install the app (browser only), Advanced |
| Log out | asks first; "Delete account" is on the same page |

Advanced, for people who know what they are looking for: readable address, private key for other apps, state of the relays, server for notifications, Preview or Stable (desktop), and reset the data on this device.

What belongs to one chat or phantom is not in Settings but in the pane of that chat: name, mute, members, and the models of that phantom.

If the principal answers a question below or in another part differently, only that row changes: the switch in Privacy (`relays.md` 2), a page for relays (`relays.md` 1), closed-app notifications (`notifications.md`), a choice of theme (`look.md`), the money address, the sound of a sent message and the wallpaper.

## Every old setting

For the new menu (step "simpler settings"). "Drop" means a good default instead.

| Old setting | What it does | New app |
|---|---|---|
| Name, text, website, picture | your profile | keep |
| Lightning address | where people can send you money, shown in your profile | question 1 |
| Readable address (NIP-05) | name@site instead of a long address | Advanced |
| Your address, copy | to give to someone | keep, as "My contact code" |
| My QR code | someone scans it to add you | keep, same page |
| Relays: list, add, remove, read and write, defaults | where messages go through | Advanced, see relays.md question 1 |
| Status | connection to each relay, and version | Advanced |
| PIN or passphrase | should ask for it at the start; the old app locks you out instead, see SEC-010 | keep, but working |
| Forgot PIN | set a new one with the 12 words | keep, on the lock screen too |
| Recovery phrase: 12 words | backup of your account | keep, as "Back up my account" |
| QR code of the 12 words | sign in on another device | replace by "Add a device" |
| Private key: text and QR code | for other Nostr apps | Advanced |
| Read receipts, "is working" | one switch for both, both ways | keep, see relays.md question 2 |
| "Relay privacy" | only a text, no setting | drop |
| Notifications: show, permission | banners on this device | keep |
| Notifications: all accounts | for more accounts in one app | drop, there is one account |
| Notifications: sound, volume, test | own signal | keep sound, drop volume |
| Sound of a sent message | soft sound | question 2 |
| Closed app: on, what it shows, server address | hidden, was switched off | keep the first two, server under Advanced |
| Text size | 12 to 20 | keep |
| Wallpaper, colour, blur, own picture | background of chats | question 3 |
| Theme: Graphite, Boring Corporate, Fun and Relaxed | look of the app | see look.md |
| Colour themes with a wallpaper | only visible in Fun and Relaxed | goes with that theme |
| Day, night, system | light or dark | keep |
| Animations, and "Power saving" with 14 switches | less movement | one switch |
| Enter or Ctrl+Enter sends | keyboard | keep, computer only |
| Kilometres or miles | for places on a map, which do not exist here | drop |
| 12 or 24 hours | time | keep |
| Folders on the left or above the list | layout | keep, computer only |
| Folder that opens first | start | keep, see chat-list.md |
| Install the app | for the browser version | keep there |
| Report a bug, save the log | help | keep, under "Help" |
| Archive, Contacts, Add contact | not settings, but in the same menu | keep in the main menu |
| Saved messages | chat with yourself | drop, see search.md |
| Release channel, check now | which version you get | desktop.md |
| Reset local data | empties this device, keeps the account | Advanced |
| Log out | | keep |
| Delete account | removes it from this device | keep, last |

Settings that exist only in the desktop app are in the desktop.md.

## Questions for the principal

1. **Do people need the money address in their profile?** The old app only shows it; you cannot pay with it. Proposal: drop it, but leave one that is already in your profile untouched.
2. **Do you want a sound when you send a message?** The old web app has it on. Proposal: drop it.
3. **Do you want to choose the wallpaper of chats?** Proposal: drop it in the first version. The themes have their own calm background.
