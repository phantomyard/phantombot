# phantomyard-ai (app/)

Phantomyard Desktop: PhantomChat with Electron replaced by Tauri 2.
Same UI, same features, one native shell and the phantombot engine as a
sidecar. The binary is `phantomyard-ai`.

The UI is the PhantomChat PWA, loaded from https://chat.phantomyard.ai. It is
GPL-3 and lives in the phantomchat repo; this app only loads it, so everything
here is MIT. The page talks to the desktop through `window.phantomchatDesktop`,
the same API the Electron app exposed, so the PWA runs unchanged.

| Path | What |
|---|---|
| `src-tauri/` | Rust shell (the Electron main process): window, tray, start at login, permission prompts, the bridge to the sidecar, diagnostics log. `src/api.js` injects `window.phantomchatDesktop`. |
| `host/` | The phantombot sidecar (Bun, compiled from this repo's `src/`): the engine bridge plus the desktop services Electron main ran (Decision Model, Embeddings, Voice models, Local tools, Scan). Moved here from the phantomchat repo with their tests. |
| `scripts/` | Release helpers: macOS DMG notarization, the fail-closed Windows signature check and its real-signature test. |
| `static/` | Placeholder `frontendDist` Tauri requires; never shown. |
| `PLAN.md` | Where this goes next, as a PR train. |

## Build

Needs Rust stable, [Bun](https://bun.sh), and on Linux
`libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev libdbus-1-dev patchelf`.

```sh
bun install && (cd app && bun install)
bun app/host/build.ts                                # the sidecar, this tree's engine
cd app && bun node_modules/@tauri-apps/cli/tauri.js build   # local unsigned bundle
cargo test --workspace                               # shell tests
bun test app/host                                    # sidecar tests (from the repo root)
```

A debug build may load a local PWA: `PHANTOMYARD_FRONTEND_ORIGIN=http://localhost:8080`.
Release builds always load https://chat.phantomyard.ai.

## CI and releases

- `app-ci.yml` (PRs touching `app/**`): sidecar typecheck, tests and a real
  stdin round trip; shell fmt, clippy and tests; unsigned bundles for Linux
  x64, macOS arm64 + x64 and Windows x64 + arm64, each running its packaged
  sidecar (`--phantombot-probe`).
- `app-release.yml` (manual, main-only): sidecar from the Latest phantombot
  release, Developer ID signed and notarized DMGs, eSigner-signed Windows
  installers, minisign-signed update artifacts plus `latest.json`, and a
  **draft** `app-v0.1.<run>` release (this repo's release list is also
  phantombot's update feed). `publish: true` publishes it and points the
  preview update feed at it, only once every host runs >= v1.1.540.
- `app-promote.yml` (manual, main-only): points the stable update feed at a
  published `app-v<version>`; nothing is rebuilt.
- Changes under `app/` never cut a phantombot release.
- Canonical rules: [release-and-install.md](../docs/contributing/invariants/release-and-install.md#desktop-app-releases-app),
  invariants 94 and 95.

## Differences from the Electron app

- New app identity (`ai.phantomyard.desktop`): it does not read the Electron
  app's data. Moving an existing install across is a later PR (see PLAN.md).
- In-app updates (`update.rs`, tauri-plugin-updater): each ring reads one
  pointer, `releases/download/app-feed-<ring>/latest.json`; every download is
  verified against the minisign key in `tauri.conf.json` before it installs.
  Windows (NSIS), macOS (.app), AppImage and .deb (via pkexec) install
  themselves; other installs are notified and sent to the release page.
  The release key's private half is the `release-signing` environment's
  `TAURI_SIGNING_PRIVATE_KEY`; losing it means installed apps can never
  update again. `PHANTOMYARD_UPDATE_FEED=<https url>` points a test install
  at another feed (still key-verified).
- macOS WKWebView has no Web Notifications API; `api.js` supplies one backed
  by UNUserNotificationCenter (`notify_mac.rs`) under the same permission
  policy, with the lifecycle the PWA uses: `close()` removes the alert, a
  click or dismissal fires `onclick`/`onclose`, a same-tag alert replaces the
  older one (`src/api.test.ts`).
- Tauri's native drag/drop handler is off for the window, so the PWA's HTML5
  attachment drops work on Windows (WebView2).
