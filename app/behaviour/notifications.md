# Notifications

Banners, sound and the number on the app icon, with the app open, in the
background and closed. Unread numbers inside the app are in `chat-list.md`, and
what counts as read is in `messages.md` and `sync.md`.

## When you get one

### NTF-001 A new message gives a notification when you are not looking at it
If its chat is open and you are using the app, there is no banner. If another chat is open, or the app is in the background, there is one. This is the same for a direct chat, a group and a session.
- Bug: new messages gave no notification at all.
- Test: let a contact write with that chat open, with another chat open and with the window hidden, in a direct chat, a group and a session. Only the first gives none.
- Sources: Cd0944a7, CODE

### NTF-002 A muted chat stays quiet
No banner, sound or vibration, and it does not count on the app icon. This holds with the app open, in the background and closed, right after you mute, and after a restart. When the time you chose is over, notifications come back.
- Bug: none reported.
- Test: mute a direct chat and a group, and let both write with the app open, hidden and closed. Mute one for an hour and move the clock.
- Old app: muting only changes how the number looks. The banner still comes.
- Sources: CODE

### NTF-003 Only messages from people you know give one
Messages from strangers, your own from another device, changed or deleted messages, ticks, "is working" and "online" give no notification.
- Bug: none known.
- Test: cause each of these while the app is hidden. Nothing appears.
- Sources: Cd0944a7, CODE

### NTF-004 Coming back after a while is not a storm
Messages that waited while you were away give one banner for each chat with the number of new messages, and at most one sound. What you already read elsewhere is left out (see messages.md).
- Bug: none reported.
- Test: let two people write twenty messages each while the app is off, then start it in the background. Two banners, one sound.
- Old app: each message makes a new banner that replaces the one before; it shows the last text, not how many.
- Sources: CODE

### NTF-005 Reading a message takes its notification away
On this device as soon as you open the chat, and on your other devices as soon as they hear that you read it. A message deleted for everyone also takes its text off the screen.
- Bug: none reported.
- Test: get a banner on phone and computer, read on the computer: the phone's goes away. Get one, and let the sender delete the message.
- Old app: a phone keeps the banner until you use the app there, and a deleted text stays readable in it.
- Sources: CODE

## What it says

### NTF-010 It names the chat, the sender and what came
A direct chat shows the contact's name as you know it, and the text. A group or session shows its name and who wrote. A photo, video, voice note or other file is named as such, with the text that came with it.
- Bug: with the app closed you saw part of an address and not the name.
- Test: with a renamed contact, receive a text, a photo with text, a voice note and a file in a direct chat and in a group.
- Old app: in a group you do not see who wrote, and the text with a photo is left out.
- Sources: P108, Cd0944a7, T:phantomchat/phantomchat-push-sw, CODE

### NTF-011 It is readable text
A card shows its summary (CRD-016), formatted text shows without its signs, and a long text is cut at about 80 characters. A secret sent to a phantom never shows, only that one was sent.
- Bug: none known besides the one in CRD-016.
- Test: receive a card, bold text, a text of 500 characters and a secret, with the app open and closed.
- Sources: T:phantomchat/phantomchat-push-sw, CODE

### NTF-012 You choose how much others can read over your shoulder
Three choices: name and text, only the name, or only "New message". The choice is the same with the app open and closed, and belongs to this device. If the app cannot read the message at that moment, it says "New message".
- Bug: none known.
- Test: try the three with the app open and closed. Take the key away from the background part: "New message" appears, and no error.
- Old app: the choice exists only for a closed app, and that part is switched off.
- Sources: Ce1a58ec, R:background-push-notifications-4, T:phantomchat/phantomchat-push-storage, T:phantomchat/phantomchat-push-sw, D:PUSH-NOTIFICATIONS, CODE

### NTF-013 A locked app gives nothing away
While the app waits for your code, a banner says only that there is a new message. Pressing it asks for the code first and then opens the chat.
- Bug: none reported.
- Test: lock the app and let a contact write. No name or text appears. Press it, enter the code, and the chat opens.
- Old app: it asks for the code only at the start, and gives no notifications before you enter it.
- Sources: CODE

### NTF-014 Several messages from one chat are one notification
The newest replaces the older one, and it says how many there are. Different chats stay apart. After you have opened the chat, counting starts again at one.
- Bug: none known.
- Test: three messages from A and one from B give two banners, and A's says 3. Open A, let A write again: 1.
- Sources: T:phantomchat/phantomchat-push-sw, T:phantomchat/phantomchat-push-storage, CODE

## Pressing it

### NTF-020 A press opens that chat at that message
The app comes to the front, or starts if it was closed, and shows the message. In a group it is the group, not the person who wrote. If the chat is gone, the list opens.
- Bug: none reported.
- Test: press a banner with the app in front, hidden and closed, on a phone and a computer, for a direct chat and a group.
- Old app: the banner of a closed app only brings the app forward. It does not open the chat.
- Sources: T:phantomchat/phantomchat-push-sw, CODE

