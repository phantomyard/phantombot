# Formatted text, cards and the activity bubble

Status: first draft, needs a second reader. Read in the old code, not run in the old app, except where an entry says "run".
Phantoms write Markdown. A card is a block in a message in a small language of its own ("phantom cards v1"), described in phantombot `docs/how-to/phantomchat-cards.md`. The activity bubble is in `docs/how-to/phantomchat-activity.md`. The app, phantombot and PhantomOps must keep to these two together.
"Is working" in the chat list is LST-030 and REL-080 to REL-083. Forwarding is MSG-102.

## Formatted text

### CRD-001 Markdown looks like text, not like code
Bold, italic, struck out, hidden text, links, headings, lists, lists inside lists, numbered lists, quotes and horizontal lines are drawn, without the signs. It works the same for what you write and what a phantom writes, and in direct chats, groups and sessions.
- Bug: headings, list signs and quote signs showed as they were typed.
- Test: send a message with each of these. No sign is left over, and copying keeps the text whole.
- Old app: a horizontal line stays three dashes.
- Sources: P136, T:phantomchat/markdown-structures

### CRD-002 Formatting works wherever it stands
Bold next to a bracket or a quotation mark, code or a link inside bold, italic with one star or one underscore, and a web address with brackets in it all come out right. Follow the common rules for Markdown, not rules of our own.
- Bug: none reported.
- Test: send `(**a**)`, `**a `b` c**`, `**[a](https://example.com)**`, `*a*`, `_a_` and a link ending in `A_(b)`. Each is drawn, and the link opens the whole address.
- Old app: all six fail (run on its pattern): the signs stay visible, and the address loses its last bracket.
- Sources: CODE

### CRD-003 Ordinary text is not changed by accident
A star, an underscore, `@5 (a)` or square brackets in normal text stay as typed. So do file names and sums. Signs without a partner stay visible.
- Bug: none reported.
- Test: send `2 * 3 * 4`, `my_file_name.txt`, `[x] (y)` and `@5 (a)`. All look as typed.
- Old app: `@5 (a)` turns into a mention of a person who does not exist.
- Sources: T:phantomchat/markdown-structures, CODE

### CRD-004 A table is a real table
It has a header, lines between the rows and the alignment that was asked for. Bold, code, links and emoji work in its cells. If it is wider than the message it scrolls sideways inside it; the chat itself never does. Short rows are filled up. It can be read in light and dark, in your own and other messages.
- Bug: a table was a block of code with broken columns and visible signs.
- Test: send a table with eight columns, all three alignments, a link, bold, and a `|` inside a cell. Look at it on a phone and a computer.
- Sources: P447, T:phantomchat/markdown-tables, T:phantomchat/markdown-tables-render

### CRD-005 Code stays exactly as it was sent
Nothing inside a block of code is formatted or taken for a table. It shows the language in colours when known, with a button to copy it and one to switch between long lines and wrapped lines. A press on short code in a sentence copies it. A short notice says it was copied.
- Bug: none known.
- Test: send a script with `|`, `#` and `**` in it. It is the same letter for letter, also after copying.
- Sources: T:phantomchat/markdown-tables, T:phantomchat/markdown-structures, CODE

### CRD-006 A message can never run anything
HTML in a message, a table, a card or the activity bubble is shown as text. No pictures, frames or scripts are loaded from it. Only links to web and mail addresses can be opened.
- Bug: none known.
- Test: send `<img src=x onerror=alert(1)>` as text, in a cell, in every text of a card and as a step of a phantom, and a link to `javascript:alert(1)`. Each time you see text and nothing happens.
- Sources: P136, P447, P524, T:phantomchat/markdown-structures, T:phantomchat/openui-cards, T:phantomchat/activity-bubble

### CRD-007 A link that hides its address asks first
If the text of a link is not its address, the app shows the real address and asks before opening. A plain address opens at once. This holds for text and tables. Cards have CRD-015.
- Bug: none known.
- Test: press `[my bank](https://example.com)`: it asks and shows example.com. Press `https://example.com`: it opens.
- Sources: CODE

