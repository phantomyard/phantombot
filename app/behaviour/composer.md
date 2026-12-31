# Message box, reactions and menus

Writing a message, the emoji picker, reactions, and the menus of a message and a
chat. Sending itself is in `messages.md`, files are in `files.md`, holding a
message on a phone is in `cards.md`, and the menu of a row is in `chat-list.md`.

## Writing

### CMP-001 What you typed is still there when you come back
Each chat keeps its own unfinished text, with its formatting and the message it answers. It survives going to another chat, a sync, a new message and closing the app, also right after the last letter. A text you are changing is not kept as a draft of a new message.
- Bug: the list said "Draft:", but the text box was empty when you opened the chat.
- Test: type in a chat without messages and in one with history, go away, refresh the list, come back. Type and close the app at once. The text is there each time.
- Old app: it is stored only after 2.5 seconds without typing, or when you go to another chat. Closing the app sooner loses the last words.
- Sources: P412, T:e2e/e2e-draft-navigate-away, CODE

### CMP-002 Enter does what you chose
On a computer Enter sends and Shift+Enter starts a new line. In settings you can turn that into Ctrl+Enter, or Cmd+Enter on a Mac. On a phone Enter is always a new line. Enter that only confirms a word in a Japanese or Chinese keyboard sends nothing.
- Bug: none known.
- Test: try both settings on a computer, Enter on a phone, and a keyboard that builds words.
- Sources: CODE

### CMP-003 You can format while you type
Select text and press Ctrl or Cmd with B, I, U, S, M, P or K for bold, italic, underlined, struck through, code, hidden or a link. The same choices show above selected text. What the other side sees is what you saw.
- Bug: none known.
- Test: send each kind of formatting to a person and a phantom.
- Sources: CODE

### CMP-004 The text box is ready for typing
On a computer you can type as soon as a chat opens, and also after you choose a reply or close a window with files. Typing while the focus is elsewhere in the chat goes into the text box. On a phone the keyboard does not open by itself.
- Bug: after closing the window with files, the first letters went nowhere and the first message was not sent.
- Test: open a chat and type. Add a file, take it away again, and type. Nothing is lost.
- Sources: C43ccd2d, F:12ebc512, CODE

### CMP-005 Emoji and spaces are sent as you typed them
Emoji made of several parts, such as families, flags and skin colours, arrive whole. A text that ends in a space shows and sends like any other. A text of only spaces is not sent.
- Bug: the random tester found sent messages of these kinds that did not show.
- Test: send a family, a flag and a hand with a skin colour, and "hi " with a space, many times quickly.
- Sources: F:3c99f5a3, F:9df3527d, F:f7b0117c, T:phantomchat/emoji-send-regression

### CMP-006 Wrong spelling can be put right
Right-click on a word with a red line gives up to five suggestions, "Add to dictionary", and undo, redo, cut, copy, paste and select all. This works in the desktop app as in a browser. Elsewhere the app shows its own menus.
- Bug: the desktop app marked the word but had no menu.
- Test: in the desktop app on each system, misspell a word, right-click and choose a suggestion.
- Sources: P238, I237

### CMP-007 Pasting a link stays quiet
A link is sent as you pasted it. The app does not fetch the page, so no website learns that you or the other side has the link.
- Bug: each paste of a link gave an error inside the app.
- Test: paste and send a link, and watch the network. Nothing is asked from that website.
- Sources: CODE

### CMP-008 There is only a button for what works
The paper clip has "Photo or video" and "Document". Nothing leads to polls, checklists, gifts or a paid subscription.
- Bug: a poll showed on your own screen and never reached anyone. A checklist asked you to buy a subscription.
- Test: open the paper clip in a direct chat, a group and a session.
- Sources: P157

## Suggestions while typing

### CMP-010 A slash shows what a phantom can do
In a chat with a phantom, "/" at the start shows its commands with a short text, and the list gets shorter as you type. Arrows and Enter or a press choose one, and it is sent at once. The list is the phantom's own, and changes when the phantom changes it. For a person there is no list.
- Bug: the menu existed but never opened.
- Test: type "/" and "/st" to a phantom and to a person. Give the phantom a new command: it shows without adding the contact again.
- Sources: P27

### CMP-011 At-sign helps you address someone in a group
In a group or session "@" shows the members, without yourself. Choosing one puts "@" and the name in the text, so that everyone can read who is meant and a phantom sees that it is addressed.
- Bug: none reported.
- Test: type "@", choose a phantom, and send. The text that arrives has "@" and the name, and the phantom answers.
- Old app: choosing a member puts in the name without "@".
- Sources: CODE

### CMP-012 Suggestions stay out of your way
They show above the text box and go with Escape, a press elsewhere or the next space. Enter chooses only when a suggestion is marked. Otherwise it sends your text.
- Bug: none known.
- Test: type "@" and Escape, then Enter: your text is sent as it is.
- Sources: CODE

