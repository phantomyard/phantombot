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
| `line`, `line-strong` | Between parts of the app; round cards, tables and fields |
| `control` | Icons, and the edge of a tick box, a choice or a switch that is off |
| `text`, `muted` | Everything you read; times, second lines, hints, empty fields |
| `accent` | Fill of the main button, unread number, switch that is on |
| `accent-text` | Blue letters and icons: links, chosen folder, "online", "working" |
| `own` | Your bubble and the open chat in the list: always the same colour (LOK-010) |
| `own-quote`, `own-line` | The quote in your bubble; the edge of the open chat |
| `hover` | The chat under the pointer |
| `danger`, `good`, `warn` | Letters and icons only. Never a whole surface |

- Dark has two blues. Letters use `accent-text`, because `accent` is too dark to read.
- Colour never says something alone: a word, sign or icon says it too.
- Every letter stands out at least 4.5 to 1 from what is behind it, and every icon
  and edge you need to see a control at least 3 to 1 (LOK-011). Every value above
  passes on the surfaces it is used on; on `own-quote` use only `text` and `accent-text`. Do not fade letters to make them quieter: use `muted`.

## Letters

The system's own font, so nothing is downloaded. Two weights do nearly everything:
400 to read, 600 for names and titles. Never under 11.

| Name | Use |
|---|---|
| `title` | Top of a settings page or pane |
| `field` | Search, settings rows. Also the text box on a phone, so an iPhone does not zoom in |
| `message` | Messages, and the text box on a computer |
| `name` | Name in the list and above the chat |
| `menu` | Menus on a computer. On a phone they use `field` |
| `body-small` | Second line, cards, tables, quotes, code, name above a group message |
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
Folders stand in one row above the list, 44 high, all four in sight.

| Part | Computer | Phone |
|---|---|---|
| Bar at the top | 56 high, `line` below it | same |
| Row in the list | 56 high, 8 from the edges, picture 28 | same |
| Messages | 40 from the edges of the chat | 20 |
| Text box | 54 high, 20 from the bottom | 46 high, 8 from the bottom |
| Send button | 54 round, 8 beside the text box | 46 round |
| New chat button | 54 round, 20 from the corner | 54 round, 14 from the corner |
| Row in a menu | 32 high, icon 20 | 48 high, icon 24 |

- A message takes at most three quarters of the chat, and never more than 500. Cards too.
- Space comes from the list 4, 8, 12, 16, 24. Messages of one person 4 apart, of two people 8.
- On a touch screen everything you press is at least 44 by 44, also if it looks smaller.
- Works from 320 wide. Only a table or code may scroll sideways, inside itself.

## Shapes and depth

- Corners by name: `row` for rows, file icons; `field` for search, menus, buttons in cards, tables;
  `input` for fields in settings; `card` for cards and windows; `bubble` for your messages,
  photos and the text box; `round` for pictures, numbers and round buttons.
- No tails on bubbles. No patterns or pictures behind the messages.
- Only what floats has a shadow: menus and windows, `0 4px 16px rgb(0 0 0 / .14)`.
  Behind a window the app gets 30% darker.

## Parts

**Row in the list.** Picture, name, last line, time at the right, and under it the unread
number: 18 high, `accent`, white 11/600. A muted chat has the same number in `control`, letters in `background`.
The open chat is `own` with a 1 wide edge in `own-line`.

**Messages.** Your own: `own`, corners 16, 4 above and below, 8 at the sides, at the right.
Others: no bubble, at the left. In a group: picture 36 at the bottom of a series, name above
the first message, in `muted`. The time follows the last word; if it does not fit it goes below.
Ticks only on your own: waiting is a clock, one tick is sent, two is delivered, two in `accent-text` is read, `danger` with "!" is not sent.

**Reply and quote.** A bar of 3 in `accent-text` at the left, `own-quote` or `fill` behind it, 13/17.

**Card.** A 1 wide edge in `line-strong`, corners 12. Head in `fill` with title and subtitle, then parts 8 apart
with 12 at the sides. Main button `accent`; second button only an edge. Buttons and fields 36 high, 44 on touch.
Under 360 wide, figures and buttons go below each other and a table becomes a list (CRD-013).

**Code.** `fill`, corners 4, head with the language, wrap and copy. Words in code use `text`, `muted`,
`accent-text` and `good` only.

**Activity bubble.** At the left, `hover` with an edge in `own-line`, corners 12, 13/18, in `muted`; the newest step or decision in `text`.

**Buttons.** Main: `accent`, white, 600. Second: only an edge. Danger: letters in `danger`, never filled.
One main button per window or card.

**Window with a question.** 312 wide, corners 12, the question as title, one sentence, then Cancel and the action.
The button names the action ("Delete chat"), not "OK".

**Settings.** Groups with a small title, rows of 48 or more: icon 24, title, one line of explanation, and the control at the right.
Switch: a line of 31 by 14 with a round knob of 20.

**Pictures without a photo.** Phantoms are a grey figure in a hood with blue eyes, each a little different
(LOK-012, CNT-081). Drawn by us.

**Icons.** Lucide (ISC licence), lines of 2, rounded ends, 24 (20 in computer menus). One set, no mixing.
The source and licence of every asset are recorded next to it.

## States every screen needs

| State | Looks like |
|---|---|
| Pointer over it | `hover`; icons get a round `fill` |
| Focus by keyboard | a ring of 2 in `accent-text`, 2 away. Always there, never removed |
| Pressed, off | slightly darker; 50% and no reaction |
| Loading | what we have, at once. Under 300 ms nothing; then grey lines in `fill`, no spinner over the screen |
| Empty | an icon of 48 in `control`, one title, one sentence on what to do |
| No connection, syncing | a small pill in `raised` with an edge, at the top of the list. It never covers a message |
| Went wrong | one sentence in `danger` where it happened, with "Try again" |

## Motion

`quick` for colours, `normal` for menus and windows, `page` for changing screens on a phone. Nothing bounces,
and nothing moves by itself except the three dots of "working". With "less movement", here or in the system, all of it is off.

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
