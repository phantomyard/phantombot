# Contacts

Status: first draft, needs a second reader. Not yet run against the old app.
A contact is a Phantom, a Human or a Provider. A Provider contact is a phantom that the desktop app itself runs for you, on an AI service or on an AI program on that computer.
Deleting, blocking and adding again are in deletes.md. Syncing contacts is in sync.md. Models, voices and permission for tools are in the settings and desktop parts.

## Adding a contact

### CNT-001 There is one way to add, wherever you start
The contact list, the plus button, the menu, a pasted address and a scanned code all open the same screen, and all give the same result.
- Bug: four ways each saved something different, so a new chat could open empty until a restart.
- Test: add a contact in each way. Every time the chat opens ready to write in, and it is still there after a restart.
- Old app: scanning from the screen with your own code skips the choice of type and name, and says nothing if adding fails.
- Sources: P422, P435, Cc10fc89, R:ui-components-1, T:phantomchat/add-contact, T:phantomchat/add-p2p-contact

### CNT-002 First you choose what it is
Phantom, Human or Provider. Each choice only shows the fields it needs. Provider is only there when this device can run one, so never in the browser.
- Bug: none known; one long form for all three would be confusing.
- Test: go through the choices on a phone, in a browser and on the desktop app. No field or choice is shown that cannot work there.
- Sources: P422, T:phantomchat/contacts-redesign

### CNT-003 A new contact opens its chat
The screen closes and the chat with the new contact is open. If adding fails, the screen stays open with everything you typed, and says why.
- Bug: none known in use; closing before it is saved would hide a failure.
- Test: add a contact: its chat is open. Make saving fail: the screen, your text and an error are there, and there is no half contact in the list.
- Sources: P439, T:phantomchat/contacts-redesign, T:e2e/e2e-add-contact-pane

### CNT-004 Pressing twice adds once
While adding is under way, the button and Enter do nothing more.
- Bug: the button and Enter could each start adding.
- Test: press the button and Enter quickly after each other. There is one contact.
- Sources: P439, T:phantomchat/contacts-redesign

### CNT-005 A wrong address is refused with a clear reason
You see it before anything is saved. That also counts for one wrong letter in the middle, and for your own address.
- Bug: none known in use.
- Test: enter an address with one letter changed, half an address and your own. Each gives its own short message, and nothing is added.
- Old app: one wrong letter only gives "Failed to add contact". Your own address is refused when you scan it, but accepted when you type it.
- Sources: CODE, T:phantomchat/add-contact, T:phantomchat/contacts-redesign

### CNT-006 The name may stay empty
For a Phantom or a Human the name from their own profile is used as soon as it is known. Until then a short piece of the address is shown. A name you type always wins (SYN-016).
- Bug: contacts were called "P2P User".
- Test: add someone without a name while offline: a piece of the address. Go online: their own name, without opening the chat again.
- Sources: P37, P60, T:phantomchat/kind0-fetch, T:phantomchat/e2e-kind0-profile, T:phantomchat/display-bridge-displayname

### CNT-007 Adding an existing contact changes nothing by accident
You land in the chat that is already there, with all its messages. Without a new name the old name stays. If adding fails, type and settings stay as they were.
- Bug: none known in use; the type is saved before the contact, so a failed try could have changed it.
- Test: add a contact again without a name: same name, same history, one row. Make it fail: nothing has changed.
- Sources: T:phantomchat/contacts-redesign, T:phantomchat/add-p2p-contact

### CNT-008 You can add someone without sound
The switch for notifications is on that same screen and is on by default.
- Bug: none known; it saves a step for a phantom that writes a lot.
- Test: add a contact with the switch off and let it write. The number shows, but there is no notification.
- Sources: P422, T:phantomchat/contacts-redesign

### CNT-009 It works on a phone
Every field and button fits on a narrow screen, without moving sideways. Lists to choose from have large rows and a search box. Closing the screen brings you back to where you were.
- Bug: the address field was a few letters wide and a switch was off the screen. After closing, a phone showed an empty screen.
- Test: on a 390 wide screen, open each type, choose from each list and close again. Nothing is cut off, and the chat list is back.
- Sources: P436, P439, P453, T:phantomchat/list-picker, T:e2e/e2e-add-contact-pane

## Your code and the camera

### CNT-020 Your own code shows who you are
It is a QR code with your address, your picture, your name and a button to copy the address. It is there at once, also right after starting. It never holds anything secret.
- Bug: after a restart the screen stayed empty.
- Test: restart and open your code. Scan it with another device: it offers to add you. Read the code: only the public address is in it.
- Sources: C6acea14, C312d500, C42820e4, T:phantomchat/avatar-for-qr, T:e2e/e2e-qr-key-exchange