## Ways to send

### CMP-020 A message goes when you say so
Nothing offers a later time unless the message then really waits, also when the app is closed. See question 1.
- Bug: none reported.
- Test: if there is "Schedule message", choose tomorrow. Nobody gets the message today. If it is not there, no menu or key leads to it.
- Old app: hold or right-click Send and choose "Schedule message", and the message goes out at once. "Send when online" does the same.
- Sources: CODE

### CMP-021 "Without sound" is true or not there
If a message can be sent without sound, the other side gets no sound for it.
- Bug: none reported.
- Test: as the rule says, with the other app in the background.
- Old app: "Send without sound" sends a normal message, with sound.
- Sources: CODE

### CMP-022 Changing a text is clearly something else than writing
Above the text box you see that you are changing a message, and which one. A cross or Escape stops it, and asks first if you had changed something. Your unfinished new text comes back after it. Arrow up in an empty text box starts changing your last message.
- Bug: none known.
- Test: type half a message, change an older one, stop, and look: the half message is there.
- Sources: CODE

### CMP-023 You can answer a part of a message
Select some words and choose "Quote". Both sides see just those words above the answer, and a press goes to that place.
- Bug: none reported.
- Test: quote three words from a long message, in a direct chat and a group. The other side sees those three words.
- Old app: the words are not sent. The other side sees the answer to the whole message.
- Sources: CODE

### CMP-024 Ctrl with arrow up chooses the message to answer
Ctrl, or Cmd on a Mac, with arrow up goes to earlier messages, and with arrow down back, until you answer nothing again.
- Bug: none known.
- Test: press it three times up and three times down.
- Sources: CODE

### CMP-025 A swipe or a double click starts an answer
On a touch screen, swipe a message to the left. It moves along with your finger, an arrow shows when you have gone far enough, and letting go starts an answer to it. Letting go sooner does nothing. With a mouse, double-click the message. Neither works while you are selecting messages, on a message that is still being sent, or where you cannot write. A double click on a file, voice note, reaction, time or button does what that part does.
- Bug: none known.
- Test: swipe a little, swipe far, and scroll up and down with a slanted finger: only the far swipe starts an answer. Double-click a text, a file and a reaction: only the text starts one.
- Sources: CODE

## Emoji

### CMP-030 One picker for all emoji
It has groups, a search field and the ones you used last. It stays open on a computer so that you can choose more, and replaces the keyboard on a phone. It has no empty tab.
- Bug: opening the part with stickers gave an error.
- Test: search and choose three emoji. Close and open again: they are in front.
- Old app: the tab with GIFs is empty and cannot find anything. The tab with stickers has 25 emoji that are sent as normal text.
- Sources: Ce600677, C1a03f62, CODE

### CMP-031 An emoji on its own is big
A message of only a few emoji shows them large, from the first moment and after a restart, on both sides. If there is no moving picture for it, there is a still one, never an empty bubble.
- Bug: it was small until a restart, or the bubble was empty.
- Test: send one heart and one rare emoji. Both show large at once, and also after a restart.
- Sources: C5f1aa6f, C54d455d, Cedf6397

## Reactions

### CMP-040 A reaction shows at once and stays
Choose one in the menu of a message or by pointing at it, and it is under the message at once, for both sides. It is there after a restart, and after you leave the chat and come back. Several different ones on one message all show.
- Bug: it did not show on your own side, was gone after opening the chat again, or one of three quick ones was missing.
- Test: put three on one message quickly, go to another chat, come back, restart. Both sides show three.
- Sources: P121, F:1526f892, F:191385d3, F:bbf8efa8, T:phantomchat/reactions-local, T:phantomchat/phantomchat-reactions-store, T:fuzz/invariants/reactions, T:fuzz/actions/reactions, D:VERIFICATION_2B1

### CMP-041 You can react to every message
To theirs and to your own, in a direct chat, a group and a session. The other side always gets it.
- Bug: a reaction to your own message never reached the other side. Relays refused some, because they named the message in a wrong way.
- Test: A reacts to A's message and to B's. B sees both.
- Sources: C6c7adfd, C241cd05, C3814fe6, T:phantomchat/phantomchat-reactions-publish, T:phantomchat/reactions-vmt-bridge, T:phantomchat/reactions-nip25

### CMP-042 A second press takes it away
Press your own reaction and it goes, for everyone and in groups as well. Pressing someone else's adds the same one from you. Nobody can take away a reaction of someone else.
- Bug: none reported.
- Test: react and press again, in a direct chat and a group of three. It is gone for all. Send a removal in the name of somebody else: nothing changes.
- Old app: you cannot take a reaction back. Pressing it does nothing, and choosing it again in the menu does nothing.
- Sources: T:e2e/e2e-reactions-bilateral, T:phantomchat/phantomchat-reactions-receive, CODE

