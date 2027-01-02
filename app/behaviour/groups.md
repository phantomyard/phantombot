# Groups and tasks

Status: checked by a second reader against the old code. Not run in the old app.
Deleting, leaving and coming back are in deletes.md (DEL-060 to DEL-066). How names, archive and members reach your own devices is in sync.md. Folders, sorting and search are in the part on the chat list.

A group is a chat with several members and one admin. A task is the same thing for work with a phantom. Today's app calls it a session, so the Bug and Old app lines and the sources use that word. A task starts with one contact, takes its name from the first message and has its own folder. Everything here holds for both, unless it says otherwise. There is no server that keeps the member list: every member has a copy, and the admin's changes are sent to each of them, encrypted.

## Making a group

### GRP-001 A new group is there at once, for everyone
Choose the members, give a name, and the chat opens. It is in the list of every member before anyone writes, also after a restart, and with the right name. Every member can write in it at once.
- Bug: groups stayed invisible until the first message, or needed a reload.
- Test: make a group with two others. All three see it within seconds, without a message. Restart all: still there.
- Sources: P12, C796df94, C2fc2068, Cfadd6ea, Cbf761be, T:phantomchat/group-inject-create-dialog, T:phantomchat/group-create-row-order, T:fuzz/postconditions/groups, F:e60cef56

### GRP-002 The plus button does what the folder is about
In Groups it opens the list to choose members. In Tasks it starts a task (GRP-020). Everywhere else it opens the contacts.
- Bug: the old menu opened out of view, so the button looked dead.
- Test: press plus in each folder, on a wide and a narrow window.
- Sources: P282

### GRP-003 A wrong member key stops everything before it starts
If one key is not valid, no group is made and nobody is added. The person sees an error.
- Bug: a group stayed behind on the maker's device that nobody else ever got.
- Test: make a group and add a member with a damaged key, and with one that only looks right. Nothing has changed on any device.
- Sources: C89d602a, T:phantomchat/group-ui-integration

### GRP-004 Two groups are never mixed up
Every new group has its own id, made from the admin's key and a random part (only an old-style group differs, see GRP-084). Any number of groups by the same admin stay separate, and all members use the same id.
- Bug: the second group of one admin could not be saved.
- Test: make twenty groups with one account. All have their own chat, on every member's device.
- Sources: P189, T:phantomchat/group-peer-id-binding, T:phantomchat/group-display, T:phantomchat/group-store, T:fuzz/invariants/groups

### GRP-005 The marker for "group made" is not a message
It gives an empty chat its place in the list. It is never sent, never shown as an empty bubble, and always comes before the first message, also when both have the same second.
- Bug: a new session showed an empty bubble with ticks. The list kept saying "created the group" after the first message.
- Test: open a new task: no bubble. Send a message right away and restart: the list shows that message, and there is one bubble.
- Sources: P387, I388, T:phantomchat/group-create-row-order, T:e2e/e2e-empty-session

## Messages in a group

### GRP-010 A message reaches every member and your other devices
It shows once for each. Your own message is at the right on all your devices, now and after a restart.
- Bug: messages were stored but not shown, or your own moved to the left after a restart.
- Test: with three members, of which one with two devices, send from each. Everyone sees each message once, on the right side. Restart and check again.
- Sources: Cfadd6ea, C5127104, C4249d1f, F:dbe8fdd2, F:79c70e73, T:phantomchat/group-chat-api, T:phantomchat/group-crypto, T:e2e/e2e-groups-bilateral, T:e2e/e2e-groups-ui-attribution, T:e2e/e2e-cross-browser

