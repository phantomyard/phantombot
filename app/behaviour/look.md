# Look

Themes, colours and the parts of the look that people asked for. The look and
feel stays; how it is made does not. Drawings for people without a picture are in
`contacts.md`. Colours, sizes and parts are in `../DESIGN.md`.

## Themes

### LOK-001 The app starts in Graphite
A quiet grey look: dark is soft graphite, not black, light is white with cool grey, with one blue accent. It is the only theme in the first version, in light and dark. Whoever had another theme in the old app also gets Graphite.
- Bug: the bright colours and patterns made a busy chat hard to read.
- Test: start fresh in light and dark. Put an unknown value, and the name of an old theme, in place of the choice and restart: Graphite, no error.
- Sources: P268, P366, P461, I265, I317, T:e2e/e2e-ui-theme

### LOK-002 Your own choice of theme is never overwritten
Not by a new default, an update or a visit to another theme. In the first version this is the choice between light, dark and system; for themes it holds as soon as there is more than one.
- Bug: an update gave people other colours than they had, and that was turned back.
- Test: choose dark, update to a version with a new default, and look. Later the same with a theme.
- Sources: P268, P273, P322, P461, T:e2e/e2e-ui-theme, T:understatedTheme

### LOK-003 Light, dark, or like the system
With "system" the app follows at once when the system changes. The chosen colours are there from the first moment: no flash of white in the dark.
- Bug: a dark app started with a white edge.
- Test: start in the dark and film the first second. Change the system while the app is open.
- Sources: P214, I213, T:phantomchat/theme-color-meta, CODE

### LOK-004 Changing light and dark never stops the app
Also while the list is still loading.
- Bug: the app froze at full load and did not come back.
- Test: start with a slow connection and change between light and dark twenty times while the list loads.
- Sources: P536

### LOK-005 The bar of the window fits the theme
From the first moment and after each change. In the quiet themes the system draws it, so it looks like your other windows.
- Bug: the bar had a general colour until you changed the theme by hand. Later it was blue above a grey app.
- Test: start the installed web app and the desktop app in light and dark, and look at the bar.
- Sources: P214, P437, I213, T:phantomchat/theme-color-meta

## Colours with a meaning

### LOK-010 Your messages have the colour of the chosen chat
In Graphite, your bubbles and the open chat in the list have the same light blue, in light and dark. Moving the pointer over a chat gives a paler one.
- Bug: none; asked for by the principal.
- Test: measure both colours in light and dark. They are equal.
- Sources: P512, P461, T:e2e/e2e-graphite-out-bubble

### LOK-011 Everything can be read
Text, time, ticks, links and the lines of text in the row of the open chat stand out enough in every theme, light and dark: at least 4.5 to 1. What has the focus can be seen.
- Bug: the time in your own message and links in the dark were too faint.
- Test: measure every kind of text on every background in each theme.
- Old app: "No messages here yet" in an empty chat is white on nearly white in light mode (seen on the live app).
- Sources: P322, P461, P268, I265

### LOK-012 Phantoms have quiet blue eyes
In the quiet themes drawings are grey with blue eyes, and stay different from each other. A picture that somebody chose is never recoloured.
- Bug: none; the blue was a later choice, first they were grey.
- Test: put ten phantoms and two pictures in the list, in light and dark.
- Sources: P363, P268, I265

## Small things people asked for

### LOK-020 One chat needs no picture above it
If there is only one chat in the list, the bar above the messages leaves out the picture. With the second chat it appears at once.
- Bug: the same picture stood twice next to each other. After a second chat came in, it stayed away.
- Test: start with one contact, and let a second one write while you look.
- Sources: P161, T:phantomchat/topbar-avatar-visibility, T:phantomchat/topbar-avatar-live-add

### LOK-021 On a phone the bar above the chat stays when the keyboard opens
- Bug: the bar moved off the screen.
- Test: open the keyboard on Android and an iPhone, in the browser and installed.
- Sources: Cebc8198

## Questions for the principal

None. The principal decided on 2026-12-31: only Graphite in the first version, in light and dark (LOK-001).