## Cards: how they look

### CRD-010 A phantom's card is drawn as a card
There are 17 parts: card, stack, text, figure, label, table, progress, bar, line and pie chart, link, button, form, and the text, choice, tick and date fields. The text above and below it stays normal text. A part the app does not know is left out and the rest is drawn.
- Bug: none known.
- Test: send a card with all 17 parts and one unknown one. All 17 show, in every theme, in light and dark.
- Sources: P524, I523, T:phantomchat/openui-cards

### CRD-011 A card that cannot be drawn still tells you something
You see its source as plain text, and the app goes on working. A very large card is cut off (400 parts, 200 rows, 60 points in a chart, 20 columns), and the card says that something was left out.
- Bug: none known.
- Test: send half a card, and a table with 300 rows. The first shows as text; the second shows 200 rows and says so.
- Old app: it cuts off without saying so.
- Sources: P524, T:phantomchat/openui-cards, CODE

### CRD-012 The card is there at once
Opening a chat with cards shows the cards, not their source first, and the messages below do not jump. A card in view does not lose what you were typing when a new message comes in.
- Bug: none reported.
- Test: open a chat with ten cards on a slow phone and film it. No source is seen and nothing moves. Type in a form while messages come in.
- Old app: it shows the source first and then swaps it for the card.
- Sources: CODE

### CRD-013 It fits a phone and a computer
A card follows the width of its message, not of the window. When narrow, table rows become a list of names and values, and figures go below each other. Buttons and fields are at least 44 points high on a touch screen. With a mouse, pointing at a chart shows the value. Everything can be reached with the keyboard, and a chart's values are also there as text.
- Bug: none known.
- Test: show one card at 320 and at 1,200 points wide, and use it with only the keyboard and with a screen reader.
- Sources: P524, I523, T:phantomchat/openui-cards

### CRD-014 Numbers are shown for reading
Numbers follow the notation of the person's language. Progress stays between 0 and 100. Charts can show values below zero.
- Bug: none known.
- Test: send progress 140 and a bar chart with 1234567, -5 and 0.
- Sources: T:phantomchat/openui-cards, CODE

### CRD-015 A card link names the site and asks first
Only secure web links (https) without a hidden user name can be opened; another one is plain text. The app asks in its own window and names the site. Cancel, Escape or closing it opens nothing.
- Bug: the question came in the plain window of the system, which looked strange in the desktop app.
- Test: press a link and cancel, press it again and open it. Send an http link: it cannot be pressed.
- Sources: P524, P545, T:phantomchat/openui-cards, T:phantomchat/openui-link-confirm

### CRD-016 Where a card cannot be drawn you read its summary
The chat list, a reply and a notification show the text that came with the card, or "Card" if there was none. You never see the source or a hidden line, not in search results either.
- Bug: a notification showed the source of the card.
- Test: receive a card with and without a summary while the app is closed. Look at the notification, the row, a reply to it, and a search for a word in the source.
- Sources: P524, I523, T:phantomchat/openui-cards

### CRD-017 Phantoms know what this app can draw
Every message you send says, inside the encryption, that this app draws cards and the activity bubble. A phantom only sends them if every person in the chat uses an app that can. Relays never see this. A new kind of card needs a new mark.
- Bug: none known.
- Test: send in a direct chat, a group, over a direct connection, and after being offline. The mark is in each message, and not in what a relay can read.
- Sources: P524, P538, I523, T:phantomchat/openui-cards

## Cards: buttons and forms

### CRD-020 A press is your next message
It sends a readable line from you, such as "▸ Merge", and with it, hidden, which button of which card it was. The app runs nothing itself. In a group the phantom that made the card gets it, also if another one spoke last or two have the same name.
- Bug: none known.
- Test: let two phantoms in a group send a card each, and press on the older one. Only its maker answers. Your line reads as text, and the hidden part shows nowhere.
- Old app: the maker is only named by its name as text, so with two phantoms of one name it is not certain who gets it.
- Sources: P524, I523, T:phantomchat/openui-cards, CODE

