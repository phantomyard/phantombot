# Search and choosing a chat

Status: first draft, needs a second reader. Not yet run against the old app.
Search only looks at what is on this device. No relay or other server ever sees what you type.

## The search box above the list

### SRC-001 One box finds everything
Results come in groups: chats, contacts, groups and tasks, folders, settings and messages. A group without a result is not shown. Someone you already have a chat with is only listed under chats.
- Bug: every word gave the whole list of chats, whatever you typed.
- Test: search for part of a contact's name, a task's name, a setting and a word from a message. Each shows in its own group, and nothing else does.
- Sources: P100, P101, P486, T:phantomchat/sidebar-search-folder, T:phantomchat/ui-cleanup

### SRC-002 Archived chats and fixed folders are found too
It does not matter in which folder you are or where a chat is. The Tasks folder is also found with its old name, "Sessions".
- Bug: from Chats you could not find a group, because Chats does not list groups.
- Test: from every folder, search for a contact, a group, a task, an archived task and the words "Tasks" and "sessions". All are found.
- Old app: archived chats are not found by name, and the fixed folders are skipped.
- Sources: CODE, I323

### SRC-003 Messages are found in every chat
Direct chats, groups and tasks, newest first, with the word marked. A press opens the chat at that message.
- Bug: messages in groups and sessions were never searched.
- Test: put the same word in a direct chat, a group and a task. Three results, and each opens at the right message.
- Sources: P485, P486, I484, T:e2e/e2e-sidebar-message-search

### SRC-004 The number of results is the real number
The first results come at once and "Show more" gives the rest, each only once. If nothing is found, it says so.
- Bug: "Show more" gave nothing, though the number said there were more.
- Test: 24 messages with one word: it says 24, and all 24 can be reached. Then a word that does not exist.
- Sources: P486, C922190c

### SRC-005 Search covers the whole history
Also a message from years ago, in a chat with very many messages.
- Bug: a search that silently leaves things out looks as if the message never existed.
- Test: 5,000 messages in one chat, with a rare word in the first. Search finds it.
- Old app: it only looks at the newest 2,000 messages of a chat and 20,000 in total, and does not tell you.
- Sources: CODE, P485

### SRC-006 What you see belongs to what you typed last
Fast typing never shows the results of an earlier word. Emptying the box shows recent searches again.
- Bug: an old answer that came late replaced the right one.
- Test: type a word quickly while storage is slow. Only results for the whole word stay.
- Sources: P485, P486

### SRC-007 Search is easy to reach and to leave
Ctrl or Cmd with F opens it, and so does Escape when nothing else is open. After you choose a result it closes. It also works in the narrow list and on a phone.
- Bug: none known; people who use the keyboard would miss it.
- Test: open it each way, choose a result, and close it with Escape.
- Sources: CODE

### SRC-008 Pasting a contact's address starts adding that contact
You do not have to know that search is not the place for it.
- Bug: a pasted address gave no result, and people thought the contact did not exist.
- Test: paste the public address of a phantom in the box. The screen to add it opens with the address filled in.
- Sources: CODE

### SRC-009 You can search by date
Type a day or a month and choose the suggestion, with or without a word. Only messages from that time are shown.
- Bug: without this an old message is hard to find when you only know when it was.
- Test: choose last month and a word: only messages from that month. Then only the month, without a word.
- Old app: a date without a word gives nothing.
- Sources: CODE

## Search in one chat

### SRC-023 The date in a chat takes you to another day
Press the date between the messages and choose a day in the calendar. The chat goes to the first message of that day, or to the nearest day that has messages. Days in the future cannot be chosen.
- Bug: without this an old message is hard to find when you only know when it was.
- Test: in a direct chat and a group with a year of messages, choose a day months ago, and a day on which nobody wrote.
- Old app: the calendar opens, but the chosen day is not used and you get the newest messages.
- Sources: CODE

### SRC-020 Search in a chat only finds messages of that chat
You see the number, a list, and arrows to go from one to the next. It works for direct chats, groups and tasks.
- Bug: results came from other chats, and in a session there were none.
- Test: the same word in two chats. Search in one: only its own results. Go through them with the arrows.
- Sources: P485, I484

### SRC-021 In a group you can search for what one member wrote
Choose the member, with or without a word.
- Bug: in a busy group a word alone gives too much.
- Test: two members use the same word. Choose one: only that one's messages. Then without a word: everything that member wrote.
- Old app: you can choose a member, but the choice has no effect. Without a word you get nothing.
- Sources: CODE

### SRC-022 Photos, files, voice and links of a chat are in one place
Each kind has its own list, newest first, also without a word. A kind it does not know stays empty, and does not show ordinary messages.
- Bug: those lists were filled with plain text messages.
- Test: a chat with one of each. Each list has exactly that one.
- Sources: P485

## Choosing a chat

### SRC-030 The list to choose from is complete and quick
Forwarding, and adding someone, offers direct chats, groups, tasks and contacts, and you can search in it. The first rows are there at once, and the rest is added while you look.
- Bug: groups were missing. With many groups the window seemed frozen before it opened.
- Test: with 200 groups, press Forward: rows within half a second. A group and a task can be found and chosen.
- Sources: P488, T:phantomchat/select-peers-first-render, T:phantomchat/select-peers-groups-stage, T:e2e/e2e-forward-picker-stalled-dialog, P487, I283

### SRC-031 You are not in that list yourself
There is no "Saved Messages" anywhere in the app.
- Bug: the first row offered to send a message to yourself, which goes nowhere.
- Test: press Forward and search for your own name. Then search for "saved" in the box above the list. Nothing comes up.
- Old app: Forward is right, but the search box still offers "Saved Messages", and Ctrl with 0 opens it.
- Sources: P488, T:phantomchat/forward-popup-no-self

## Questions for the principal

None. The faults found are written down as "Old app" lines.
