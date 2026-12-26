# phantomyard-ai — plan (revised 2026-12-20)

Goal: two repos in the end, phantomops and this one, renamed `phantomyard-ai`
once PhantomChat's Electron app is retired. Work is planned and reported as
PRs, not dates.

## Decisions

- **Step 1 is a swap, not a rewrite.** PhantomChat's UI stays exactly as it is
  (the PWA from chat.phantomyard.ai); Electron is replaced by a Tauri 2 shell;
  the phantombot engine ships as a sidecar. Binary `phantomyard-ai`.
- **Licences.** This directory is MIT. The PWA (a Telegram Web K fork, GPL-3)
  stays in the phantomchat repo and is only loaded by the app.
- **Shell = OS glue, sidecar = logic.** Electron main's Node-only services moved
  into the sidecar with their tests; Rust holds window, tray, presence,
  permission prompts, keystore and the bridge.
- **The engine in a release is built from the same commit** as the app and
  ships in the same `v1.1.N` release as phantombot (one pipeline since 3b);
  PR builds bundle the branch's engine.
- **End state: one binary, `phantomyard-ai`, on every machine.** It replaces
  `phantombot`, `phantombot-host` and the PhantomChat Electron app, and its
  own migration removes them. The Rust port (Rig) is planned work and starts
  now (decided 2026-12-19, see "Single binary" below).
- A lean Solid UI is still NOT planned work; the desktop keeps the PWA.

## PR train

