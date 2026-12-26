# Harnesses — contributor invariants

Part of the phantombot contributor guide: the tool watchdog, spawn/kill/timeout coordination, the fallback chain, resume and nudge, native Pi. The index of every invariant is in [`/AGENTS.md`](../../../AGENTS.md). Numbers are stable identifiers — code comments and tests cite them — so a new rule takes the next free number and nothing is renumbered or reused (the one-time renumbering into 71–73 and 77 is recorded in AGENTS.md). Only the `### N.` headings below, each with its `inv-N` anchor, are numbered invariants; a numbered list in an intro section is prose, so never cite its item numbers. Each rule records a real incident; a deliberate, documented trade-off is not a defect.

## Coder-swap empty completion recovery (issue #692)

The existing ladder in `app/engine/src/turn/pi.rs` treats a completed attempt with no
usable assistant text and no tool progress as a recoverable empty result.
Whitespace, reasoning/replay, and lifecycle/completion markers are not answers.
Hold terminal success until classification; discard leading whitespace only for
empty attempts. Empty results and eligible explicit errors share the existing
three coder attempts, followed by one primary attempt. Preserve the existing
routing/manual overrides, timeout policy, cancellation, hard-cap, terminal-error,
rate-limit and outer fallback rules. Never replay usable text or tool progress.
Log the fixed empty-result reason through existing retry/exhaustion diagnostics,
without including reply/reasoning content or tool arguments.

Phantom handoffs use an explicit nonempty `SILENT` token (invariant 90), not an
empty-result exception. The Pi ladder and outer fallback recover empty or
whitespace replies normally for every caller. `SILENT` is usable assistant text
at those layers, so it completes once without retries. Only a wake-enabled
`runTurn` interprets the bare token in the final post-tool segment and replaces
it with a descriptive history marker; the PhantomChat adapter suppresses its
bubble/voice output. Exhausted empty chains retain failure logs and records.

## Invariants

<a id="inv-9"></a>
### 9. Adding a new harness — three places that must be touched, not one.

`app/engine/src/turn/chain.rs` (factory: instantiate the wrapper class), `app/engine/src/harness_cli.rs` (`SUPPORTED_HARNESSES` for the TUI + `detectAvailability` for the binary-on-PATH check), and `app/engine/src/config/load.rs` (Config type slot + loader for `[harnesses.<id>]`). Plus inline test fixtures across ~12 files that have a literal Config object. If you forget any, the compiler and tests catch it — but it's tedious; extracting the chain builder was specifically to retire the *fourth* duplicate that was about to land with each new harness. Gemini CLI is retired; Gemini embeddings remain under `[embeddings]`.

<a id="inv-26"></a>
### 26. Two different kernel limits govern argv, and the one that bites on Linux is per-STRING (issue #426).

`getconf ARG_MAX` reports ~2 MB and bounds argv **plus** the environment in total; `MAX_ARG_STRLEN` is **131,071 bytes for a single argv element**, hard-coded as 32 pages in `fs/exec.c`, with no sysctl and no ulimit to raise it. `turn/argv_files.rs` cited the wrong one for a year and gated its temp-file spill on `platform === "win32"` alone, on the stated reasoning that "POSIX ARG_MAX is ~2 MB, so phantombot's rendered payloads pass fine as argv". They did not: a persona whose journal grew past ~128 KB wedged completely, every turn dying at `posix_spawn` with `E2BIG: argument list too long` on a box with gigabytes free. `argvNeedsTempFiles(platform, payloadBytes)` is therefore **size-aware everywhere and unconditional only on Windows** — Windows' limit is on the WHOLE command line (~8,191 chars), which no per-payload test can clear because the other args share the same budget, while on POSIX any payload past `ARGV_SPILL_THRESHOLD_BYTES` (96 KB, ~35 KB of headroom) goes to a temp file. Load-bearing details: **measure `Buffer.byteLength`, never `.length`** — a journal of em dashes or CJK is up to 3x its character count in UTF-8, and a char-based threshold would leave a 270 KB argv inline and reproduce the bug exactly; **spill early rather than snugly**, since an over-eager spill costs one small file write and one read in the child while an under-eager one takes the persona off the air entirely; and **claude is the only harness that needed this** — pi already spills unconditionally, codex sends everything on stdin, and claude's conversation is on stdin too, so `--system-prompt` is the single argv element at risk and is what gets sized. The second half of the same bug is in `turn/fallback.rs`: the spawn itself **fails** with E2BIG/ENOENT/EACCES rather than yielding an error chunk, and an uncaught throw propagated straight out of `runWithFallback`, so the chain never advanced and one unspawnable primary silently disabled every fallback behind it — the log read `trying harness claude attempt 1 of 2` and then nothing. The `for await` over `harness.invoke()` is wrapped: a throw becomes the recoverable failure the loop already knows how to handle (cool off, alert, fall through), and on the last harness it becomes an error chunk plus a `noteExhausted`, never a rejected iterator. `describeInvokeThrow` glosses E2BIG with the real limit, because the raw message "argument list too long" sends an operator to `getconf ARG_MAX` and a dead end. Treat any harness adapter as able to throw; the chain's job is to survive it. Finally, **the spill is an optimisation, never a precondition**: it touches a filesystem, and a filesystem can refuse (full disk, read-only mount, drifted perms on the persona dir), so `turn/claude.rs` wraps the `createHarnessTempDir` / `file()` pair in its own `try` and degrades to the inline `--system-prompt` with a `log.warn` rather than letting the failure leave `invoke()`. That degraded path is honest and bounded — on POSIX anything in the 96 KB-128 KB band still spawns fine inline, and above it (or on Windows, where the whole command line is the budget) the spawn fails as a NORMAL harness error the chain can act on. A partially-created temp dir is cleaned up on that path rather than leaked. The rule this instantiates is the general one: on a headless box nobody is watching, so a best-effort convenience must never be able to take the daemon off the air. **Spilled payloads land under `<personaDir>/tmp`, never the shared system `/tmp`** (issue #365) — a system prompt carries that persona's memory, drawers and conversation, so all three production callers (`turn/orchestrator.rs`, `turn/threat_judge.rs`, `turn/durable_facts.rs`) resolve a persona-scoped `tmpBaseDir`; the judge and the extractor derive it from the same `cwd` they already floor at `homedir()`, so even the degenerate no-persona-dir case stays in a directory owned by the running user. `createHarnessTempDir`'s `os.tmpdir()` fallback survives for tests only and now `log.warn`s when taken, because a production spill landing there is a plumbing regression rather than a configuration choice.

