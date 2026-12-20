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
| `console/` | `phantomyard-ai.com`, the Windows console launcher (built by `scripts/console-launcher.ts` on Windows). |
| `static/` | Placeholder `frontendDist` Tauri requires; never shown. |
| `PLAN.md` | Where this goes next, as a PR train. |

## Running it

One binary, a desktop app or a command line (`src-tauri/src/front.rs`):

| You run | What happens |
|---|---|
| `phantomyard-ai` | phantombot's terminal UI in a terminal; Desktop when there is none (double-click, Start menu, Dock) |
| `phantomyard-ai --desktop` | Phantomyard Desktop (menu shortcuts and start-at-login use this or `--hidden`) |
| `phantomyard-ai -p "<prompt>"` | one headless answer (`phantombot ask`); with no prompt, a piped stdin is the prompt (`echo hi \| phantomyard-ai -p --persona kai`) |
| `phantomyard-ai serve` | the phantom as a service (`phantombot run`) |
| `phantomyard-ai <command>` | that phantombot command (`task`, `notify`, `memory`, ...) |

Desktop is chosen only when EVERY argument is a desktop flag (`--desktop`,
`--hidden`), which is what shortcuts and start-at-login pass. A desktop flag
anywhere else is data for the command (`-p -- --hidden` asks about the word
`--hidden`); the router and the Windows launcher share one function for this
(`console/src/lib.rs` `is_desktop_run`).

Commands already ported to Rust (`engine/`, so far `workspace lock`,
`unlock` and `status`, `vault list`, `get`, `set`, `unset` and `exec`,
`memory search`, and `task list`, `show` and `log`)
run inside the app; `PHANTOMYARD_NATIVE=0` sends them
to the built-in engine instead. A port only takes over once the contract
tests (`tests/contract/`, app/PLAN.md) give the TypeScript engine's recorded
answers. Every other command line run goes to the built-in phantombot CLI (the `phantombot-host`
sidecar) and uses the normal phantombot data, the same personas a standalone
phantombot on that machine sees. The desktop app keeps its own engine root
until the migration step. `update`, `install` and `uninstall` are refused
(exit 2) until then: they would replace or register this app's engine as the
system phantombot. No route but Desktop starts GTK, so a Linux server runs them
with the libraries installed and no display.

On Windows the release build is a GUI program, so a double-click opens no
console window, and cmd and PowerShell would not wait for it. Typed in a shell,
`phantomyard-ai` is instead `phantomyard-ai.com` (`console/`), a small console
launcher both shells pick before `.exe` (PATHEXT). It runs the app with the
same arguments and console, waits, and passes the exit code back. While it
waits it survives Ctrl+C with its own handler, so the app and its engine still
get Ctrl+C (never `SetConsoleCtrlHandler(NULL, TRUE)`, whose ignore flag the
children inherit; `console/tests/ctrl_c.rs` proves it in a private console).
Desktop runs
(`--desktop`, `--hidden`) are started and not waited on. The installer puts it
alone in `<install dir>\bin` and adds that folder to the user's PATH
(`src-tauri/windows/hooks.nsh`); uninstall takes the entry out again. Open a
new terminal after installing.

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

The app is built, signed and released together with phantombot, same version.

- `PR checks` (`ci.yml`): for any PR touching `app/`, phantombot code or the
  pipeline: sidecar typecheck, tests and a real stdin round trip; shell fmt,
  clippy and tests; unsigned bundles for Linux x64, macOS arm64 + x64 and
  Windows x64 + arm64 with THIS branch's phantombot inside, each running its
  packaged sidecar (`--phantombot-probe`). The installers are on the run's
  artifacts.
- `Release` (`release.yml`, every runtime merge to main): one prerelease
  `v1.1.<run>` with the phantombot binaries, Developer ID signed + notarized
  DMGs, eSigner-signed Windows installers, the Linux .deb + AppImage,
  minisign-signed update files, `phantomyard-update.json` and `SHA256SUMS`.
  The embedded engine is compiled from that same commit.
- `Promote to Stable` (`promote.yml`): makes a release Latest, which is the
  app's stable feed too; nothing is rebuilt.
- Canonical rules: [release-and-install.md](../docs/contributing/invariants/release-and-install.md#desktop-app-releases-app),
  invariants 94 and 95.

## Differences from the Electron app

- New app identity (`ai.phantomyard.desktop`): it does not read the Electron
  app's data. Moving an existing install across is a later PR (see PLAN.md).
- In-app updates (`update.rs`, tauri-plugin-updater): stable reads
  `releases/latest/download/phantomyard-update.json`, preview the newest
  release carrying that manifest; every download is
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
