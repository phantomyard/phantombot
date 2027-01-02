# Deletes: chats, contacts, groups and messages

Status: checked by a second reader against the old code. Not run in the old app.

"Delete record" below means a permanent note that something was deleted, and when.

## Deleting a chat

### DEL-001 A deleted chat never comes back
Delete chat removes the chat and its whole history for good. Nothing automatic brings it back: not old messages sent again by a relay, not sync, not a restart, not another tab.
- Bug: relays send old messages again after every reconnect, and each one rebuilt the deleted chat.
- Test: delete a chat, replay all its messages, restart, and replay again. The chat stays gone each time.
- Sources: P8, P520, C033e8a8, R:agents-17, T:phantomchat/delete-is-final, T:e2e/e2e-delete-persist

### DEL-002 A really new message starts a fresh, empty chat
If the contact still exists, a message sent after the delete and never seen before opens a new chat. The old history stays gone.
- Bug: this is the wanted exception; blocking it would lose new messages.
- Test: delete a chat, then send a new message from the contact. The chat shows that one message only.
- Sources: P520, T:phantomchat/delete-is-final, T:phantomchat/delete-is-final-group-render

### DEL-003 A deleted message is recognised by its id, not only its date
The delete record remembers which messages were in the chat (the old app keeps up to 5,000 ids). One of those is dropped even if its date is later than the delete.
- Bug: a sender whose clock ran ahead could send deleted history back in.
- Test: replay a deleted message with a date after the delete, in a direct chat and in a group. It is dropped, not saved and not drawn.
- Sources: P520, T:phantomchat/delete-is-final, T:phantomchat/delete-is-final-group-render

### DEL-004 The delete record is written first, then the data is wiped
If the record cannot be written, nothing is wiped and the delete counts as failed.
- Bug: a message saved between the wipe and the record brought the chat back.
- Test: make writing the record fail. The chat and its messages are still there and the person sees an error.
- Sources: P520, T:phantomchat/delete-is-final

### DEL-005 A save that races a delete loses
A message that was already being saved while the chat was deleted, in this window or in another one, must not survive. The check and the save happen in one step, and leftovers are removed before a chat is read.
- Bug: a second tab with old knowledge wrote deleted history back.
- Test: with two open windows on one store, start a save in one and delete in the other, in both orders. No old message is left.
- Sources: P520, T:phantomchat/delete-is-final

### DEL-006 A failed delete says so
A delete that did nothing is a failure: the person sees a message and the log has an error. Not finding what to delete is also a failure.
- Bug: twice, deletes did nothing and reported success. The chat came back at the next start.
- Test: make the delete fail, and delete a chat that cannot be resolved. Both show an error and never "done".
- Sources: P520, P521, T:phantomchat/delete-is-final

### DEL-007 Every delete button is tested down to the stored data
A test starts at the button, or the command it sends, and ends at the store. Every destructive command must be handled; an unknown command is an error, never a silent "ok".
- Bug: Delete chat was answered "ok" halfway and never reached the store, while all tests of the store itself passed.
- Test: for every destructive command, send it the way the screen does and read the store. Send an unknown command and expect an error.
- Sources: P521, R:agents-17, T:phantomchat/delete-reaches-vmt

### DEL-008 A chat without a contact can still be deleted
Messages may be left over from someone who is no longer a contact. Such a chat can be deleted like any other.
- Bug: the delete looked up the contact, found none, and did nothing.
- Test: store messages from an unknown sender, delete that chat, restart. It is gone.
- Sources: P520

### DEL-009 The chat list repairs itself, but only a delete record removes a chat
At start the list is compared with the stored chats. Missing chats are added. A chat is removed only when there is a delete record, never because a read came back short, empty or failed.
- Bug: chats vanished from the list while their messages were still stored, and deleted ones came back at the next start.
- Test: remove a chat from the saved list only: it returns. Make the store read fail or return nothing: no chat disappears. Delete a contact and restart: its chat stays gone.
- Sources: P542, P199, T:phantomchat/phantomchat-launch-dialogs

