# Chat list and folders

Status: first draft, needs a second reader. Not yet run against the old app.
The text in a row, the unread number and moving up are in messages.md (MSG-080 to MSG-091). Pins, archive and unread marks of groups and sessions are in groups.md (GRP-060 to GRP-064). What follows you to other devices is in sync.md. Sizes and colours are in the part on the look of each screen.

## Folders

### LST-001 Four fixed folders, always in the same order
Chats is first, then Groups, Sessions, and Archived last. Another order from an old version or another device is put right. The folder that opens at start does not change the order.
- Bug: Sessions or an own folder stood before Chats.
- Test: load an old account with a different order. Chats is first and Archived last, at the left and on top.
- Sources: P390, Cc3da0bc, T:phantomchat/folders-default-order

### LST-002 Each chat is in one folder
Chats has direct chats only. A group is in Groups, a session in Sessions, and anything archived only in Archived. This holds for the list, the number on the folder and "Mark all as read", at start and after every new message.
- Bug: groups came back into Chats with the first new message.
- Test: receive in a group, a session and an archived group. None shows up in Chats, and the number on Chats stays the same. "Mark all as read" on Chats leaves Groups alone.
- Sources: P282, I284, T:phantomchat/chats-folder-excludes-groups

### LST-003 The number on a folder counts chats with something new
Every folder counts all its unread chats. The number is grey when all of them are muted.
- Bug: without this a folder says nothing, or shouts about a chat you muted.
- Test: with one muted and one normal unread chat in each folder, every folder says 2 in colour. Read the normal one: 1, in grey.
- Old app: Chats leaves muted chats out of its number, the other folders count them. So one muted unread chat shows nothing on Chats and a grey 1 on Groups.
- Sources: CODE, P354

### LST-004 You choose which folder opens first
The menu of a folder can make it the first one at start, on this device. You go there at once and get a short confirmation. "Use Chats as Default" undoes it. If that folder no longer exists, Chats opens. Archived cannot be chosen.
- Bug: after a change or a reset the app kept opening at the wrong folder.
- Test: choose Sessions and restart: Sessions opens. Reset it: Chats opens now and after a restart. There is no such choice on Archived.
- Sources: P275, P390, T:e2e/e2e-default-folder, T:phantomchat/folders-default-menu, T:phantomchat/archive-context-menu

### LST-005 Choosing a folder always shows that folder
It does not matter how you choose it: a press, its menu, search or a swipe. What was open over the list closes, and the marked folder is the one you see.
- Bug: a folder was marked while the list still showed another.
- Test: open Archived, then use the menu of Sessions to make it the first folder. The list shows Sessions.
- Old app: that test fails. Sessions is marked, but the list still shows Archived until you go back.
- Sources: I392, I393

### LST-006 Archived is marked like any other folder
It is marked while you are in it, and the others are not. It has its own number, and its name is translated.
- Bug: with folders on top, Archived opened while Chats stayed marked, and its name was always English.
- Test: open and close Archived, with folders at the left and on top. The mark follows.
- Sources: P354, I358, T:phantomchat/archive-tile-selection

### LST-007 A link to a chat goes before the first folder
If you start the app from a notification or a link, that chat opens, whatever folder you chose for the start.
- Bug: the choice of folder could take the chat away from under the link.
- Test: with Sessions as first folder, press a notification of a direct chat while the app is closed. That chat is open.
- Sources: P275

### LST-008 A press on the folder you are in goes to the top
The list scrolls up smoothly. Every other folder keeps its own scroll position when you come back.
- Bug: a switch lost your place in the list.
- Test: scroll down in Chats, look in Groups, come back: same place. Press Chats again: the top.
- Sources: P502, CODE

### LST-009 Folders are at the left or on top
On a wide window you choose, and the choice can be undone from where you are. On a phone they are always on top, all four fit without scrolling, and there is no button for it. A swipe over the list goes to the next folder.
- Bug: after hiding the left bar, the way back was hard to find. On a phone the button did nothing.
- Test: switch both ways on a wide window. Make the window narrow, from 320 pixels up: folders are on top, all four in sight, and the button is gone.
- Sources: P285, P354, C872f442, T:phantomchat/ui-batch6, T:phantomchat/ui-batch8, T:phantomchat/ui-batch8-cascade

### LST-010 The icon of an own folder stays
A folder that somebody made in an older version keeps its chosen icon, or the emoji in its name. The fixed folders have their own icon.
- Bug: own folders all looked the same.
- Test: update from an old version with an own folder with an icon. The icon is the same, also on another device.
- Sources: P275, I266, C3f7ecc3, T:phantomchat/folders-icon-emoticon

