# phantomyard-ai — Rust port plan (approved 2026-12-17)

Reviewed: phantomchat main (shallow clone 12-17), phantombot main (v1.1.537 line).

## Where it lives (decided 12-17)

- Built inside the **phantombot repo, in `app/`** — not a new repo. End state is two repos:
  phantomops + this one, renamed to `phantomyard-ai` once PhantomChat is decommissioned
  (GitHub redirects the old name; fleet auto-update through the redirect is tested before the rename).
- phantomtools (MIT) merges in later with history (subtree). PhantomChat (GPL-3, tweb fork) is
  **not** merged in — only its CI patterns and Apple signing secrets carry over; it is archived at the end.
- `app/**` never cuts a phantombot release and never runs the phantombot suite (path classifiers in
  `ci.yml` / `release.yml`); the app has its own `app-ci.yml` and manual `app-release.yml`.
- App releases are tagged `app-v0.1.<run>` and published as **drafts only** until the phantombot update
  resolvers filter by tag prefix fleet-wide (a published app release would hijack the preview ring).

## What the code review found

- **PhantomChat is a Telegram Web K fork.** ~400k lines of TS/SCSS: components 179k, lib 143k
  (appManagers 1.7 MB, mtproto 716 KB), scss 39k. Nostr sits behind a *Virtual MTProto Server*
  that fakes Telegram's API from IndexedDB. Our real logic is `src/lib/phantomchat/` (~2.6 MB, ~190 files).
- Most of the tweb tree is Telegram features we never use: stories, star gifts, premium, payments,
  boosts, RTMP, group calls, bots/web apps, media editor, sticker store, instant view, passcode, MTProto.
  **That is the "legacy Telegram code" to leave behind.** Correction to my earlier card: we should NOT
  reuse the PWA UI as-is — it would drag all of tweb into Tauri.
- Electron shell: 12k lines (updater, tray, permissions, local tools host, local personas scan,
  bundled phantombot host over IPC, voice/embedding/platform models).
- phantombot: ~190k lines TS on Bun. Big parts: lib 43k (task scheduler, memory index, systemd/launchd,
  vault, threat judge, embedded Pi), cli 22k, tui 19k, channels 16k (Telegram only ~1.3k), orchestrator 6.5k,
  memory 6k, harnesses 4.4k, engine 4.2k, security 3.4k, p2p 1.7k (werift WebRTC), mcp 1.6k, browser 1k.
- Tests: 390 phantomchat + 372 phantombot test files. They encode the invariants we must keep.

## Features we actually use (the port list)

Chat: DMs + groups (NIP-17/44/59 gift-wrap), contacts (phantom + human, delete = final/blocked),
sessions, folders, cross-device CRDT sync (kind 30078 v2, tombstones, deliberateAddAt), delivery ticks,
read receipts, reactions, typing, encrypted files via Blossom, voice notes + STT/TTS, OpenUI cards,
activity bubble, markdown/tables, QR/npub add, NIP-05/NIP-65 relays, P2P mesh (WebRTC), local tools,
PhantomOps contacts (platform models), web push (PWA only).

Engine: persona + vault (identity.json-derived key), memory (journal, drawers, KB, FTS + vectors,
heartbeat, nightly), task scheduler, threat judge + sandbox, harness chain (Claude/Codex CLIs + native loop),
MCP client, browser (CDP), notify, voice, update rings, autostart (systemd/launchd/Windows).

Dropped: all tweb/MTProto code, Telegram channel, Pi + Bun, Electron, unused harness glue.

## Target architecture

```
app/  (phantomyard-ai, one binary)
├── crates/core/ Rust library crate — the product
│   ├── identity, vault        (byte-compatible with today's files)
│   ├── nostr transport        (rust-nostr: NIP-17/44/59, relay pool, first-ACK)
│   ├── chat store             (SQLite: messages, groups, contacts, tombstones, CRDT sync)
│   ├── engine                 (Rig agent loop behind our own Provider trait; Claude/Codex = spawned CLIs)
│   ├── memory                 (rusqlite + FTS5 + sqlite-vec, same schema as memory.sqlite)
│   ├── scheduler, judge, sandbox, MCP (rmcp), browser (CDP), voice, p2p (str0m/webrtc-rs)
├── src-tauri/   Tauri 2 shell — window, tray, updater, deep links, notifications
├── ui/          NEW lean web UI — Solid 1.x + TypeScript + Vite (decided 12-17) — ~15-25k lines target
└── crates/cli/  (Phase 3) -p one-shot, `serve` daemon (VPS/rig), `tui` (ratatui), `migrate`
```

