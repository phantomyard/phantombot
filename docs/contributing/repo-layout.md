# Repo layout

The annotated tree of the phantombot checkout, moved out of [`/AGENTS.md`](../../AGENTS.md) so a session only pays for it when it needs it. Every Rust file opens with a `//!` comment that says what it is for; this page names the directories and the files you are most likely to look for. Keep it current when you move or add one.

```
phantombot/
├── README.md                 # user-facing docs
├── AGENTS.md                 # contributor guide + invariants index (read first)
├── install.sh install.ps1    # the installers for the command-line program
├── docs/                     # user docs; contributing/invariants/ holds the numbered rules, one file per area
├── .github/workflows/
│   ├── ci.yml                # PR checks; the full matrix on a push to the integration branch
│   ├── release.yml           # 1. Publish Preview: builds and publishes what is on main, only when started
│   ├── promote.yml           # 2. Promote to Stable: prerelease → stable, by hand, never a rebuild
│   └── deploy-pages.yml      # the docs site, when www/ changes
├── app/                      # the Cargo workspace
│   ├── engine/               # the engine and every command (crate phantomyard-engine)
│   │   ├── src/lib.rs        # run_cli: routes a command line to its module
│   │   ├── src/cli.rs        # the command tree: help, usage errors, parsing
│   │   ├── src/root_help.rs  # the grouped root --help (HELP_GROUPS)
│   │   ├── src/version.rs    # CI replaces the "0.1.0-dev" placeholder with 1.1.<run>
│   │   ├── src/paths.rs env.rs state.rs log.rs localtime.rs   # XDG roots, environment, state.json, log lines, printed times
│   │   ├── src/test_guard.rs # test builds: a throwaway home, and the refusal to write outside it
│   │   ├── src/turn/         # one turn: orchestrator, harness adapters (claude, codex, pi), fallback, resume,
│   │   │                     #   threat screen and judge, decision model, prompt cache, nightly stages
│   │   ├── src/native/       # the native harness: provider client, agent loop, its tools
│   │   ├── src/persona/      # persona files and the system prompt
│   │   ├── src/memory/       # memory.sqlite, journal, drawers, search index, embeddings, heartbeat, backup
│   │   ├── src/channels/     # Telegram and PhantomChat, routing, streaming, cards, slash commands
│   │   ├── src/acp*.rs       # editors over ACP: server, sessions, installers, the embedded VS Code and OpenCode files
│   │   ├── src/tui/          # the full-screen terminal app and its wizards
│   │   ├── src/tasks/        # scheduled tasks: store, add, tick, wake
│   │   ├── src/jobs/         # long jobs in PhantomChat sessions: record, actions, run prompt
│   │   ├── src/sandbox/      # OS isolation for untrusted turns (Linux, macOS, Windows)
│   │   ├── src/browser_*.rs  # phantombot browser: discovery, daemon, worker, Chrome protocol
│   │   ├── src/mcp*.rs pbot_*.rs   # MCP servers and phantombot's own tool catalog
│   │   ├── src/vault/        # per-persona encrypted secrets
│   │   ├── src/config/       # config.toml, persona overlay, harness detection, model catalogs, Pi extension files
│   │   ├── src/services/     # systemd, launchd and Task Scheduler
│   │   ├── src/update/       # phantombot update: releases, download, checksum, swap
│   │   ├── src/migrate/      # takes over an older phantombot or PhantomChat install
│   │   ├── src/p2p/          # the WebRTC transport
│   │   ├── src/engine/       # the engine as the desktop app uses it, on its own root
│   │   ├── src/desktop/      # the desktop app's own services: settings, voice, scan, local tools
│   │   ├── src/bin/phantomyard-native.rs   # the program without a window; released as phantombot-<tag>-<target>
│   │   ├── tests/live/ tests/browser_live.rs   # the real sandbox and a real Chrome
│   │   └── examples/eval_decision_model.rs     # calibration run of the threat judge (needs a key)
│   ├── src-tauri/            # the desktop shell (Tauri): window, tray, permissions, updater; builds phantomyard-ai
│   ├── chat-protocol/        # what a phantom and the chat app do the same way: encryption, envelopes, relay conversation
│   ├── chat-core/            # the rules of the new chat app (#1283), without screen, socket or file; README.md first
│   ├── chat-native/          # chat-core on a computer or phone: database, connections, keychain, the loop around it, and log out
│   ├── console/              # phantomyard-ai.com, the Windows console launcher
│   ├── contract/             # runs tests/contract/ against any built program
│   ├── guards/               # tests of the repo itself: docs, installers, workflows, engine rules
│   ├── manifest/             # writes the app updater's phantomyard-update.json
│   ├── scripts/              # signing, notarization, launcher build
│   └── tui-frames/           # recorded terminal frames the Rust TUI is compared with
├── tests/contract/           # <area>.suite.json (cases) and <area>.expected.json (recorded answers)
├── editors/
│   ├── vscode/               # the VS Code extension (TypeScript: VS Code loads it) and the tests of all three extensions
│   └── opencode/tests/       # tests of the OpenCode provider in app/engine/src/
├── pi-extension/             # capability routing for Pi (TypeScript: Pi loads it); embedded in the binary
└── agents/phantom/           # placeholder persona used by tests
```