## The list stays calm

### LST-020 No grey rows that never fill
Rows that are still loading are only shown while something is really loading. The list is as long as the number of chats in that folder.
- Bug: a folder with 5 chats showed 2 grey rows for ever, because it counted the chats of the whole app.
- Test: open a folder with 2 of your 30 chats: 2 rows. The same for an empty one: no grey rows.
- Sources: P44, I42, Ca3033e2, T:phantomchat/folder-count-ghost-rows

### LST-021 A row never disappears for a moment
Sending, receiving, typing or a phantom at work does not take away a row and put it back. That also holds for the only chat in a folder.
- Bug: rows jumped or blinked in folders, and with one chat the whole list was empty for a moment.
- Test: with one chat, and with ten, type, send and receive in every folder and film the screen. No frame misses a row.
- Sources: P46, P54, P500, T:phantomchat/folder-row-flicker-membership, T:phantomchat/chatlist-single-chat-flash

### LST-022 "Nothing here" only when that is true
The message for an empty folder waits until loading is ready, and goes away with the first row. A failed load does not show it.
- Bug: the empty picture flashed at every switch, or stayed over a list with a chat in it.
- Test: slow down storage and switch between Sessions and Chats: no empty picture. Open a folder that is empty: the message. Receive a first chat: it is gone.
- Sources: P489, Cc90f26c, T:phantomchat/empty-space-pane-teardown, T:e2e/e2e-empty-chats-flash

### LST-023 An empty folder tells what to do next
It says which folder you are in and offers the next step: add a contact, make a group, or start a session.
- Bug: an empty screen looks like a fault.
- Test: open every folder on a new account. Each has its own text and a button that works.
- Old app: without contacts, the text in Chats tells you to sync your contacts with the PhantomChat app for Android or iOS, but its links open telegram.org. The other folders only say that they are empty.
- Sources: CODE

### LST-024 A folder you have opened is there at once
Its rows stay ready and up to date while you are elsewhere. Coming back needs no loading.
- Bug: every switch built the list again and showed a white screen first.
- Test: slow down storage, visit all folders, then switch between them. Rows are there at once, with messages that came in meanwhile.
- Sources: P502

### LST-025 The list at start comes from this device
You can read and press the list as soon as the saved rows are there, with their text. Nothing waits for the internet. This holds for every folder. News comes in later, in the same rows.
- Bug: with a dead connection the start took more than 11 seconds; now it takes less than 2. Sessions, Groups and Archived showed grey rows for a long time.
- Test: start with 40 contacts and 6,000 messages while the relays never answer. The list can be used within 2 seconds on a slow phone, in every folder.
- Sources: P543, P552, T:phantomchat/folder-list-from-saved

### LST-026 The loading picture costs nothing when nobody sees it
It is not drawn behind the start screen, and it survives a change between light and dark.
- Bug: changing to dark while the list was loading froze the desktop app.
- Test: change the theme and the window size while the list loads. The app goes on.
- Sources: T:dialogsPlaceholderBootSplash, T:dialogsPlaceholderThemeChange

## The row

### LST-030 "Is working" is shown as long as it is true
The row of a chat and the top of that chat always say the same. The line stays when a message comes in, when you scroll away and back, and after a restart of the list. It goes away as soon as the work stops.
- Bug: the top of the chat said "is working" and its row was empty, or the row still said it after the end.
- Test: let a phantom work in a chat far down the list. Scroll away and back, and let another message come in. Row and chat agree at every moment.
- Sources: P53, P385, I386, T:phantomchat/dialog-typing-indicator, T:phantomchat/dialog-typing-repaint, P59

### LST-031 You can read that line in every theme
Also in the row of the open chat, in light and dark.
- Bug: white letters on a white row, so the row looked empty.
- Test: in every theme, open a chat with a phantom at work. The line has enough contrast.
- Sources: P394, T:e2e/e2e-chatlist-typing-contrast

### LST-032 A draft shows in the row
A text you did not send shows as "Draft:" in the row and moves the chat up. It is there after a restart, and a sync does not wipe it. Emptying the text box takes it away.
- Bug: the row said "Draft:" but the text box was empty.
- Test: type in a chat, go to another, restart, go back. The text is there. Empty it: the row shows the last message again.
- Sources: T:phantomchat/dialog-draft-preserved