### GRP-009 Ticks in a group mean something
One tick is "a relay has it". Two ticks are "it is on a device of every member". There are no read ticks in groups. Someone who joins later does not count for older messages, and someone who leaves or is removed no longer counts. Phantoms are members like everyone else, so they confirm too. While a member uses an old app or an old phantom version that does not confirm in groups, the message stays at one tick: the app never guesses the second one.
- Bug: none reported.
- Test: with two members of whom one is offline, send: one tick. The other comes back: two. Restart: still two. Remove a member who never came online: the message goes to two. Do the same with a phantom as member. With one member on the old app: one tick, also after a restart, and no message is sent again because of it.
- Old app: members send no confirmations for groups, and phantoms do not either (they only confirm direct messages). The phantom engine must learn this before two ticks can show in a group with a phantom. After a restart a message can show two ticks although nobody has it.
- Sources: CODE

### GRP-011 You always see who wrote it
Each message has its writer's name and picture, live and after a restart, in the chat and in the list. It never shows the group as writer, and never "Deleted Account" for a member who is not your contact. Such a member gets a short name made from the key until the real name is known.
- Bug: names disappeared after a restart, and own messages got the name of the group.
- Test: let a member you do not know write. The name is right in the chat and the list. Restart: the same, for your own messages too.
- Sources: C499a1da, Cfca4cc1, I389, F:ee66f7ae, T:phantomchat/group-sender-attribution, T:e2e/e2e-groups-ui-attribution, F:3ce67f93, T:phantomchat/phantomchat-peer-mapper

### GRP-012 Someone you only know from a group is not a contact
Members do not appear in your contacts or in the list for a new chat until you add them. A group or task is never a contact.
- Bug: group members and even whole groups showed up in the list of contacts.
- Test: join a group with strangers. The contacts are unchanged. Add one: now that one is there, once.
- Sources: P307, T:phantomchat/session-class-stability

### GRP-051 Pressing a member's picture leads somewhere useful
For a contact or one of your phantoms it opens your chat with them. For someone you only know from the group it shows who it is, with "Add as contact". No chat opens until you have added them.
- Bug: none reported.
- Test: in a group with a contact, a phantom and a stranger, press each picture beside a message.
- Old app: it also opens a chat with a stranger. What you write there does not arrive, because they do not have you as a contact.
- Sources: CODE

### GRP-013 Only members count
A message from someone who is not in the group is not shown, stored or counted. The same goes for people who left or were removed. You cannot write in a group you are no longer in.
- Bug: a removed member could go on writing.
- Test: remove a member and let an old copy of that app send a text, a file and a reaction. Nobody sees them.
- Sources: C89d602a, T:phantomchat/group-chat-api

### GRP-014 A photo, file or voice note from a member shows at once
It appears with its picture or player in the open chat, with the right sender and caption, and stays after a restart. Your own is at the bottom, in view, once.
- Bug: a voice note stayed away until you left the chat and came back, or was placed above the older messages.
- Test: with the chat open on both sides, send a photo, a file and a voice note each way, also two within a second. All show at the bottom and play. Restart twice and check again.
- Sources: P383, P401, P408, I382, I397, I402, I421, T:phantomchat/group-incoming-media-projection, T:e2e/e2e-group-voice-live, T:e2e/e2e-group-voice-refresh

### GRP-015 Everyone sees a reaction
Any member can react to any message, and all members and your own devices see it. The same reaction arriving again counts once. You can take it back, and then it goes for everyone.
- Bug: only the writer of the message was told, and not even that one could find it.
- Test: with three members, B reacts to a message from A. C sees it too, live and after a restart. Send it twice: it counts once. B takes it back: it is gone for all three. A reaction from someone who is not a member shows nowhere.
- Old app: a reaction cannot be taken back, and one from someone who is not a member is accepted.
- Sources: C148cba4, C89d602a, T:phantomchat/group-reactions-apply, T:phantomchat/group-reactions-wiring

### GRP-016 "Is typing" shows in the group, with the name
It appears in that group or task and not in the direct chat with that person. Several people are named together.
- Bug: it showed in the wrong chat, or not at all in a session.
- Test: let two members type in a group, and a phantom work in a task. The names show there, and the direct chats show nothing.
- Sources: T:phantomchat/typing-receive, T:phantomchat/typing-relay-dispatch