<a id="inv-31"></a>
### 31. There is ONE harness detector, and a persisted bin is a CACHE that must be platform-checked (issue #450).

`resolveHarnessAvailability()` (`app/engine/src/config/harness_availability.rs`) is the single resolver: absolute path with `PATHEXT` suffixes, then `PATH`, then the `harnessSearchPath()` sweep (`%APPDATA%\npm`, `~/.bun/bin`, nvm/fnm node dirs), then an absolute -> bare-name retry for a stale configured path. `checkConfiguredHarnesses`, `detectAvailability` (`app/engine/src/harness_cli.rs`) and the engine's `engine.harnesses.detect()` (`app/engine/src/engine_harnesses.rs`) all go through it, and nothing may reintroduce a second one. On macOS the sweep also covers `/opt/homebrew/bin` and `/usr/local/bin`, because a Finder/Dock-launched app inherits launchd's PATH and would otherwise report Homebrew installs NOT FOUND; that is part of the sweep's contract, not an engine special case. The bug this closes: the `phantombot harness` wizard and `init` called a bare `whichBinary()` on the configured bin, skipping the sweep AND the retry, so `doctor`/`run` resolved claude while the wizard reported NOT FOUND on the same config — **the wizard must never be a weaker detector than the daemon it configures**, because it is the tool an operator reaches for precisely when detection is already suspect, and a false NOT FOUND there sends them to reinstall a harness that was working. Separately, `loadConfig` reads `state.harness_bins.<id>` AHEAD of the bare-name default, and `state.json` lives in the DATA DIR, not beside `config.toml` — so a once-resolved absolute path survives editing or deleting the config file entirely and there is no obvious knob that clears it. A path written by a WSL/Git-Bash run and read back natively on Windows is the live case: `path.win32.isAbsolute("/bin/claude")` is `true`, so it looks well-formed, never resolves, and reads to the user exactly like a bad hardcoded default — which is why #450 was reported against `config/load.rs` where the default is in fact already the correct bare `"claude"`. `usablePersistedBin` (`app/engine/src/config/harness_bin_path.rs`) therefore drops a persisted value whose path FLAVOUR cannot belong to this platform (POSIX-rooted on win32; drive-letter or UNC on POSIX) so the chain falls through to the default the sweep can find. Two properties to keep: it is a **pure string test, never a filesystem check** — a well-formed path that merely does not exist right now is KEPT, because reporting a missing install against the configured path is the honest diagnostic and silently rewriting it would hide an uninstalled harness; and it is applied at the READ in `loadConfig`, not at the write in `saveHarnessBins`, so an already-poisoned `state.json` on a live box is neutralised without a migration. Documented in `docs/operations/harness-detection.md`; if you change the precedence chain or the sweep, update it.

<a id="inv-33"></a>
### 33. A turn wedged mid-flight is RESUMED with context, not dropped — and the trade that buys is stated, not hidden (issue #459).

