# phantomyard-ai (app/)

The Phantomyard desktop app: a Rust core, a Tauri 2 shell and a lean Solid UI.
It will replace PhantomChat (Electron) and, phase by phase, the TypeScript
phantombot runtime. The plan, phases and decisions are in [PLAN.md](PLAN.md).

**Status: Phase 0 skeleton.** The window opens and shows the core version over
the Tauri bridge. Nothing else works yet.

## Layout

| Path | What |
|---|---|
| `crates/core/` | `phantomyard-core`: all product logic. The `Provider` trait is the engine seam (Rig goes behind it). |
| `src-tauri/` | Tauri 2 shell (`phantomyard-ai` binary): window, tray, updater, OS glue. Thin on purpose. |
| `ui/` | Solid 1.x + TypeScript + Vite. Only `src/core.ts` may talk to the core. |
| `scripts/` | Release helpers: macOS DMG notarization, the fail-closed Windows signature check (`verify-authenticode.sh`) and its real-signature test. |

## Build

Needs Rust stable, [Bun](https://bun.sh), and on Linux the WebKitGTK deps:
`libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev patchelf`.

```sh
cd app/ui && bun install && cd ..
bun ui/node_modules/@tauri-apps/cli/tauri.js dev      # run with hot reload
bun ui/node_modules/@tauri-apps/cli/tauri.js build    # local unsigned bundle
cargo test --workspace                                # core tests
```

## CI and releases

- `app-ci.yml` runs on PRs touching `app/**`: fmt, clippy, tests, UI build, and
  unsigned bundles for Linux x64, macOS arm64 + x64 and Windows x64 + arm64.
- `app-release.yml` is manual and main-only: Developer ID signs and notarizes the
  DMGs, eSigner signs the Windows installers, and creates a **draft**
  `app-v0.1.<run>` release. Drafts only, because this repo's release list is
  also phantombot's update feed (see the workflow header).
- Changes under `app/` never cut a phantombot release.
- Canonical rules (draft-only, signing environment, fail-closed Windows
  signature check): [release-and-install.md](../docs/contributing/invariants/release-and-install.md#desktop-app-releases-app),
  invariants 94 and 95.

The UI is **not** deployed to GitHub Pages; the current PWA stays as it is
until this app replaces it (PLAN.md, Phase 5).
