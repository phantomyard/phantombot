# Sync: keeping your own devices equal

Status: first draft, needs a second reader. Not yet run against the old app.
What a delete does on other devices is in deletes.md (DEL-025, DEL-026, DEL-040 to DEL-048). How groups work is in groups.md. How the folders look and which one opens first is in the part on the chat list.

"Your devices" are all apps signed in with the same key. There is no server that knows the truth and no main device: every device keeps its own copy, and they exchange encrypted data over the relays.

## What is the same on every device

### SYN-001 These things follow you
Contacts and the names you gave them, groups and sessions with their name, picture, members, archive, pin and "marked as unread", how far you have read, folders with their chats and order, and your own profile. You do not have to press anything.
- Bug: a new device came up without contacts, or showed other folders and archived chats than the first.
- Test: with two devices, change each of these on A. B shows it without a restart. Then sign in on a third, empty device: it shows the same.
- Sources: P494, C9a2318d, D:ACCOUNT-CATALOG, T:e2e/e2e-session-sync, T:e2e/e2e-account-catalog, T:phantomchat/folders-sync

### SYN-002 These things stay on one device
The folder that opens first, whether folders are at the left or on top, drafts, and the permission for tools on this computer. A contact's type (Phantom, Human or Provider) also stays on one device today, see question 5.
- Bug: tool access to one computer must never be switched on by another device.
- Test: change each on A. Nothing changes on B. In particular, "Local tools" on A never gives access on B.
- Sources: I267, T:phantomchat/folders-default, T:phantomchat/contact-kind

### SYN-003 A change is there within seconds
An add, rename or delete goes out about two seconds after the last change, and then the other devices are told to look. Coming back to the app, getting a connection back and a regular check do the same, so a missed signal only costs time.
- Bug: a device that stayed open for days only looked at start-up and never saw the change.
- Test: rename a contact on A: B shows it within 10 seconds. Block the signal and repeat: B still gets it later without a restart.
- Sources: T:phantomchat/sync-nudge-receive, T:phantomchat/phantomchat-sync-triggers

### SYN-004 A signal to look is only that
It carries no data, is only accepted from your own key, is ignored by the device that sent it and when it is more than ten minutes old, and never shows as a message.
- Bug: every start of the app would replay days of old signals.
- Test: send one from a stranger, an old one, a damaged one and your own. None causes a check, and none shows up in a chat.
- Sources: T:phantomchat/sync-nudge-receive

## When two devices disagree

### SYN-010 Changes to different things are both kept
Two devices that were offline and each added a contact, folder or group end up with both. Renaming a folder on one device and adding a chat to it on the other keeps both changes.
- Bug: the last device to send replaced everything the other had added.
- Test: take A and B offline, make different changes on each, reconnect in both orders. Both devices have all changes.
- Sources: P494, D:ACCOUNT-CATALOG, T:phantomchat/account-catalog, T:e2e/e2e-account-catalog

### SYN-011 Changes to the same thing end the same everywhere
One change wins, and all devices choose the same one, whatever order the data arrives in. For folders and the archive, a change made after seeing another change always wins from it, even if that device's clock is wrong.
- Bug: each device kept its own answer and they sent it back and forth for ever.
- Test: change the same name on A and B offline, reconnect in every order, with three devices and with one clock an hour off. All end the same, and then the traffic stops.
- Sources: I187, T:phantomchat/account-catalog

### SYN-012 Two folders are never mixed up
Folders made on two offline devices stay two folders, also if both devices gave them the same internal number.
- Bug: one folder took the place of the other.
- Test: make a folder on A and on B, both offline. After reconnecting, both devices have two folders with the right chats.
- Sources: T:phantomchat/account-catalog, T:e2e/e2e-account-catalog

### SYN-013 A change made during a sync survives
What you change while a device is fetching or applying data is kept and sent afterwards.
- Bug: the older data was put over the new edit.
- Test: hold the relay's answer, change a folder, let the answer through. The change is there, and reaches B.
- Sources: T:phantomchat/account-catalog

### SYN-014 A new name does not go back to the old one
The name, description and picture of a group each count from when they were really changed. Another change to that group, a new device that builds it up again, or an old rename that arrives late never brings back an older name.
- Bug: sessions were called "New session" again on every device after signing in on a new one.
- Test: rename a session, sign in on a new device, and let the original "created" message arrive last. The new name stays on all devices. Repeat with a member change on an old device.
- Sources: P441, I364, T:phantomchat/groups-sync-name-merge, T:phantomchat/groups-sync-info-watermark

