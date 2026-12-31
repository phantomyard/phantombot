# Release and install — contributor invariants

Part of the phantombot contributor guide: the release pipeline and rings, versioning, the installers, `phantombot update`. The index of every invariant is in [`/AGENTS.md`](../../../AGENTS.md). Numbers are stable identifiers — code comments and tests cite them — so a new rule takes the next free number and nothing is renumbered or reused (the one-time renumbering into 71–73 and 77 is recorded in AGENTS.md). Only the `### N.` headings below, each with its `inv-N` anchor, are numbered invariants; a numbered list in an intro section is prose, so never cite its item numbers. Each rule records a real incident; a deliberate, documented trade-off is not a defect.

## Release pipeline

Merging to `main` publishes nothing. `1. Publish Preview`
(`.github/workflows/release.yml`) publishes everything that is on `main` as one
**prerelease** `v1.1.<RUN_NUMBER>`:

1. Runs only when someone starts it (`workflow_dispatch`): the button on the
   Actions page, or `gh workflow run release.yml --ref main`. No step waits for
   a person, so it can run unattended: watch the run, and
   `gh run rerun <id> --failed` a job that failed on something temporary (the
   version stays the same). It refuses any ref but `main`, and runs one at a
   time.
2. Checks out the tip of `main` at the start, so the tag pins to exactly that
   code, and lists the PRs merged since the previous release. With nothing new
   it stops.
3. Tests the engine and the editor extensions as gates.
4. `sed -i "s/0.1.0-dev/1.1.${RUN_NUMBER}/" app/engine/src/version.rs` (replaces
   only the literal placeholder, preserves the doc comment block).
5. Regenerates + version-stamps the embedded VS Code extension.
6. Builds the six engine-only `phantombot-<tag>-<target>` files (linux, darwin,
   windows; x64 and arm64) in the `legacy-*` jobs, each on its own OS and arch,
   and runs each one before it ships.
7. Computes `SHA256SUMS`.
8. `gh release create v1.1.<RUN_NUMBER> --prerelease --target <sha> …`.

