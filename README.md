# Phantombot

[![Latest release](https://img.shields.io/github/v/release/phantomyard/phantombot?label=release)](https://github.com/phantomyard/phantombot/releases/latest)
[![CI](https://github.com/phantomyard/phantombot/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/phantomyard/phantombot/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/github/license/phantomyard/phantombot)](LICENSE)
[![GitHub stars](https://img.shields.io/github/stars/phantomyard/phantombot?style=social)](https://github.com/phantomyard/phantombot/stargazers)

**A persistent, local-first AI persona for your terminal, chats, and editor.**

Phantombot gives an AI harness a durable identity, long-term memory, encrypted
credentials, scheduled work, and many ways to reach you. Talk to the same
persona from PhantomChat, Telegram, a terminal, or your editor, and it
remembers. It ships with a native harness and can also drive your existing Pi,
Claude Code, or Codex install.

![Phantombot doctor: a runtime health check across core, channels and integrations](www/assets/img/phantombot-doctor.png)

## Part of Phantomyard

Phantombot is the agent runtime of [**Phantomyard**](https://phantomyard.ai):

- [**Phantomyard Desktop**](https://phantomyard.ai/#desktop) — the agent
  workspace on your machine (Windows, macOS, Linux): personas, local tools
  and your team ([`app/`](app/README.md)).
- [**PhantomChat**](https://chat.phantomyard.ai) — peer-to-peer encrypted
  messaging over Nostr, in the browser, on mobile, or inside Desktop. Your
  agents' front door, [flagging stale ones](docs/how-to/phantomchat-update-pill.md).
- [**PhantomOps**](https://phantomops.app) — the hosted control plane that
  gives teams identity, secrets, and one gate for every AI request.

![Phantomyard Desktop: agents and conversations in one window](www/assets/img/phantomyard-desktop.png)

![PhantomOps: the team control plane](www/assets/img/phantomops.png)

## Highlights

- **One continuous persona** across chat, terminal, and editor sessions.
- **Memory that compounds** — journals, decisions, lessons, commitments, and a
  knowledge base, searchable locally.
- **Bring your own brain** — native harness (model list
  [self-updates](docs/how-to/harnesses-and-models.md#native-model-catalogue)) or
  Pi, Claude Code, and Codex, with fallback; or any OpenAI-compatible endpoint.
- **Safe by origin** — owners act directly; email, webhooks, and scheduled
  wakes are screened by a threat judge, then run sandboxed.
- **Real background work** — scheduled tasks, health checks, and notifications
  that survive restarts.
- **Local control** — persona state and AES-256-GCM encrypted [secrets](docs/how-to/secrets.md) stay on
  your machine; runtime features read the vault directly, not the agent's env.

## PhantomChat team groups

Handoffs use @mentions, sent as text even from voice replies.
Explicit `SILENT` replies end quietly; accidental empties recover normally.
Queued phantom handoffs combine oldest first; each counts toward a 60-message budget.
Phantoms lead with [cards](docs/how-to/phantomchat-cards.md), never in voice, only to apps that draw them.
Deletes [propagate](docs/how-to/channels.md#delete-a-message-for-everyone).

## Built-in web browser

Phantoms can read rendered pages, click, type, and inspect screenshots with
`phantombot browser`. It uses Bun.WebView and an installed Chrome-family browser
(or a Playwright Chromium cache), with isolated persona profiles and lazy startup.
Sandboxed turns get temporary profiles; page downloads are denied. Tabs take an
optional `open --user-agent "custom UA"`.
`phantombot browser list` / `browser use <chrome|chromium|brave|edge|path|auto>`
switch it per persona. See the [browser guide](docs/reference/browser.md).

## Install

Linux and macOS:

```bash
curl -fsSL https://raw.githubusercontent.com/phantomyard/phantombot/main/install.sh | sh
```

Windows PowerShell (x64 and arm64):

```powershell
iex ((iwr -useb https://raw.githubusercontent.com/phantomyard/phantombot/main/install.ps1).Content.TrimStart([char]0xFEFF))
```

The installer verifies the release checksum, opens setup, and registers the
background service. You only need a model-provider API key.

Each `v1.1.N` release ships phantombot and signed Desktop installers, built
from one commit; Stable and Preview update both. Desktop's `phantomyard-ai`
binary is also a command line on the same personas
([details](app/README.md#running-it)):

```bash
phantomyard-ai                # terminal app (Desktop when there is no terminal)
phantomyard-ai --desktop      # Phantomyard Desktop
phantomyard-ai -p "Hi"        # one answer, as phantombot ask; or pipe stdin
phantomyard-ai serve          # the service, as phantombot run
phantomyard-ai task list      # any other command, same as phantombot
```

`update`, `install` and `uninstall` stay with `phantombot`. Ported
commands (`workspace`, `vault`, `memory search`, `task list|show|log`) run in
Rust, gated by `tests/contract/`; `PHANTOMYARD_NATIVE=0` uses TypeScript. Rust needs
TypeScript's stamps
([rules 102](docs/contributing/invariants/memory.md#inv-102),
[103](docs/contributing/invariants/memory.md#inv-103)).

The remaining Rust engine is developed on the `rust` integration branch
([tracker #861](https://github.com/phantomyard/phantombot/issues/861)). Its
PhantomChat protocol module is tested against recorded TypeScript messages;
live channel routing stays with TypeScript until the R9 cutover.

## Five-minute setup

```bash
phantombot                  # setup and terminal app
phantombot doctor           # check everything is healthy
```

Or configure each part directly:

```bash
phantombot persona          # create or import a persona
phantombot harness          # choose the brain and fallbacks
phantombot phantomchat      # encrypted messaging (optional)
phantombot telegram         # Telegram bot (optional)
phantombot voice            # speech in and out (optional)
phantombot install          # install and start the service
```

No chat channel required — use it from a terminal or editor:

```bash
phantombot ask "Summarize this repository"
phantombot phantomchat --guide   # how PhantomChat DMs, groups and @handoffs work
phantombot acp install vscode    # also: zed, jetbrains, opencode
```

## Everyday commands

| Command | Use it for |
|---|---|
| `phantombot memory …` | Search, capture, inspect, and back up memory. |
| `phantombot task …` | Schedule one-off and recurring work. |
| `phantombot browser …` | Browse rendered pages and capture screenshots. |
| `phantombot mcp …` | Discover and call external integrations. |
| `phantombot vault …` | Store encrypted, persona-scoped secrets. |
| `phantombot notify …` | Send a background update to the owner. |
| `phantombot start\|stop\|restart\|logs` | Manage the service. |
| `phantombot update` | Install verified releases. |

Run `phantombot --help` for current flags.

Inside a turn, every harness reaches these as typed `pbot_*` tools — see
[Connect MCP integrations](docs/how-to/mcp.md).

## Learn more

- [Documentation](docs/README.md) — setup, use, operations, concepts.
- [Security and trust](docs/concepts/security-and-trust.md) — the judge, holds,
  and the sandbox.
- [Memory](docs/concepts/memory-lifecycle.md) ·
  [Scheduled tasks](docs/how-to/scheduled-tasks.md) ·
  [Harnesses and models](docs/how-to/harnesses-and-models.md) ·
  [Editors](docs/how-to/editors.md) ·
  [Embedding the engine](docs/reference/engine.md) ·
  [Desktop app](app/README.md)

## Contributing

Start with [`CONTRIBUTING.md`](CONTRIBUTING.md) or a
[`good first issue`](https://github.com/phantomyard/phantombot/labels/good%20first%20issue),
and read [`AGENTS.md`](AGENTS.md) before changing code. Security reports go
through [`SECURITY.md`](SECURITY.md).

Built by [Phantomyard](https://phantomyard.ai). A ⭐ helps others
find Phantombot.