### CRD-021 One press is one answer
The button is off right after the press. If sending is refused, it comes on again and you see why. Without a connection the answer waits like any message (MSG-020), and is sent once.
- Bug: none known.
- Test: press five times quickly: one message. Do it offline and connect: one message. Let sending fail: you can press again.
- Sources: P524, T:phantomchat/openui-cards

### CRD-022 A card remembers what you answered
After a restart, and on your other devices, an answered card shows which button you pressed or what you filled in, and stays off. If you want something else, you type it. An answered form has a button "Change my answer": it opens with your last answer, and sends a new one.
- Bug: none reported.
- Test: press "Yes", restart, and open the chat on a second device. Both show that you chose Yes, and no button works. Change the answer of a form on the second device: the phantom gets a second answer, and both devices show the new one.
- Old app: after opening the chat again every button works again, so an old "Merge" can be sent twice.
- Sources: CODE

### CRD-023 A form starts with what the phantom filled in
You correct a draft instead of typing it again. What you do not touch is sent as it was. A choice that is not in the list is still shown as chosen, and never swapped for the first one.
- Bug: a draft had to be typed again from an empty form.
- Test: send a form with a text, a choice outside its list, a tick and a date. Change only the text and send: the phantom gets all four.
- Sources: P561, T:phantomchat/openui-cards

### CRD-024 Your whole answer arrives
Whatever fits in the fields arrives complete at the phantom. If there is a limit you see it while you type, before sending.
- Bug: a form with five long answers never reached the phantom. After that, long answers were cut off to 4 KB with a note.
- Test: fill in five fields of 1,000 characters each, also in Chinese and with emoji. The phantom repeats all of it.
- Old app: answers of more than about 3,000 characters together still go wrong (run on its splitting code): the message is over 4,096 characters, is sent in two pieces, and the phantom gets no answer but two lines of odd signs.
- Sources: T:phantomchat/openui-cards, CODE

### CRD-025 A long form on a phone has its own sheet
More than three fields open in a sheet from the bottom, with a cross. Closing it by the cross, beside it or with the back button keeps what you typed. If sending fails, the sheet stays open with your answers and the reason.
- Bug: none known.
- Test: fill in half, close, open again: it is still there. Let sending fail.
- Old app: the sheet closes before sending, so you do not see the reason until you open it again. The back button leaves the chat, and the sheet stays.
- Sources: P524, T:phantomchat/openui-cards, CODE

### CRD-026 A form you left is still filled in when you come back
What you typed in a form stays when you scroll far away or open another chat, as long as the app is open.
- Bug: none reported.
- Test: fill in half a form, open another chat, and come back.
- Old app: it is empty again.
- Sources: CODE

### CRD-027 A forwarded card is only for looking
It is drawn with its buttons and fields off, and says that this is because it was forwarded. Links still work. A card in your own message is off too. The hidden part of an answer is not forwarded.
- Bug: a button on a forwarded card could reach a phantom in the new chat that had never made it.
- Test: forward a card, and an answer to a card, to another phantom. Nothing can be pressed, and that phantom gets no action.
- Sources: P525, T:phantomchat/card-forward-select

### CRD-028 You can see whether a box is ticked
A tick box in a form shows its box, ticked or empty, on every screen and in light and dark. A press on its text works too.
- Bug: none reported.
- Test: open a form with one ticked and one empty box, in both colours, on a phone and a computer. You can tell them apart, and a press changes what you see.
- Old app: only the text is there, the box is invisible. Seen on the live app (1.0.603) on a computer.
- Sources: CODE

## Pressing and copying a message on a phone

### CRD-030 A tap does what you tap, holding opens the menu
A tap on a button, link, field or picture does just that. Holding anywhere on a message opens its menu, on a card as well. Letting go after holding presses nothing. In a field, holding does what the phone normally does.
- Bug: every tap opened the menu, so buttons and fields in cards could not be used.
- Test: on an iPhone and an Android phone, tap a button and hold it. The first sends one answer, the second opens the menu and sends nothing. Hold in a field: the phone's own paste menu comes.
- Sources: P525, T:phantomchat/touch-press