`turn/resume.rs` + the attempt loop in `turn/fallback.rs`: when a harness is killed by the IDLE watchdog *after* it had already streamed output, the orchestrator respawns that same harness ONCE, in the same chain slot, handing it a preamble built from the killed attempt's chunk log — the narration the user can already see, plus the `progress` titles of the tool calls that were in flight. Before this, that case had no recovery path anywhere: pi's coder ladder is gated on `!producedOutput` precisely so it never replays a side effect, and a single-entry chain (`chain = ["pi"]`, how every pi-only persona is configured) has no next harness, so the turn was dropped and the user got an apology bubble. Six such kills on one persona in a week. Load-bearing, each with a failure mode if "tidied": **the branch keys on the STRUCTURED `killCause` on the error chunk, never on the message text** — `killCauseToErrorChunk` sets it for all five causes and there is a test pinning each, because recovering the distinction by matching on the prose is one rename away from silently disabling the whole feature. **Only `idle` qualifies.** A hard-cap `timeout` is the one timer that must stay final (resuming it multiplies a 60-minute cap), `startup` means no output at all and the ordinary fall-through already covers it more cheaply, `aborted` is `/stop`, `policy` is a tripwire. **Only after output.** With nothing produced there is nothing to resume WITH, and the plain chain is both safer and faster. **One resume per harness per turn** (`MAX_RESUME_ATTEMPTS`): a second wedge is not transient and each attempt costs a full idle window of the user's patience. **The preamble must not claim the tool failed.** The stall may have happened AFTER a tool completed perfectly; the honest — and the only safe — instruction is that each call *may or may not have applied* and current state must be VERIFIED before anything is redone. Weaken that wording into "retry the call" and this becomes the blind replay it was designed to avoid. **The resume is preferred over falling through even when a next harness exists**, because the harness that was making progress holds the context a cold hand-off to a different model does not. **No config flag, deliberately** (Andrew, 2026-08-27): an opt-in fix for a user-visible failure is a fix nobody gets, and the guarantee being traded away ("never silently replay a side effect") is replaced by a better one ("never silently drop a turn") — with *silently* doing the work, since the recovery attempt is told exactly what is uncertain. The chunk log is per ATTEMPT, not per harness slot, or a second wedge would describe the first one's calls. **Only a structured `chunk.tool` counts as a started tool call** — the chunk contract allows bare `progress` for diagnostics and liveness lines, and letting one satisfy the output predicate would both steal the turn from the cheaper no-output fall-through and tell the model that a version warning may or may not have applied. **A resumed slot's terminal `done.finalText` is STITCHED across both attempts**, because that field is contracted to be the sum of the slot's text chunks: `runTurn` persists it, voice and other non-streaming channels deliver only it, and the Telegram/PhantomChat transports diff it against what they already sent to compute the remaining suffix — forwarding the recovery attempt's own `finalText` would drop the pre-kill text from history and from voice, and make the transports resend the tail. Tests: `app/engine/src/turn/resume.rs`.

<a id="inv-44"></a>
### 44. Two Pi providers are two harness INSTANCES, never one shared Pi config.

Brain and `phantombot harness` encode Pi-to-Pi failover as `pi-primary -> pi-fallback`, backed by `[harnesses.instances.<id>]`. Each instance owns routing and a distinct persona-vault API-key name, and its full instance id must survive into `Harness.id`: cooldown, alert incidents, status/model reporting, probing, and fallback decisions key on that id. Collapsing either instance back to bare `pi` couples provider failures and credentials. Existing bare `pi`, `[harnesses.pi.routing]`, and `PHANTOMBOT_PI_API_KEY` are the backward-compatible default instance and must keep working unchanged.

<a id="inv-48"></a>
### 48. `recoverable` on an orchestrator error chunk describes what the ORCHESTRATOR may do, NOT whether the user was spared — never filter on it at a channel.

`runWithFallback` consumes the recoverable errors it can fall through from, so the only error chunks that reach a channel are terminal or chain-exhausted: both mean no reply. `chatSession` used to drop them, which turned a dead harness into a blank bubble with no error anywhere. Every error chunk now surfaces, and a turn that produced no text renders `(no reply)` in BOTH the TUI and `--no-tui` — an empty bubble is never a valid render.

<a id="inv-56"></a>
### 56. The native harness is this program's OWN engine; everything else about pi is the host's business.