### GRP-017 Messages sent in the same second keep their order
All members see them in the order in which they were sent by one person.
- Bug: messages sent quickly after each other showed in a different order. In the old app this was seen for groups and not looked into.
- Test: send ten messages within a second. The order is right on every device, also after a restart.
- Sources: I402

### GRP-019 What you do in a group while offline is not lost
Messages, a new name and changes of members wait on your device, just like direct messages (MSG-020), and go out when a relay is back, also after a restart. Until then a message shows the clock.
- Bug: none reported.
- Test: go offline, write in a group, rename it and add someone. Restart, wait five minutes and go online. All of it reaches every member, once.
- Old app: it waits at most 30 seconds and does not try again. Your own app shows it as sent.
- Sources: CODE

### GRP-018 The number of members is right
Under the name you see how many members there are. It changes with every add, removal and leave. A group you are no longer in says so.
- Bug: it said "1 member" for every group, and an old link to a group you left gave an error.
- Test: add and remove members and compare on all devices. Open an old link to a group you left.
- Sources: F:e8327b23, T:phantomchat/group-ui-integration

## Tasks

### GRP-020 Plus starts a task in as few steps as possible
With no contacts you go to "New contact", and that contact becomes the task. With one contact the task opens directly. With more you choose one. Choosing a contact always starts a task, also when the direct chat with that contact is open.
- Bug: the first press opened a direct chat, and choosing the contact of the open chat opened the edit pane.
- Test: do it with zero, one and three contacts, and with the direct chat open. Each gives one new task.
- Sources: P292, P460, T:phantomchat/session-plus, T:phantomchat/session-pick-hook, T:e2e/e2e-sessions-plus

### GRP-021 Phantoms in your tasks can be chosen too
If you have tasks but no direct chats, plus offers the phantoms from those tasks.
- Bug: still open in the old app. It asks for a new contact, although you are already working with several phantoms.
- Test: use an account with two tasks and no direct chat. Press plus: both phantoms can be chosen.
- Sources: I531

### GRP-022 A task takes its name from the first words you send
It starts as "New task". That is only how it is shown: the automatic name that is sent and synced stays "New session", because today's app recognises an unnamed one by it. One made in today's app shows as "New task" too. The first text, or the caption of a first file, becomes the name: the first 128 characters on one line, without dots at the end. A file without a caption changes nothing; the next text does. This happens once, and never for a group.
- Bug: a session that began with a file was called "New session" for ever.
- Test: start with a text, a long text with line breaks, a file with a caption and a file without one followed by a text. Send a second text: the name stays. Start one here and open it in today's app before the first text: it is called "New session" there, and the first text names it on both.
- Sources: P359, P384, P474, T:phantomchat/session-peer-class, T:phantomchat/group-chat-api

### GRP-023 A name a person chose always wins
An automatic name never replaces it, also when both happen at the same moment or an old message is received again.
- Bug: seconds after a rename, or after a restart, the automatic name was back, on all devices.
- Test: send the first text and rename within two seconds. Restart, and sign in on a second device. Your name stays.
- Sources: P360, I365, T:phantomchat/group-name-revert-replay, T:phantomchat/group-request-title-race

### GRP-024 Start a task from selected text
Select text in a chat and choose "Open New Task". You choose the contact, and the text is in the new task's message box with its line breaks. It is not sent. On a phone the list comes forward first. The chat you came from stays open behind it if you stop.
- Bug: the text was lost while the chat opened, or the menu seemed to do nothing on a phone.
- Test: do it on a wide window and a phone, choose a contact, and restart before sending: the text is still there. Do it again and cancel.
- Sources: P400, T:phantomchat/session-from-selection, T:phantomchat/session-column-reveal