## UI decisions (12-17)

- **Framework: Solid 1.x + TypeScript, Vite build.** (Note 12-17: solid-js 2.0 is now `latest` on npm, but
  vite-plugin-solid's stable line still peers on solid-js ^1.7 — Solid 2 needs its 3.0 pre-release. Stay on 1.9.x.)
  Chosen over React (heavier, VDOM) and Leptos
  (0.x churn, slow Rust rebuild loop, small ecosystem). Move to Solid 2 once its Vite plugin is stable.
- **Shared types generated from Rust** (specta/ts-rs via tauri-specta) — the UI never hand-writes core types.
- **Thin UI:** all logic in the Rust core; the UI renders state and sends commands.
- **Rollout:** lean UI ships ONLY inside the Tauri app until proven. No GitHub Pages deploy of it.
  The current PWA gets minimal changes (fixes only) meanwhile. When the Tauri app is accepted,
  the lean UI + wasm core replaces the PWA (Phase 5).

PWA drift answer (Phase 5): compile `core` (chat parts only) to **WASM** for the PWA. Same UI code, same protocol
code, two hosts: Tauri (native core) and browser (wasm core + IndexedDB/OPFS). One codebase, no drift.

Performance rules carried over from AGENTS.md: optimistic paint first, in-memory caches, no sync storage
on hot paths, virtualised lists, retained chat views. Heavy work lives in Rust, never in the webview.
Audio capture/playback in Rust (cpal) — WebKitGTK media/WebRTC on Linux is weak.

## Phases (realistic, fleet-assisted)

| Phase | Scope | Exit gate | Est. |
|---|---|---|---|
| 0. Contracts + spikes | Golden fixtures from TS (vault files, memory.sqlite, nostr events, CRDT blobs, local-tools wire); Rig spike (streaming + tools + usage metering); Tauri hello on Win/Mac/Linux | Rust reads every fixture byte-for-byte; Rig turn with tools works | 2 wk |
| 1. Chat core (headless) | identity, vault, relay pool, DM + group send/receive, store, dedup, tombstones, sync | `phantomyard-ai` chats with today's PhantomChat clients (test identity) | 5 wk |
| 2. UI MVP (Tauri) | chat list, DM, groups, contacts, cards, ticks, files, voice notes, settings | The principal dogfoods on a test identity side by side with PhantomChat | 7 wk |
| 3. Engine | Rig loop + Provider trait, tools, MCP, memory, judge, scheduler, Claude/Codex spawn, -p / serve / tui | Robbie-clone persona passes a replay suite of real turns | 9 wk |
| 4. Migration + ship | wizard + `migrate` (detect, backup, import, verify, cutover, uninstall), installers, signing, updater, release rings | Clean migration of the principal's laptop + one fleet host, rollback tested | 4 wk |
| 5. PWA + retire | new UI + wasm core as the PWA; fleet hosts move to `serve`; freeze TS repos | All 7 personas on phantomyard-ai for 2 weeks | 4 wk |

Total ≈ 7–8 months. Phases 1 and 3 can overlap once Phase 0 contracts are fixed.

## Naming

`phantomyard-ai` works on all OSes (hyphens are fine in exe names, package names and paths).
Proposal: product name "Phantomyard", binary `phantomyard-ai`, data dir `phantomyard-ai`.
Short alias optional later (`pyai`); no `phantomchat` alias (fresh app, decided 12-17).

## Top risks

1. **Wire/file compatibility** — one byte off in vault, NIP-44 or CRDT merge = lost secrets or resurrected
   deletes. Mitigation: Phase 0 golden fixtures + property tests against the TS implementation.
2. **Rig API churn** (breaks most minor releases). Pin version, keep it behind our Provider trait; genai as backup.
3. **Losing Pi features**: subscription OAuth logins, model catalogue, compaction — must be rebuilt.
4. **Linux WebKitGTK** quirks/perf. Keep the UI simple; media in Rust; test on Ubuntu early.
5. **Two stacks in parallel** for ~6 months: freeze new features on PhantomChat/phantombot TS except fixes.
6. **Behaviour drift** — port the hard rules (delete = final, persistent replay dedup, single group store key,
   optimistic send) as Rust tests first, code second.