### NTF-021 One press, one window
If the app is open somewhere, that window is used. No second one opens.
- Bug: none known.
- Test: with the app open in the background, press a banner. Count the windows.
- Sources: T:phantomchat/phantomchat-push-sw, CODE

## With the app closed

### NTF-030 A closed app still tells you about a new message
On a phone and on a computer, within about half a minute, also after the device restarted. A message that already came in another way gives no second banner.
- Bug: the server for this did not exist, so every start gave errors. The part was switched off for that reason and never came back.
- Test: close the app completely on Android, an iPhone and a computer. Send a message to each. Open the app and check there is no second banner for it.
- Old app: nothing arrives while it is closed. See question 1.
- Sources: Ce1a58ec, P13, R:background-push-notifications-1, T:e2e/e2e-push-bilateral, D:PUSH-NOTIFICATIONS, CODE

### NTF-031 The server that wakes your phone learns as little as possible
It knows your address, where to reach this device, and when something arrives. It cannot read messages or see who sent them. Google or Apple see only that something came. The app says this in plain words where you switch it on.
- Bug: none known.
- Test: record what the app sends when you switch it on, and what the server passes on. There is no name, text or sender in it.
- Sources: D:PUSH-NOTIFICATIONS, R:background-push-notifications-2, R:background-push-notifications-6

### NTF-032 Only you can sign a device on or off
Every such request carries proof that it comes from your account, for that request alone.
- Bug: none known.
- Test: send a request without proof, with another person's proof, and with an old one. All are refused.
- Sources: R:background-push-notifications-3, T:phantomchat/phantomchat-push-client, D:PUSH-NOTIFICATIONS

### NTF-033 Off means off
Switching it off, logging out or deleting the account signs this device off at the server too. If the server cannot be reached then, the device stops anyway and the app tries again later.
- Bug: none known.
- Test: switch it off, with and without a connection, and send a message: nothing appears. Log out and do the same.
- Old app: if the server cannot be reached, it is not told later.
- Sources: T:phantomchat/phantomchat-push-client, D:PUSH-NOTIFICATIONS, CODE

### NTF-034 It keeps working without you looking after it
If the system gives this device a new place to reach it, or another account signs in, the app registers again by itself. A server that does not answer is tried again quietly, and settings shows whether it works.
- Bug: a missing server gave an error at every start.
- Test: let the registration lapse and start the app. Change account. Block the server for an hour. Each time messages come through afterwards.
- Old app: it registers once and believes that is still good.
- Sources: P13, T:phantomchat/phantomchat-push-client, CODE

### NTF-035 The part that runs while the app is closed has all it needs
It can find the name of the sender and your settings by itself, and it never holds up the app: no log out, update or delete waits for it.
- Bug: the names were looked for in the wrong place, so they were never found. A connection it left open held up other work for seconds.
- Test: receive five messages while closed, then log out at once and update the app. Both go without waiting.
- Sources: P108, R:background-push-notifications-5, T:phantomchat/phantomchat-push-sw

## Permission, sound and numbers

### NTF-040 The app asks for permission at a sensible moment
Once, in a line you can close, after you press. Never by itself at the start. If you refuse, it does not ask again, and settings explains how to allow it in the system. If the system says no, the switch does not say yes.
- Bug: none known.
- Test: start fresh, close the line and restart: it stays away. Refuse, and look at settings.
- Sources: CODE

### NTF-041 Every switch in the notification settings does something
There is: notifications on or off for this device, how much is shown, and sound. Changing one works at once. A switch that needs the permission says so.
- Bug: there were switches for kinds of chats that do not exist here, some marked "not implemented".
- Test: change each one and receive a message. The result differs each time.
- Sources: P13, Ca05e0a5, CODE

### NTF-042 Sound is at most one short signal
Several messages together give one. Sound off is really silent, in the system too. You can also hear a soft sound for your own sent message, or switch it off.
- Bug: none in the old web app. In the first desktop version each sound left something open, and after a few messages the window froze.
- Test: receive ten messages in a second. Send fifty messages in the desktop app with sound on: it keeps responding.
- Old app: its own signal is off by default, and the system adds its own.
- Sources: CODE

### NTF-043 The number on the app icon is right or absent
It is the number of unread chats that are not muted, and it changes when you read on another device. The title of the window shows no number.
- Bug: the title said "31 notifications" after everything had been read, because the count went up but not down.
- Test: get unread messages in three chats, one of them muted: the icon shows 2. Read one on another device: 1. The title never has a number.
- Sources: P48, CODE

### NTF-044 A computer clears its banners by itself
After about eight seconds, and all of them as soon as you use the app. On a phone they stay until you act.
- Bug: none known.
- Test: get a banner and wait. Get three and click in the app.
- Sources: CODE

## Questions for the principal

1. **Do you want notifications while the app is closed?** The old app has this built but switched off, because it needs a small server of ours. That server learns your address, your network address and when messages arrive, never who writes or what. Without it a phone stays silent until you open the app. Proposal: yes, in the first version, with our own server.
2. **What may a notification show at first?** The old choice for a closed app was only "New message". Proposal: name and text, because that is what most people expect, with the other two one press away.