### GRP-025 A task is always a task
It is in Tasks on every device and never in Groups or Chats, whatever version made or synced it. What is sent and synced keeps marking it as a session, so today's app and the phantoms still know it. If a device has it in the wrong place, it moves by itself and keeps its history, unread number, pin and archive.
- Bug: sessions jumped between the two folders, or disappeared until a reload.
- Test: sync a task from an old version that did not mark it as one. It is in Tasks, with its history and pin. Make the move fail halfway: nothing is lost and it moves the next time.
- Sources: P294, P307, I296, I297, I313, T:phantomchat/group-class-reconcile, T:phantomchat/group-relocate-carried-state, T:phantomchat/session-class-stability, T:phantomchat/session-dialog-moves, T:phantomchat/session-peer-class

### GRP-026 The words say what it is
In a task every menu, question and button says "task", and in a group "group". The word "session" is not shown anywhere, except in a name someone typed; such a name is never changed. The edit pane itself just says "Name", "Members" and "Add Members".
- Bug: sessions asked whether you wanted to delete the group.
- Test: go through edit, leave, delete, make admin and remove member in both, in each language and after an update from an older version. Name a task "Session notes" in today's app: here it has the same name.
- Sources: P462, T:phantomchat/session-wording-langpack, T:e2e/e2e-session-wording

## The edit pane

### GRP-030 One pane for name and members
It opens from the menu, from the picture at the top, and by clicking the chat that is already open. The same click closes it. On a narrow window, where the list and the chat are not side by side, that click opens the chat. A click with Ctrl, Cmd or Shift, and a click on a search result, do what they always do.
- Bug: a second, almost empty pane from the old design opened for some groups.
- Test: open and close it in each way for a group and a task, and switch between two groups: the pane always shows the right one.
- Sources: P137, P138, P302, P438, T:phantomchat/group-edit-sidebar

### GRP-031 The check button is always there and means "done"
It saves the name and the members, and closes the pane. Enter in the name does the same. With no changes it only closes. Pressing twice saves once. An empty name is never saved.
- Bug: a pasted name could not be saved, because the button was waiting for a key press.
- Test: paste a name and press the button at once; press Enter twice; clear the name and save; choose a word in Japanese with Enter (that must not save).
- Sources: P302, P438, T:phantomchat/group-edit-pane, T:phantomchat/group-edit-sidebar

### GRP-032 If saving fails, your changes are still there
The person sees an error, the pane stays open with what was typed, and can be tried again. The member list never shows someone who was not really added.
- Bug: the list showed members that nobody else had.
- Test: let the second of three adds fail. The list shows what really happened, and a second try finishes the rest.
- Sources: P138, T:phantomchat/group-edit-pane

### GRP-033 A pasted name becomes plain text
Bold, links and headings from a page or document are dropped and the text is kept.
- Bug: saving did nothing and gave no error.
- Test: paste bold text, a link and a heading, in the edit pane and when making a group. Save: the name is the plain text.
- Sources: P510, T:e2e/e2e-group-name-paste-plain, T:phantomchat/rich-value-plain-read

### GRP-034 Members see the pane without the admin's buttons
Only the admin can change the name, add and remove members, make someone else admin and delete. Members see the list and "Leave". The admin does not see "Leave", because the group needs one.
- Bug: the admin was not recognised after a restart and lost all buttons.
- Test: open the pane as admin and as member, before and after a restart.
- Sources: P138, P302, T:phantomchat/group-edit-pane

## Members and admin

### GRP-040 Adding several people quickly keeps them all
Additions never remove anyone, in whatever order they arrive. A removal is always its own message.
- Bug: of five people added in two seconds, two were left.
- Test: add five within two seconds from the pane and through a phantom. All members have the same list. Deliver the messages in reverse order: the same.
- Sources: P504, I503, T:phantomchat/group-add-member-convergence

