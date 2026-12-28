# PhantomChat cards (OpenUI)

A phantom can answer on PhantomChat with an interactive card (stats, tables, charts, buttons, forms) instead of plain text. Cards are written in [OpenUI Lang](https://github.com/thesysdev/openui) and drawn by the PhantomChat app. This page is the contract shared by phantombot, the PhantomChat app and PhantomOps. Change all of them together.

## Wire format

A card is an ordinary PhantomChat text message: a plain-text summary, then a fenced block.

````
Deploy status: develop is on 1.1.868, prod on 1.1.857.
```openui
root = Card("Deploys", [stats])
stats = Stack([dev, prod], "row")
dev = Stat("develop", "1.1.868", "+11", "good")
prod = Stat("prod", "1.1.857")
```
````

Encryption doesn't change. Notifications, chat previews, voice replies and older apps all use the summary.

## The capability gate

Old apps can't draw cards, so phantoms only send a card when the reader's app has said it can.

- The PhantomChat app adds `["caps", "openui:1"]` to the **inner, encrypted** kind-14 rumor of every message it sends. It never goes on the outer kind-1059 event.
- In a DM, phantombot reads the sender's latest message. In a group, it reads the latest message from **every** human member, and a member it hasn't heard from counts as unable to draw cards.
- The cards prompt is added only when the gate passes, the turn is trusted and the reply is text. Voice replies never include it.
- If the gate is closed, any card the phantom writes anyway is reduced to its summary before sending. Telegram and every other channel always strip cards.

There is one remaining gap. A person might use a new desktop app and an old phone at the same time, and the phone can still receive a card. In that case the old app shows the summary followed by the source in a code block.

## When to use a card

Phantoms are card-first on PhantomChat: the goal is chats that are light on prose.

- Anything with structure is a card: status, progress, PRs, pipelines, tickets, deploys, plans, a summary of work done, numbers, comparisons, and lists of three or more items.
- A choice the phantom needs back is buttons (or a form) instead of a "want me to…?" paragraph. Typing a reply still works.
- More than 50 words means a card. Prose is limited to the 1-2 sentence summary before the card. A one-line answer, small talk, or a question that needs free text stays plain text.
- An `@name` inside a card still wakes that phantom, so handoffs go in the plain text, never in the card.
- Voice replies never carry cards (see the gate above), so voice notes are unchanged.

### The 50-word check

Phantombot counts the words outside the card before it sends a reply to an app that draws cards. Above 50, one extra model call without tools turns the reply into a card, which can take up to a minute. The original goes out unchanged if that fails, or if the result drops a link, changes a button, or adds a figure or an `@name`. A reply with code written as indented lines, instead of a fenced block, also goes out unchanged. Code, handoffs to another phantom, voice replies and text you asked for in full (a draft email, a document) are exempt.

PhantomOps has the same rule in its instruction, without the check.

### Card layout

Every phantom lays a card out in the same order, leaving out what does not apply:

1. the result in one line, as the title
2. one or two sentences on what happened
3. up to three key figures
4. what the task needs: a chart, a table or a form
5. the decision, as a question, with a recommendation
6. what happens if it goes wrong
7. one to three buttons, always last

## Components: phantom cards v1

Only these components are rendered:

```
Card(title, children[], subtitle?)          Stack(children[], "column"|"row"?)
Text(text, "default"|"muted"|"strong"?)     Stat(label, value, delta?, "good"|"bad"|"neutral"?)
Badge(text, "good"|"warn"|"bad"|"info"|"neutral"?)
Table(columns[], rows[][])                  Progress(label, 0-100)
BarChart(labels[], values[], title?)        LineChart(labels[], values[], title?)
PieChart(labels[], values[], title?)        Link(label, https-url)
Button(label, action, "primary"|"secondary"|"danger"?)
Form(id, fields[], submitLabel?)            Input(name, label, placeholder?, value?)
Select(name, label, options[], value?)      Checkbox(name, label, checked?)
DateInput(name, label, value? YYYY-MM-DD)
```

A field with a `value` (or `checked`) starts filled in, so a draft can be corrected instead of retyped. An app from before this was added ignores the value and shows the field empty, or a `Select` on its first option, so the card should also show the current values.

Arguments are positional. The prompt text lives in `PHANTOMCHAT_CARDS_INSTRUCTION` (`app/engine/src/channels/prompts.rs`).

## Buttons and forms run on the phantom's side

The browser never runs a tool. When someone presses a button or submits a form, the app sends a normal message from that person containing:

- readable text for the bubble, for example `▸ Promote to prod`. In a group the app puts the phantom's name in front so the right phantom wakes up.
- a final line `[openui-action:<base64>]`, where `<base64>` is standard base64 of `{"v":1,"kind":"button"|"form","action":"…","label":"…","card":"…","values":{…}}`. The action travels in the text because the text is the one thing every PhantomChat send path (relay, P2P and the offline queue) carries unchanged. Base64 stops the app's Markdown parser from altering the JSON, and the app hides the line in bubbles and previews.

Phantombot adds the payload to the turn as the sender's own input. It has exactly the trust that person's typed message would have, and the phantom's normal confirm-before-acting rules still apply. Phantombot always removes the marker line. Payloads that are malformed, over 4 KB or of an unknown version are ignored, and the readable text still gets through.

## Splitting

A card is never split mid-fence. The reply splitter keeps an `openui` fence whole up to 16 000 characters. A larger card is force-split like any other fence, and the app then shows it as source.
