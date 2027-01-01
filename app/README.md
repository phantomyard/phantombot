# phantomyard-ai (app/)

Phantomyard Desktop: PhantomChat with Electron replaced by Tauri 2.
Same UI, same features, one native shell with the phantombot engine inside.
The binary is `phantomyard-ai`.

The UI is the PhantomChat PWA, loaded from https://chat.phantomyard.ai. It is
GPL-3 and lives in the phantomchat repo; this app only loads it, so everything
here is MIT. The page talks to the desktop through `window.phantomchatDesktop`,
the same API the Electron app exposed, so the PWA runs unchanged.

| Path | What |
|---|---|
| `src-tauri/` | Rust shell (the Electron main process): window, tray, start at login, permission prompts, the bridge to the engine, diagnostics log. `src/api.js` injects `window.phantomchatDesktop`. |
| `chat-protocol/` | What a phantom and the chat app must do the same way: encryption, message envelope, group rules, relay conversation. No files, sockets or clock; it also runs in a browser (#1283). |
| `chat-core/` | The rules of the new chat app (#1283): what to store, send and show, for desktop, phone and browser. Its [README](chat-core/README.md) says how it runs. Not in the app yet. |
| `chat-native/` | What `chat-core` needs from a computer or phone. The SQLite file, the connections, the account key in the system's keychain, the loop that drives one core, and log out, which removes all of it. On Linux it needs `libdbus-1-dev` to build. |
| `engine/` | The phantombot engine: every command, plus the desktop services Electron main ran (Decision Model, Embeddings, Voice models, Local tools, Scan) in `engine/src/desktop/`. |
| `scripts/` | Release helpers: macOS DMG notarization, the fail-closed Windows signature check and its real-signature test. |
| `console/` | `phantomyard-ai.com`, the Windows console launcher (built by `scripts/console-launcher.mjs` on Windows). |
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

Every install also adds the command `phantombot`: the same program, always the
command line and never Desktop. The Windows and .deb installers make it. A Mac
app and an AppImage link both commands into `~/.local/bin` on their first start
(`engine/src/desktop/command_links.rs`). A phantombot that is already on the
computer keeps the name; see
[rule 107](../docs/contributing/invariants/release-and-install.md#inv-107).

Desktop is chosen only when EVERY argument is a desktop flag (`--desktop`,
`--hidden`), which is what shortcuts and start-at-login pass. A desktop flag
anywhere else is data for the command (`-p -- --hidden` asks about the word
`--hidden`); the router and the Windows launcher share one function for this
(`console/src/lib.rs` `is_desktop_run`).

Every command runs in the app's own process (`engine/`) on the normal
phantombot data, the same personas a standalone phantombot on that machine
sees. The contract tests (`tests/contract/`, app/PLAN.md) hold the answers to
the recorded ones. The desktop app keeps its own engine
root. `update` is refused where the app updates as a bundle; the Linux copy in
the user's folder (below) replaces itself. No route but Desktop starts GTK, so a Linux server runs them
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
in `<install dir>\bin`, with a second name `phantombot.com`, and adds that folder to the user's PATH
(`src-tauri/windows/hooks.nsh`); uninstall takes the entry out again. Open a
new terminal after installing.

## One copy per Linux PC

The .deb is an installer, not the place the app lives. Started from `/usr/bin`,
the app copies itself to `~/.local/bin/phantomyard-ai`, makes `phantombot` there
a link to it, and goes on as that copy. The phantom's service is restarted on it
and watched for 20 seconds; if it does not stay up, the old files come back and
the app returns to `/usr/bin`. A minute after the window opens, the app asks once
a week at most to remove the package, with the last password it needs. The
window libraries are marked as wanted first, so `apt autoremove` leaves them.

From then on the app's update and `phantombot update` replace that one file
(`phantomyard-<tag>-linux-x64`) without a password, and the app and the phantom
both restart on it. The code is `engine/src/desktop/home_copy.rs` (the rules)
and `src-tauri/src/home_copy.rs` (window, menu entry, restart); see
[rule 109](../docs/contributing/invariants/release-and-install.md#inv-109).

To remove the app from such a PC: `phantombot uninstall`, then delete
`~/.local/bin/phantomyard-ai`, `~/.local/bin/.phantomyard-ai.lock`,
`~/.local/bin/phantombot`,
`~/.local/share/applications/Phantomyard Desktop.desktop` and
`~/.config/autostart/phantomyard-ai.desktop`.

## Models of a phantom

Every phantom on the computer has one Edit screen in PhantomChat, through
`desktop.phantomSettings.get/check/save`: its harness chain in order, its
Decision Model, Embeddings and Voice. The app's shared models are the default a
phantom can follow or replace with its own. A phantom of the app starts on the
shared ones. A phantom of an installed phantombot keeps what it has, and
follows the app only when that is picked. The app talks to that phantombot
through its own command, so it needs v1.1.570 or later
([rule 106](../docs/contributing/invariants/personas-and-config.md#inv-106)).

## Build

Needs Rust stable, Node 22 or newer (for the Tauri command line), and on Linux
`libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev libdbus-1-dev patchelf`.

```sh
cd app && npm ci
node node_modules/@tauri-apps/cli/tauri.js build   # local unsigned bundle
cargo test --workspace                               # engine, shell, repo guards and manifest tests
```

A debug build may load a local PWA: `PHANTOMYARD_FRONTEND_ORIGIN=http://localhost:8080`.
Release builds always load https://chat.phantomyard.ai.

## CI and releases

The app is built, signed and released together with phantombot, same version.

- `Automatic: PR checks` (`ci.yml`): for any PR touching `app/`, phantombot code
  or the pipeline: engine unit tests, fmt, and the desktop app's own clippy and
  tests, on Linux. It builds no installers.
- `1. Publish Preview` (`release.yml`, only when someone starts it): one
  prerelease `v1.1.<run>` of everything on main, with the phantombot binaries,
  Developer ID signed + notarized DMGs, eSigner-signed Windows installers, the
  Linux .deb + AppImage, minisign-signed update files, `phantomyard-update.json`
  and `SHA256SUMS`. The embedded engine is compiled from that same commit.
- `2. Promote to Stable` (`promote.yml`): makes a release Latest, which is the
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
  Windows (NSIS), macOS (.app), AppImage, the Linux copy in the user's folder
  and .deb (via pkexec) install themselves; other installs are notified and sent to the release page.
  The release key's private half is the `release-signing` environment's
  `TAURI_SIGNING_PRIVATE_KEY`; losing it means installed apps can never
  update again. `PHANTOMYARD_UPDATE_FEED=<https url>` points a test install
  at another feed (still key-verified).
- macOS WKWebView has no Web Notifications API; `api.js` supplies one backed
  by UNUserNotificationCenter (`notify_mac.rs`) under the same permission
  policy, with the lifecycle the PWA uses: `close()` removes the alert, a
  click or dismissal fires `onclick`/`onclose`, a same-tag alert replaces the
  older one (`app/guards/tests/js/api_notification.mjs`, run by `tests/api_js.rs`).
- Tauri's native drag/drop handler is off for the window, so the PWA's HTML5
  attachment drops work on Windows (WebView2).