### GRP-041 Only the admin's changes count
A new name, member list or admin from anyone else is ignored by every member.
That also goes for who was admin once and sends a change with a date from then: it cannot end the group, take out who was made admin after them, or make somebody else admin. A former name, or a member they say they added or removed then, looks the same as real news that is late. That still counts, and the admin of now can put it right.
- Bug: anyone who knew the group's id could change the member list, and so read along.
- Test: send each kind of change as a member, as a stranger and as the former admin. Nothing changes. Hand over twice, and let each earlier admin send a removal of the new one, a second hand-over and a delete of the group with an old date, in every order: everybody still has the group with the last admin.
- Sources: I281, P138, T:phantomchat/group-chat-api

### GRP-042 A new member gets the group, whatever arrives first
The invitation, the member list, a new name and the older messages can come in any order. What comes too early waits until the group is there. The same goes for a hand-over: the older messages from who was admin when they sent them are there, also if the new member hears of the new admin first.
- Bug: a new member got nothing, or the group with its first name.
- Test: deliver these messages in every order to a new member. The result is always the same: right name, right members, right messages. Do it also with a hand-over right after the invitation.
- Sources: P367, I376, T:phantomchat/group-history-backfill-cold-join, T:phantomchat/group-add-member-convergence

### GRP-043 A new member sees the last part of the conversation
The admin's app sends the newest messages to that person: up to 32 KB of text and at most 400 messages, with writer, time, answers and files. Messages of people who have left are not included. They come in without an unread number, a sound or a notification. If the writer's own copy of one comes too, it takes its place: what the writer changed, the reactions and the answers stay, and what was read stays read. What counts is the moment it goes out: a message that was deleted or does not count any more by then (DEL-065) is not sent, an edited one goes with its new text, and the others go all the same. An edit shows as one there too. A message that counts again is sent too. An own message that could not be sent goes to the new member when it is sent to the others. Somebody who is taken out again before that gets nothing, unless it turns out that they were in it all the time. What somebody wrote, changed or deleted before they heard of the new member reaches that member too, by the admin, however late it comes, also if the admin who added them has handed over since. What is from before they were added goes to them as long as it is still among those newest messages. Who was removed or left, and is added again, gets it as any new member does, with what they wrote themselves. What they deleted, or what was deleted for everyone, stays gone.
- Bug: a new member saw an empty chat. An earlier limit cut off the newest messages and not the oldest.
- Test: add someone to a group with 1,000 messages. The latest are there, in order, and count as read. A photo opens. Add someone while no relay takes anything. Remove somebody and add them again: they have the same part, without what they had deleted. Then delete a message, edit one, let late news say that the writer of one was out, take the new member out again, each with and without a restart. Connect and look at what is sent.
- Sources: P367, T:phantomchat/group-history-backfill, T:phantomchat/group-history-backfill-api

### GRP-044 Nobody can plant old messages
Older messages are only accepted from who was admin when they sent them, only by the new member they are meant for, only if the writer was a member at that time, and not with a date in the future. The receiver has its own limit.
- Bug: any member could have made up messages in someone else's name.
- Test: send such a packet as a member, to the wrong person, with a stranger as writer, with a message a member wrote after they were removed, with a future date and far too large. Send one as the earlier admin after a hand-over, and one as the new admin from before it, and deliver them before and after the hand-over. Nothing wrong appears. What they wrote while they were a member is there, whether the removal arrives before or after it.
- Sources: P367, T:phantomchat/group-history-backfill, T:phantomchat/group-history-backfill-api