### CRD-031 The menu on a phone is about one message
Holding does not start choosing several messages, and the menu does not offer it. That is in the menu at the top of the chat. On a computer it is also in the menu of a message, and is called "Select messages".
- Bug: holding a message started choosing several. "Select" and "Select text" looked like the same thing.
- Test: hold a message on a phone: there is no "Select messages". Right-click on a computer: it is there.
- Sources: P525, P526, P527, T:phantomchat/card-forward-select, T:phantomchat/touch-press

### CRD-032 You can take a piece of the text
"Select text" in the menu on a phone chooses all text of that message, with the phone's own handles and its Copy bar. A tap elsewhere ends it. If a phone cannot do that inside a message, the text opens in a sheet where it can.
- Bug: when holding opened the menu, there was no way left to copy one word.
- Test: on both kinds of phone, take one word from a long message and one from a card.
- Sources: P525, T:phantomchat/card-forward-select

### CRD-033 Copy gives what you see
For a card that is the summary and the text in the card: titles, figures, cells and names of fields. Not its source, buttons or the time. A table pastes into a spreadsheet as cells.
- Bug: Copy on a card gave the source.
- Test: copy a card with a table into a text and a spreadsheet. Do the same with a normal table.
- Old app: a normal table is copied as its Markdown source.
- Sources: P527, T:phantomchat/card-forward-select, CODE

## The activity bubble

### CRD-040 While a phantom works you see its steps
One quiet, small message at the end of the chat says "Working…" with the last three steps, and is changed in place. "+4" opens the earlier ones, up to twelve. Something it decided is marked as a decision, and the same step twice shows "×2".
- Bug: a phantom sent a separate message for every step, and the answer got lost between them.
- Test: let a phantom do ten steps. There is one bubble and no loose messages. Open it, and it stays open while steps come in.
- Sources: P538, P539, T:phantomchat/activity-bubble

### CRD-041 It is the last row of the chat
It scrolls with the messages and never covers one. New messages and dates go above it. If you were at the bottom, you stay there; if you were reading back, nothing moves. In a group it stands in line with the other messages.
- Bug: it floated over messages and cards.
- Test: let a phantom work while you are at the bottom, and while you read back. Let others write in the meantime.
- Sources: P539, T:phantomchat/activity-bubble

### CRD-042 When the answer comes, it is gone
Nothing stays behind. It also goes 45 seconds after the last sign, for example when the phantom has stopped. A late sign of an earlier turn never brings it back.
- Bug: a summary of the steps stayed under the answer. A late sign brought a finished bubble back.
- Test: let the signs arrive in the wrong order, and stop a phantom halfway. No bubble is left after 45 seconds.
- Sources: P539, T:phantomchat/activity-bubble

### CRD-043 Each phantom has its own bubble
Two that work in one group at the same time both show, with their names. When one is ready, the other stays. The same phantom can work in two chats without mixing them up.
- Bug: a finished phantom also took away the bubble of another one.
- Test: let two phantoms work in a group at once, and one of them also in a direct chat.
- Old app: there is one bubble for each chat, without a name. The two take it from each other every few seconds.
- Sources: T:phantomchat/activity-bubble, CODE

### CRD-044 Only the phantom itself can write in it
A sign is ignored if it is not encrypted by the phantom for you, has a wrong signature, is over 30 seconds old, or comes from someone who is not a contact or not in that group. It is not kept, not even on relays.
- Bug: none known.
- Test: send a false, an old and an unencrypted one, and one from a stranger for a group you are in. Nothing shows.
- Old app: it does not check whether the sender is a contact or is in the group.
- Sources: P538, T:phantomchat/activity-bubble, CODE

### CRD-045 It fits the theme
It is quieter than a message, but can be read in light and dark, and in every theme that is added later. The first version has only Graphite (LOK-001).
- Bug: its blue looked wrong in one of the light themes of the old app.
- Test: look at it in every theme there is, in light and dark.
- Sources: P541, T:phantomchat/activity-bubble-theme

## Questions for the principal

None. The principal decided on 2026-12-31: an answered card stays off and shows your choice (CRD-022).
