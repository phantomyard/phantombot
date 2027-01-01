---
name: Graphite
version: 1
unit: px
colors:
  light:
    background: "#fcfcfc"
    side: "#fafafa"
    raised: "#ffffff"
    fill: "#ededee"
    pill: "#f4f4f5"
    line: "#e4e4e7"
    line-strong: "#d4d4d8"
    control: "#71717b"
    text: "#27272a"
    muted: "#63636c"
    accent: "#1b4ed8"
    accent-text: "#1b4ed8"
    on-accent: "#ffffff"
    own: "#e6ecfa"
    own-quote: "#d2dcf7"
    own-line: "#b9c9f2"
    hover: "#f2f4fa"
    danger: "#c81e28"
    good: "#1d7a42"
    warn: "#8a5a00"
  dark:
    background: "#1a1a1d"
    side: "#1a1a1d"
    raised: "#232327"
    fill: "#29292c"
    pill: "#222226"
    line: "#2c2c31"
    line-strong: "#36363c"
    control: "#a1a1aa"
    text: "#ececef"
    muted: "#a1a1aa"
    accent: "#346bf1"
    accent-text: "#7da0f5"
    on-accent: "#ffffff"
    own: "#1d2742"
    own-quote: "#1f2e54"
    own-line: "#253f7f"
    hover: "#1f2330"
    danger: "#ff6b72"
    good: "#4cc27d"
    warn: "#e5b04a"
typography:
  family: '-apple-system, BlinkMacSystemFont, "Segoe UI", system-ui, sans-serif'
  mono: 'ui-monospace, "SF Mono", SFMono-Regular, Menlo, Consolas, monospace'
  title: { size: 20, line: 30, weight: 600 }
  field: { size: 16, line: 21, weight: 400 }
  message: { size: 15, line: 22.5, weight: 400 }
  name: { size: 14, line: 20, weight: 600 }
  menu: { size: 14, line: 18, weight: 500 }
  body-small: { size: 13, line: 19, weight: 400 }
  second-line: { size: 13, line: 17, weight: 400 }
  steps: { size: 13, line: 18, weight: 400 }
  time-list: { size: 12, line: 16, weight: 400 }
  time: { size: 11, line: 11, weight: 400 }
  label: { size: 11, line: 14, weight: 600 }
radius: { code: 4, row: 6, field: 8, input: 10, card: 12, bubble: 16, round: 999 }
space: [4, 8, 12, 16, 24]
layout:
  phone-up-to: 925
  rail: 56
  list: 420
  pane: "25% of the window, 320 to 420"
  bar: 56
motion: { quick: 150ms, normal: 200ms, page: 250ms, curve: "cubic-bezier(.4, 0, .2, 1)" }
---

# How the new chat app looks

