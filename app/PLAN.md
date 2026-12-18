# phantomyard-ai — plan (revised 2026-12-17)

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
- A Rust engine (Rig) and a Solid UI port are NOT planned work. They become
  PRs only if measurements after step 1 show they are worth it.

## PR train

| PR | What | Needs |
|---|---|---|
| 1 | Tauri shell + sidecar + CI, replaces the #843 skeleton (#844, merged) | — |
| 2 | Fleet ignores `app-v*` tags in `githubReleases.ts` + `promote.yml` (#845, merged) | — |
| 3 | In-app updates: tauri-plugin-updater, signing key, per-ring feed (#848, merged; first release app-v0.1.1) | — |
| 3b | One pipeline: phantombot + Phantomyard in the same `v1.1.N` release, app rings = phantombot rings, app-* workflows and releases retired (this PR) | reinstall 0.1.1 installs once from the first unified release |
| 4 | Move an Electron install across: copy the engine root and settings, re-enter API keys (new OS keystore key), re-link the chat identity | — |
| 5 | Windows: sign the inner `phantomyard-ai.exe` and `phantombot-host.exe`, not just the installer; Linux AppImage `--install` menu entry | — |
| 6 | Baseline vs Electron: cold start, RAM, install size, time to open a chat, per-turn overhead | first signed release |
| 7 | Retire the Electron app: last Electron update points users at phantomyard-ai | PRs 3-4 |

## Open risks

- **macOS WKWebView and Linux WebKitGTK** are not Chromium. Service-worker
  features (push, media streaming) and storage need checking on real machines
  with the first build. Windows (WebView2) is Chromium.
- **First launch is online-only.** The PWA's own service worker caches it after
  that; Electron kept its own disk copy.
