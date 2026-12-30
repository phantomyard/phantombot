# PhantomChat activity bubble

While a phantom works, the PhantomChat app shows one quiet bubble that updates in place: small grey italic lines such as "⟳ Checking a PR" or "◆ Decided: hold prod". When the answer arrives the bubble collapses to a one-line summary ("4 steps · 1 decision · 12s") that expands on tap. It replaces the pre-tool narration bubbles ("Checking your calendar…") on apps that can draw it. Those bubbles were ordinary chat messages, stored forever and paid for in model tokens on every turn.

This page is the contract shared by phantombot (`app/engine/src/channels/activity.rs`) and the PhantomChat app. Change both together.

## The capability gate

- The app adds `activity:1` to the `["caps", …]` tag on the **inner, encrypted** rumor of every message it sends, next to `openui:1`: `["caps", "openui:1", "activity:1"]`.
- Phantombot uses the bubble only when the turn is trusted, woken by a human, the reply is text, and the latest message of **every** human reader carried `activity:1` (the same rule as cards).
- When the gate is open, the model gets the short activity instruction **instead of** the narration instruction. Text it writes before a tool goes to the bubble, never to the chat, and the answer arrives as whole messages when the turn ends.
- When the gate is closed, nothing changes: narration bubbles work exactly as before. Voice replies never use the bubble.

## What it shows

Only a tool step worth a reader's attention. A step becomes a tool line when BOTH hold:

- **It has a useful description** — something naming what runs: the model's own short description, a phrasebook line ("Checking a PR"), a program name ("Running gh"), a file basename ("Editing a.ts"), or the name of an unclassified tool ("Using memory"). A bare kind or name is never shown: no "Running a command", no "Using a tool", no "Reading a file", no "Searching".
- **It has been running for ~3 seconds** (`TOOL_STEP_MIN_MS`, 3000 ms). A shorter call never appears, no matter how many of them a turn makes; one that is still running is shown once it crosses the threshold, and the line stays in the list when it ends.

The `steps` counter still counts every tool call, shown or not. Notes and decisions are unaffected. The same rule feeds the TUI's tool rows and activity line (`app/engine/src/turn/tool_activity.rs`).

## Wire format

Each update is a NIP-16 **ephemeral** event, kind `20002`. Relays relay it to connected clients and never store it, like the typing dots (kind `20001`).

- One event per human reader. `content` is NIP-44 v2 encrypted to that reader. Tags: `["p", <reader hex>]`, plus `["group", <group id>]` in a group.
- Every event carries the **whole** current state, so a dropped event is healed by the next one:

```json
{
  "v": 1,
  "id": "m3xk2-1a2b3c4d",
  "seq": 3,
  "done": false,
  "lines": [
    { "k": "tool", "t": "Checking PR CI" },
    { "k": "decision", "t": "hold prod, dev is red." },
    { "k": "tool", "t": "Editing a.ts", "n": 2 }
  ],
  "steps": 4,
  "decisions": 1,
  "ms": 8400
}
```

- `id` is the turn. The app replaces the bubble with the same `id` and ignores a lower `seq`. Once a newer turn from the same phantom replaces it, a late event for the older `id` (or one older than the current turn's event) is dropped, so a delayed event never brings an old turn back.
- `k` is `tool`, `note` (pre-tool text the model wrote) or `decision` (a line the model started with "Decided:"). `n` repeats a tool line.
- `done: true` is sent once, when the turn ends: collapse to the summary.
- At most 12 lines (the newest) and 140 characters per line. Changes are sent at most once a second; an unchanged state is re-sent every 15 seconds while the turn runs, so a single long tool call stays inside the app's 45-second live TTL.

## What a line may say

- Tool lines are built by phantombot, never from raw arguments. In order: the short description the model wrote for the call ("Show CI status for PR 539"), redacted and clipped to 60 characters (claude's Bash tool has the field, and on pi/native phantombot adds an optional `description` to pi's `bash` tool); else, for a well-known command, a fixed phrasebook line ("Checking a PR", "Pushing a branch") that never contains command text; else the kind plus the program name ("Running gh") or a file's basename ("Editing a.ts"); else the generic kind line, which is never shown (see "What it shows"). Vault runs show "Running gh with vault secrets" and never the model's text or secret names. The tool title is never used because it holds raw arguments such as commands, URLs and tokens.
- Note and decision lines are text the model wrote, which previously went out as a narration bubble. They are clipped and run through the log redactor.
- Raw model thinking is never sent.

## Background runs show the typing dots

A scheduled fire bound to a group or session (a job, or a loop made with `--group`) shows the ordinary typing dots (kind `20001`) there while it works, so everyone can see which phantom is busy. They come from the runtime (`app/engine/src/channels/phantomchat/working.rs`), not from the model, and need nothing new in the app.

- They start with the run and stop just before its report is posted, also when the run fails, times out or ends on SILENT. If the process is killed, the app drops them after 6 seconds.
- They go to the current members, read again at every tick. A phantom that was removed shows none.
- Not the activity bubble: that has one place per chat and no name on it, so a background run would push away the bubble of a reply in progress.
- A self-review fire, a `--command` task and a task bound to no group show nothing.
- As with all typing dots, somebody who turned read receipts off does not see them.
