# app/ — rules for agents

Read the repo-root AGENTS.md first; these rules add to it for `app/`.

1. **Logic lives in `crates/core`.** The Tauri shell and the UI stay thin: the
   shell wires OS features, the UI renders state and sends commands.
2. **No Rig type outside the engine module.** Everything else uses the
   `Provider` trait, so the Rig dependency can be bumped or swapped in one place.
3. **The UI talks to the core only through `ui/src/core.ts`.** The PWA (Phase 5)
   swaps that file for the wasm core.
4. **Byte compatibility first.** Vault, identity, memory DB and Nostr formats
   must match the TypeScript implementation exactly. Land the golden fixture
   and its test before the Rust code that reads it.
5. **Never publish an app release.** `app-release.yml` creates drafts on
   purpose; a published `app-v*` release would become phantombot's update target
   on preview-ring hosts.
6. **Tauri permissions are explicit.** Add capabilities per feature in
   `src-tauri/capabilities/`; never wildcard.
7. Pin versions: Rust deps via `Cargo.lock`, UI deps exactly, and every
   external action in the app workflows to a full commit sha.