### CNT-021 You can share the code
On a phone it opens the normal share menu. Elsewhere it saves a picture. Stopping halfway does nothing.
- Bug: none known.
- Test: share on a phone, stop halfway, and share on a computer. The picture can be scanned.
- Sources: CODE

### CNT-022 The camera says what it sees
A right code closes the camera and fills in the address. Your own code, a code that is not an address and an unsupported one each give a short message, and the camera goes on looking.
- Bug: after a successful scan the camera only disappeared, and people thought nothing had happened.
- Test: show the camera a web link, your own code and a contact's code, one after the other.
- Sources: C6acea14, T:phantomchat/qr-payload, T:phantomchat/add-p2p-contact

### CNT-023 Without a camera you are not stuck
If there is no camera or you do not allow it, the app says so and what you can do, and you can type the address. The camera always goes off when you close.
- Bug: none known in use.
- Test: refuse the camera, use a computer without one, and close while it is starting. The light of the camera is off each time.
- Sources: CODE, C6acea14

## Provider contacts, desktop only

### CNT-030 The services you need most are on top
PhantomOps and Anthropic come first, then the AI programs found on this computer, then the rest. You can search. A service that cannot work without more settings is left out.
- Bug: PhantomOps was at the bottom of a long list.
- Test: open the list with one AI program installed. The order is right, and an AI program that is not installed is not there.
- Sources: P453, P537, T:phantomchat/provider-contacts, T:phantomchat/list-picker

### CNT-031 The token is checked for you
It is checked at once when you paste it, or when you stop typing. The models you can choose then appear, with the usual one chosen. The add button waits until that is done and says what it is waiting for.
- Bug: you had to press twice, and a quick press made a contact without a voice.
- Test: paste a token and press Enter at once. Nothing is added until models and voices are there. Then one press is enough.
- Sources: P440, P453, P478, T:phantomchat/contacts-redesign, T:phantomchat/new-contact-voice

### CNT-032 A refused token makes nothing
The message says that the service refused it. If the service cannot be asked, it says that, and you may still go on.
- Bug: checking was a separate button that you could forget.
- Test: use a wrong token: no contact and no phantom on this computer. Switch off the network: a different message.
- Sources: P440, T:phantomchat/contacts-redesign, T:phantomchat/provider-contacts

### CNT-033 An answer always belongs to your last choice
If you change the service or the token during a check, the old answer is thrown away.
- Bug: a late answer could fill in the models of the previous service.
- Test: choose a slow service, then a quick one. Only the second one's models and messages show, and only the second is used.
- Sources: P453, T:phantomchat/contacts-redesign

### CNT-034 It gets a name of its own
A name is needed, with at least one letter or number, and it must differ from your other Provider contacts. Capitals and signs do not count as different.
- Bug: none known; the phantom on this computer is named after the contact, so two alike would clash.
- Test: try an empty name, "!!!" and, next to "Barry", "barry!". Each is refused with its own reason.
- Old app: letters from other alphabets, such as Greek or Arabic, do not count as letters, so such a name is refused.
- Sources: P468, T:phantomchat/provider-contacts

### CNT-035 All or nothing
If one step fails, the phantom that was being made is removed again. If it is made but has not started yet, you do get the contact, and it starts by itself later.
- Bug: "no identity" came after everything seemed right, and nothing could be added.
- Test: make each step fail in turn. There is never a phantom without a contact, or a contact without a phantom.
- Sources: P422, P440, T:phantomchat/provider-contacts

### CNT-036 Only you can talk to it
The new phantom answers only you, and its first message always reaches you.
- Bug: none known in use; its first hello can come before the contact is saved, and would then count as a message from a stranger.
- Test: make one and wait: the hello is there. Write to it from another account: no answer.
- Sources: P422, T:phantomchat/provider-contacts

### CNT-037 The token stays on the computer
After saving it can never be read back, only replaced. The screen shows that there is one. A new service needs a new token.
- Bug: none known; this protects your account at that service.
- Test: save, open the screen again and look in the app's storage. The token is nowhere to be read.
- Sources: P422, P468, T:phantomchat/provider-contact-editor

### CNT-038 An AI program on this computer needs no token
Claude Code, Codex or Pi can be the brain of a contact. The app says which one it found, and how to sign in there. If the program is removed later, the contact still shows what it was using and that it is missing.
- Bug: none known.
- Test: add one without a token and get an answer. Remove the program: the contact's screen says it is not found, and you can choose another.
- Sources: P537, T:phantomchat/provider-contacts, T:phantomchat/provider-contact-editor

### CNT-039 A PhantomOps contact follows its server
Models and voices come from that server, for old contacts too. If you move the contact to another service, it uses the app's own settings again.
- Bug: existing contacts kept the app's settings until someone saved them again.
- Test: add one and compare its models with the server. Move it to another service and back. Each time the right settings are used.
- Sources: P475, P476, T:phantomchat/new-contact-voice