### DEL-010 A deleted chat is gone on all your devices
Deleting a chat and keeping the contact removes that chat on your other devices too, also on one that is offline and comes back later.
- Bug: none reported.
- Test: with two devices, delete a chat on A and keep the contact. The chat goes from B, and the contact stays on both. Repeat with B offline during the delete.
- Old app: it goes on one device only.
- Sources: CODE

## Deleting a contact

### DEL-020 Deleting a contact also blocks them
The contact disappears from every list. Everything they send is dropped: direct messages, group invites, messages in shared groups, requests to change a group, and calls to local tools. The person sees nothing of it.
- Bug: a deleted phantom kept talking and its chat came back.
- Test: delete a contact, then send each of those five kinds. Nothing is stored, shown or run.
- Sources: P520, R:agents-17, T:phantomchat/delete-is-final, T:phantomchat/stored-mapping-cache-eviction

### DEL-021 A phantom on the same computer gets no exception
A local phantom is normally trusted, but a delete is stronger. It is also not added again automatically at the next start.
- Bug: the trust check came before the block, so deleted local phantoms walked back in.
- Test: delete a local phantom, let it send a message, restart. It stays gone.
- Sources: P491, P520, T:phantomchat/delete-is-final

### DEL-022 Only adding the contact again on purpose undoes it
The block ends when the person adds the contact again, on this device or another. Automatic changes never do that, however new their date is: profile updates, incoming messages, old sync data or an old app version.
- Bug: every automatic profile update got a new date, which beat the older delete.
- Test: after a delete, apply a profile update, a sync record with a later date, and an old message. Still deleted. Add by hand on a second device: it returns on both.
- Sources: P185, P520, I180, R:agents-12, T:phantomchat/sync-crdt, T:phantomchat/contacts-sync-adapter, T:phantomchat/virtual-peers-tombstone, T:phantomchat/virtual-peers-db-deliberate-add

### DEL-023 Adding again is all or nothing
The proof that the person added the contact on purpose is saved together with the contact, before the block is lifted. If saving fails, the person sees an error and the contact stays deleted.
- Bug: the block was lifted first. When the next step failed, the contact disappeared again later without a word.
- Test: make saving fail while adding a deleted contact. Error shown, still blocked.
- Sources: P189, I186, T:phantomchat/add-p2p-contact-readd

### DEL-024 The block survives a cleanup that fails
The block is written before anything else is cleaned up. A failed cleanup is retried at a later start.
- Bug: when cleaning up a phantom failed, the contact was not blocked either.
- Test: make the cleanup throw. The contact is blocked, and the next start finishes the cleanup.
- Sources: P448, P520, T:phantomchat/delete-is-final, T:phantomchat/delete-contact

### DEL-025 A delete reaches the other devices within seconds
Other devices that are online drop the contact without a restart. Devices that are offline do it when they come back.
- Bug: other devices only noticed at their next half-hourly check.
- Test: two devices on one account; delete on one. The other drops the contact and the chat within seconds, and after a reload it is still gone.
- Sources: P448, T:phantomchat/sync-nudge, T:e2e/e2e-contact-delete-everywhere

### DEL-026 A delete learned from another device removes everything here too
Not only the contact but also the chat, the messages and any placeholder made when the contact was added.
- Bug: a leftover placeholder message was enough to show the deleted contact again.
- Test: sync a delete to a device that has the chat. Contact, chat and stored messages are all gone.
- Sources: P199, I198, T:phantomchat/contacts-sync-adapter, T:phantomchat/contacts-residue-wipe

### DEL-027 Deleting a Provider contact also deletes the phantom behind it
Its keys, settings, memory and history are removed on the computer that runs it, also when the delete came from another device. For any other phantom or a human, only the contact goes. The question names what will be removed.
- Bug: deleting did nothing at all; later, phantoms kept running without an owner.
- Test: delete a Provider contact on a second device. The computer that owns it removes the phantom. Delete another phantom's contact: that phantom keeps running.
- Sources: P448, T:phantomchat/delete-contact

### DEL-028 A contact added again is never wiped by late cleanup
Cleanup left over from an old delete skips a contact that was added again since.
- Bug: found in review: the retry would have deleted the new contact's data.
- Test: delete, make the cleanup fail, add again, restart. The new contact and its data are untouched.
- Sources: P448, T:phantomchat/delete-contact