### SYN-015 Archive follows the last real press
Archive and unarchive are only changed by someone doing it. Another change to that chat on an old or offline device never undoes it.
- Bug: renaming a session on one computer took it out of the archive on all of them.
- Test: archive on A, rename on offline B, reconnect. It has the new name and stays archived. Repeat with unarchive.
- Sources: P494, T:phantomchat/groups-sync-name-merge, T:phantomchat/account-catalog

### SYN-016 The name you gave a contact wins from their own
If you typed a name, a new profile name of that contact does not replace it. If you did not, the shown name follows their profile. The list and the top of the chat change together, without opening the chat again.
- Bug: your name was replaced by the start of the key after a restart, or a contact's new name never came through.
- Test: contact 1 has your own name, contact 2 has not. Both change their profile name. Only contact 2 changes on screen, in the list and in the chat, also after a restart.
- Sources: P60, Cd91b7b8, C7401e49, R:virtual-mtproto-middleware-rules-1, R:virtual-mtproto-middleware-rules-4, T:phantomchat/rename-p2p-contact, T:phantomchat/peer-profile-cache, T:phantomchat/virtual-peers-db, F:5329aa12

## Read state

### SYN-020 Read on one device is read on all
The furthest place you have read counts for every device, whoever reports last. When another device has read further, the number in the row and in the folder changes here without opening the chat.
- Bug: every chat was unread again on the next device you opened.
- Test: read a chat on A: the number on B goes down by itself. Let B report an older place later: A does not become unread.
- Sources: P218, I217, T:phantomchat/read-state-sync-adapter

### SYN-021 It keeps working with many chats
The size of the account never stops sync. Data that is too big for one packet is divided, and all parts together are read as one.
- Bug: with a few hundred chats the packet became too big, and read state silently stopped syncing.
- Test: use an account with 2,000 chats, 1,000 contacts and 1,000 groups. A change to each still reaches B. An unreadable part does not lead to overwriting it. Delete a contact and a group, then let B receive an old part again: neither comes back.
- Sources: P515, I514, T:phantomchat/crdt-sync-shard

### SYN-022 Read state costs almost nothing
Reading through a chat sends one update after a pause, not one per message, and a sync of a large account does not freeze the app.
- Bug: each read recounted every message of a chat, for every chat in the account.
- Test: scroll through 500 unread messages: at most a few updates go out. Sync 500 chats at once: typing stays smooth.
- Sources: I352

## A new device, or one that was away

### SYN-030 A new device gets everything the relays still have
It walks back through all history, newest first, and goes on where it stopped after a restart or lost connection. It only says it is finished if a relay really answered that there is nothing older.
- Bug: a new device showed only today's messages and claimed to be up to date.
- Test: sign in on an empty device with six months of messages on the relay, and restart halfway. In the end every message is there. Repeat with many messages that have exactly the same time.
- Sources: P159, P115, I154, I80

### SYN-032 Slow relays at start-up are not "nothing there"
No answer, or an early empty answer, leads to another try. Nothing is deleted or overwritten because of it.
- Bug: a new device asked before the connection was ready, saw nothing and gave up for good.
- Test: start with a relay that answers after 20 seconds, and with one that first answers "empty". Contacts, groups and folders all appear.
- Sources: Cac96414, P307

### SYN-033 Your devices fill each other's gaps
When two of your devices are both on, the open direct chat is compared, and a device that misses recent messages (the last 500) gets them from the other, also when the relays no longer have them. This only adds messages. It never brings back a deleted one (DEL-001, DEL-080).
- Bug: a message that a relay had dropped was missing on one device for ever.
- Test: remove ten messages from A's store and from the relay, open the chat on A and B. A has them back, at the right place. Delete one on A first: that one does not come back.
- Sources: T:phantomchat/device-sync-pull, T:phantomchat/device-sync-receive

### SYN-034 That comparison is quiet
A person with one device sends nothing extra. A burst of messages or typing leads to one comparison. Old requests are not answered, and a comparison never holds up a message or shows anything.
- Bug: devices answered days-old requests, and each new message waited for a sync.
- Test: with one device, chat for a minute and look at the relay: no such traffic. With two, send 20 messages quickly: one comparison.
- Sources: T:phantomchat/device-sync-replay, T:phantomchat/device-sync-triggers, T:phantomchat/phantomchat-sync