### CNT-040 If something cannot be loaded, you see that
The choice of voice or model then stays in its place, switched off, with the reason. It is only left out when it does not apply. One that fails does not take the rest of the screen with it.
- Bug: the choice of voice was gone without a word, in five different cases.
- Test: let the server not answer, answer slowly, and answer without voices. Each time you see the choice with a reason, and other changes can still be saved.
- Sources: P478, P506, T:phantomchat/new-contact-voice, T:phantomchat/provider-contact-editor

## Phantoms that are already on this computer

### CNT-050 The app finds them and asks once
"We found Max on this computer". Yes makes a contact and lets you talk to it. The phantom keeps its own memory and settings, and nothing is moved. After "Not now" it does not ask again, but you can still find it from the screen to add a contact.
- Bug: people had to look up and copy a long address for a phantom on their own computer.
- Test: have two phantoms, say yes to one and not now to the other, and restart. No new question. Then add the second by hand.
- Sources: P562, I127, T:phantomchat/local-phantom-offer

### CNT-051 It never offers one you deleted
Also not one you deleted on another device. The question waits until contacts are synced.
- Bug: deleted phantoms walked back in (DEL-021).
- Test: delete such a contact on device A and start the app on B. No question and no contact.
- Sources: P562, T:phantomchat/local-phantom-offer, T:phantomchat/local-phantoms

### CNT-052 The app's own phantoms belong to whoever signs in
Phantoms the desktop app runs are contacts in every account you use on that computer, unless that account deleted them.
- Bug: after a new account they kept running, nobody could reach them, and their names were taken.
- Test: make two, delete the account and make a new one. Both are contacts and answer. One failing does not stop the other.
- Sources: P491, T:phantomchat/local-phantoms

## The contact list

### CNT-060 An empty list helps you on
It says that you have no contacts yet and has a button to add the first one. The plus button in Chats goes straight there. A search without result says only that.
- Bug: a new user saw an empty screen with nothing to press.
- Test: start fresh and press plus in Chats: the screen to add. Add one: its chat opens, and the list shows it without a reload.
- Sources: P478, T:phantomchat/contacts-empty

### CNT-061 A press reaches the conversation
The chat opens, also if it has no messages yet. On a wide window the contact's pane opens next to it and the list stays, so the next contact is one press away. On a phone the way back from the pane leads to the chat.
- Bug: on a phone a press opened the pane and you could not get to the chat.
- Test: do it on a wide window and on a phone, with an old and a brand-new contact.
- Sources: P442, T:phantomchat/topbar-routing, T:e2e/e2e-contact-click-narrow, T:e2e/e2e-edit-pane-toggle

### CNT-062 A choice for one screen stays in that screen
If you open the list to choose someone for a session, a press only chooses. Opened normally, a press opens the chat, also right after you used it to choose.
- Bug: choosing for a session opened a direct chat. Later, normal presses made sessions.
- Test: switch between the two uses several times without closing the list.
- Sources: P292, P478

### CNT-063 The list shows real contacts only
Each contact is there once, by name, and you can search in it. Someone you only met in a group is not there (GRP-012), nor is anyone you deleted.
- Bug: in one of the two ways the list is made, deleted people are still listed as "Deleted Account".
- Test: have a contact, a stranger in a group and a deleted contact. Only the first is listed.
- Sources: CODE, P520

## One contact

### CNT-070 The pane has only what you can change
It has the picture, the name, notifications, and Delete at the bottom. For a phantom that runs on this computer, its models are there too. There is no last name, note or telephone number.
- Bug: none known in use; the old screen had fields that mean nothing here.
- Test: open the pane for each type. Every field you change is still changed after a restart.
- Sources: P422, P562, T:phantomchat/contacts-redesign

### CNT-071 A new name shows everywhere at once
In the list, above the chat, in groups and on your other devices. An empty name cannot be saved. If saving fails, you see it, what you typed stays, and you can try again.
- Bug: a new name went back to the address after a moment.
- Test: change a name with the chat open and look at all four places. Then make saving fail and try again.
- Old app: after a failed save the button stays switched off, and a failure to store the name is not shown at all.
- Sources: CODE, T:phantomchat/rename-p2p-contact

### CNT-072 The name of a Provider contact is fixed
It is also the name of the phantom on this computer.
- Bug: none known; with two different names you would not know which phantom you delete.
- Test: open the pane of a Provider contact. You can read the name but not change it.
- Sources: P468, T:phantomchat/provider-contact-editor

### CNT-073 A message never changes a contact
Name, type and settings stay as they are when messages come in or the app restarts.
- Bug: a phantom lost the name you gave it with every message it sent.
- Test: give a phantom a name, let it write ten messages, and restart. Name, badge and settings are the same.
- Sources: P37, P451, T:phantomchat/ensure-sender-bot-flag, T:phantomchat/virtual-peers-db