### LST-033 The time in the row is short
Today shows the time, this week the day, this year the date, and older the date with the year. In a group, the name of the writer comes before the text, or "You".
- Bug: without this you cannot see at a glance how old a message is.
- Test: rows with a message from today, this week, this year and last year. In a group, your own and someone else's message.
- Sources: CODE, T:phantomchat/group-sender-attribution

### LST-034 Letters in the list follow the text size you chose
Names and texts in the list and at the top of a chat grow with the messages, up to what fits in the row. Nothing is cut off.
- Bug: the setting changed the messages only.
- Test: every step of the setting, on a phone and a wide window. No line is cut off.
- Sources: P508, T:e2e/e2e-chatlist-text-size

### LST-035 Rows look the same in every folder
Archived is not different: same height and same size of picture.
- Bug: archived rows were bigger than their place, so they overlapped.
- Test: compare the first three rows of every folder.
- Sources: P324, P330, I326, T:phantomchat/archive-avatar-size

## Opening and the menu

### LST-040 A press opens the chat, a second press shows its pane
On a wide window, a press on the chat that is already open opens the pane to edit it, and the next press closes it. On a phone a press always goes to the chat. With Ctrl or Cmd you get a new tab.
- Bug: the pane opened again in place of closing. On a phone you could not get back to the chat.
- Test: press the same row three times on a wide window: chat, pane, no pane. Do it on a phone: always the chat. Do it for a contact, a group and a session, and from the top of the chat.
- Sources: P442, P452, T:phantomchat/group-edit-sidebar, T:phantomchat/peer-editor-toggle, T:e2e/e2e-selected-row-click

### LST-041 The pane closes when you go on with something else
Another chat, a folder, the text box or a menu closes it. A choice or a question that belongs to the pane itself does not.
- Bug: the pane kept showing the previous contact. Later, choosing a model closed the pane before you could save.
- Test: open the pane and press each of these. Then choose a model in the pane: it stays open and can be saved.
- Sources: P477, P479, T:phantomchat/peer-editor-dismiss

### LST-042 The menu of a row has only what works
Edit, new tab, read or unread, pin, mute, archive for groups and sessions, and delete as the last one. For an admin of a group it says "Delete", for a member "Leave".
- Bug: things were offered that did nothing, such as leaving a group as its only admin.
- Test: open the menu for a contact, a group as admin, a session as member and an archived one. Every entry does what it says.
- Sources: P282, T:phantomchat/archive-context-menu

### LST-043 Every way to pin gives the same result
Pinned chats are on top, in one order, also after a restart. If a chat goes to another folder, nothing stays behind in the old one. Unpinning takes away that chat and no other. There is no limit on the number.
- Bug: unpinning took a different chat out of the list, and an archived group kept a pinned place in Groups.
- Test: pin eight chats, restart, unpin the third: the other seven keep their order. Pin a group, archive it, unpin it there, bring it back: nowhere pinned.
- Old app: it means to have a limit, but it never gets a number for it, so there is none.
- Sources: P334, I315, I319, I320, T:phantomchat/folder-pin-cap-live-set, T:phantomchat/group-pin-space-move

### LST-044 Alt with arrow up or down goes to the next chat
It follows the order of the folder you are in.
- Bug: none known; people who use the keyboard would miss it.
- Test: in Groups with three groups, press Alt and arrow down twice. The third is open.
- Sources: CODE

## The narrow list

### LST-050 On a wide window the list can be made narrow
Drag its edge. If you make it narrow enough, only the pictures are left. The width is kept after a restart, and going back to a wide list is as easy.
- Bug: buttons of the narrow list stood over the name of the chat on a very wide screen.
- Test: drag to narrow and back at 1280 and 2200 pixels, and restart in between. All buttons stay inside the list.
- Sources: P285, P549, T:phantomchat/ui-batch7, T:phantomchat/ui-batch9, P550, T:phantomchat/swipe-handler-hybrid-touch

### LST-051 The narrow list still tells you the news
The picture has the unread number. A dot blinks while a phantom works, and stands still when an update is waiting. They never cover each other.
- Bug: in the narrow list you could not see that a phantom was at work.
- Test: a chat that is working and has unread messages: number and blinking dot, both visible. With animations off the dot does not blink.
- Sources: P549

### LST-052 Pointing at a picture shows name and last message
Only in the narrow list and only with a mouse, after a short wait. It goes away when you move off, press or scroll.
- Bug: with pictures only, you had to guess which session it was.
- Test: point at each kind of chat. The text is the same as in the wide list. On a touch screen it never shows.
- Sources: P549, T:collapsedChatTooltip

## Questions for the principal

None. The faults found are written down as "Old app" lines.
