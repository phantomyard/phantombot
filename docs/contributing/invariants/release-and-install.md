# Release and install — contributor invariants

Part of the phantombot contributor guide: the release pipeline and rings, versioning, the installers, `phantombot update`. The index of every invariant is in [`/AGENTS.md`](../../../AGENTS.md). Numbers are stable identifiers — code comments and tests cite them — so a new rule takes the next free number and nothing is renumbered or reused (the one-time renumbering into 71–73 and 77 is recorded in AGENTS.md). Only the `### N.` headings below, each with its `inv-N` anchor, are numbered invariants; a numbered list in an intro section is prose, so never cite its item numbers. Each rule records a real incident; a deliberate, documented trade-off is not a defect.

## Release pipeline

Every runtime-affecting merge to `main` auto-releases `v1.1.<RUN_NUMBER>` as a
**prerelease**. Docs-only merges run a lightweight classifier and no build or
release job. The workflow at `.github/workflows/release.yml`:

1. Triggers on `push: main` (branch protection means a push IS a merge), then a
   lightweight fail-safe classifier skips the release job for a narrow
   denylist of docs/website surfaces. It checks old and new names for renames
   and defaults to releasing if GitHub's file listing fails. NOT
   `pull_request: closed` — a fork-merged PR runs that with a read-only token and
   `gh release create` 403s.
2. Checks out `github.sha` (the merge commit), so the tag pins to exactly the
   code that merged.
3. Runs `bun tsc --noEmit` and `bun test` as gates.
4. `sed -i "s/0.1.0-dev/1.1.${RUN_NUMBER}/" src/version.ts` (replaces only the
   literal placeholder, preserves the doc comment block).
5. Regenerates + version-stamps the embedded VS Code extension.
6. Cross-compiles linux x64-baseline/arm64, darwin x64/arm64, windows x64/arm64.
7. Computes `SHA256SUMS`.
8. `gh release create v1.1.<RUN_NUMBER> --prerelease --target <sha> …`.