### GRP-045 Removing and inviting again works, also after days offline
What counts is when each was sent and not when it arrived. If they have the same second, the removal wins. The same goes for messages: what somebody wrote while they were in the group is there in the end, and what they wrote in between is not. That is from the moment at which they really left or were added, whoever passes it on and however late. Who is invited again does not see somebody who had left by then, also if who invited them did not know it.
- Bug: someone who had been offline missed the new invitation, and then the admin saw a member who had no group.
- Test: remove and invite again while that person is offline, then deliver in every order. They are in the group. Do the same with another member offline, and with a message of that person from before, from in between and from after: that member has the first and the last. Let somebody hear that Ben left only from the admin, later: what he wrote in between is not there, and what he wrote before is. Let Dora leave, and let the admin, who has not heard it, remove Anna, add her again, make her admin and leave: Anna does not have Dora in her list, whenever she hears it. If Dora was added again too, she stays.
- Sources: I369, T:phantomchat/group-reinvite-ordering

### GRP-050 Someone you remove is told
The group goes away for that person, with a short message that they were removed (DEL-060). This also reaches someone who was offline.
- Bug: none reported.
- Test: remove a member who is online and one who is offline. Both see the message and the group is gone from their list. Invite one again: the group works as before.
- Old app: only the members who stay are told. The removed person can go on writing, and nobody sees it.
- Sources: CODE

### GRP-046 The admin can hand over
"Make Admin" asks first, then the other person is admin on every device. The new admin can do everything the old one could, and the old one cannot any more. Whoever leaves, is added or gets removed around that moment, and every new name, reaches all members, also those whom its sender did not know, and also if that is the new admin. Nothing that was changed after it is undone, and it ends: nobody tells somebody the same thing twice. Whatever is signed, a hand-over or a leaving, every member can pass on. So they do that for whom its writer did not know, if the admin is not among those who were told. Who left and hears after that of somebody they did not know tells that person, also if that one was invited later: the others may all have left too. What somebody changed who is not in the group any more, the admin tells. A hand-over is signed and names the one before it. So their order is the same for everybody, whatever arrives first, and no date changes it. Of two hand-overs from the same place a member keeps the first they heard of. An earlier admin who does not know it yet may remove somebody or delete the group: that counts for nothing, and the new admin invites again whoever lost the group by it, also another device of their own or of that earlier admin. That takes nobody back in who had really gone, and takes nobody out who was added again.
- Bug: the button's message was understood by everyone but never sent.
- Test: hand over, then let the new admin rename, add, remove and delete, and let the old one try. Someone the new admin adds really gets the group. Let Ben leave without knowing Dora, and let the new admin hear that before the hand-over: Dora does not have Ben in her list, and what she writes does not go to him. If Ben was added again since, he stays. Let Ben leave right after Dora became admin, before he has heard of her: the same. What he wrote to her from another device before he left stays, and what he wrote after it goes, in every order. Let only Gus hear that Ben left, and not the admin: everybody knows it in the end. Let the admin add Carl without knowing that Ben left, and leave too: Carl is alone in his list. If Ben was added again before Carl came, Carl keeps him. Let Ben leave and be added again, and let only the admin hear of the leaving, later: he stays a member, and what he wrote in between goes for everybody.
- Old app: it does not say who else got a change, so the new app takes it that everybody whom its writer knew did. It signs nothing when somebody leaves, and ignores what others pass on as signed. So with an old app around, the admin who was told passes a leaving on as a removal, as the old app does, and not if that person is back. A new member accepts an invitation only from the person who made the group. After a hand-over the others see a new member who never got it.
- Sources: P138, T:phantomchat/group-chat-api

### GRP-047 A group always has an admin who is in it
If an admin leaves in another way, every member's app chooses the same new one without asking: the member with the lowest public key, compared as hex. Today's app does the same. This app signs the leaving, and that names the next admin, so they can prove it. If nothing is signed, somebody who is not in the group believes the one who invites them. That gives the inviter no more than a new group of their own would: who is in the group does not notice it, and as soon as an admin who can prove it invites the same person, or the proof comes, that counts and the other is gone.
- Bug: the group kept an admin who was gone, and nobody could change it any more.
- Test: let an old app leave as admin. All others show the same new admin. Let that one invite somebody: they are in the group. Let a former member, a removed member and a stranger who knows the group's id invite an outsider and a member: no member notices it, and when the real admin invites the outsider, they have the real group, in every order.
- Sources: Cc2ba660, T:fuzz/invariants/groups