| PR | What | Needs |
|---|---|---|
| 1 | Tauri shell + sidecar + CI, replaces the #843 skeleton (#844, merged) | — |
| 2 | Fleet ignores `app-v*` tags in `githubReleases.ts` + `promote.yml` (#845, merged) | — |
| 3 | In-app updates: tauri-plugin-updater, signing key, per-ring feed (#848, merged; first release app-v0.1.1) | — |
| 3b | One pipeline: phantombot + Phantomyard in the same `v1.1.N` release, app rings = phantombot rings, app-* workflows and releases retired (this PR) | reinstall 0.1.1 installs once from the first unified release |
| 4 | ~~Move an Electron install across~~: folded into the single-binary migration (S-last) so it is written once, in Rust | — |
| 5 | Windows: sign the inner `phantomyard-ai.exe`, `phantombot-host.exe` and `bin\phantomyard-ai.com`, not just the installer; Linux AppImage `--install` menu entry | — |
| 6 | Baseline vs Electron: cold start, RAM, install size, time to open a chat, per-turn overhead | first signed release |
| 7 | ~~Retire the Electron app~~: folded into the single-binary hand-over (S-last) | — |

## Single binary (Rust port)

Decided with the principal 2026-12-19.

- **One binary everywhere**, desktop and server. The Linux desktop bundles
  link GTK/WebKit, because a screen is needed only for `--desktop`. All six
  legacy files — `phantombot-<tag>-linux-x64`, `-linux-arm64`, `-darwin-x64`,
  `-darwin-arm64`, `-windows-x64.exe` and `-windows-arm64.exe` — are the
  engine-only build (release `phantomyard-native`): no GTK, WebKit, libsoup,
  AppKit or WebView2 is linked, so a server starts one with no display. The
  desktop app ships only in its own installers. Decided with the principal:
  the two Linux files 2026-12-25, macOS and Windows 2026-12-26. Each keeps
  the floor of the TypeScript file it replaces, so an old host still starts
  after updating: Linux glibc 2.17 (cargo-zigbuild against the 2.17 stubs;
  the `legacy-linux` CI job fails a file that needs a newer `GLIBC_*`
  symbol), macOS 13.0 (`minos` no newer than the Bun file's; `legacy-darwin`
  fails a newer one and any dylib outside the four system ones the Bun file
  linked and the engine's own three (Security, CoreFoundation, libiconv)),
  Windows the console subsystem with no VC++ runtime
  (`+crt-static`; `legacy-windows` fails a non-console PE, an import outside
  the OS DLLs the Bun file needed plus the DLLs the engine links itself
  (user32 for the window station, advapi32, ws2_32, combase, oleaut32,
  crypt32, iphlpapi, userenv, dnsapi, secur32, and the `api-ms-win-core-*`
  sets), or any VCRUNTIME/MSVCP/UCRT DLL). The
  same three jobs drop a built file in as `phantombot` and prove its first
  run migrates; `legacy-darwin` and `legacy-windows` also prove
  `phantombot update` treats it as engine-only (never the desktop refusal)
  and run the update module's swap tests on that OS.
- **Commands.** No arguments = the TUI in the terminal (no window);
  `--desktop` = Phantomyard Desktop (installers create shortcuts that run
  this); `-p` = one headless answer; `serve` = the phantom as a service;
  every current `phantombot` command (`notify`, `task`, `memory`, ...) keeps
  its name and flags.
- **Big-bang switch (decided 2026-12-20, supersedes area-by-area).** The
  remaining engine is built in Rust alongside TypeScript, one area per PR
  (R1-R8 below), each proven by its contract suite against the TypeScript
  engine it replaces. TypeScript stays the live engine on Preview until R9,
  which switches everything to Rust and deletes all TypeScript and Bun in one
  PR. No new TypeScript is written from R1 on: fixes and features go into the
  Rust side. Loading Rust into the TypeScript process was rejected: Bun's
  SQLite is private, so a Rust library would bring a second SQLite copy into
  one process on the same files, and on Linux and macOS a `close()` in one copy
  drops the other's POSIX locks (a documented corruption path). Separate
  processes sharing the files, as the fleet does today, are safe.
- **Until R9, ported areas are not routed.** S1-T1 commands stay routed as
  they are; R1-R8 code is reached only through `phantomyard-native` and the
  contract suites, so Preview keeps running one engine per area at a time.
  The packaged app's front door has a contract-only gate,
  `PHANTOMYARD_CONTRACT_ROUTE=<area>`, set only by the contract runner: it
  routes that one R area to Rust so the suite proves it on all 5 builds in the
  PR that ports it, not first at R9. Without the gate R1-R8 go to TypeScript.
- **Same files, no conversion.** The Rust engine reads today's
  `identity.json`, vault, `memory.sqlite`, tasks and chat keys as they are.
  `identity.json` and the phantoms' chat keys are never rewritten: a changed
  byte makes every vault unreadable and loses the chat identity.
  This byte-for-byte reuse covers the standalone and persona stores only;
  desktop settings and their API keys move through the hand-over below.
- **Migration and clean-up come just before the switch** (S-last, merged
  before R9), written once in Rust: detect an
  existing phantombot or PhantomChat install, copy, verify, switch over, keep
  a backup, and remove the old programs only after the switch is proven. A
  failure at any step leaves the old install working.
- **Electron's encrypted API keys move too, and are proven before removal.**
  PhantomChat Electron keeps the decision-model, embeddings and voice-model
  API keys under Electron `safeStorage` (OS keychain / DPAPI / libsecret),
  which only Electron can decrypt. So the last Electron update itself
  decrypts them and hands them to `phantomyard-ai`'s own encrypted store.
  `phantomyard-ai` then proves recovery: every handed-over key decrypts, and
  each provider's check passes or the key matches byte-for-byte. Only then
  are the Electron app and its `userData` removed. If any key fails, or the
  OS keychain is locked or unavailable on either side, Electron
  stays installed and the user is told which key to re-enter; the encrypted
  originals stay in the migration backup either way. Persona identity
  preservation does not cover these keys.
- **The fleet migrates itself.** The last phantombot update and the last
  Electron update install `phantomyard-ai` and hand over; no manual
  reinstall.
- **`phantombot` becomes a permanent alias** of `phantomyard-ai` (the binary
  checks the name it was called by) so existing scripts, tasks, prompts and
  muscle memory keep working. It is only created after the port and is never
  removed: we cannot know that no one's scripts still call it. On Linux and
  macOS it is a symlink; on Windows, where symlinks need admin rights, it is a
  hard link or a small `phantombot.exe` shim. Every install and update
  recreates it if it is missing.

| PR | What | Needs |
|---|---|---|
| S1 | Rust front door: no args = TUI, `--desktop`, `-p`, `serve`; unported commands go to the TypeScript engine; headless start on a server proven in CI | — |
| S2 | Contract tests that run the real binary (`tests/contract/`), recorded from TypeScript; first port: `workspace lock/unlock/status` (`app/engine`) | S1 |
| S3 | Vault: `vault list/get/set/unset/exec` plain forms (`app/engine/src/vault/`); help, errors and `vaultMigrate` stay TypeScript; never creates an identity or a vault | S2 |
| S3 memory D | `memory search` read-only in Rust (`app/engine/src/memory/`): one pipeline for BM25, link-graph and hybrid search, the query embedded over HTTPS; TypeScript stays the only index writer and searches whenever its refresh would change anything (invariant 103) | S3 |
| S3 tasks T1 | `task list`, `show` and `log` read-only in Rust (`app/engine/src/tasks/`); local times via `app/engine/src/localtime.rs`, handed to TypeScript in any zone Rust cannot name with certainty (the Americas) and on macOS and Windows; TypeScript stays the only writer of the task tables (invariant 104) | S3 |
| R1 | Memory writes: journal, drawers, search index (notes + turns), embeddings, capture log, backup, heartbeat's mechanical steps; nightly's LLM steps wait for R3; adds the `PHANTOMYARD_CONTRACT_ROUTE` gate | T1 |
| R2 | Tasks: `task add`/`cancel` and the schedule parser (`nextFire`); `tick` moves with R4 | R1 |
| R3 | Harness chain, orchestrator, turn engine (claude / pi / native); nightly, heartbeat and durable-fact LLM steps. Until R4, an untrusted turn is held, as `runTurn` does today with no threat screen | R1 |
| R4 | Threat judge + sandbox; `tick` scheduler (`runTaskWake` builds the screen on every non-system wake, dispatches turns, writes the turn index, and `recordRun` recomputes `next_run_at` with R2's `nextFire`) | R2, R3 |
| R5 | Channels: PhantomChat, Telegram, p2p, nostr, voice (they build the threat screen; `runTurn` holds untrusted turns without one) | R3, R4 |
| R6 | MCP, browser, connectors, `pbot_*` tools (`pbot_notify` and `pbot_group` call channels, `pbot_task` calls tasks) | R2, R3, R5 |
| R7 | Remaining CLI, install, update, services, Windows scheduler; help, usage errors and parser corner cases for EVERY command, including the S1-R6 ones that hand those to TypeScript today; the contract runner rewritten in Rust (cases and expectations as data files) so the suites outlive Bun | R2-R6 |
| R8 | TUI in Rust: same screens, keys and flows as the Ink TUI, checked against frames recorded from it first (it calls channel commands and status, the MCP hub and the CLI flows) | R1-R7 |
| S-last | `migrate` + clean-up of phantombot and PhantomChat, permanent `phantombot` alias (symlink; hard link or shim on Windows), the hand-over in the last phantombot + Electron updates; Electron API keys handed over and recovery verified before Electron is removed. Built and contract-tested unrouted (like R1-R8) and merged BEFORE R9, so the first Rust-only Preview release already carries it; the hand-over reaches the fleet only with the Stable promote after R10 | R1-R8 |
| R9 | Switch: Rust is the only engine; delete all TypeScript, Bun and `phantombot-host`; Preview 100% Rust. Keeps the legacy update contract: the release still publishes `phantombot-<tag>-<target>` (now the Rust binary, which answers as `phantombot` by its call name), so a Preview host's TypeScript `phantombot update` fetches it, its services keep calling `phantombot`, and its first run goes through S-last's migrate. All six files are the engine-only build: the Linux pair built with cargo-zigbuild against glibc 2.17 (the TypeScript file's floor; R9 release job: zig 0.17.1 + cargo-zigbuild 0.25.1, target `<arch>-unknown-linux-gnu.2.17`), the macOS pair with its `minos` no newer than 13.0 and only the four system dylibs the Bun file linked plus the engine's own (Security, CoreFoundation, libiconv), the Windows pair with `+crt-static` and no GUI/webview or VC++ runtime import. Proven by the `legacy-linux`, `legacy-darwin` and `legacy-windows` CI jobs: each fails a file below that floor or outside those link rules, drops a built file in as `phantombot` for a real first run, and the macOS/Windows jobs also prove `phantombot update` treats it as engine-only and run the update swap tests on that OS (`detect_supported_target` now serves darwin-x64, so an Intel Mac updates too). The desktop bundle drops the `phantombot-host` sidecar in the same release, and the app updater replaces the whole bundle | S-last |
| R10 | Headless upgrade on the rig and the VPS, fixed until clean: Stable -> Preview AND a Preview host that was on the last pre-R9 release -> R9+, both through S-last's migrate path; then the principal promotes Stable, which ships the hand-over | R9 |
| S-end | Remove other old names; the `phantombot` alias is never removed | nothing calls them |

At most two R PRs are open at once: R1, then R2 with R3, then R4 (after
both), then R5, R6, R7, R8, S-last, R9 and R10 in turn. After R2 and R3 the
dependencies are a chain, so the tail is sequential.

## Contract tests (S2)

The engine's own unit tests call TypeScript functions, so they cannot judge a
Rust binary. A port is judged from the outside instead, by
`tests/contract/`:

- Each area has a suite of cases (`<area>.cases.ts`): seed files, run the
  real binary with a throwaway home, and record exit code, stdout, stderr and
  the files left in the engine's state directories. Paths, timestamps, pids
  and UUIDs are normalised; log lines count only for the area under test.
- Until R9, the expectations (`<area>.expected.json`) are RECORDED from the
  TypeScript engine (`bun tests/contract/run.ts --impl ts --record`) and
  checked in.
  `tests/contract-<area>.test.ts` keeps TypeScript honest against them in the
  normal test run, so a behaviour change has to be re-recorded, and then the
  Rust side fails until it is ported too.
- `--alt` runs every other step on a second engine, so a claim one engine
  writes is read, judged and released by the other. Both engines share these
  files on a real machine until R9.
- Rust takes an area over only when its suite passes against
  `phantomyard-native` (the engine crate alone, `app-core`, Ubuntu only) and
  against every packaged app on all 5 builds (`app-bundle`): Rust, the
  built-in TypeScript engine (`PHANTOMYARD_NATIVE=0`), and both taking turns.
  For R1-R8, which are not routed before R9, the contract runner sets
  `PHANTOMYARD_CONTRACT_ROUTE=<area>` so the packaged app's Rust and `--alt`
  runs really reach the Rust code on macOS and Windows too.
- **After R9 the suites stay, frozen.** R7 rewrites the runner in Rust and
  moves the cases to data files; at R9 the TypeScript recording step, the
  `--impl ts`/`--alt` modes and `tests/contract-<area>.test.ts` go with
  TypeScript, and the checked-in expectations become golden files that the
  Rust runner replays against `phantomyard-native` and every packaged build.
  A deliberate behaviour change after R9 edits the expectation by hand in the
  same PR.
- Until R7, the Rust side takes only the plain forms of a command and leaves
  anything else (help, usage errors, parser corner cases) to TypeScript. R7
  ports those for every command, each recorded by a contract case first, so
  R9 deletes no user-visible help or error text without a Rust owner. `PHANTOMYARD_NATIVE=0` sends everything
  to TypeScript, to compare or to back out.
- A rule that only a race can show (two processes inside one guard) is a Rust
  unit test next to the code, since one command at a time cannot reach it.

Each later area adds a suite before its port, records it from TypeScript,
then ports until it passes.

## Open risks

- **macOS WKWebView and Linux WebKitGTK** are not Chromium. Service-worker
  features (push, media streaming) and storage need checking on real machines
  with the first build. Windows (WebView2) is Chromium.
- **First launch is online-only.** The PWA's own service worker caches it after
  that; Electron kept its own disk copy.