### DEL-029 Clearing history is not deleting the contact
Clearing a chat's history leaves the contact in place, here and on other devices.
- Bug: both used the same mark, so a cleared chat could look like a deleted contact.
- Test: clear the history of a contact and sync. The contact is still there on both devices.
- Sources: T:phantomchat/contacts-sync-adapter, T:phantomchat/groups-sync-adapter

## How deletes travel between devices

### DEL-040 "Missing" never means "deleted"
A contact or group that is absent on one device or relay is not deleted. Only a delete record is.
- Bug: this is the base rule that keeps two devices from erasing each other's additions.
- Test: add different contacts on two offline devices and sync. Both have all of them.
- Sources: P73, T:phantomchat/sync-crdt

### DEL-041 Delete records are kept for ever
They never expire and are never cleaned up.
- Bug: they used to expire after 90 days, which would have brought old contacts back.
- Test: sync a delete record that is years old. It still wins and is still sent on.
- Sources: P179, T:phantomchat/sync-crdt, T:phantomchat/crdt-sync

### DEL-042 A tie goes to the delete
If a delete and an addition have the same time, the delete wins. Every part of the app uses the same rule and the same unit of time.
- Bug: seconds and milliseconds were mixed, so an addition always beat a delete.
- Test: same-second delete and addition, in both orders and on three devices. Always deleted.
- Sources: P73, P185, T:phantomchat/sync-crdt, T:phantomchat/contacts-sync-adapter, T:phantomchat/groups-sync-adapter

### DEL-043 A delete is its own record, not a conclusion
The delete is stored as a fact, not worked out from what is missing. Deletes from other devices are stored the same way, even if this device never had the contact.
- Bug: sync erased the very mark from which it worked out the delete, so nobody remembered it.
- Test: a device that never had the contact receives the delete, then an old copy of the contact. It stays deleted.
- Sources: P174, I173, T:phantomchat/contacts-sync-adapter

### DEL-044 Sending a delete is retried until a relay has it
"Sent" means it was read back from a relay. When it finally gives up, the log says so, and the regular check tries again.
- Bug: one failed attempt lost the delete without any sign, and the contact came back for days.
- Test: fail the first attempts, then let one through: it arrives. Let the relay accept but not store it: that counts as not sent.
- Sources: P156, I155, R:agents-11, T:phantomchat/crdt-sync

### DEL-045 A delete made during a sync is not lost
A change made while a sync is running is picked up by another round straight after it.
- Bug: the running sync had already read the old state and the change was dropped.
- Test: hold a sync halfway, delete a contact, let it finish. The delete reaches the relay.
- Sources: P156, I155, T:phantomchat/crdt-sync

### DEL-046 Every device keeps checking
Sync runs at start, on return to the app, after a reconnect and at regular times, not only at start.
- Bug: a computer that stayed on for days never saw deletes from the phone.
- Test: leave a device running, delete elsewhere without the quick signal. It disappears at the next regular check.
- Sources: P156, P493, I155

### DEL-047 A date only moves when something really changed
Saving the same profile again does not make a contact look newer.
- Bug: routine refreshes made an old copy win over the delete.
- Test: save an identical profile twice. The contact's date stays the same.
- Sources: P156, I155, R:agents-11, T:phantomchat/virtual-peers-db-migration

### DEL-048 Never write over sync data that cannot be read
If the relay is unreachable, or its data is damaged or from a newer app version, the device changes nothing there. One damaged item does not spoil the rest.
- Bug: an unreadable answer treated as "empty" would wipe everyone's deletes.
- Test: offer unreadable data, a future version, and a list with one bad item. Nothing is overwritten in the first two; the good items are used in the third.
- Sources: P73, P185, T:phantomchat/crdt-sync, T:phantomchat/sync-crdt

## Deleting and leaving groups

### DEL-060 A deleted, left or lost group stays gone
Whether you delete a group, leave it or are removed from it, the same record is kept and old messages about it are ignored.
- Bug: being removed left no record, so another device put the group back.
- Test: do each of the three, replay the group's whole history and sync an old copy. The group stays gone on all devices.
- Sources: P179, P183, I181, T:phantomchat/group-management, T:phantomchat/groups-sync-adapter, T:phantomchat/group-resurrection-guard, T:phantomchat/group-resurrection-live-path, T:phantomchat/group-cleanup-mirror