**Release rings (#432).** `--prerelease` in step 8 is the whole gate. GitHub's
`/releases/latest` excludes prereleases, and that is what a `stable` host
resolves (`src/lib/githubReleases.ts`); a host with `update_channel = "preview"`
resolves the `/releases` LIST instead and takes its newest non-draft entry. So a
merge reaches only the preview ring until a human runs the
`.github/workflows/promote.yml` workflow_dispatch, which flips
`--prerelease=false --latest` on an **existing** release.

Four things here look like tidy-up candidates and are not:

- **Promotion must never rebuild.** The point of a ring is that the bytes the
  fleet installs are the bytes that soaked. A promotion that rebuilt would ship
  an artifact nobody ran, and the soak would be theatre.
- **CI must not decide stable.** Green tests are the bar for MERGING. If they
  were also the bar for promotion the two rings would be one ring. Stable means
  a human watched a real host run it.
- **The updater compares versions for EQUALITY, not `>`** (`src/cli/update.ts`).
  This is what makes rollback free: a host stranded on preview `1.1.291` flips
  `update_channel` back to `stable` and installs `1.1.280`, a LOWER number.
  Turning that into a "newer than" compare strands every preview host on
  whatever build broke; `tests/cli-update.test.ts` has a test that goes red if
  you do.
- **An unrecognised `update_channel` falls back to `stable`, not preview**
  (`resolveUpdateChannel` in `src/config.ts`). A typo must never opt a box into
  a ring its operator did not choose.

`phantombot update`, the `/update` chat command and the heartbeat update-check
all resolve through the host's configured ring, and `phantombot doctor` reports
it — a bug report that does not say which ring it came from is uninterpretable
once `latest` stops meaning "newest build".

**Behaviour-change label (#797).** Release notes are generated from the
originating PR, so on their own they say no more than its title. When a PR
changes what an existing, working setup does after `phantombot update` (a
default flips, something that used to work is now refused, a task or config
needs migrating), add the `behaviour-change` label **before merging**. The
release job reads the PR's labels and puts a `⚠️ Behaviour change` banner at the
top of the notes, linking the PR, so the PR description must explain what
changes and what to do about it. The banner stays when the release is promoted,
because promotion never touches the notes. `tests/release-workflow-behaviour-change.test.ts`
runs the workflow's real step to pin this.

**Versioning is intentionally not semver.** `1.1.<RUN_NUMBER>` — patch is the
release workflow's monotonic run number, not semantic impact and not the PR
number (PR numbers can regress; the PR is recorded in the release title/notes).
Don't bolt semver-aware logic on (`phantombot update --major-only` etc.); the
version string can't carry that information.

## Desktop app releases (`app/`)

Phantomyard Desktop lives in `app/` and ships **in the same release as
phantombot**: one pipeline, one version, one release.

- **Workflows.** Five, by display name: `PR checks` (`ci.yml`), `Release`
  (`release.yml`), `Promote to Stable` (`promote.yml`), `Security sandbox`
  and `Docs site` (`deploy-pages.yml`). `release.yml`'s file path never
  changes: `run_number` is keyed to it and is the version.
- **PR checks.** The classifier has two classes: `runtime` (not docs, not
  `app/`) runs the phantombot suites; `app` (`app/` code, any runtime change,
  or a pipeline change) runs the desktop jobs. The app embeds phantombot
  compiled from the branch (`PHANTOMBOT_HOST_ENGINE=tree`), so an engine PR
  gets its own unsigned installers. No PR job sees a secret.
- **Release.** Every runtime merge to main (now including `app/` code) builds
  the phantombot binaries, then the desktop bundles from the same stamped
  source, then signs and publishes ONE prerelease `v1.1.<run>` holding
  `phantombot-<tag>-*`, `phantomyard-<tag>-*`, `phantomyard-update.json` and
  one `SHA256SUMS`. Engine resolvers, `install.sh` and `install.ps1` pick their
  file by exact name, so the desktop files beside them are inert to them. The
  release is created only after every file exists.
- **Signing environment.** The macOS jobs and `publish` run in the
  `release-signing` environment (restricted to `main`): `APPLE_CSC_LINK`
  (base64 .p12), `APPLE_CSC_KEY_PASSWORD`, `APPLE_ID`,
  `APPLE_APP_SPECIFIC_PASSWORD`, `APPLE_TEAM_ID`, and `TAURI_SIGNING_PRIVATE_KEY`
  + `_PASSWORD` (the updater's minisign key, id `D9BAB9EBD40EDFEB`); the `ES_*`
  eSigner secrets sign all four Windows `.exe` files in `publish`. Missing
  secrets stop the run before signing; a release never degrades to unsigned.
- **In-app updates follow phantombot's rings, with no pointers.** Stable reads
  `releases/latest/download/phantomyard-update.json`, so `promote.yml` moving
  `latest` promotes both products. Preview reads the releases list and takes
  the newest non-draft `vX.Y.Z` release that carries the manifest
  (`preview_feed_from_releases`); the URL is built from the tag. `publish`
  minisign-signs each update file AFTER Authenticode (the signature covers the
  final bytes). `promote.yml` refuses a release that carries any desktop file
  but not the full set, re-checks its manifest, and reads the stable feed back
  after promoting. Older phantombot-only releases stay promotable.
- **The updater key is irreplaceable.** Every installed app trusts only the
  public key in `tauri.conf.json` (pinned by
  `built_in_pubkey_verifies_the_release_key`). Lose or rotate the private key
  and installed apps can never auto-update again; rotation means shipping a
  new pubkey in a release signed by the OLD key first.
- **Update state and the staged download share one lock.** The page's update
  state and the downloaded, verified update both live in `update::Updater` and
  change only in generation-checked calls, so a check from before a ring
  switch can't clear or replace a newer staged download
  (`stale_check_cannot_wipe_a_newer_staged_download`).
- **One version everywhere.** The run's `1.1.<run>` is baked into
  `src/version.ts` (the engine, including the one inside the app) and passed to
  Tauri (`--config version`), and the app reports Tauri's package version, so
  phantombot, the app and its installer all say the same version
  (`Cargo.toml` stays `0.1.0`). Each desktop job asserts its sidecar reports it.
- **The engine is this commit's.** Release and PR builds compile the sidecar
  (`app/host`) from the tree. `PHANTOMBOT_HOST_ENGINE=latest|vX.Y.Z` remain for
  deliberate local one-offs only; a tag from before the S1 front door gets its
  `src/cliMain.ts` generated from its own `src/index.ts` (`legacyCliMain`).
- **Signer bytes are pinned.** `publish` fetches CodeSignTool by a reviewed URL +
  sha256 and sets `CODESIGNTOOL_PATH`, so the eSigner action never downloads
  its own copy onto the `ES_*` path.
- **The app is also a command line.** `phantomyard-ai` routes argv before any
  GUI code (invariant 99) to the Rust engine for ported commands
  (invariant 101) and otherwise to `phantombot-host`, which is the full phantombot CLI
  until the Rust port replaces it. On Windows the NSIS installer adds
  `<install dir>\bin` (holding only the `phantomyard-ai.com` console launcher)
  to the front of the user PATH and uninstall removes it (`src-tauri/windows/hooks.nsh`);
  the bundle job installs, reinstalls and uninstalls it and checks PATH, the
  launcher's PE subsystem and exit codes. Ctrl+C rules: invariant 100.
- **Windows signatures fail closed** — see invariant 95.

## Invariants

<a id="inv-1"></a>
### 1. `bun-linux-x64` instead of baseline

— SIGILLs on pre-AVX2 hardware. Use `bun-linux-x64-baseline`. Documented at the top of `.github/workflows/release.yml`.

<a id="inv-2"></a>
### 2. `echo … > src/version.ts` in CI

— would clobber the comment block. Use `sed -i "s/0.1.0-dev/$VERSION/" src/version.ts` instead. The placeholder literal must round-trip exactly; if you change `version.ts`, also update the sed pattern in the workflow.

<a id="inv-3"></a>
### 3. `sudo cp` to install someone's binary

— leaves `.bak` root-owned, blocks future `phantombot update` from the unprivileged user. Use `sudo install -o <user> -g <group> -m 755 …`. Documented in PR #47's repro.

<a id="inv-4"></a>
### 4. `copyFile` over an existing foreign-owned file

— fails with EACCES because `O_TRUNC` checks the existing file's mode. `applyUpdate` unlinks `.bak` first; if you add similar copy logic, do the same.

<a id="inv-8"></a>
### 8. `install.sh` piped to `sh` runs without a TTY

— interactive @clack TUIs would misbehave. The script detects this with `[ -t 0 ] && [ -t 1 ]` before launching the persona TUI, and prints the next-step hint instead. If you add interactive setup steps to the install flow, repeat the check.

<a id="inv-12"></a>
### 12. `GITHUB_TOKEN` for `phantombot update` isn't always safe to send.

GitHub App installation tokens are scoped to a single org's repos; using one against the public `phantomyard/phantombot` releases endpoint returns 401 even though the endpoint is anonymously reachable. `findLatestRelease` in `src/lib/githubReleases.ts` therefore retries once *without* the auth header on 401/403 before failing, and the final error mentions org-scoping explicitly. If you add another auth'd GitHub API call (e.g. for changelog fetch, asset metadata, etc.), reuse the `buildHeaders(withAuth)` helper and replicate the unauth-retry path — otherwise users with org-scoped tokens hit a dead end on what should be a public read. See issue #115 / PR #120.

<a id="inv-50"></a>
### 50. A progress tick must be earned. If a checklist step cannot fail, it is not a step — delete it or make it real.

`install.sh` / `install.ps1` print `Inspecting System / Downloading Binary / Installing Now / Verifying`, and "Verifying" was an `if` block with an empty body followed by an unconditional green `✓` — it would have reported success for a zero-byte file, a wrong-arch asset or a broken macOS codesign, which is worse than not checking, because the user now has a receipt. Verifying executes the installed binary (`--version`) and prints a red `✗` plus the captured output on failure. The same rule retired `$PB_BIN install >/dev/null 2>&1 || true`: a service registration whose failure is discarded is indistinguishable from one that worked until the next reboot, so it is now its own reported step and the closing line degrades to "the background service is not" rather than claiming success. Tests: `tests/install-sh.test.ts` (each assertion proven against the pre-fix script).

<a id="inv-53"></a>
### 53. `install.ps1` must parse and run under Windows PowerShell 5.1 — that is the floor a fresh Windows box ships, and no Linux check can see it.

Three faults shipped past a fully green CI at once (PR #539): `[switch]$DryRun` alongside `[switch]$dryrun` is a `DuplicateFormalParameter` parse error because PowerShell identifiers are case-insensitive; a BOM-less file is decoded as the ANSI codepage by 5.1, so the banner's box-drawing glyphs corrupt mid-string and take the parse with them (**install.ps1 must keep its UTF-8 BOM**); and `"$c123$boldLearns ..."` reads as a variable named `$boldLearns`, which `Set-StrictMode` turns into a hard error — interpolate as `${bold}`. 5.1 also renders host output in the console OEM codepage, so `[Console]::OutputEncoding` is set to UTF-8 before the banner or every glyph arrives as `?`. The gate is real execution: CI's `test-windows` job parses the script with the 5.1 parser and runs it `-DryRun`, and `tests/install-ps1.test.ts` mirrors the static half locally. **The BOM cuts both ways: it is required on disk and fatal through `iex`.** `iwr -useb ... | iex` hands the BOM to the parser as a leading U+FEFF, and 5.1 then loses the `<#` opener, parses the help text as code (`Unexpected token 'Clears' ...`) and rejects `[CmdletBinding()]` for not being first - a user on a fresh Windows box hit exactly this from the command on the website. No layout of the script survives it (BOM + blank line, BOM + `#` line: both still fail on `[CmdletBinding()]`, verified on 5.1.26100), so the *published command* is what has to change: every doc shows `iex ((iwr -useb ...).Content.TrimStart([char]0xFEFF))`, `tests/install-ps1.test.ts` fails if any doc pipes the raw download into `iex`, and CI parses the BOM-led string to prove it still needs stripping.

<a id="inv-94"></a>
### 94. Fleet update resolution accepts only `vX.Y.Z` tags.

Every resolver of the fleet's update target accepts ONLY a phantombot release tag, `^v\d+\.\d+\.\d+$` (`isPhantombotReleaseTag` in `src/lib/githubReleases.ts`), and treats anything else as someone else's release. Since the unification the desktop app ships inside those same `vX.Y.Z` releases, so no other tag is created; the filter stays as a guard against the retired `app-v*` / `app-feed-*` tags and anything a future workflow might add:

- a `preview` host takes the newest non-draft entry of `/releases` **with a phantombot tag**;
- a `stable` host trusts GitHub's `latest` pointer (it may legitimately point backwards after a rollback, so it must not be replaced by a list walk), but if that pointer lands on a non-phantombot tag it **fails closed**: no install, an error naming the tag;
- `promote.yml` picks the newest non-draft phantombot prerelease and refuses an explicit non-phantombot `tag` input;
- the desktop app's preview lookup (`preview_feed_from_releases`) applies the same tag shape;
- `app/host/build.ts` refuses a non-phantombot `latest` for a one-off engine build.

Tests: `tests/lib-githubReleases.test.ts` ("shared feed with app-v* releases" and "a unified release"), `app/src-tauri/src/update.rs` (`preview_takes_the_newest_release_with_the_manifest`).

<a id="inv-95"></a>
### 95. A signed Windows installer passes only on full cryptographic verification plus an exact signer CN — never on the CN alone.

`osslsigncode verify … || true` followed by `grep "CN=<signer>"` accepts a file whose PKCS#7 signature is corrupt: the certificate, and so its CN, is still printed (PR #843 review reproduced it with a one-byte flip of the RSA signature). `app/scripts/verify-authenticode.sh` fails on any non-zero `osslsigncode` exit (verified against the system roots for the signer and the timestamp authority), requires `Signature verification: ok`, and matches the LEAF signer's CN exactly. `app/scripts/verify-authenticode.test.sh` (run by `PR checks`, job `release-guards`) signs a real PE with a throwaway CA and proves it accepts the good file and rejects unsigned, corrupt-signature, tampered-body, wrong-signer, lookalike-CN and untrusted-root files. `release.yml` runs it on all four signed `.exe` files, phantombot and Phantomyard alike.