### CMP-043 You see how many, and who
Equal reactions stand together with a number, and yours are marked. Pointing at one or holding it shows the names.
- Bug: none reported.
- Test: in a group two people give a thumb and one a heart. It says 2 and 1, with the right names.
- Old app: you see only the emoji, without number or names.
- Sources: CODE

### CMP-044 Reactions are as private as messages
Only the people in the chat can learn who reacted, to what and with which emoji. A reaction counts only if it comes from someone in that chat.
- Bug: none reported.
- Test: read along on the relay while two people react. There is no emoji, no message id and no sender to read. Send one from a stranger: nothing shows.
- Old app: in a direct chat a reaction goes to the relays unencrypted, with both addresses and the emoji. It does not check who sends it.
- Sources: CODE

### CMP-045 A reaction waits for its message
If it arrives before the message, it is kept and shows as soon as the message is there, also a day later.
- Bug: a reaction that came first was lost.
- Test: let the reaction come a minute before its message, and with a restart in between.
- Old app: it waits only five seconds.
- Sources: T:phantomchat/phantomchat-reactions-receive, CODE

### CMP-046 Reactions work offline and on all your devices
Made without a connection it shows at once and is sent later. Your own reactions show on your other devices too, and so does taking one away.
- Bug: none reported.
- Test: react offline, connect, and look at the other side and at your second device.
- Old app: your reaction to a message of the other person does not reach your own second device.
- Sources: CODE

### CMP-047 You can choose any emoji
The usual eight are there at once: thumb, heart, laughing, fire, party, sad, angry and thinking. "More" opens the whole picker. The list is never empty, and choosing never gives an error.
- Bug: the list was empty. After it was filled, choosing one stopped with an error.
- Test: react with each of the eight and with one from the picker.
- Old app: only those eight can be chosen.
- Sources: C0a0f38a, C8dc2c86, Cea3ea98, C04d07ff, F:2fda8762, F:7fd7bc72, F:2f61ff8b, F:5c45981a, T:phantomchat/reaction-guard, T:fuzz/invariants/reactions-ui, CODE

## Menus

### CMP-050 The menu of a message has only what works
On a computer: Reply, Change, Copy, Forward, Select messages and Delete, with the row of reactions above it. With a file there is Download too. "Change" is there only if you may. Nothing leads to a paid subscription. The phone's menu is in CRD-031.
- Bug: Pin was there, but the other side never saw it, and you got no answer either.
- Test: right-click your own and another's text, photo, file and card, in a direct chat and a group. Press each item: each does what it says.
- Old app: a text in a foreign language also has "Translate", which cannot work.
- Sources: C66350b0, F:6a2e9f8e, T:e2e/e2e-context-menu, CODE

### CMP-051 Selected words have their own menu
With words selected it has Quote, Reply, Copy selected text, Open new session, Forward, Select messages and Delete. Copying takes just those words. Words from two messages cannot be quoted.
- Bug: "Search selected text" replaced the chat by a search screen. The principal had it removed.
- Test: in a real browser, wide and narrow, select words and compare the menu with this list. Copy gives those words, and nothing starts a search.
- Sources: P403, I404, T:phantomchat/selection-menu-entries

### CMP-052 Links and code have their own copy
Right-click on a link can copy its address. A press on a piece of code copies it and says so. Long code has a button for wrapping lines.
- Bug: none known.
- Test: copy a link, a word of code and a block of code, and paste each.
- Sources: CODE

### CMP-053 Several messages at once
While you select, each press on a message adds or removes it, and the bar shows the number with Forward and Delete. Copy takes the texts in the order of the chat. Escape stops. What is not possible for all of them is off.
- Bug: none known.
- Test: select five, forward them, select again and delete.
- Sources: CODE

### CMP-054 A menu follows what happens in the chat
It closes if its message is deleted meanwhile. It fits on the screen, and Escape, the back button or a press beside it closes only the menu.
- Bug: none known.
- Test: open the menu and let the other side delete that message for everyone.
- Sources: CODE

### CMP-055 An empty chat says so until the first message
Then that text goes at once, whether you or the other side writes first. Names and sides are the same live and after a restart.
- Bug: the text for an empty chat stayed beside the first message. In a session your own first message sometimes had another look after a restart.
- Test: open a new chat and send, and let the other side write in another new one. Compare with after a restart.
- Sources: Cb98c477, C99301ac, I391, T:phantomchat/vmt-outgoing-sender-attribution

## Questions for the principal

1. **Do you want to send messages later or without sound?** The old app offers both, but sends at once and with sound. Proposal: leave both out of the first version. Sending later needs something that stays awake when the app is closed.