Harness ids: `native` (`app/engine/src/native/`, driven by `[harnesses.pi.routing]`; it answers in pi's wording, so a prompt written for the earlier embedded pi keeps working), `pi-host` (the host's own `pi`, passed no `--provider`/`--model`/`--api-key` — configured by its owner like claude and codex), `claude`, `codex`. Load-bearing, each with the failure it prevents: **native ALWAYS uses the embedded engine, even when a host pi exists** — the routing schema is tied to the version we ship and test, and a different host pi breaks it silently. **Attribution (`Phantomyard's Phantombot`, `https://phantombot.bot`) is sent by native only**, never by a host harness. **A host pi is spawned with `PHANTOMBOT_PI_COMMAND` blanked**, so its extension's delegates use the host's own pi. **The per-turn API key never travels on argv — it is relayed via the provider's NATIVE env var, and the native store is stripped so env is the ONLY source (#602, PR #606)**: `/proc/<pid>/cmdline` is world-readable (0444) while `environ` is 0400 owner-only, so `--api-key` would publish the key to every local user for the process's lifetime. Pi prefers a STORED credential over env vars, and the native agent dir is PER-PERSONA (one per persona under `personas/<persona>/agent`, `app/engine/src/turn/native_agent_dir.rs`) — a left-behind api_key entry would decide THIS persona's key (wrong account billed silently after a vault rotation). So each relayed turn removes the provider's api_key entry from that persona's OWN native `auth.json` before spawn (`removePiApiKey`, which requires an `agentDir` target — the host's `~/.pi` is never deletable), and persona-scoping is what makes the strip safe on a multi-persona host: a sibling's tier-2 fallback or oauth login lives in the sibling's own store and is unreachable (PR #606 round-4). The strip is FAIL-CLOSED (PR #606 re-review): Pi resolves ANY stored credential — api_key AND an oauth login — ahead of env vars, so a strip failure or a surviving oauth entry ABORTS the relayed turn with a loud error BEFORE spawn (nothing authenticates as the wrong key) rather than warn-and-spawn; tier-2 no-key turns are untouched. A persona's first scoped use absorbs the LEGACY shared dir (`<root>/agent`) — auth.json OAUTH-FILTERED (api_key entries only: the shared file has no persona attribution, and one operator's interactive login must not become every persona's stored fallback or a fail-closed abort on their first relayed turn — the operator who logged in re-runs Configure→Brain once) plus the local-config files pi resolves `useLocalConfig` turns from (settings.json, models.json, models-store.json — verbatim, or a pre-upgrade local-config persona keeps its credential but silently loses its model choice), so pre-scoping upgrades keep tier-2 fallbacks working. The absorb is gated on an explicit SENTINEL (`personas/<persona>/agent/.legacy-absorbed`, LEGACY_ABSORBED_MARKER), never on the store file's existence (issue #609, PR #610): a strip that empties the store leaves `{}` on disk, and file-existence-as-marker would block the legacy re-absorb forever. A real strip therefore deletes the sentinel BEFORE committing the stripped store — a crash or unlink failure in between must leave the OLD store intact (re-absorbable), never a thinned store behind an intact marker reporting `ok: true` — and any unlink error other than ENOENT (no marker: never absorbed / already stripped / ephemeral dir, the normal case) aborts the strip fail-closed before the rewrite. The next tier-2 ensure then re-absorbs at PROVIDER level: missing legacy providers merge back in, wizard/persona-owned entries are never clobbered, so even a PARTIAL strip heals. The legacy dir is STRICTLY a read-only migration source (plus the agent dir for a bare persona-less NON-relayed `__pi` hand-run): a persona-less RELAYED turn (threat judge, durable-fact extraction) carries its key in env and needs no store, so it runs on a per-turn EPHEMERAL agent dir under the turn's temp dir — the strip never reaches the legacy file and a legacy oauth entry can never abort a judge/extraction turn. The wizard re-writes the entry transiently for its own `--list-models` runs, and only a provider missing from `PI_PROVIDER_CATALOG` (live-only) keeps the legacy argv flag, with a logged warning. The managed capability-routing extension stays stamped ONCE at the host level and is handed to each persona child explicitly via pi's `--extension` flag — the persona-scoped agent dir carries only its own auth, never a copy of the stamp. A delegate child inherits the same relayed env, never key argv. **The menus detect LIVE**: native always offered, host harnesses only when their binary resolves, nothing is ever installed (the Pi installer is gone). **native is never persisted to `state.json harness_bins`** (its path is this binary, which moves on update); pi-host persists under `pi`. **A legacy `pi` has ONE decision (`config/harness_reconcile.rs`) with two callers**: `loadConfig` maps it in memory with host-pi presence UNKNOWN (routing → native, else pi-host — the pre-upgrade meaning), and `doctor` (repair on; also the daemon's startup doctor) writes it with a live probe (routing-less + no host pi → native), backing up `config.toml` first. A claude-/codex-only config is a normal state: zero changes, zero output, file untouched, native never injected. The second run is byte-identical. Rollback to a pre-native binary is accepted as unsupported (older binaries skip unknown ids), so the migration must be right, not reversible. Tests: `app/engine/src/config/harness_reconcile.rs`, `app/engine/src/turn/pi_native.rs`, `app/engine/src/native/image.rs`, `app/engine/src/config/load.rs`, `app/engine/src/turn/pi.rs` (native vs pi-host), `app/engine/src/harness_cli.rs`, `app/engine/src/tui/brain_flow.rs`, `app/engine/src/tui/brain_onboarding.rs`. **On win32 the agent dir is also seeded with `defaultTools` so the model has a shell it can actually run (issue #614).** Pi's `powershell` tool is OPT-IN — pi's built-in default set is `read, bash, edit, write`, and `getShellConfig()` on win32 resolves bash from `%ProgramFiles%\Git\bin\bash.exe`, the x86 variant, then `bash.exe` on PATH — so on a Windows box without Git Bash EVERY command failed with "No bash shell found" and `getPowerShellConfig()` (pwsh.exe ?? powershell.exe) was unreachable in the same bundle. `ensureWindowsShellTools` (`app/engine/src/turn/native_agent_dir.rs`) writes pi's defaults PLUS `powershell` into the dir's `settings.json` — both shells, so a box WITH Git Bash keeps the behaviour existing prompts assume. It runs AFTER the legacy absorb (the absorb may have just inherited a settings.json — seeding first would write a list the absorb then refuses to clobber, losing the operator's model choice), and REFUSES an unparseable or non-object file rather than clobbering it; ephemeral relayed-turn dirs get it too. **ONLY AN ABSENT `defaultTools` IS SEEDED — a present key is authoritative whatever its shape and is never written (PR #615 round 1, Kai blocking + Lena concurring).** The earlier version appended `powershell` to any array, which re-armed a model-callable shell on exactly the configurations that exist to remove one: pi's `docs/settings.md` documents `defaultTools: []` as "no built-in tools while preserving extension and SDK custom tools", and a list like `["read"]` omits every shell on purpose. A present-but-non-array value (a string, `null`) is refused too, not replaced with our list — same refuse-don't-clobber rule as the auth absorb. The accepted cost is that an operator who hand-writes a tool list on Windows does not get `powershell` for free; that fails CLOSED, and a tool list is the one file where a silent superset is a security regression rather than a convenience. Deliberately NOT pi's `--tools` flag: that is a strict allowlist over ALL tools and would disable the managed capability-routing extension's tools. Test: `app/engine/src/turn/native_agent_dir.rs` (issue #614 block, proven by removing both call sites — 7 failures — and the present-key rule by restoring the append branch — 5 failures).

PR #840 adds the headless catalogue refresh. Pi runs `--print --mode json
--offline` and only refreshes in interactive/RPC mode or on `update --models`,
so a daemon-only host stayed on the catalogue bundled into the binary.
`refreshPiModelsIfStale` (`turn/pi_native.rs`), called per persona from
`phantombot heartbeat`, is the fix. Load-bearing, each with the failure it
prevents: **the child is AWAITED, never detached** — the heartbeat is a systemd
`Type=oneshot` (KillMode=control-group), so a detached child is SIGKILLed when
heartbeat exits; the bound is `PI_MODELS_REFRESH_TIMEOUT_MS` (120 s, SIGKILL),
safe because a oneshot's start timeout is infinite. **The clock is the marker
`agent/.phantombot-models-refresh`, and once it exists it is the ONLY clock** —
pi persists each provider that succeeds even when another fails, so gating on
`models-store.json`'s mtime let a partial success push a failed provider's
retry out 4 h; the store mtime only stands in before the first attempt. The
marker is set to now BEFORE the spawn (a write failure means no spawn, never one
child per heartbeat); success leaves it (next refresh in 4 h,
`PI_MODELS_REFRESH_INTERVAL_MS`), any failure backdates it so the retry is due
in 1 h (`PI_MODELS_REFRESH_RETRY_MS`). **The child starts from
`embeddedPiChildEnv`, so a compiled binary passes `PI_PACKAGE_DIR`** — without it
pi reports VERSION 0.0.0, pi.dev answers 404 "no compatible catalog", and the
refresh only re-filters the bundled list. **A hand-run `phantombot __pi` with no
`PI_PACKAGE_DIR` re-execs itself with it set** (`reexecEmbeddedPi`, stdio
inherited, exit code passed through, SIGTERM/SIGHUP forwarded, SIGINT left to
the child): setting it in-process is too late, because the static import graph
(`native/tools.rs`) has already loaded pi's `config.js`, which froze
VERSION at 0.0.0. Only a COMPILED binary shows it (`__pi --version`). **It skips, never creates, a missing
agent dir** (creating it would skip the legacy absorb on first use). Opt-outs:
`PHANTOMBOT_PI_MODELS_SYNC_OFF`, `PI_OFFLINE`. Tests:
`app/engine/src/turn/pi_native.rs`,
`app/engine/src/heartbeat_cli.rs`.

Issue #674 adds one qualification to the managed-extension handoff above. A
persona-less local-config child is rooted at the host-level agent dir, so Pi
auto-discovers its `agent/extensions/capability-routing` stamp. Phantombot must
omit the matching `--extension` there or Pi loads the tool twice and aborts on
the duplicate `look_at_image` registration. Decide from the final
`PI_CODING_AGENT_DIR`, not merely persona presence: relayed persona-less turns
use an ephemeral isolated dir and still need the explicit flag.

<a id="inv-59"></a>
### 59. A failed-over harness dies with its stream, and heartbeats are not progress.

Two failures from one 2026-09-16 turn. (a) claude emitted a recoverable, non-terminal `server_error`; `runWithFallback` `break`s to the next harness, which returns the adapter generator, but `runHarnessProcess`'s `finally` only disposed timers and cancelled the reader, so claude ran 78s more and applied a Home Assistant change while native applied the same prompt in parallel. The `finally` now AWAITS `KillCoordinator.abandon()` (cause `abandoned`) whenever stdout did NOT reach EOF and no policy tripwire already killed it; a normally-finished process is never touched. Abandonment SIGKILLs the group with no grace and resolves only once the process has exited, so the next harness cannot start while the old one lives: a fire-and-forget SIGTERM with a 5s grace let a TERM-trapping primary run its side effect after the fallback had started (review of #572). Probe a killed child via `proc.exited`, never `exitCode` (null for a signalled process). (b) native then went silent for 40 minutes with neither the 5-min idle nor the 20-min tool timer firing, because `touch()` ignored its activity class and every `"model"` heartbeat re-armed the full idle window. `"model"` activity now extends the idle deadline only to `lastProductiveAt + thinkingTimeoutMs` (default `DEFAULT_THINKING_TIMEOUT_MS` = 600s, `harness_thinking_timeout_s`), never shortens an armed deadline, and productive output or a finished tool restarts the budget. **A non-empty REASONING delta is productive, not liveness (2026-11-03).** Every adapter classifies it that way (pi `thinking_delta`, claude `thinking_delta`, codex `reasoning` item) while the emitted chunk stays a payload-less heartbeat, so a model that reasons for longer than the budget re-arms the full idle window and is never killed mid-thought; the budget keeps guarding what it was added for — payload-less heartbeats and nameless `toolcall_*` noise (issue #641). The alternative (deleting the default) lets a wedged harness sit on "Thinking..." until the hard cap, so it is not the fix; `app/engine/src/turn/runner.rs` pins both directions end to end through `runHarnessProcess`. The public contract is therefore `max(idle, thinking)` after the last productive output: the idle window is a floor. EVERY config-backed request builder (engine, PhantomChat turns AND reactions, ask, tick, ACP, TUI, durable facts, the PhantomChat greeting) passes `thinkingTimeoutMs` next to `toolTimeoutMs`; `app/guards/tests/engine_rules.rs` scans `src/` and fails when a builder forwards `harnessIdleTimeoutMs` without it, so the setting cannot depend on which entry point started the turn. Also: aborted turns persist through ONE helper, `turn/interrupted.rs` (`persistInterruptedTurn` + `abortReasonString`), on EVERY interactive surface: Telegram, PhantomChat, the TUI (`tui/chat_session.rs`) and the ACP editor bridge (`acp_turn_bridge.rs`, so every editor connector). It keeps streamed text ahead of `[interrupted before reply]`, skips `/reset`, and never writes a turn that already reported `done`. Abort reasons are uniform: `/stop`, TUI `^c` and ACP `session/cancel` are `"stop"`; a new prompt mid-turn is `"interrupt"`. The TUI follows the same "type to interrupt" design as the other channels: a prompt sent while a turn runs aborts it and is sent once the old turn has unwound (a prompt superseded while waiting is dropped, like the backlog flush), and the input box stays live during a turn. Tests: `app/engine/src/turn/fallback.rs` (real subprocess through `runWithFallback`; side-effect file must not appear), `app/engine/src/turn/interrupted.rs`, `app/engine/src/channels/daemon_phantomchat_live.rs` (/stop persists), `app/engine/src/channels/telegram_bot.rs`, `app/engine/src/tui/chat.rs` (session persistence + screen interrupt/stop reasons), `app/engine/src/acp_server.rs` (cancel persists); all proven by mutation. **A pi `assistantMessageEvent toolcall_*`/`tool_use_*` record is `'model'`, NEVER `'tool'` (issue #641)** — it is the model COMPOSING a tool call inside its message, not executing one; pi signals execution with the top-level `tool_execution_start`/`_update`, which stay `'tool'` AND open a per-tool timer via `piToolBoundary`. The stream-side records never drive a `toolStart`, so classifying them `'tool'` handed every delta a FULL unbounded idle reset with no cap covering it — that is how a stalled GLM turn emitting nameless toolcall noise outran the 600s ceiling (873s observed). The fix-1 trip stays "no activity of any kind for `idleTimeoutMs`": true silence already trips at the idle window, and heartbeats/toolcall noise only buy the thinking budget — a genuinely working tool run (Kai's hour-long turns) keeps its full resets and is untouched. Named toolcall records are still `'model'` too: until `tool_execution_start` fires the model is only planning, and the next execution event restores the full reset. Claude/codex need no equivalent change — their `'tool'` classifications are always paired with a real boundary id. Tests: `app/engine/src/turn/pi.rs` (classification), `app/engine/src/turn/runner.rs` (thinking-budget cap, legacy no-budget guard, in-tool immunity).

<a id="inv-61"></a>
### 61. A harness crash may fail a turn; it may not erase the request or its evidence (issue #571).

`runTurn` applies `DEFAULT_HISTORY_MAX_BYTES` (128 KiB UTF-8) after the 30-row query and before prompt-cache preparation, keeping the newest whole stored messages and logging the loaded/included bytes with the registry turn id. Do not move this into Pi: every harness receives the same bounded canonical history, while system prompt, current message, retrieval and cache epochs keep their own budgets. When the terminal chain result is an error, the orchestrator atomically appends the user message plus an assistant recovery marker telling the next turn to verify side effects before retrying; operator aborts and host shutdowns are excluded because the channel interruption path owns those. `runHarnessProcess` stamps natural failures with structured `exitCode`/`signalCode`; the outer `runTurn` wrapper writes status, safe error, exit/signal and the already-redacted 20-line stderr tail into the existing turn-registry JSON retained for two hours. `pi-host` may set `[harnesses.pi] max_old_space_mb` (or per-instance) / `PHANTOMBOT_PI_MAX_OLD_SPACE_MB`; the child env appends the explicit max-old-space cap so Node's last-flag-wins behavior overrides inherited values without reparsing or damaging other `NODE_OPTIONS`. Never derive or auto-raise it from RAM: on small hosts that silently trades a V8 abort for system-wide swap/OOM pressure. Daemon startup probes host Node only when `pi-host` has no explicit cap and warns below `EXPECTED_PI_HEAP_MB` (2048); the native harness is part of this program and is not probed. Tests: `app/engine/src/turn/orchestrator.rs`, `app/engine/src/registry.rs`, `app/engine/src/turn/runner.rs`, `app/engine/src/turn/pi.rs`, `app/engine/src/run_cli.rs`.

<a id="inv-66"></a>
### 66. The hard cap is a backstop, not the deadline — and outage alerts speak for the persona that died (issues #639, #638).

Two halves of the 2026-10-01 kw-phantombot incident: kai's codex primary was quota-dead, pi-native served a legitimate 502-tool-call hour of work, and the 3600s hard cap killed it mid-flight — with the resulting 🚨 notification emitted from the DEFAULT persona's channels, and no stderr anywhere to say why codex had failed. **(a) Soft deadline + nudge (`turn/orchestrator.rs`).** At `harness_soft_timeout_s` (default 3000s; only armed when strictly below the hard cap — short-cap turns like recovery replies, probes and the threat judge are auto-disabled, so no caller needed touching) the kill coordinator SIGTERMs the process group with a NEW kill cause `"soft"`, and `runTurnBody` starts a NEW pass: same chain, fresh hard budget, the nudge as the user message, and the interrupted pair(s) appended to the request's `epochTurns` (original user message → partial streamed text + `INTERRUPTED_MARKER`) so the fresh process knows what was asked and how far the reply got. The pairs are APPEND-ONLY onto the epoch turns — that keeps a prepared prompt-cache prefix valid and lands them after history and before the current message, which is exactly the slot the render order gives them; do not flatten them into `history`. The nudge pass's `done.finalText` is stitched onto the earlier passes' text — on the internal `finalText` AND on the yielded chunk, because consumers take the reply from `done.finalText` and the transports diff it against what they streamed (unstitched = pass 1's delivered text vanishes from history and voice; caught in test). Passes are bounded by `harness_nudge_cap` (default 2); after exhaustion the soft deadline is disarmed and the hard cap kills for real. A soft kill is NOT a harness failure: `runWithFallback` returns it without a cooldown bump, an alerter incident or a fall-through, and `runTurnBody` swallows the chunk so a chat channel never sees an error bubble over a reply that is still coming. The persistent turn pair stays ONE pair (original user → full stitched reply); the nudge is runtime bookkeeping, not conversation history. **(b) Attribution + evidence (`turn/alert.rs`, `turn/fallback.rs`, `turn/harness_failure_log.rs`).** `AlertSender` takes the originating persona (`req.persona`); `run_cli.rs` routes `runNotify` through THAT persona's bot/phantomchat identity, falling back to the daemon default only when the turn had none. Every failure the orchestrator records (recoverable fall-through, terminal, throw, empty reply) also flows through `onHarnessFailure` into `<agentDir>/harness-failures/<date>.jsonl` — bounded (last 20 stderr lines × 400 chars), redacted upstream, best-effort (a broken sink latches off rather than breaking a failing turn) — because a mid-chain failure a fallback absorbed previously left NO evidence: the turn registry only records the terminal error's tail, and the alerter kept counts. The exhausted alert gains a one-line excerpt from the chain's FIRST failure, so "native timed out" can also say "codex: You've hit your usage limit" without SSH. Tests: `app/engine/src/turn/orchestrator.rs` (soft deadline block), `app/engine/src/turn/runner.rs`, `app/engine/src/turn/fallback.rs`, `app/engine/src/turn/alert.rs`, `app/engine/src/turn/harness_failure_log.rs`, `app/engine/src/config/load.rs`.

<a id="inv-74"></a>
### 74. Tool watchdog (issue #552): tool execution is a parser-owned lifecycle, not an idle activity hint.

`runHarnessProcess` receives stable tool start/end IDs from every adapter and
`KillCoordinator` suspends model-idle watching while any ID remains in flight.
Each tool has its own `harness_tool_timeout_s` cap (default 1200s, clamped to
the hard turn cap); the final matching end restarts idle from zero, and every
terminal path clears the set. Tool-cap kills never fall through to another
harness. Claude pairs `tool_use.id` with `tool_result.tool_use_id`, Pi pairs
`tool_execution_start`/`tool_execution_end` by `toolCallId`, and Codex pairs
tool `item.started`/`item.completed` by `item.id`; anonymous names and progress
text are not identifiers because parallel calls make them ambiguous.

<a id="inv-79"></a>
### 79. A bring-your-own-endpoint provider is a `models.json` ENTRY phantombot owns — never a vendor entry, never a guess (issue #694).

Pi resolves every catalogue provider's endpoint itself; the two providers added
for self-hosters (`openai-compatible`) and PhantomOps users (`phantomops`) have
no such entry, so `config/pi_custom_provider.rs` writes one into the child's agent
dir (`providers.<id>` with `baseUrl`, `api: "openai-completions"`, `apiKey` and
`models`). Load-bearing, each with the failure it prevents: **the key is a
`$VAR` reference, never a value** — the per-turn relay stays on the existing
`PI_PROVIDER_CATALOG` env-var contract (#602), so a credential never reaches a
world-readable agent dir; **an unauthenticated endpoint gets a literal
placeholder, not an unresolvable reference** — verified against pi 1.0.4 and
re-verified at the 1.4.0 pin on 2026-10-30 (pi 1.4.0's bundled CLI still prints
`1.0.4` for `--version`, an upstream artifact — never pin an assertion to that
output): a provider whose `apiKey` cannot be resolved is not merely
unauthenticated, it is INVISIBLE (`pi --list-models` omits it and the turn
dies with "Use /login to log into a provider"), which is why "no key" is spelled `no-key-required`; **the
merge REFUSES an unparseable or non-object document instead of clobbering it** —
the agent dir is shared with whatever the operator or a host pi put there, and
`removeProviderEntry` deletes only phantombot's own id; **models are UNIONED,
never replaced** — the wizard seeds them from the live `/models` list and adds
the operator's picks, and the spawn-time refresh adds the configured
primary/vision/coder ids (passing none only worked when the wizard's entry was
already in that exact agent dir — a fresh dir produced an empty list and
`Unknown provider`, review, Kai), so no write can ever shrink the list under
the operator; **nothing is ever guessed** —
`openai-compatible` has no default endpoint (that is the whole point of the
provider), PhantomOps defaults to the gateway so its personal token is the only
input, and a base URL is normalised at the prompt (trailing slash, pasted
`/chat/completions` or `/models`) rather than at request time; **the entry is
re-asserted at SPAWN**, because a turn must not depend on a wizard write from an
upgrade ago, and it is written only when it has drifted (`entryMatches`);
**`base_url` is TOML-only and belongs to the provider** — `computeRoutingWrites`
drops it for a catalogue provider and `computeRoutingClears` erases it, so a
leftover endpoint can never read like a live setting; and `phantomops/auto`
stays FIRST in the picker (a product decision, restated in code so a server-side
reorder cannot silently demote the full phantom to a raw model). Tests:
`app/engine/src/config/pi_custom_provider.rs`, `app/engine/src/config/provider_model_catalog.rs`,
`app/engine/src/config/provider_key_probe.rs`, `app/engine/src/config/pi_routing.rs`,
`app/engine/src/harness_cli.rs`.

<a id="inv-80"></a>
### 80. PhantomOps asks for a token and a test — never a model selector (issue #696).

`phantomops/auto` runs the full phantom server-side and IS the reason the
provider exists, so a picker whose only meaningful answer is the preselected
default is friction, not choice. Both wizards (the interactive TUI flow and the
CLI `harness` wizard) check ONE predicate — `usesAutoRouting` in
`config/pi_custom_provider.rs` — and for PhantomOps skip the primary/vision/coder
pickers entirely, resolving every slot to `phantomops/auto` silently. The
operator path is: provider → personal token → test. The entry/routing
discipline of invariant 79 still applies on this path (endpoint persisted,
entry unioned and never shrunk, no credential on disk). A future provider that
wants the same treatment opts in there explicitly; `openai-compatible` never
does, because there a model choice is a real decision. Tests:
`app/engine/src/tui/brain_flow.rs`, `app/engine/src/harness_cli.rs`.

<a id="inv-91"></a>
### 91. Phantombot's capabilities are ONE tool catalog every harness drives — never a per-harness tool, never a shell-out (issue #820).

The typed `pbot_*` tools (`app/engine/src/pbot_tools.rs`) and the persona's registered MCP
servers form one `ToolCatalog` (`app/engine/src/pbot_catalog.rs`). claude and codex reach
it through `phantombot mcp proxy` (projected on EVERY foreground turn, registry
or not); the native harness reaches it through an inline extension of the
embedded pi (`app/engine/src/pbot_host.rs`), in the `__pi` process, with no server
hop. Four rules hold it together:

- **One action, two faces.** Each tool calls the same exported `run*` function
  its CLI command calls (`runMemoryCapture`, `runVaultSet`, `runTaskAdd`, …),
  which own every side effect of a write: the capture log the nudge and
  `doctor` count, index-on-write, the sandbox forward and its markdown
  fallback, the conversation key. A tool never spawns `phantombot` and never
  touches a store directly. Context (persona, conversation, tier) is passed in
  from the turn — the proxy child gets it as explicit `env` in the projected
  config, because an MCP client is not required to hand a stdio server its own
  environment (codex does not). Parity tests: `app/engine/src/pbot_tools.rs`.
- **One loading rule.** `EAGER_PBOT_TOOLS` (memory, vault) plus `pbot_tools`
  are in the first tool list on every harness; everything else loads via
  `pbot_tools describe` (proxy: `tools/list_changed`; pi: a late
  `registerTool`, which pi activates for the next model call). `pbot_memory`
  must stay eager: the memory reflex names it.
- **The prompt follows the spawn, not the turn.** The persona prompt is built
  once and shared by the fallback chain, so each harness runs
  `adaptRequestForPbotTools` on the spawn it makes: CLI sections become tool
  sections only when THAT spawn carries the tools; otherwise the prompt is
  byte-identical. No harness is told to use a route its prompt does not
  document.
- **Untrusted turns are unchanged.** Judge (`toolsMode "none"`), background
  (`mcpMode "none"`) and sandboxed (security session) spawns never get the
  catalog — the pi extension checks both its runtime-owned
  `PHANTOMBOT_PBOT_TOOLS` flag and the absence of a security session.
  Widening that is a separate, deliberate change.

`[vault] agent_env` (`agentSpawnEnv` in `vault/spawn_env.rs`) is the companion
credential rule: when set, a harness hands its agent child only those vault
names; the rest reach commands through `pbot_vault exec` / `phantombot vault
exec`, which strips every vault name from the command's env, adds back only
the requested ones and redacts their values from the output. A harness that
needs a secret for the spawn itself (pi's provider key) sets it AFTER the
filter. Tests: `app/engine/src/persona/prompt.rs`, `app/engine/src/mcp_proxy.rs`,
`app/engine/src/vault/mod.rs`, `app/engine/src/mcp_harness_config.rs`.