### GRP-048 A new name is the same everywhere
It shows at once in the list, at the top and in the pane, for all members. An old name that arrives later is ignored.
- Bug: other members kept seeing the old name.
- Test: rename twice within a minute and deliver in reverse order. Everyone has the last name, also after a restart.
- Sources: P360, Ce3c1e89, I365, F:3f07bfd3, T:phantomchat/group-name-revert-replay, T:phantomchat/vmt-edit-chat-title

### GRP-049 A wrong date cannot freeze a group
A change with a date more than a minute in the future does not count yet, so it cannot block all later ones. It waits, and is looked at again when the group changes or the app starts. It counts from then on if its date has come.
- Bug: one false message would have locked the member list for ever.
- Test: send a member change dated next year. It does nothing, and a normal change after it works.
- Sources: T:phantomchat/group-chat-api

## Archive, pin and unread

### GRP-060 Archive takes it away and makes it read-only
It moves at once to the one archive that all chats share, on all your devices. New messages do not bring it back. You cannot write or send a file there, also not by dropping a file or trying again. Unarchive puts it back in its own folder.
- Bug: it stayed in the list until you left the folder, and every new message put it back.
- Test: archive a group and a task. They go at once. Let someone write: they stay in the archive. Drop a file on the chat: refused. Unarchive.
- Sources: P292, P307, P318, T:phantomchat/archive-live-refresh, T:phantomchat/group-chat-api

### GRP-061 Pin and "mark as unread" stay
They are still there after a restart and on your other devices. Opening the chat removes the mark.
- Bug: both were gone after a restart.
- Test: pin one and mark one as unread, restart, look at a second device, then undo both.
- Sources: P314, T:phantomchat/group-dialog-flags, T:e2e/e2e-group-menu-flags

### GRP-062 Unpinned means back in its normal place
The chat goes to where its last message puts it, not to the top. That is also right after a restart, and after pinning or unpinning in the archive.
- Bug: the pin sign went away but the chat stayed at the top, or a pinned chat stood in the middle.
- Test: pin, restart, unpin. Pin, archive, unpin there, unarchive. The place is right each time, and a new message lifts it.
- Sources: P321, P335, I316, I332, T:phantomchat/group-pin-space-move, T:phantomchat/group-dialog-flags

### GRP-064 Folders count what is really unread
A new message lights the number on Tasks or Groups. It counts chats and not messages. Your own message, an open chat and older messages for a new member do not count. Reading clears both the chat and the folder.
- Bug: a session showed unread while its folder did not.
- Test: receive five messages in one task: the folder says 1. Read it: gone, also when messages come in at that moment.
- Sources: P381, T:phantomchat/session-folder-unread, T:phantomchat/group-207-honest-dialog

## Phantoms that ask for a change

### GRP-070 A phantom can ask, your app decides
A phantom in a group or task can ask to add a phantom, remove one (also itself) or change the name. Your app checks it and makes the change as admin, so other members see a normal change. The question and the answer never show as a message.
- Bug: a phantom had no way to bring in help, and people had to do it by hand.
- Test: let a phantom ask for each. It is done within seconds, the phantom hears the result, and no chat shows the request.
- Sources: P509, P513, I483, D:GROUP-REQUESTS, T:phantomchat/group-requests

### GRP-071 It only works for your own phantoms in your own groups
The one asking must be a member and a Phantom or Provider contact of yours. You must be the admin, and the group must not be archived. Only Phantom and Provider contacts can be added or removed: never a person, a stranger or the admin.
- Bug: Provider contacts were refused and then said they were set up as a person.
- Test: try each forbidden case. Each is refused with a reason in words, and nothing changes. Try the allowed ones with a Phantom and a Provider.
- Sources: P509, P540, D:GROUP-REQUESTS, T:phantomchat/group-requests

