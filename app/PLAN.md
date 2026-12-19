# phantomyard-ai — plan (revised 2026-12-19)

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

- **One binary everywhere**, desktop and server. On Linux it links GTK/WebKit,
  so servers install those libraries with the package (about 150 MB, unused).
  A screen is needed only for `--desktop`.
- **Commands.** No arguments = the TUI in the terminal (no window);
  `--desktop` = Phantomyard Desktop (installers create shortcuts that run
  this); `-p` = one headless answer; `serve` = the phantom as a service;
  every current `phantombot` command (`notify`, `task`, `memory`, ...) keeps
  its name and flags.
- **Front door first, engine one area at a time.** The Rust binary owns the
  command line from its first PR. A command it has not ported yet is handed to
  today's TypeScript engine, so the fleet never stops working mid-port. Each
  area switches over only when the same contract tests pass against Rust.
- **`phantombot-host` stays until the engine runs in-process.** Today the
  engine is TypeScript and must be a second program; once the port is done it
  runs inside `phantomyard-ai` and the sidecar is deleted. No interim
  "pack the sidecar inside the binary" step.
- **Same files, no conversion.** The Rust engine reads today's
  `identity.json`, vault, `memory.sqlite`, tasks and chat keys as they are.
  `identity.json` and the phantoms' chat keys are never rewritten: a changed
  byte makes every vault unreadable and loses the chat identity.
  This byte-for-byte reuse covers the standalone and persona stores only;
  desktop settings and their API keys move through the hand-over below.
- **Migration and clean-up come last**, written once in Rust: detect an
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
- **`phantombot` becomes a symlink** to `phantomyard-ai` (the binary checks
  the name it was called by) so existing scripts, tasks and prompts keep
  working. It is only created after the port, and removed once nothing calls
  it.

| PR | What | Needs |
|---|---|---|
| S1 | Rust front door: no args = TUI, `--desktop`, `-p`, `serve`; unported commands go to the TypeScript engine; headless start on a server proven in CI | — |
| S2+ | Port one area per PR (memory, vault, tasks, channels, harness chain, judge, ...), each gated by the existing contract tests | S1 |
| S-host | Engine in-process; `phantombot-host` removed from the bundle | all S2+ |
| S-last | `migrate` + clean-up of phantombot and PhantomChat, `phantombot` symlink, last phantombot + Electron updates hand over; Electron API keys handed over and recovery verified before Electron is removed | S-host |
| S-end | Remove the `phantombot` symlink and old names | nothing calls them |

## Open risks

- **macOS WKWebView and Linux WebKitGTK** are not Chromium. Service-worker
  features (push, media streaming) and storage need checking on real machines
  with the first build. Windows (WebView2) is Chromium.
- **First launch is online-only.** The PWA's own service worker caches it after
  that; Electron kept its own disk copy.