For everyone who builds or reviews a screen of the new chat app (#1283). The
theme is called Graphite. Use the values above by name; never type a colour or a
size into a screen. Need one that is not here? Change this file first, in the
same PR, and say why.

This file says how it **looks**. What it must **do** is in `behaviour/`. If the
two disagree, `behaviour/` decides, and this file is corrected.

The colours and main sizes were measured on the running app on 2027-01-01 (version
1.0.603), in light and dark, 320 to 2560 wide. No code, style sheet, icon or other
asset was taken from it. "Changed on purpose" lists where we differ. What today's app
has no clear answer for, such as most of "States", is our own choice.

![The list and a chat, in light and dark, on a computer and a phone](design/samples.png)

The pictures are drawn from the values above, as an example. They are not a screen of the app.

## The feel

A quiet place to read. Grey does the work, one blue says "this is yours" or "press
here". The phantom's text stands straight on the page, without a bubble; only your
own messages have one. Flat: lines and small steps in grey separate things, not
shadows. Nothing moves unless you did something.

## Colours

| Name | Use |
|---|---|
| `background` | Behind the messages and the pane |
| `side` | Rail, chat list, settings |
| `raised` | Search, text box, menus, windows, the round "down" button |
| `fill` | Figures, heads of cards and tables, fields in a card, code, notices |
| `pill` | The day between messages |
| `line`, `line-strong` | Between parts of the app; round cards, tables and second buttons. Never the only sign of a control: it is under 1.5 to 1 |
| `control` | Icons, and the edge of a tick box, a choice, a field (in settings and in a card) or a switch that is off; the line of a slider or of progress |
| `text`, `muted` | Everything you read; times, second lines, hints, empty fields |
| `accent` | Fill of the main button, unread number, switch that is on |
| `accent-text` | Blue letters and icons: links, chosen folder, "online", "working" |
| `own` | Your bubble and the open chat in the list: always the same colour (LOK-010) |
| `own-quote`, `own-line` | The quote in your bubble; the soft edge of the open chat and of the activity bubble. That edge is decoration, so the contrast rule below does not count for it |
| `hover` | The chat under the pointer |
| `danger`, `good`, `warn` | Letters and icons only. Never a whole surface |

- Dark has two blues. Letters use `accent-text`, because `accent` is too dark to read.
- Colour never says something alone: a word, sign or icon says it too.
- Every letter stands out at least 4.5 to 1 from what is behind it, and every icon
  and edge you need to see a control at least 3 to 1. Ticks count as letters: 4.5 to 1 (LOK-011). Every value above
  passes on the surfaces it is used on. A second button, search and the text box are known by their words and icons, so their own edge or surface may be faint; on `own-quote` use only `text` and `accent-text`. Do not fade letters to make them quieter: use `muted`.

## Letters

The system's own font, so nothing is downloaded. Two weights do nearly everything:
400 to read, 600 for names and titles. Never under 11.

| Name | Use |
|---|---|
| `title` | Top of a settings page or pane |
| `field` | Search, settings rows and the text box. Never smaller there, or an iPhone zooms in |
| `message` | Messages |
| `name` | Name in the list and above the chat |
| `menu` | Menus on a computer. On a phone they use `field` |
| `body-small` | Last line in the list, cards, tables, code, name above a group message |
| `second-line` | Second line above a chat, and quotes: closer together, because they belong to the line next to them |
| `steps` | The activity bubble |
| `time-list`, `time` | Time in the list; time under a message |
| `label` | Folders, heads of tables, labels in a card |

- The person's text size (Settings, Appearance) changes `message` from 15. Names and
  lines in the list and above the chat grow with it, and rows grow along (LST-034).
- Figures in a card are 18/24, weight 600. Numbers line up in tables.
- Ordinary sentence case on buttons and menus, never capitals only. Exception: the small
  labels above table columns and figures.

## Layout

**Computer, from 926 wide.** From left to right: rail 56, list 420 (can be dragged,
down to pictures only), chat, and the pane if it is open. Under 1280 the pane lies over the chat.

**Phone, up to 925 wide.** One thing at a time: the list, or a chat with a back arrow.
Folders stand in one row above the list, 44 high, all four in sight. Only if the person has own folders
from an older version does that row scroll sideways.

| Part | Computer | Phone |
|---|---|---|
| Bar at the top | 56 high, `line` below it | same |
| Row in the list | 56 high, 8 from the edges, picture 28 | same |
| Messages | 40 from the edges of the chat | 20 |
| Text box | 54 high, 20 from the bottom, 40 from the edges of the chat | 46 high, 8 from the bottom, 12 from the edges |
| Send button | 54 round, 8 beside the text box | 46 round |
| New chat button | 54 round, 20 from the corner | 54 round, 14 from the corner |
| Row in a menu | 32 high, icon 20 | 48 high, icon 24 |

- A message takes at most three quarters of the chat, and never more than 500. Cards too.
- Space comes from the list 4, 8, 12, 16, 24. Messages of one person 4 apart, of two people 8.
- On a touch screen everything you press is at least 44 by 44, also if it looks smaller.
- Works from 320 wide. Only a table, code or a row with own folders may scroll sideways, inside itself.

## Shapes and depth

- Corners by name: `row` for rows, file icons; `field` for search, menus, buttons in cards, tables;
  `input` for fields in settings; `card` for cards and windows; `bubble` for your messages,
  photos and the text box; `round` for pictures, numbers and round buttons.
- No tails on bubbles. No patterns or pictures behind the messages.
- Only what floats has a shadow: menus and windows, `0 4px 16px rgb(0 0 0 / .14)`.
  Behind a window the app gets 30% darker.

## Parts

Parts that are not in the picture are our own choice, made from the same values. The principal sees them on the first real screen.

**Folder.** Icon above the name, both in the middle, in `control`; the chosen one in `accent-text`. The name is a `label`, on one line.

| | At the left (rail) | In a row (phone, or a computer with folders on top) |
|---|---|---|
| Size | 56 wide, 72 high, 12 above the icon | equal parts, 44 high, 2 above the icon |
| Icon | 26, name 5 below it | 22, name 2 below it |

- **Unread number** (see below), over the top right corner of the icon: it starts 15 from the icon's
  left and 5 above it, and grows to the right. In the rail it never comes closer than 2 to the edge; a wider one moves to the left. Grey when every chat in it is muted (LST-003).
- Icons: Chats `message-circle`, Groups `users`, Tasks `hash`, Archived `archive`.
- An own folder stands between Tasks and Archived. It shows its emoji at the size of the icon, or the Lucide icon that
  stands for its old one; if there is none, `folder` (LST-010). In a row above the list it is 72 wide. The rail scrolls if it does not fit.
- The menu button is at the top of the rail, 56 high, icon 24. With folders in a row it is left of search, 40 round.

**Unread number.** The same everywhere: in a row, on a folder, in the narrow list and on the "down" button. 18 high and at least 18 wide,
`round`, 5 at the sides, so one figure is a circle and more figures make it wider. `accent`, with the number in the middle in `label`, `on-accent`.
Above 99 it says "99+"; the full number is in its name for a screen reader. Muted: `control`, number in `background`.

**Search.** 44 high, `raised`, no edge, corners `field`, 8 from the edges of the list. `search` 22 in `control`, 16 from the left, then 12, then the
text in `field`. Empty: "Search" in `muted`. With text in it: `x` 20 in `control` at the right, in a place of 40.

**Row in the list.** Picture, name, last line, time at the right, and under it the unread number.
The open chat is `own` with a 1 wide edge in `own-line`. The edge may be faint: the name above the
chat also says which chat is open. Its name, last line, time and ticks do meet LOK-011.

- Inside: 12 at the sides, 10 between picture and text. The name is `name`, the last line `body-small` in `muted`, the time
  `time-list` in `muted`. Name and last line take one line and end in "…". Ticks are 15 and stand before the time.
- The last line shows one thing, the first that is true: working, draft, last message.
- **Working:** three dots and "working", or "typing" for a person, or "recording" for a voice note (REL-080), in `accent-text`, `body-small`. In a group the name comes first: "Nova is working" (LST-030).
- **Draft:** "Draft:" in `text`, 600, then the text in `muted` (LST-032).
- **Muted:** `bell-off`, 14, in `control`, 4 after the name. The name gets shorter, not the sign. The picture above does not show it yet.
- **Pinned:** `pin`, 16, in `control`, under the time. With an unread number both stand there, the pin at the left, 4 apart.
- **Marked as unread:** the unread number without a figure, a dot of 18. In `control` if the chat is muted.
- List pulled in to pictures only: 72 wide, rows 56, picture 28 in the middle, the unread number over its top right corner.
  At the bottom right of the picture is the place for one dot of 8 in `accent-text` (LST-051). Working: filled, and it may blink. An update is waiting: an open
  ring, 2 wide, that stands still, so the two also differ with animations off. Both true: working. The number is above, the dot below, so they never touch.

**Bar above a chat.** From left to right, all in the middle of the 56:

| | Computer | Phone |
|---|---|---|
| Sides, and space between parts | 16, 12 | 8, 8 |
| Back arrow | none | 40 round, icon 24 |
| Picture | 32 | 32 |
| Name, with a second line below it | `name`, `second-line` | same |
| Menu | 40 round, icon 24 | same |

- With one chat in the list there is no picture, and the name moves to its place (LOK-020).
- The second line shows the first that is true. In a direct chat: working or recording (as in the list), "online" in `accent-text`, "last seen" with its time in `muted`
  (REL-071). In a group: who is working or recording, then the number of members in `muted`.
  With nothing to say the line goes, and the name stands in the middle.
- Name and second line take one line and end in "…". Pressing picture or name opens the pane.

**"Down" button.** 44 round, `raised`, a 1 wide edge in `line`, `chevron-down` 24 in `control`. 12 above the text box, in line with
the right side of the send button. New messages: the unread number over the middle of its top edge.

**Text box.** `raised`, no edge, corners `bubble`. From left to right: `smile` 24, the text, `paperclip` 22, both icons in `control`; 14 at the sides, 12 between.
What you press around an icon is 40, 44 on touch. The text is `field` in `text`; empty it says "Message" in `muted`.

- The row with the text is as high as the box alone: 54, on a phone 46, with everything in the middle. It grows with the text, up to 8 lines, and then
  scrolls inside. The icons and the round button stay at the bottom. An answer or files stand above this row, and the row follows right below them.
- Answering or changing a message: a block on top, inside the box, 8 from its top and sides (CMP-022). 40 high, 44 on touch, `fill`, corners 4, everything in the middle.
  From left to right, all inside the block: the bar of 3 in `accent-text`, over the full height; 8; `reply` or `pencil` 20 in `accent-text`; 8; one line in `second-line`;
  8; `x` 20 in `control`, in a place of 40 by 40, 44 by 44 on touch, against the right edge.
  The line is the name at 600 in `accent-text`, 4, then the words in `text`, ending in "…". Changing: "Change message" stands in the place of the name.
  With a block the box is 8 + the block + the row with the text: 102 on a computer, 106 on a computer with touch, 98 on a phone.
- **Chosen files** (FIL-001): a list inside the box, one row for each file, in the order they will go. From top to bottom: the answer block, the files, the row with the text; 8 between the block and the files.
  They never share a row, so an answer and five files can stand there together.
  - Up and down: 8 above the first file, below the block or, without a block, below the top of the box. 4 between files. 0 between the last file and the row with the text.
  - So n files make the list 52 × n − 4 high, and the box is 8 + the list + the row with the text. With one line of text that is 110 for one file and 318 for five;
    on a phone 102 and 310. An answer block adds its own height and 8: 48, on touch 52.
  - A row is 48 high, 8 from the edges of the box, with no edge of its own. From left to right: a place of 40, corners `row`; 8; two lines; `x` 20 in `control`, in a place of 40, 44 on touch.
  - In the place of 40: the photo, or the first image of a video with `play` 16 in `on-accent` on a round of 24 in `accent`. Any other file: `fill` with `file` 20 in `control`.
  - First line: the name in `body-small`, `text`. Too long: the middle becomes "…", so the ending stays in sight. Second line: kind and size in `second-line`, `muted` ("PDF, 2.4 MB").
    A photo that goes out unchanged says "Sent as a file, with its place" there (FIL-004).
  - Not sent (FIL-023): the second line says "Not sent" in `danger`, with `circle-alert` 16 before it. The files after it keep their normal second line.
  - Refused (FIL-002): it gets no row. Below the list one sentence for each, in `body-small`, `danger`, with the name and the reason,
    8 from the edges of the box; a long one goes on to a next line. 4 above each, also below the last file; 8 above the first if there are no files. 0 between the last one and the row with the text.
    Each adds its gap above and 19 for every line to the height of the box: 23 for one line, but 27 for the first if there are no files, with or without an answer block.
    It goes at the next choice of files or when you send.
  - Little room, as on a phone with the keyboard open: the whole box takes at most half of the height between the bar above the chat and the keyboard. First the text
    scrolls, from 2 lines, then the list, up and down, never sideways. At least one whole row, the answer block and one line of text stay in sight, also if that takes more than half.
    If the list scrolls, "3 files" stands above it in `second-line`, `muted`, so you know there are more. It has a line of its own that does not scroll: 8 above it, 17 high, 4 below it,
    then the first file. So it takes 21 of the height, and the list gets what is left.
- **Round button beside it:** `accent`, icon 24 in `on-accent`. Empty box: `mic`. Text or a file in it, or recording: `send`. Changing a message: `check`.
- **Recording:** the row with the text shows only this; `smile`, the text and `paperclip` are gone until it ends. From left to right: 14; a dot of 8 in `danger`, in the middle
  of the place of 24 where `smile` was; 12; the running time in `field`, `text`, as "0:07", with figures of equal width, so it starts where the text starts; free space; `trash-2` 22
  in `control` where `paperclip` was, to throw it away; 14. The height stays 54, on a phone 46. An answer block stays above it. Around the round button
  a ring in `own-line` of 2 to 8 wide moves with your voice; with less movement it stays at 2.

**New chat button.** Round, `accent`, `plus` 26 in `on-accent`, no shadow.

**Menu.** `raised`, a 1 wide edge in `line`, corners `field`, at least 190 wide. In a row: 16 at the sides, the icon, 16, the word in `menu` and `text`, icon too.
A row that deletes is `danger`, icon and word, and comes last.

**Messages.** Your own: `own`, corners 16, 4 above and below, 8 at the sides, at the right.
Others: no bubble, at the left. In a group: picture 36 at the bottom of a series, name above
the first message, in `muted`. The time follows the last word; if it does not fit it goes below.
Ticks only on your own, in `muted`: waiting is a clock, one tick is sent, two is delivered. Two in `accent-text` is read,
`danger` with "!" is not sent. Never `control` for ticks, also not in the list: on `own` in light it is only 4.1 to 1.

- **Day:** in the middle, `pill`, `round`, `body-small` at 600 in `muted`, 4 above and below, 10 at the sides, 8 from the messages.
- **Edited:** the word "edited" before the time, in `time` and `muted`, 4 apart: "edited 13:08" (MSG-100). No icon.
- **Reactions:** under the message, 4 below it, never on the bubble, so they look the same for both sides. At the right under your own message,
  at the left under others; 4 apart, and they go on to a next line.
  - One reaction: 24 high, `round`, 8 at the sides, emoji 14, then the number in `label`, 4 apart. The number is there from 1 up (CMP-043).
  - Not yours: `fill`, number in `muted`. With yours in it: `own`, a 1 wide edge in `accent-text`, number in `accent-text`.
  - Pointing or holding shows the names in a small window like a menu, `body-small`, one name on each line.
- **Choosing a reaction:** a row above the menu of the message, 8 from it: `raised`, edge `line`, corners `card`, 4 inside, and the shadow of a menu.
  The eight usual ones and "More" (`plus`) (CMP-047). Computer: places of 32, emoji 20, one line. Touch: places of 44, emoji 24, on two lines
  if the screen is under 420 wide. Yours has `own` behind it.

**Reply and quote.** In a message, above its text, with 4 above and below. `own-quote` in your own bubble, `fill` in others, corners 4. A bar of 3 in `accent-text`
at the left, inside the block and over its full height; then 8, the words, and 8 at the right; 3 above and below.

- An answer: two lines in `second-line`, so 40 high. First the name at 600 in `accent-text`, then the words in `text`, each on one line ending in "…". No icon and no cross.
  The whole block is what you press to go to the message; on touch that is 44 high, 2 more above and below (MSG-101).
- The first message is not on this device yet: the same 40 high, with "Not here yet" in `text` for the words. So nothing jumps when it comes.
- A quote written in the text itself: the same block without a name, with all its lines. It cannot be pressed.

**Card.** A 1 wide edge in `line-strong`, corners 12. Head in `fill` with title and subtitle, then parts 8 apart
with 12 at the sides. Main button `accent`; second button only an edge in `line-strong`. Fields are `fill` with a 1 wide edge in `control`. Buttons and fields 36 high, 44 on touch.
Under 360 wide, figures and buttons go below each other and a table becomes a list (CRD-013).

**Code.** `fill`, corners 4, head with the language, wrap and copy. Words in code use `text`, `muted`,
`accent-text` and `good` only.

**Activity bubble.** At the left, `hover` with an edge in `own-line`, corners 12, `steps`, in `muted`; the newest step or decision in `text`.

**Buttons.** Main: `accent`, white, 600. Second: only an edge in `line-strong`. Danger: letters in `danger` with the edge of a second button, never filled.
One main button per window or card.

**Window with a question.** In the middle, 312 wide, or the screen less 16 at each side if that is smaller. `raised`, corners `card`, 24 inside.

- The question is the `title`, in `text`. 8 below it one sentence in `field`, `muted`. 24 below that the buttons.
- Buttons side by side at the right, 8 apart: Cancel first, then the action. 40 high, 44 on touch, 16 at the sides, `name`.
  If they do not fit on one line they go below each other at full width, the action on top.
- Cancel is a second button. The action is a main button, or a danger button: letters in `danger` with the edge of a second button.
- The button names the action ("Delete chat"), not "OK". In a danger window Cancel has the focus.

**Wiping in progress (DEL-104).** The whole screen in `background`, above every other window, with nothing to press. In the middle, at most 312 wide:
the `title` ("Removing your data from this device"), 8 below it one sentence in `field`, `muted` ("This takes a moment. Do not close the app."),
24 below that a bar of 8 high, `round`, empty inside with a 1 wide edge in `control`, filled from the left in `accent-text` by the share that is done. No spinner.
If a part goes wrong, the rest goes on (DEL-103): the bar stays, and 12 below it comes one sentence in `body-small`, `danger` ("Some data could not be removed."). No "Try again"
here: the app restarts by itself whatever happens (DEL-100).

**Settings.** The page stands in the place of the list; on a phone it takes the screen.

- Top: 56 high, back arrow 40 round with icon 24, 8 from the left, then the heading in `title`, starting at 72.
- A group: its small title in `name`, `text`, 16 from the left, 16 above it and 8 below. Groups are parted by a `line`.
- A row: 48 or more high, 16 at the sides. Icon 24 in `control`, then the title in `field` starting at 64, one line of explanation in
  `body-small`, `muted`, and the control at the right. Without an icon the title starts at 16.
- A row that opens a page ends with the present value in `field`, `muted`, and `chevron-right` 20 in `control`.
- **Switch:** a line of 31 by 14 with a round knob of 20. Off: line in `control`, knob `raised` with an edge in `control`. On: both in `accent`.
- **Choice** (light, dark, system; 12 or 24 hours; folders left or on top): every possibility is a row of its own, with a ring of 20 at the right,
  2 wide, in `control`. The chosen one: ring in `accent-text` with a dot of 10 in it. No pull-down lists.
- **Tick box:** 20, corners `code`, edge 2 in `control`. Ticked: `accent` with `check` 16 in `on-accent`.
- **Slider** (text size, 12 to 20, steps of 1): title at the left and the number at the right, both `field`, the number in `muted`. 12 below it a line of 4, `round`,
  in `control`, and in `accent-text` up to a round knob of 20 in `accent-text`. The knob and the number say the value, not the difference between
  the two colours, which is small. Under it an example message in the chosen size (SET-020).
- **Field:** the name above it in `body-small`, `muted`, 4 between. 44 high, 12 inside, `raised`, corners `input`, edge 1 in `control`, letters `field`.
  A field for more lines starts at 3 and grows to 6. Help, or how many letters are left, is below it in `body-small`, `muted`.
  Wrong: edge and help in `danger`, and the help says what to do.

**Pictures without a photo.** Phantoms are a grey figure in a hood with blue eyes, each a little different
(LOK-012, CNT-081). Drawn by us.

**Icons.** Lucide (ISC licence), lines of 2, rounded ends, 24 (20 in computer menus). One set, no mixing.
The source and licence of every asset are recorded next to it.

**Not here yet.** The pane, search results, photos, files and voice notes in a chat, the emoji picker, adding a contact, signing in and adding a device. Whoever builds one of these
first adds its values here, in the same PR, made from the parts above, and shows a picture. Until then nobody guesses.

## States every screen needs

| State | Looks like |
|---|---|
| Pointer over it | `hover`; icons get a round `fill` |
| Focus by keyboard | a ring of 2 in `accent-text`, 2 away. Always there, never removed |
| Pressed, off | slightly darker; 50% and no reaction |
| Loading | what we have, at once. Under 300 ms nothing; then grey lines in `fill`, no spinner over the screen |
| Empty | an icon of 48 in `control`, one title, one sentence on what to do |
| No connection, syncing | a small pill in `raised` with an edge, at the top of the list. It never covers a message |
| Went wrong | one sentence in `danger` where it happened, with "Try again". Only the wiping screen has no button |

## Motion

`quick` for colours, `normal` for menus and windows, `page` for changing screens on a phone. Nothing bounces,
and nothing moves by itself except the three dots of "working", its dot in the narrow list, and the ring while you record. With "less movement", here or in the system, all of it is off.

## Do and do not

- Do put the newest message, and the person's next step, first.
- Do check light, dark, 320, 390, 926 and 1280 wide, and the largest text size.
- Do not add a second accent colour, a gradient, a pattern or a coloured side panel.
- Do not put a card inside a card, or a shadow on something that does not float.
- Do not invent a new button, row or field if one from "Parts" fits.
- Do not open the old app's code to see how it did something. Ask for a measurement.

## Changed on purpose

| Was | Is | Why |
|---|---|---|
| Quotes and code in purple | Grey with blue | One accent (LOK-001); purple was hard to read |
| Hints in search and the text box 2.3 and 2.7 to 1 in light | `muted`, over 5 to 1 | LOK-011 |
| Red 3.7 to 1 in light | `danger` 5.5 to 1 | LOK-011 |
| Blue letters in dark 3.7 to 1, name in a reply 2.9 | `accent-text`, over 5 to 1 | LOK-011 |
| Green in cards 2.9 to 1 in light | `good` 4.6 to 1 | LOK-011 |
| "Syncing" in another, brighter blue | A grey pill | One accent |
| No ring when you use the keyboard | A ring | LOK-011 |
| Letters of 10 and smaller in cards and folders | 11 or more | Too small to read |
| Buttons in windows in capitals | Sentence case | Same as in cards |

## Checking a screen

1. Every value comes from this file by name; a search for typed colours finds none.
2. Old and new side by side, in light and dark, on a phone and a computer. Every difference is in the
   table above or in the PR.
3. The contrast of each pair of letters and background is measured on the real screen, not read from this file.
4. The principal approves the result before the screen counts as done.