### DEL-061 A new invitation after leaving works
An invitation newer than the removal brings the group back. An old one sent again does not.
- Bug: a too strict block would keep people out for ever.
- Test: remove someone, replay the old invitation (ignored), then invite again (joined).
- Sources: P183, T:phantomchat/group-management

### DEL-062 Only the admin can delete a group for everyone
A delete from anyone else is ignored. The admin's key is part of the group's id, so nobody can claim to be admin of another person's group. Somebody who believed the word of who invited them (GRP-047) can lose only that: what it kept out comes in when the real admin invites them.
- Bug: a stranger could announce a group as their own and then delete it on all your devices.
- Test: send a delete from a member, from a stranger, and a forged create followed by a delete. The group stays and no delete record is written.
- Sources: P184, P189, I182, I188, T:phantomchat/group-management

### DEL-063 A delete that arrives before its group waits
Messages can arrive in the wrong order. A delete for an unknown group waits in the store with everything that cannot be read yet, so it is still there after a restart. It deletes nothing by itself, and counts only if the group then turns out to belong to that sender. The group may be in the list for a moment before the delete is applied.
- Bug: acting at once let strangers delete; dropping it brought back groups that were really deleted.
- Test: delete first, then create: from the admin the group does not appear; from someone else it does.
- Old app: it waits in memory only, for up to 24 hours.
- Sources: P184, P192, P191, I182, I190, T:phantomchat/group-management

### DEL-064 A flood of fake deletes cannot push out a real one
The waiting list has a limit per sender and in total. Deletes that can never count are not kept at all.
- Bug: 512 fake deletes were enough to push out a real one.
- Test: flood from one sender and from sixteen senders, with one real delete in between. The real one still counts.
- Sources: P192, P194, I193

### DEL-065 Someone removed from a group is not put back by an old message
A removal wins over any addition with the same or an earlier time, whatever order they arrive in. Only the admin can add or remove members. A newer addition works. What the person wrote before the removal stays, what they wrote after it goes. If they turn out to have been added again, what they wrote from then on is there, as read or unread as it was. What you deleted yourself stays deleted. For that, the app keeps what goes for 30 days, out of sight. This holds for your own messages too: what is out of sight is not sent, and if it turns out to count, it still goes out to whoever did not get it. What somebody had written before they were removed and no relay has yet waits in the same way, and goes out if they are added again within that time.
- Bug: a late copy of an earlier member list put removed people back.
- Test: remove, then deliver older additions, the same-second one and a full member list. Still removed. A newer addition works. A message that was read and goes at a late removal comes back as read, without a notification, when the newer addition arrives. Write while you are offline, hear that you were out of the group at that time, and start the app again: nothing goes out. Hear that you were in it after all: it goes out once.
- Sources: P507, I505, T:phantomchat/group-membership-authz-resurrection

### DEL-066 The admin sees Delete, members see Leave
For tasks the words are Delete Task and Leave Task. If the role cannot be read, the app shows Leave.
- Bug: admins saw "Leave Group" on a button that deleted the group.
- Test: open the menu as admin, as member and with the group data unreadable, for a group and a task.
- Sources: P314, P368, T:phantomchat/delete-dialog-session-wording, T:phantomchat/chat-menu-controls

## Deleting messages

### DEL-080 A deleted message disappears at once and stays gone
It leaves the open chat, the chat list preview and the store, and is still gone after a reload. The app remembers which message was deleted, so a relay that sends it again does not bring it back.
- Bug: the bubble stayed on screen, or came back the next time the chat was opened.
- Test: delete a message, reopen the chat, reload, and let a relay send it again. Gone each time.
- Old app: it keeps no lasting record of a single deleted message, so after a restart a relay can bring it back.
- Sources: P544, Cdc00df2, T:phantomchat/delete-messages-p2p, T:e2e/e2e-deletion-and-extras, F:0ed3a22c, F:676d365a, Cb1b3c44

