# app/ — rules for agents

Read the repo-root AGENTS.md first; these rules add to it for `app/`.

1. **The PWA is not in this repo.** The UI is PhantomChat (GPL-3), loaded from
   https://chat.phantomyard.ai. Never copy its code here; this directory is MIT.
2. **`window.phantomchatDesktop` is a contract.** `src-tauri/src/api.js` must
   match the Electron preload (phantomchat repo, `electron/preload.ts`) method
   for method, with the same argument and result shapes, because the same PWA
   bundle runs in both apps.
3. **Three lists move together.** A new engine method goes in
   `host/methods.ts` AND `src-tauri/src/methods.rs`; a new desktop service in
   `host/services.ts` AND `methods.rs`. A test fails when they drift.
4. **New commands are permissioned.** Add the command to `build.rs` and to
   `permissions/desktop-api.toml`; the PWA origin gets only that set. Never
   wildcard, never add another remote origin.
5. **Shell = OS glue, sidecar = logic.** Anything that does not need a native
   API (settings, keys, engine calls) belongs in `host/`, where it runs next to
   the engine and is tested with `bun test`.
6. **Never publish an app release yet.** `app-release.yml` creates drafts
   unless run with `publish: true`; leave that input off. Today's resolvers
   skip `app-v*` tags, but hosts on older builds do not; publishing waits
   until every host runs a build with the filter, v1.1.540 (invariant 94).
   Rings are the `app-feed-preview` / `app-feed-stable` pointers, moved only
   by `app-release.yml` (`publish: true`) and `app-promote.yml`.
7. Pin versions: Rust deps via `Cargo.lock`, the Tauri CLI exactly, and every
   external action in the app workflows to a full commit sha.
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