## When something goes wrong

### SYN-040 A failed sync is tried again by itself
Each try has a time limit, and the wait between tries grows to at most a minute. A late answer from a try that was given up changes nothing. There is no button to press.
- Bug: one hanging request stopped all sync until a restart.
- Test: let a relay hang for ever once, then work. The device is up to date again without help. Release the hanging answer afterwards: nothing changes.
- Sources: P494, T:phantomchat/session-sync-state, T:phantomchat/account-catalog

### SYN-041 A failed sync does not lock your chats
You can keep reading and writing in all chats when the list of groups cannot be fetched. Only a chat of which the device knows that something changed, and does not know what, waits, and your text stays in the box.
- Bug: one failed request blocked sending in every group.
- Test: make the group list unreadable for good. Sending works in a direct chat, a group and a session. Tell the device that one group has changed: only that one waits, and the draft stays.
- Sources: P494, T:phantomchat/session-sync-state, T:phantomchat/session-sync-selected, T:e2e/e2e-session-sync

### SYN-042 The chat you are looking at goes first
The open chat is brought up to date without waiting for the rest of the account. If you change to another chat, the old one's answer cannot change the state of the new one.
- Bug: the open group waited for a full account sync that never finished.
- Test: let the account sync hang and open a group with missed messages: they appear. Switch quickly between two chats: each gets its own messages.
- Sources: T:phantomchat/session-sync-selected

### SYN-043 "Syncing" is only shown when it takes long
The small sign appears after four seconds and goes away after ten at the latest, also if sync is still trying. It is not shown when offline or for a failure.
- Bug: the sign stayed for ever, or flashed at every start.
- Test: sync in 2 seconds: no sign. Let it take a minute: the sign shows once, for a few seconds.
- Sources: P494, T:phantomchat/session-sync-ui

### SYN-044 The list does not jump while it is updated
When many chats change at once, you see the old list and then the new one, not the steps between. If applying takes too long, the list becomes usable anyway.
- Bug: rows moved and flashed one by one during a sync.
- Test: apply 50 changes at once and record the screen: one change. Let it hang: the list works again after at most 30 seconds.
- Sources: T:phantomchat/session-sync-ui

### SYN-045 The chat list always follows the data
After each good sync, the device compares the rows with what it knows and repairs missing rows, rows in the wrong folder and rows without a chat. After a failed or empty answer it removes nothing.
- Bug: two devices had the same data but showed different lists. A failed read deleted rows that came back later.
- Test: remove a row, put one in the wrong folder and add one without a chat. After the next sync the list is right. Repeat with a relay that fails: no row disappears.
- Sources: P494, P307, T:phantomchat/catalog-dialog-projection, T:phantomchat/account-catalog

### SYN-046 Damaged data is refused as a whole or per item, never half used
Data from a relay is checked before it touches anything. One bad contact does not cost you the others. Folder data that cannot be read is not used and not overwritten.
- Bug: a damaged entry could spoil the stored list.
- Test: put damaged entries, wrong ids and an unknown version on the relay. Local data stays as it was, and good contacts still sync.
- Sources: T:phantomchat/account-catalog, T:phantomchat/crdt-sync-shard

### SYN-047 One device does not write over another's copy
Each device stores its part at its own place, and only counts it as sent when it can read it back.
- Bug: two devices that sent at the same moment removed each other's only copy.
- Test: send from A and B at the same second. A new device C gets both.
- Sources: D:ACCOUNT-CATALOG, T:phantomchat/account-catalog

### SYN-048 Signing out stops sync at once
Work that is still running for the old account does not touch the next one, and does not put back data that was just wiped.
- Bug: a late answer wrote private data again after signing out.
- Test: sign out during a sync and sign in with another key. Nothing from the first account is stored or shown.
- Sources: T:phantomchat/session-sync-state, T:phantomchat/session-sync-selected, T:phantomchat/device-sync-triggers, T:phantomchat/account-catalog

## Folders and updates

### SYN-050 Folders survive a restart and an update
Your own folders, with chats, order and icon, are still there after a restart and after every update of the app, also from a very old version.
- Bug: four fixes in a row. Each start wiped the folders, because old start-up code thought it was the first start.
- Test: make two folders in an old version, update to the new app, restart three times. Both are there.
- Sources: P39, P40, P41, T:phantomchat/filters-custom-folder-survival, T:phantomchat/state-migration-folder-survival, T:phantomchat/multiaccount-migration-folder-survival, T:phantomchat/folders-sync-new-folder