### CNT-074 The app knows a phantom when it sees one
The type you chose counts. Without a choice, the contact's own profile says whether it is a phantom. Its badge, its commands and its options are then the same in every screen, also after a restart.
- Bug: options for a phantom came and went, depending on which screen you had opened last.
- Test: take an old contact without a type whose profile says phantom. Open the list, the chat and the pane in every order, and restart.
- Sources: P451, T:phantomchat/contact-kind, T:phantomchat/ensure-sender-bot-flag

### CNT-075 You can read what a contact says about themselves
Their own text, website, payment address and name address (such as anna@example.com) are in the pane, with a press to copy. Something they left empty is not shown. The name address only gets a tick if the app has checked it. It is there at the first look.
- Bug: these lines only came after a few seconds, or never.
- Test: add someone who filled in all four and open the pane at once. Then someone who filled in nothing.
- Old app: the pane you get from the chat does not have these lines any more; they are in an older pane that is hard to reach.
- Sources: C67f93c8, Ceaf09ec, Cbf95604, C703f654, Cb74ce5d, Cc58c5c3, T:e2e/e2e-user-info-kind0

## Pictures

### CNT-080 Everyone has one picture, and only they can change it
A contact's picture is the one from their own profile, the same for everybody. You cannot give a contact or a group a picture of your own.
- Bug: there were buttons to change a contact's picture that did nothing.
- Test: change your picture: every contact sees it in lists, chats and groups. There is no button to change someone else's.
- Sources: P445, T:phantomchat/contacts-redesign

### CNT-081 Without a picture you get a drawing
It is made from the address, so it is always the same for that contact, on every device. Phantoms, people and groups each have their own kind of drawing.
- Bug: people and phantoms looked the same.
- Test: compare two devices, and compare a phantom, a human and a group. Change the theme: the colours change, the shapes do not.
- Sources: P135, P422, T:generateDicebearAvatar, T:e2e/e2e-avatar

### CNT-082 A slow picture holds nothing up
If it is not there almost at once, the drawing is shown, and the picture replaces it when it arrives. A broken picture never shows.
- Bug: one slow server kept the whole chat list grey.
- Test: let one picture take ten seconds and one never arrive. The list is there at once, the first picture comes later, and the second stays a drawing.
- Sources: T:phantomchat/avatar-picture-grace

### CNT-083 A picture cannot be used to follow you
Pictures are only loaded from servers the app itself uses. Any other address gives the drawing.
- Bug: anyone could see when and from where you looked at them.
- Test: give a contact a picture on an unknown server. The app never contacts that server.
- Sources: CODE

## The Update button

### CNT-090 You see which of your phantoms is behind
A blue Update button is in the contact list, in the chat list and above the chat, for a phantom that runs an older version than the newest one for its channel, Stable or Preview.
- Bug: a phantom that was already up to date kept the button until you opened its chat.
- Test: bring out a new version while all three places are on screen. The button comes in each, without a restart. Update the phantom: it goes away in each.
- Sources: P546, P548, P551, T:phantomchat/phantom-update, T:phantomchat/phantom-update-pill-release, T:phantomchat/phantom-update-pill-stale, T:phantomchat/phantom-update-pill-chatlist

### CNT-091 Only when it is really yours to update
It does not show for people, for someone else's phantom, for one the desktop app runs itself, for a test version, or for one that does not say which version it is.
- Bug: every PhantomOps contact had the button, and it did nothing there.
- Test: have one contact of each kind. None of them has the button.
- Sources: P546, P547, T:phantomchat/phantom-update

### CNT-092 One press, one update
A press asks the phantom to update and does not open the chat. The button goes away everywhere at once. If there is no newer version after a quarter of an hour, it comes back.
- Bug: a press on the button in a list opened the chat instead.
- Test: press it in the list, with a mouse and with a finger, and also in the open chat's row. The phantom gets one request. Keep the phantom switched off: the button is back after a quarter of an hour, also after a restart in between.
- Sources: P546, P547, T:phantomchat/phantom-update-pill-press, T:phantomchat/phantom-update-pill-touch, T:phantomchat/phantom-update-pill-hit, T:phantomchat/phantom-update-pill-list

### CNT-093 Checking costs almost nothing
The newest version is asked for once an hour for all phantoms together, and a phantom's profile not more than once in five minutes. If the check fails, nothing appears and nothing breaks.
- Bug: none known in use; each row asking on its own would soon be refused by the server.
- Test: have fifty phantoms on screen for an hour and count the requests. Then block the server.
- Sources: P546, P548, T:phantomchat/phantom-update, T:phantomchat/phantom-update-pill-cooldown