**Release rings (#432).** `--prerelease` in step 8 is the whole gate. GitHub's
`/releases/latest` excludes prereleases, and that is what a `stable` host
resolves (`app/engine/src/update/releases.rs`); a host with `update_channel = "preview"`
resolves the `/releases` LIST instead and takes its newest non-draft entry. So a
Preview reaches only the preview ring until a human runs
`2. Promote to Stable` (`.github/workflows/promote.yml`), which flips
`--prerelease=false --latest` on an **existing** release.

Four things here look like tidy-up candidates and are not:

- **Promotion must never rebuild.** The point of a ring is that the bytes the
  fleet installs are the bytes that soaked. A promotion that rebuilt would ship
  an artifact nobody ran, and the soak would be theatre.
- **CI must not decide stable.** Green tests are the bar for MERGING. If they
  were also the bar for promotion the two rings would be one ring. Stable means
  a human watched a real host run it.
- **The updater compares versions for EQUALITY, not `>`** (`app/engine/src/update/action.rs`).
  This is what makes rollback free: a host stranded on preview `1.1.291` flips
  `update_channel` back to `stable` and installs `1.1.280`, a LOWER number.
  Turning that into a "newer than" compare strands every preview host on
  whatever build broke; `app/engine/src/update/action.rs` has a test that goes red if
  you do.
- **An unrecognised `update_channel` falls back to `stable`, not preview**
  (`resolveUpdateChannel` in `app/engine/src/config/load.rs`). A typo must never opt a box into
  a ring its operator did not choose.

`phantombot update`, the `/update` chat command and the heartbeat update-check
all resolve through the host's configured ring, and `phantombot doctor` reports
it — a bug report that does not say which ring it came from is uninterpretable
once `latest` stops meaning "newest build".

**Behaviour-change label (#797).** Release notes list the PRs since the previous
release, so on their own they say no more than their titles. When a PR
changes what an existing, working setup does after `phantombot update` (a
default flips, something that used to work is now refused, a task or config
needs migrating), add the `behaviour-change` label **before merging**. The
release job reads the labels of every PR it lists and puts a
`⚠️ Behaviour change` banner at the top of the notes, linking those PRs, so the PR description must explain what
changes and what to do about it. The banner stays when the release is promoted,
because promotion never touches the notes. `app/guards/tests/release_workflow.rs`
runs the workflow's real step to pin this.

**Versioning is intentionally not semver.** `1.1.<RUN_NUMBER>` — patch is the
release workflow's monotonic run number, not semantic impact and not the PR
number (PR numbers can regress; the PRs are recorded in the release notes).
Don't bolt semver-aware logic on (`phantombot update --major-only` etc.); the
version string can't carry that information.

## Desktop app releases (`app/`)

Phantomyard Desktop lives in `app/` and ships **in the same release as
phantombot**: one pipeline, one version, one release.

- **Workflows.** The Actions menu explains itself: two buttons, numbered in the
  order they are used, `1. Publish Preview` (`release.yml`) and
  `2. Promote to Stable` (`promote.yml`), and two that nobody starts,
  `Automatic: PR checks` (`ci.yml`) and `Automatic: Docs site`
  (`deploy-pages.yml`). GitHub adds its own `CodeQL`. Adding or renaming one
  means editing the list in `app/guards/tests/release_workflow.rs`. A workflow
  tried out on a branch stays in the menu until its runs are deleted, so delete
  them with the branch. `release.yml`'s file path never changes: `run_number` is
  keyed to it and is the version.
- **PR checks.** The classifier has two classes: `runtime` (not docs, not
  `app/`) and `app` (`app/` code, any runtime change, or a pipeline change).
  `app` runs the engine unit tests and the desktop app's clippy and tests, both
  in the required `test` job: a merge does not build the app, so a mistake there
  has to show on the PR. No PR job sees a secret.
- **Release.** A run builds the phantombot binaries and the desktop bundles from
  the same stamped source, then signs and publishes ONE prerelease `v1.1.<run>`
  holding `phantombot-<tag>-*`, `phantomyard-<tag>-*`, `phantomyard-update.json`
  and one `SHA256SUMS`. Engine resolvers, `install.sh` and `install.ps1` pick
  their file by exact name, so the desktop files beside them are inert to them.
  The release is created only after every file exists.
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
  `app/engine/src/version.rs` (the engine, also inside the app) and passed to
  Tauri (`--config version`), and the app reports Tauri's package version, so
  phantombot, the app and its installer all say the same version
  (`Cargo.toml` stays `0.1.0`). Each desktop job runs the built app and asserts it reports it.
- **The engine is this commit's.** Release and PR builds compile it from the tree, into
  the app itself. No second program ships: the installers of an update remove a
  `phantombot-host` an older app left behind.
- **Signer bytes are pinned.** `publish` fetches CodeSignTool by a reviewed URL +
  sha256 and sets `CODESIGNTOOL_PATH`, so the eSigner action never downloads
  its own copy onto the `ES_*` path.
- **The app is also a command line.** `phantomyard-ai` routes argv before any
  GUI code (invariant 99) to the engine in its own process
  (invariant 101). On Windows the NSIS installer adds
  `<install dir>\bin` (holding only the `phantomyard-ai.com` console launcher and its `phantombot.com` link)
  to the front of the user PATH and uninstall removes it (`src-tauri/windows/hooks.nsh`);
  the bundle job installs, reinstalls and uninstalls it and checks PATH, the
  launcher's PE subsystem and exit codes. Ctrl+C rules: invariant 100.
- **Windows signatures fail closed** — see invariant 95.

## Invariants

<a id="inv-1"></a>
### 1. A Linux x64 build that needs AVX2

— SIGILLs on pre-AVX2 hardware. Build for plain `x86_64`, with no `target-cpu`. Documented at the top of `.github/workflows/release.yml`.

<a id="inv-2"></a>
### 2. `echo … > app/engine/src/version.rs` in CI

— would clobber the comment block. Use `sed -i "s/0.1.0-dev/$VERSION/" app/engine/src/version.rs` instead. The placeholder literal must round-trip exactly; if you change `version.rs`, also update the sed pattern in the workflow.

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

GitHub App installation tokens are scoped to a single org's repos; using one against the public `phantomyard/phantombot` releases endpoint returns 401 even though the endpoint is anonymously reachable. `findLatestRelease` in `app/engine/src/update/releases.rs` therefore retries once *without* the auth header on 401/403 before failing, and the final error mentions org-scoping explicitly. If you add another auth'd GitHub API call (e.g. for changelog fetch, asset metadata, etc.), reuse the `buildHeaders(withAuth)` helper and replicate the unauth-retry path — otherwise users with org-scoped tokens hit a dead end on what should be a public read. See issue #115 / PR #120.

<a id="inv-50"></a>
### 50. A progress tick must be earned. If a checklist step cannot fail, it is not a step — delete it or make it real.

`install.sh` / `install.ps1` print `Inspecting System / Downloading Binary / Installing Now / Verifying`, and "Verifying" was an `if` block with an empty body followed by an unconditional green `✓` — it would have reported success for a zero-byte file, a wrong-arch asset or a broken macOS codesign, which is worse than not checking, because the user now has a receipt. Verifying executes the installed binary (`--version`) and prints a red `✗` plus the captured output on failure. The same rule retired `$PB_BIN install >/dev/null 2>&1 || true`: a service registration whose failure is discarded is indistinguishable from one that worked until the next reboot, so it is now its own reported step and the closing line degrades to "the background service is not" rather than claiming success. Tests: `app/guards/tests/install_sh.rs` (each assertion proven against the pre-fix script).

<a id="inv-53"></a>
### 53. `install.ps1` must parse and run under Windows PowerShell 5.1 — that is the floor a fresh Windows box ships, and no Linux check can see it.

Three faults shipped past a fully green CI at once (PR #539): `[switch]$DryRun` alongside `[switch]$dryrun` is a `DuplicateFormalParameter` parse error because PowerShell identifiers are case-insensitive; a BOM-less file is decoded as the ANSI codepage by 5.1, so the banner's box-drawing glyphs corrupt mid-string and take the parse with them (**install.ps1 must keep its UTF-8 BOM**); and `"$c123$boldLearns ..."` reads as a variable named `$boldLearns`, which `Set-StrictMode` turns into a hard error — interpolate as `${bold}`. 5.1 also renders host output in the console OEM codepage, so `[Console]::OutputEncoding` is set to UTF-8 before the banner or every glyph arrives as `?`. The gate is real execution: CI's `test-windows` job parses the script with the 5.1 parser and runs it `-DryRun`, and `app/guards/tests/install_ps1.rs` mirrors the static half locally. **The BOM cuts both ways: it is required on disk and fatal through `iex`.** `iwr -useb ... | iex` hands the BOM to the parser as a leading U+FEFF, and 5.1 then loses the `<#` opener, parses the help text as code (`Unexpected token 'Clears' ...`) and rejects `[CmdletBinding()]` for not being first - a user on a fresh Windows box hit exactly this from the command on the website. No layout of the script survives it (BOM + blank line, BOM + `#` line: both still fail on `[CmdletBinding()]`, verified on 5.1.26100), so the *published command* is what has to change: every doc shows `iex ((iwr -useb ...).Content.TrimStart([char]0xFEFF))`, `app/guards/tests/install_ps1.rs` fails if any doc pipes the raw download into `iex`, and CI parses the BOM-led string to prove it still needs stripping.

<a id="inv-94"></a>
### 94. Fleet update resolution accepts only `vX.Y.Z` tags.

Every resolver of the fleet's update target accepts ONLY a phantombot release tag, `^v\d+\.\d+\.\d+$` (`isPhantombotReleaseTag` in `app/engine/src/update/releases.rs`), and treats anything else as someone else's release. Since the unification the desktop app ships inside those same `vX.Y.Z` releases, so no other tag is created; the filter stays as a guard against the retired `app-v*` / `app-feed-*` tags and anything a future workflow might add:

- a `preview` host takes the newest non-draft entry of `/releases` **with a phantombot tag**;
- a `stable` host trusts GitHub's `latest` pointer (it may legitimately point backwards after a rollback, so it must not be replaced by a list walk), but if that pointer lands on a non-phantombot tag it **fails closed**: no install, an error naming the tag;
- `promote.yml` picks the newest non-draft phantombot prerelease and refuses an explicit non-phantombot `tag` input;
- the desktop app's preview lookup (`preview_feed_from_releases`) applies the same tag shape;

Tests: `app/engine/src/update/releases.rs` ("shared feed with app-v* releases" and "a unified release"), `app/src-tauri/src/update.rs` (`preview_takes_the_newest_release_with_the_manifest`).

<a id="inv-95"></a>
### 95. A signed Windows installer passes only on full cryptographic verification plus an exact signer CN — never on the CN alone.

`osslsigncode verify … || true` followed by `grep "CN=<signer>"` accepts a file whose PKCS#7 signature is corrupt: the certificate, and so its CN, is still printed (PR #843 review reproduced it with a one-byte flip of the RSA signature). `app/scripts/verify-authenticode.sh` fails on any non-zero `osslsigncode` exit (verified against the system roots for the signer and the timestamp authority), requires `Signature verification: ok`, and matches the LEAF signer's CN exactly. `app/scripts/verify-authenticode.test.sh` (`ci.yml`, job `release-guards`) signs a real PE with a throwaway CA and proves it accepts the good file and rejects unsigned, corrupt-signature, tampered-body, wrong-signer, lookalike-CN and untrusted-root files. `release.yml` runs it on all four signed `.exe` files, phantombot and Phantomyard alike.

<a id="inv-107"></a>
### 107. Every Desktop install adds the `phantombot` command, and never takes the name from a phantombot that is already there.

One rule, three places, because each kind of install can act at another moment:
- **Windows:** `src-tauri/windows/hooks.nsh` hard-links `bin\phantombot.com` to the console launcher. `bin` goes first on the user's PATH, so the link is made only when no other phantombot is installed or on PATH. `bin` belongs to the app, so a `phantombot.com` already there is made again on every install: a hard link does not follow a replaced file. A phantombot installed after the app gets the name because `install.ps1` removes the app's link, and only a hard link to the `phantomyard-ai.com` beside it (the same file, not the same name): any other file under that name is the user's; the hook cannot decide that itself, because a migrated host also has a `phantombot.exe` at the old path and needs the link.
- **.deb:** `src-tauri/linux/postinst.sh` links `/usr/bin/phantombot` only when nothing is there and leaves a marker in `/var/lib/phantomyard-ai`; `prerm.sh` removes the link only with that marker. The link's target proves nothing: someone else may have made the same link. Never put it in the package as a file: dpkg would overwrite one it does not own.
- **Mac app and AppImage:** no installer runs, so `app/engine/src/desktop/command_links.rs` links both commands into `~/.local/bin` at start. The link is to the AppImage file, never to the folder it is mounted on. A Mac app on its disk image or in quarantine links nothing.

The `phantomyard-ai` link in `~/.local/bin` is not an installed engine. The first run of a phantombot installed there later replaces it (`migrate/first_run.rs`) and migrates as usual.

A program started by the Windows launcher or an AppImage cannot see the name it was called by, so that name travels in `ARGV0` (`front::call_name`), which is trusted only in those two cases and taken out of the environment at once. An AppImage cannot be a background service, because its folder is gone when it stops: `phantombot install` says so.

<a id="inv-109"></a>
### 109. A Linux PC with the desktop app has ONE copy of the program, in the user's folder, and it is only ever replaced by the full program.

Two copies drift apart: the .deb updates with a password, the phantom's own copy without, so the app and the phantom end up on different versions. The app therefore moves itself from `/usr/bin` to `~/.local/bin/phantomyard-ai` (`app/engine/src/desktop/home_copy.rs`), and `phantombot` there is a link to it.

- **Nothing is replaced before the new file has run from that folder**, and what it replaced is kept until the phantom has stayed up on it, as one process, for 20 seconds. Otherwise the old files, the service files and the old program come back, and that version is not tried again. The app's own update goes the same way. Moving, proving and going back all happen under one lock (`~/.local/bin/.phantomyard-ai.lock`). `phantombot update` and `/update` swap the file under that same lock (`home_copy::replace`): while it is taken, or when the file is no longer the one the update was chosen for, they refuse. A server has no lock file and never gets one. Program paths are compared by their real folder: the home folder may be a link.
- **The two builds never take each other's file.** The full copy asks only for `phantomyard-<tag>-linux-x64` (`DESKTOP_LINUX_TARGET`), the engine-only build only for `phantombot-<tag>-<target>`. An engine-only file over the full copy would leave a PC without the app, so `install.sh` stops when the full copy is there. The published file is taken out of the .deb, because the bundler's package mark in it is what makes it move and update itself.
- **No move past another phantombot.** One that runs from elsewhere (a package manager, `/usr/local/bin`) or is newer than the app means everything stays as it is: a newer phantom's data may be in a format the older app cannot read.
- **The system package goes last, with consent.** Only after the phantom is proven, asked in the app at most once a week, and refused by the root script itself while another user on the PC has the app's data but no copy that is there, proven and in their menu. The app does not even ask while the user's own menu entry does not start the copy. The window libraries are marked as wanted BEFORE the package goes, or the next `apt autoremove` would take them.
- The menu entry carries the package's own file name, so there is one entry and a pinned app stays pinned. Going back removes only the files the app noted as its own (`home-copy-menu.json`) and nobody changed since.
- `current_exe()` names a replaced file `... (deleted)`: the shell asks for its own path once, at the start (`own_program`).
- `phantomyard-updater-manifest --check` accepts a manifest without `linux-x86_64-program`, so older releases stay promotable; `promote.yml` insists that the file and its entry come together.