### SYN-051 Moving to the new way of syncing loses nothing
Folders that were changed offline before the update win from the older copy on the relay. A stored copy from an older version is never seen as a new change, so it cannot bring back a deleted folder.
- Bug: the first start after an update could undo changes.
- Test: change a folder offline in the old app, delete another on B, then update. The change is kept and the deleted folder stays away.
- Sources: D:ACCOUNT-CATALOG, T:phantomchat/account-catalog, T:phantomchat/folders-sync-merge, T:phantomchat/folders-sync-state

### SYN-052 The fixed folders are always there
Chats, Groups, Sessions and Archived cannot be deleted by a person or by sync. A name you gave one is kept on all devices, and a standard name is not treated as your choice.
- Bug: data from a device without a fixed folder removed it here.
- Test: sync from a device whose data lacks Groups. Groups is still there. Rename it: the name is the same on B.
- Sources: C698b7c6, T:phantomchat/folders-protection, T:phantomchat/folders-sync-snapshot, T:phantomchat/filters-seed, T:e2e/e2e-default-folders-sync

## Your own profile

### SYN-060 Your profile is shown at once and then checked
The app shows the stored name, picture and text immediately, and takes a newer version from a relay when there is one. An older version never replaces it. The newest of all relays counts, not the first that answers.
- Bug: the profile was empty at start-up, or an old one came back.
- Test: change your name on A. B, started offline, shows the old name; online it shows the new one. Put an old version on the fastest relay: nothing changes.
- Sources: Ca0cb1f3, T:phantomchat/own-profile-sync

### SYN-061 Changing one field keeps the others
Saving a new name keeps your picture, text and website, also those set in another app.
- Bug: saving the name removed the picture.
- Test: set all fields, then change only the name. All other fields are still there on the relay. Clear the name: the old one is really gone.
- Sources: C003ee4d, C69ab85f, T:phantomchat/own-profile-sync

### SYN-062 A profile only counts if it is really theirs
A profile with a wrong signature or from another key is ignored. The same person is not asked for more than once in five minutes, however many rows show them.
- Bug: opening the list made hundreds of connections, and then messages no longer came in.
- Test: let a relay return a forged profile: it is not used. Scroll through 100 contacts twice: each is asked for once.
- Sources: T:phantomchat/peer-profile-cache, T:phantomchat/nostr-profile

## Questions for the principal

Found by reading today's code. Not yet proven with a running app.

1. **Contacts and groups can still outgrow one packet.** Only read state, folders and the newer group list are divided. The contact list goes in one packet of at most 64 KB, which is roughly 190 contacts. Deleted ones are kept for ever and take about half the space each. After that it silently stops. The older group channel is not divided either, and it fills up sooner because each group carries its whole member list: about 30 groups of 30 members come close to the limit. The newer group list also carries the groups and is divided, so this mainly hurts devices that only know the older channel. Proposal: divide everything, as in SYN-021.
2. **A new name for a contact can be undone by another device.** If B refreshes that contact's profile before it has seen the new name from A, B's old name counts as newer. Phantoms change their profile at every update, so this can really happen. Proposal: give the name its own date, as groups already have (SYN-014).
3. **Pinned and "marked as unread" only sync for groups and sessions.** For a direct chat they stay on one device. Proposal: sync them for all chats.
4. **Muted chats stay on one device.** Proposal: mute on all devices, because that is what most people expect. The other choice is to keep it per device, for example sound on the phone only.
5. **The type of a contact does not sync.** Phantom, Human or Provider is chosen again on each device. Proposal: sync the type, but never the permission for tools.
6. **Your own folders can no longer be made or changed.** Old ones still work and still sync, but the screens for it were removed on purpose in #282. Proposal: keep existing folders working, and leave making new ones out.
7. **A new device may get only three days of direct messages.** It fetches everything, but messages older than three days are then dropped (question 3 in messages.md). What is older only comes from another of your devices, for an open chat, up to 500 messages. Proposal: SYN-030 without that limit.
8. **Gaps in groups are not filled by your other devices.** That only works for direct chats. Proposal: do the same for groups and sessions.
