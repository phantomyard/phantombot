# app/ — rules for agents

Read the repo-root AGENTS.md first; these rules add to it for `app/`.

1. **The PWA is not in this repo.** The UI is PhantomChat (GPL-3), loaded from
   https://chat.phantomyard.ai. Never copy its code here; this directory is MIT.
2. **`window.phantomchatDesktop` is a contract.** `src-tauri/src/api.js` must
   match the Electron preload (phantomchat repo, `electron/preload.ts`) method
   for method, with the same argument and result shapes, because the same PWA
   bundle runs in both apps.
3. **Two lists move together.** A new engine method goes in
   `engine/src/engine/dispatch.rs` AND `src-tauri/src/methods.rs`; a new
   desktop service in `engine/src/desktop/services.rs` AND `methods.rs`. A
   test fails when they drift.
4. **New commands are permissioned.** Add the command to `build.rs` and to
   `permissions/desktop-api.toml`; the PWA origin gets only that set. Never
   wildcard, never add another remote origin.
5. **Shell = OS glue, engine = logic.** Anything that does not need a native
   API (settings, keys, engine calls) belongs in `engine/`, where it is
   tested without a GUI.
6. **The app ships in phantombot's release.** `release.yml` builds, signs
   and publishes both products as one `v1.1.<run>` release; there are no
   `app-v*` tags or feed releases, and none may be added. The in-app rings
   are phantombot's: stable = `releases/latest/download/phantomyard-update.json`,
   preview = the newest release carrying it (invariant 94, `update.rs`).
   Only a switch from Preview back to Stable may offer an older version
   (`update::offers`).
7. Pin versions: Rust deps via `Cargo.lock`, the Tauri CLI exactly, and every
   external action in `release.yml` / `promote.yml` to a full commit sha.
8. **Prompts are in-app; the native dialog is only a fallback.** Permission
   prompts are drawn by api.js with PhantomChat's own popup classes
   (`src/prompt.rs`); capture asks before `getUserMedia` because the webview's
   permission callback is synchronous. The native fallback must never be a
   blocking rfd dialog on Linux's main thread: rfd's GTK backend queues its
   dialog on that thread and waits for it, which deadlocks (the first mic
   prompt froze the app). On Linux it is `gtk::MessageDialog::run()`.
9. **The display name is `Phantomyard Desktop`** (as PhantomChat's Electron
   app), in `presence::APP_NAME` and `productName`, pinned by a test. The
   icons come from PhantomChat's `electron/build/icon.png`
   (`tauri icon` regenerates the set).
10. **Linux paste reads the clipboard natively.** WebKitGTK's paste event
    carries no files, so api.js asks the shell (`src/clipboard.rs`), which
    offers what it read under random ids. The page never names a path.
11. **`chat-protocol/` exists once and stays pure.** What a phantom and the chat
    app must do the same way goes there and nowhere else: encryption, message
    envelope, group rules, relay conversation (#1283). It never opens a file or
    socket or reads the clock; times are arguments. Its tests also run in a
    browser, so a new test module there starts with the `wasm_bindgen_test`
    import its neighbours have (`guards/tests/engine_rules.rs`).
12. **`chat-core/` decides, the platform does.** The new chat app's rules go
    there, as pure as `chat-protocol/`, and it gets its random numbers handed in
    too. Read `chat-core/README.md` before adding to it.