### GRP-072 A phantom does not take away the name you chose
On its own it can only rename a task that still has an automatic name, never a group. If you ask the phantom to rename, it may change any name, and that then counts as your choice. If you rename it while the request is on its way, yours stays.
- Bug: a phantom's name could replace one a person had just typed.
- Test: rename a task yourself and let the phantom try: refused. Ask it to: done. Then let it try again on its own: refused.
- Sources: P509, P511, D:GROUP-REQUESTS, T:phantomchat/group-requests, T:phantomchat/group-request-title-race

### GRP-073 A phantom can name another one by its name
A name, an npub or a key works. If two contacts have that name, it is refused and the phantom is told why. A person is never found by name this way.
- Bug: guessing could add the wrong one.
- Test: ask with each form, with a name two contacts share, and with a person's name.
- Sources: P509, D:GROUP-REQUESTS, T:phantomchat/group-requests

### GRP-074 A request counts once and only now
One older than two minutes is ignored. The same request is done once per device, and a second device of yours changes nothing more. Asking for what is already so answers "ok". If none of your devices is on, nobody answers.
- Bug: relays send old messages again, so an old request could undo a later change.
- Test: send a request twice, send one from an hour ago, and have two devices on. One change, no more.
- Sources: P509, D:GROUP-REQUESTS, T:phantomchat/group-requests

## Groups from older versions

### GRP-082 The app cleans up rows without a group, and nothing else
A row whose group is gone is removed, but only when the data was really read. If reading fails or a relay does not answer, nothing is removed.
- Bug: dead groups came back in the list at every start; later, a failed read removed live ones.
- Test: leave a row without a group: it goes. Make the group data unreadable, and separately take all relays away: every group stays.
- Sources: P307, C4249d1f, T:phantomchat/group-ui-integration

### GRP-083 A group has one history
All its messages, its unread number and its last-read point belong together under one name in storage. Rows from an older version are moved there.
- Bug: a group you had read was unread again after every restart.
- Test: update an account with an old group. Read it and restart: still read, with every message there once.
- Sources: R:agents-15, T:phantomchat/group-207-honest-dialog, I298

### GRP-084 A group with an old-style id is kept, but only to read
What counts is the shape of the id, not the date: an old-style id does not contain the admin's key. Such groups were made before October 2026, or later by an app that was not updated. So nobody can prove to be its admin (GRP-004, DEL-062). The new app does not upgrade it. It keeps the chat with its name, members and history, and new messages from the members it knows still come in. That list of members is the one from the moment of the move: someone who is taken out in the old app later still counts as a member here. You cannot write in it or change it. One line says why, and what to do: let the admin open the old app once, or make a new group. You can delete it from your own devices. A message from anyone that makes, changes or deletes a group with such an id is ignored. If the admin upgrades it in the old app, the new group arrives as a group of its own next to it.
- Bug: none reported.
- Test: move an account over that has such a group. The history is complete, there is no text box, and the line is there. A member writes: it shows. Send a false create, a member change and a delete for that id, as a member and as a stranger: nothing changes. Delete it yourself: it is gone on all your devices and stays gone. Let the admin upgrade it in the old app: the new group works, and the old one keeps its history.
- Old app: it upgrades such a group by itself, but only when the admin opens the app.
- Sources: CODE, NEW

## Questions for the principal

None. The principal decided on 2026-12-31: two ticks in a group mean that every member has the message (GRP-009). The upgrade of groups with an old-style id, nearly all from before October 2026, is not built. **Before anyone is moved to the new app** (step 7 of issue #1283) every account that moves is checked for such a group. If it has one, its admin opens the old app first, which upgrades it. We cannot check accounts we do not hold, and an admin may never come back: for those there is GRP-084.