### DEL-081 "Also delete for" really deletes on the other side
In a direct chat the box is shown for a phantom and for a person. For a phantom it is ticked beforehand, so that a pasted password also leaves its memory; for a person it is not. Ticked, the other side removes the message too. Cleared, only your copy goes. In a direct chat either side may delete any message on both sides, also one that the other wrote. Today's app allows the same.
- Bug: the choice was lost on the way, and phantoms never got the box.
- Test: delete with and without the tick, to a phantom and to a person, and check both stores.
- Sources: P544, C529f1c5, T:phantomchat/delete-for-phantom, T:e2e/e2e-phantom-delete-and-secret

### DEL-082 In a group you can delete your own messages for everyone, the admin any message
You choose between "for me" and "for everyone". "For everyone" is only offered for your own messages, and to the admin for every message. It is gone on all devices of all members, and like every delete it stays gone. Whoever deletes may not know all members yet: then the admin tells the others, also if there is a new admin since. Each app checks who asks: a delete by anyone else is ignored. The admin is who was it at the time of the delete, also when the hand-over is heard of later. A member who uses an old app keeps their copy.
- Bug: none reported.
- Test: with an admin and two members, one offline: delete your own message for everyone, and one for yourself only. The admin deletes a message of someone else. The offline member comes back and the relays send the messages again: they stay gone. A member who is not admin sends a false delete for the message of another: nothing happens. The same for someone who was removed from the group. Hand the group over, and deliver a delete by the earlier admin from before it and one by the new admin from after it, in every order: both work.
- Old app: it can offer "Delete for all members", and then removes only your own copy.
- Sources: P544

## Log out, reset and delete account

### DEL-100 Wiping always finishes
Log out, Reset Local Data and Delete Account close every open connection to the store first, and have a time limit. Whatever happens, the app restarts by itself.
- Bug: the screen stayed on "Deleting..." or "Resetting..." for ever.
- Test: keep a second window open, or block one store, and run all three. Each ends in a restarted app within the limit.
- Sources: P482, I480, I481, R:logout-data-cleanup-3, R:logout-data-cleanup-4, T:phantomchat/phantomchat-cleanup, T:phantomchat/phantomchat-cleanup-idb

### DEL-101 Log out and Delete Account leave nothing behind
Messages, contacts, groups, reactions, files, cached profiles, settings and the account key are all gone, from memory too. Afterwards the app shows the sign-in screen.
- Bug: none reported.
- Test: use every feature, log out, then list everything stored. Nothing is left. The test fails when a new store is not wiped.
- Old app: four things stay behind: unsent messages, voice notes waiting to be uploaded, contact settings, and the encrypted messages it kept to pass on to others.
- Sources: C954d5bc, Cd7bbbc9, R:logout-data-cleanup-1, R:logout-data-cleanup-5, R:logout-data-cleanup-6, T:phantomchat/phantomchat-cleanup, T:e2e/e2e-logout

### DEL-102 Reset Local Data keeps you signed in
It wipes everything except the account key. After the restart a short message confirms it.
- Bug: none; it exists so that people can repair the app without losing their account.
- Test: reset. Same account, no sign-in needed, data comes back through sync, message shown once.
- Sources: Cb0c963d, C3c1e89c, Ca3f1213, Cfcf46c8, R:logout-data-cleanup-8, T:phantomchat/phantomchat-cleanup

### DEL-103 One failing step does not stop the wipe
Each part is wiped on its own. A failure is noted and the rest goes on.
- Bug: one error left the rest of the data in place.
- Test: make one store fail. All others are empty afterwards.
- Sources: T:phantomchat/phantomchat-cleanup

### DEL-104 The person sees that wiping is under way
A full-screen message shows progress, above every other window.
- Bug: the message was hidden behind the closing popup.
- Test: log out from settings on a phone size and a desktop size. The message is visible until the restart.
- Sources: R:logout-data-cleanup-7, T:e2e/e2e-logout

### DEL-105 Phantoms on this computer survive Delete Account
Phantoms keep running after the account is deleted. The next account that signs in on this computer gets them as contacts, except those it deleted itself.
- Bug: the phantoms ran on with nobody able to reach them, and their names stayed taken.
- Test: delete the account, sign in with a new one. The phantoms are in the contacts and answer.
- Sources: P491

## Questions for the principal

None. The principal decided on 2026-12-31: "Delete for everyone" in groups is built for real (DEL-082).
