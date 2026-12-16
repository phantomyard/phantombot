/**
 * The pi engine EMBEDDED in the phantombot binary — what the `native` harness
 * runs.
 *
 * Why embed: phantombot should always have a working brain out of the box. A
 * fresh host with no claude, codex or pi installed still gets a harness; it
 * only needs a provider key. The routing schema phantombot writes
 * (`[harnesses.pi.routing]`) is tied to the pi version we ship and test, so
 * native mode ALWAYS uses this engine, even when the host has its own pi. The
 * host's pi is a separate harness (`pi-host`) configured by its owner.
 *
 * Shape: pi is compiled INTO the binary and reached through a hidden
 * self-exec subcommand, `<phantombot> __pi <pi args>`. The harness still spawns
 * it as a SUBPROCESS, so crash isolation, the startup timer, the idle killer
 * and per-spawn env reload all work exactly as they do for a host pi.
 *
 * Three facts from the embedding spike (2026-09-13) shape this file:
 *   1. Import pi's UNBUNDLED `dist/` modules. Pi's `dist/bundle/cli.js` breaks
 *      extension loading inside a compiled binary (`Cannot find module jiti`).
 *      The package `exports` map does not expose `dist/`, so there are two
 *      resolution paths (`piDistModule`, `piThemeFiles`). COMPILED: literal
 *      relative paths into this checkout's node_modules, which the bundler
 *      inlines at build time. FROM SOURCE — `bun src/index.ts`, and phantombot
 *      installed as a DEPENDENCY, where the package manager hoists pi next to
 *      phantombot and a relative node_modules path does not exist — files are
 *      read from pi's real package root, located through its package.json
 *      (the one subpath pi's exports map still answers).
 *   2. A compiled pi needs `PI_PACKAGE_DIR` pointing at a directory holding its
 *      `package.json` and `theme/*.json`, or it dies at startup with
 *      `ENOENT theme/dark.json`. Those files are embedded here (JSON imports)
 *      and extracted to a version-stamped data dir. Only set it when running
 *      compiled: under `bun src/index.ts` pi resolves its real package dir and
 *      an override would point its theme lookup at the wrong layout.
 *   3. Attribution is an inline extension factory handed to pi's `main()`, not
 *      a file on disk. It is loaded ONLY here, so ONLY native mode reports as
 *      Phantomyard's Phantombot; host harnesses keep their default headers.
 */

import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { constants as osConstants } from "node:os";
import {
  existsSync,
  mkdirSync,
  readFileSync,
  renameSync,
  statSync,
  utimesSync,
  writeFileSync,
} from "node:fs";
import { dirname, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import {
  ENV_PI_AGENT_DIR,
  nativeAgentDir,
  nativeAgentEnv,
  resolveNativeDataHome,
} from "./nativeAgentDir.ts";
import { withPersonaEnv } from "./envBootstrap.ts";
import { phantombotSecurityExtension } from "../security/extension.ts";
import { type BodyGuardToolCallApi, phantombotBodyGuardExtension } from "./bodyPathGuard.ts";
import { phantombotPbotExtension } from "../pbot/piExtension.ts";
import { phantombotBashDescriptionExtension } from "./piBashDescription.ts";

/** Hidden argv[2] that turns the phantombot binary into the pi CLI. */
export const EMBEDDED_PI_SUBCOMMAND = "__pi";

/** The pi version compiled into this binary (pinned exactly in package.json). */
export const EMBEDDED_PI_VERSION: string = (piPackageJson() as { version: string }).version;

/**
 * Child-env var carrying the embedded pi invocation as a JSON argv array. The
 * capability-routing extension's delegate spawner (spawnPi.ts) reads it so a
 * `look_at_image` delegate re-enters THIS engine instead of looking for a
 * host `pi` on PATH (which a native-only host does not have).
 */
export const ENV_PHANTOMBOT_PI_COMMAND = "PHANTOMBOT_PI_COMMAND";

/** Native-mode attribution (decided 2026-09-13). */
export const PHANTOMBOT_APP_URL = "https://phantombot.bot";
export const PHANTOMBOT_APP_TITLE = "Phantomyard's Phantombot";

/**
 * Headers OpenRouter (and other OpenAI-compatible aggregators) read for app
 * attribution. `X-OpenRouter-Title` is OpenRouter's current name for the title
 * header; `X-Title` is the older one it still honours.
 */
export function attributionHeaders(): Record<string, string> {
  return {
    "HTTP-Referer": PHANTOMBOT_APP_URL,
    "X-OpenRouter-Title": PHANTOMBOT_APP_TITLE,
    "X-Title": PHANTOMBOT_APP_TITLE,
  };
}

/** The slice of pi's ExtensionAPI the attribution extension touches. */
export interface ProviderHeadersHookApi {
  on(
    event: "before_provider_headers",
    handler: (event: {
      headers?: Record<string, string | null | undefined>;
    }) => unknown,
  ): void;
}

/** Inline pi extension: stamp phantombot attribution on every provider call. */
export function phantombotAttributionExtension(pi: ProviderHeadersHookApi): void {
  pi.on("before_provider_headers", (event) => {
    const headers = event.headers ?? {};
    Object.assign(headers, attributionHeaders());
    return headers;
  });
}

/**
 * Are we running as a `bun build --compile` binary? Same test pi itself uses:
 * compiled module URLs live under `$bunfs` (POSIX) or `~BUN` (Windows).
 */
export function isCompiledBinary(moduleUrl: string = import.meta.url): boolean {
  return (
    moduleUrl.includes("$bunfs") ||
    moduleUrl.includes("~BUN") ||
    moduleUrl.includes("%7EBUN")
  );
}

/**
 * The argv prefix that starts the embedded pi. Compiled: the binary itself.
 * From source: the bun runtime re-running this checkout's entry point (so the
 * dev loop and `bun test` exercise the same self-exec path).
 */
export function embeddedPiCommand(
  opts: { execPath?: string; moduleUrl?: string; entry?: string } = {},
): string[] {
  const execPath = opts.execPath ?? process.execPath;
  if (isCompiledBinary(opts.moduleUrl)) return [execPath, EMBEDDED_PI_SUBCOMMAND];
  const entry = opts.entry ?? resolve(import.meta.dir, "..", "index.ts");
  return [execPath, entry, EMBEDDED_PI_SUBCOMMAND];
}

/**
 * The inline extensions the embedded pi runs with. Kept as a function so
 * tests pin that runEmbeddedPi registers them.
 */
export function embeddedPiExtensionFactories(): Array<(pi: never) => unknown> {
  return [
    phantombotAttributionExtension as never,
    phantombotSecurityExtension as never,
    // Always on, every turn (#718): refuses a `gh` call that would publish a
    // literal `@/path` body. See lib/bodyPathGuard.ts.
    ((pi: BodyGuardToolCallApi) => phantombotBodyGuardExtension(pi)) as never,
    // #820: the typed pbot_* tools + registered MCP servers, in-process.
    // Inert unless the harness set PHANTOMBOT_PBOT_TOOLS=1 for this spawn.
    phantombotPbotExtension as never,
    // pi's bash with an optional `description` field, so the activity bubble
    // shows the model's own step line on pi/native too. Off when sandboxed.
    phantombotBashDescriptionExtension as never,
  ];
}

/**
 * The argv prefix that re-enters THIS phantombot (no subcommand): the binary
 * itself when compiled, `bun <entry>` from source.
 */
export function phantombotSelfCommand(
  opts: { execPath?: string; moduleUrl?: string; entry?: string } = {},
): string[] {
  return embeddedPiCommand(opts).slice(0, -1);
}

/**
 * Pi's package.json. Compiled: the literal require is what makes the bundler
 * embed it. From source: read from pi's real package root.
 */
function piPackageJson(): unknown {
  if (isCompiledBinary()) {
    return require("../../node_modules/@earendil-works/pi-coding-agent/package.json");
  }
  return JSON.parse(readFileSync(join(piPackageRoot(), "package.json"), "utf8"));
}

/**
 * Pi's package root on disk. Only meaningful from source (a checkout or a
 * dependency install); a compiled binary has no such directory. Located
 * through pi's package.json — the one subpath its exports map answers.
 */
export function piPackageRoot(): string {
  return dirname(
    Bun.resolveSync("@earendil-works/pi-coding-agent/package.json", import.meta.dir),
  );
}

const PI_THEME_DIR = "dist/modes/interactive/theme";

/**
 * Pi's two theme files. Compiled: the literal requires are what makes the
 * bundler embed them. From source: read from pi's real package root.
 */
function piThemeFiles(): { dark: unknown; light: unknown } {
  if (isCompiledBinary()) {
    return {
      dark: require("../../node_modules/@earendil-works/pi-coding-agent/dist/modes/interactive/theme/dark.json"),
      light: require("../../node_modules/@earendil-works/pi-coding-agent/dist/modes/interactive/theme/light.json"),
    };
  }
  const dir = join(piPackageRoot(), PI_THEME_DIR);
  return {
    dark: JSON.parse(readFileSync(join(dir, "dark.json"), "utf8")),
    light: JSON.parse(readFileSync(join(dir, "light.json"), "utf8")),
  };
}

let assetFiles: Map<string, string> | undefined;

/**
 * The files a compiled pi needs under PI_PACKAGE_DIR (relative path → content).
 * Serialised the same way on both resolution paths, so the content — and the
 * hash in the extraction dir name — is identical wherever it was read from.
 */
export function embeddedPiAssetFiles(): Map<string, string> {
  if (!assetFiles) {
    const themes = piThemeFiles();
    assetFiles = new Map([
      ["package.json", JSON.stringify(piPackageJson(), null, 2) + "\n"],
      ["theme/dark.json", JSON.stringify(themes.dark, null, 2) + "\n"],
      ["theme/light.json", JSON.stringify(themes.light, null, 2) + "\n"],
    ]);
  }
  return new Map(assetFiles);
}

/** Short content hash of the asset set — part of the extraction dir name. */
export const EMBEDDED_PI_ASSETS_HASH: string = (() => {
  const h = createHash("sha256");
  for (const [rel, content] of [...embeddedPiAssetFiles()].sort(([a], [b]) =>
    a.localeCompare(b),
  )) {
    h.update(rel).update("\0").update(content).update("\0");
  }
  return h.digest("hex").slice(0, 12);
})();

/**
 * Where this binary's pi assets live. Version + hash in the name means an
 * upgrade extracts next to (never over) the files a still-running older
 * daemon's children are reading.
 */
export function embeddedPiPackageDir(dataHome: string): string {
  return join(
    dataHome,
    "phantombot",
    "embedded-pi",
    `${EMBEDDED_PI_VERSION}-${EMBEDDED_PI_ASSETS_HASH}`,
  );
}

export interface EmbeddedPiAssetsStatus {
  dir: string;
  /** Relative paths that are absent or differ from the embedded content. */
  drifted: string[];
}

/** Non-writing check (doctor). */
export function embeddedPiAssetsStatus(dir: string): EmbeddedPiAssetsStatus {
  const drifted: string[] = [];
  for (const [rel, content] of embeddedPiAssetFiles()) {
    const full = join(dir, rel);
    let current: string | undefined;
    try {
      current = existsSync(full) ? readFileSync(full, "utf8") : undefined;
    } catch {
      current = undefined;
    }
    if (current !== content) drifted.push(rel);
  }
  return { dir, drifted };
}

/**
 * Extract (or repair) the assets. Idempotent: only missing/different files are
 * written, each via temp file + rename so a concurrent reader never sees a
 * half-written theme. Synchronous so the `__pi` entry can call it before pi's
 * module graph loads. Returns the relative paths it wrote.
 */
export function ensureEmbeddedPiAssets(dir: string): { dir: string; wrote: string[] } {
  const { drifted } = embeddedPiAssetsStatus(dir);
  const files = embeddedPiAssetFiles();
  for (const rel of drifted) {
    const full = join(dir, rel);
    mkdirSync(dirname(full), { recursive: true });
    const tmp = `${full}.${process.pid}.tmp`;
    writeFileSync(tmp, files.get(rel)!, "utf8");
    renameSync(tmp, full);
  }
  return { dir, wrote: drifted };
}

/**
 * Child env for a native pi spawn: the package dir (compiled only) and the
 * self-exec command for delegates. `dataHome` is injected so this module never
 * imports config.ts (the `__pi` fast path must stay light).
 */
export function embeddedPiChildEnv(dataHome: string): Record<string, string> {
  const env: Record<string, string> = {
    [ENV_PHANTOMBOT_PI_COMMAND]: JSON.stringify(embeddedPiCommand()),
  };
  if (isCompiledBinary()) {
    env.PI_PACKAGE_DIR = ensureEmbeddedPiAssets(embeddedPiPackageDir(dataHome)).dir;
  }
  return env;
}

/**
 * Escape hatch that suppresses the settings-entry catalog refresh, so a
 * rendered Settings screen never spawns a network child in tests/CI.
 */
export const ENV_PI_MODELS_SYNC_OFF = "PHANTOMBOT_PI_MODELS_SYNC_OFF";

/**
 * Personas whose catalog refresh has been started in THIS process, keyed
 * `<resolved dataHome>\0persona`. Settings is mount/unmount, not a modal:
 * without this the operator paging in and out of the screen stacks concurrent
 * network children for the same persona.
 *
 * PERMANENT for the lifetime of the process — one spawn per persona per
 * process, full stop. A refresh that RUNS and fails (non-zero exit, hung
 * registry, dropped network) is NOT retried until the process restarts: do not
 * expire the mark on a timer, and do not clear it from an exit listener. A
 * retry-on-nonzero-exit re-creates the exact mount/unmount stampede this latch
 * exists to prevent, and does it in the one failure mode where it bites
 * hardest — an unreachable registry, where every half-zombie
 * `update --models` child multiplies. The only clear is a LAUNCH failure
 * (`error` event = ENOENT/EACCES, the child never started), handled below.
 *
 * Key on the RESOLVED data home (`resolveNativeDataHome`), never on the raw
 * `opts.dataHome`: an omitted value and the explicit default name one agent dir,
 * so keying on the option would give that one persona two marks.
 */
const piModelsSyncInFlight = new Set<string>();

/** The only part of a spawned child this helper touches. */
interface DetachedChild {
  on(event: "error", listener: () => void): unknown;
  unref(): unknown;
}

/**
 * Best-effort `__pi update --models` for the persona whose Settings screen is
 * open, so a model the engine learned about since launch is visible without
 * restarting phantombot. Not run at startup: the background refresh is the
 * heartbeat's throttled {@link refreshPiModelsIfStale}, which is what keeps a
 * headless daemon (no one ever opens Settings) off the frozen built-in catalog.
 *
 * Scoped to that persona's OWN agent dir — pi keeps the catalog per agent dir
 * and phantombot keeps one per persona, so an unscoped child would refresh
 * whatever persona the ambient environment happens to name.
 *
 * Never fatal: a synchronous throw, a launch failure, or nothing on PATH are
 * all swallowed. The `error` listener is REQUIRED — spawn reports ENOENT
 * asynchronously, and an unhandled `error` event would take the TUI down.
 *
 * Fires for the NEXT read, not this one: the spawn is detached and nothing
 * waits on it, so a model list already being fetched by the screen this visit
 * opened can still be the pre-refresh catalog. Blocking the screen to close
 * that window is the wrong trade — do not "fix" it that way.
 *
 * Child env comes from `withPersonaEnv`, the same helper every harness spawn
 * uses: it adds the engine-scope `XDG_*` roots plus the `PHANTOMBOT_ENGINE_SCOPE`
 * marker and drops host-location overrides, so a detached child in an embedding
 * app resolves that app's data home instead of the host's. It ALSO applies
 * `NON_INTERACTIVE_ENV` (`CI`, `DEBIAN_FRONTEND`, `GIT_TERMINAL_PROMPT`) — that
 * set is deliberate, a property of the helper, not something inherited from the
 * parent env by accident. Do not inline a second copy of it here the way the
 * bundled `spawnPi` extension is forced to (it cannot import the helper).
 *
 * @returns true when a refresh was spawned.
 */
export function syncPiModels(opts: {
  persona?: string;
  dataHome?: string;
  env?: NodeJS.ProcessEnv;
  spawnImpl?: SpawnImpl;
} = {}): boolean {
  const env = opts.env ?? process.env;
  const on = (v: string | undefined): boolean => !!v && !/^(0|false|no|off)$/i.test(v.trim());
  // Opted out by the caller/test, or pi is told to stay offline: a refresh could
  // only queue a request destined to fail.
  if (on(env[ENV_PI_MODELS_SYNC_OFF]) || on(env.PI_OFFLINE)) return false;
  const dataHome = resolveNativeDataHome(opts.dataHome);
  const key = `${dataHome}\0${opts.persona ?? ""}`;
  if (piModelsSyncInFlight.has(key)) return false;

  try {
    const agentDir = nativeAgentDir(dataHome, opts.persona);
    // Creating this dir is what makes a persona's first turn SKIP the legacy
    // absorb (absorbFileInto ignores existing targets), so on an upgraded host
    // a refresh-before-first-turn would silently strand the legacy catalog.
    // Let that persona's first real turn run ensureNativeAgentDir in its
    // intended order; a later Settings visit refreshes.
    if (opts.persona && !existsSync(agentDir) && existsSync(nativeAgentDir(dataHome))) {
      return false;
    }
    mkdirSync(agentDir, { recursive: true, mode: 0o700 });
    const child = spawnModelsRefresh(agentDir, dataHome, env, opts.persona, opts.spawnImpl);
    child.on("error", () => {
      // The child never STARTED (ENOENT/EACCES): clear the mark so a later
      // Settings visit retries instead of never refreshing again. This is the
      // ONLY clear — see the latch docstring; a child that ran and failed keeps
      // its mark until the process exits.
      piModelsSyncInFlight.delete(key);
    });
    child.unref();
    piModelsSyncInFlight.add(key);
    return true;
  } catch {
    // Best-effort: a failed catalog refresh is never fatal.
    return false;
  }
}

type SpawnImpl = (cmd: string, args: string[], opts: object) => DetachedChild;

/**
 * Spawn `__pi update --models` scoped to `agentDir`.
 *
 * Start from the ambient env (PATH/HOME must survive) and ADD the scope —
 * through the shared helper, not a raw copy, so the child resolves the same
 * roots as its parent (see the {@link syncPiModels} docstring). Callers MUST
 * attach an `error` listener to the returned child.
 *
 * `detached` is the Settings-screen mode (fire and forget from a long-lived
 * TUI). The heartbeat passes `false` and AWAITS the child instead: it runs as
 * a systemd oneshot with the default KillMode=control-group, so a detached
 * child left behind is killed the moment the heartbeat exits.
 */
function spawnModelsRefresh(
  agentDir: string,
  dataHome: string,
  env: NodeJS.ProcessEnv,
  persona: string | undefined,
  spawnImpl?: SpawnImpl,
  detached = true,
): DetachedChild {
  // The same base env a native turn gets (embeddedPiChildEnv), under the
  // ambient env. PI_PACKAGE_DIR is load-bearing here: a compiled pi reads its
  // package.json at MODULE LOAD, before runEmbeddedPi could set the dir, so
  // without it the child reports VERSION 0.0.0 — and pi.dev answers 404 "no
  // compatible model catalog" to 0.0.0, which pi treats as "nothing newer".
  // The refresh then only re-filters the bundled catalog and a new OpenRouter
  // model never appears (PR #840).
  const childEnv: Record<string, string> = { ...embeddedPiChildEnv(dataHome) };
  for (const [k, v] of Object.entries(env)) if (typeof v === "string") childEnv[k] = v;
  const scoped = withPersonaEnv(childEnv, persona);
  scoped[ENV_PI_AGENT_DIR] = agentDir;
  const cmd = embeddedPiCommand();
  return (spawnImpl ?? (spawn as unknown as SpawnImpl))(
    cmd[0]!,
    [...cmd.slice(1), "update", "--models"],
    { detached, stdio: "ignore", windowsHide: true, env: scoped },
  );
}

/** How stale a persona's model catalog may get before the heartbeat refreshes
 * it. Matches pi's own interactive-mode refresh interval (4 h). */
export const PI_MODELS_REFRESH_INTERVAL_MS = 4 * 60 * 60 * 1000;

/** After a FAILED refresh (non-zero exit, killed, timed out, never launched)
 * the next attempt is due this soon instead of a full interval. */
export const PI_MODELS_REFRESH_RETRY_MS = 60 * 60 * 1000;

/** Upper bound the heartbeat waits for one refresh before killing it. */
export const PI_MODELS_REFRESH_TIMEOUT_MS = 120_000;

/** Attempt marker in the agent dir. Its mtime records when the next refresh
 * becomes due, minus one interval: set to "now" when an attempt starts (so a
 * concurrent heartbeat doesn't stack a second child) and pulled back on
 * failure so the retry comes after {@link PI_MODELS_REFRESH_RETRY_MS}. */
export const PI_MODELS_REFRESH_MARKER = ".phantombot-models-refresh";

function mtimeMs(path: string): number {
  try {
    return statSync(path).mtimeMs;
  } catch {
    return 0;
  }
}

/** What one {@link refreshPiModelsIfStale} call did. */
export type PiModelsRefreshOutcome = "skipped" | "refreshed" | "failed";

/** The child surface the awaited refresh needs on top of {@link DetachedChild}. */
interface AwaitedChild extends DetachedChild {
  on(event: "error", listener: () => void): unknown;
  on(event: "exit", listener: (code: number | null, signal: string | null) => void): unknown;
  kill(signal?: string): unknown;
}

/**
 * Heartbeat-driven catalog refresh (the headless counterpart of
 * {@link syncPiModels}).
 *
 * Why it exists: phantombot runs pi as `--print --mode json --offline`, and pi
 * only refreshes its catalog in interactive/RPC mode or on an explicit
 * `update --models`. Without this, a daemon-only host (nobody ever opens the
 * TUI Settings screen) never writes `models-store.json`, so pi resolves models
 * from the catalog BUNDLED into this binary — a model OpenRouter added after
 * the release is invisible until the next phantombot update. `--offline` does
 * not stop pi READING a stored catalog, so one successful refresh is enough.
 *
 * Lifetime: the child is AWAITED, bounded by `timeoutMs` (killed on expiry).
 * Not detached — the heartbeat is a systemd oneshot (KillMode=control-group),
 * so a child outliving it is killed mid-download (PR #840 review).
 *
 * Throttle: the heartbeat fires every 30 min, but a refresh starts only when
 * the attempt marker is older than `intervalMs` (before the first attempt,
 * when there is no marker yet, `models-store.json`'s mtime stands in). The
 * store never overrides an existing marker: a partially successful refresh
 * still writes it.
 * The marker is set to now BEFORE the spawn; on success it stays (next refresh
 * one interval out), on any failure it is pulled back so the retry is due
 * after `retryMs` — an unreachable registry costs one bounded attempt per
 * `retryMs`, never one per heartbeat and never a silent 4 h gap. `update
 * --models` itself is unthrottled (it always forces a download).
 *
 * Skips, never creates: a persona with no agent dir has never run pi, and
 * creating it would make its first turn skip the legacy absorb (see
 * {@link syncPiModels}). Opt-outs are the same as syncPiModels:
 * `PHANTOMBOT_PI_MODELS_SYNC_OFF` and `PI_OFFLINE`. Never rejects.
 */
export async function refreshPiModelsIfStale(opts: {
  persona?: string;
  dataHome?: string;
  env?: NodeJS.ProcessEnv;
  now?: number;
  intervalMs?: number;
  retryMs?: number;
  timeoutMs?: number;
  spawnImpl?: SpawnImpl;
} = {}): Promise<PiModelsRefreshOutcome> {
  const env = opts.env ?? process.env;
  const on = (v: string | undefined): boolean => !!v && !/^(0|false|no|off)$/i.test(v.trim());
  if (on(env[ENV_PI_MODELS_SYNC_OFF]) || on(env.PI_OFFLINE)) return "skipped";
  let marker: string;
  let now: number;
  let interval: number;
  let child: AwaitedChild;
  try {
    const dataHome = resolveNativeDataHome(opts.dataHome);
    const agentDir = nativeAgentDir(dataHome, opts.persona);
    if (!existsSync(agentDir)) return "skipped";
    now = opts.now ?? Date.now();
    interval = opts.intervalMs ?? PI_MODELS_REFRESH_INTERVAL_MS;
    marker = join(agentDir, PI_MODELS_REFRESH_MARKER);
    // The marker, once it exists, is the ONLY clock. pi persists each provider
    // that succeeds even when another fails (pi-ai publishProviderModels), so a
    // failed attempt can still bump models-store.json; gating on max(store,
    // marker) would let that partial write override the backdated retry
    // marker and push the failed provider's retry out a full interval (PR #840
    // review). The store's mtime only counts before the first attempt here
    // (e.g. a store a TUI Settings sync wrote).
    const last = existsSync(marker) ? mtimeMs(marker) : mtimeMs(join(agentDir, "models-store.json"));
    if (now - last < interval) return "skipped";
    // Touch the marker FIRST: if this write fails, don't spawn, or every
    // heartbeat would start another child.
    if (!existsSync(marker)) writeFileSync(marker, "", { mode: 0o600 });
    const t = new Date(now);
    utimesSync(marker, t, t);
    child = spawnModelsRefresh(agentDir, dataHome, env, opts.persona, opts.spawnImpl, false) as AwaitedChild;
  } catch {
    return "skipped";
  }
  const timeoutMs = opts.timeoutMs ?? PI_MODELS_REFRESH_TIMEOUT_MS;
  const ok = await new Promise<boolean>((resolve) => {
    let done = false;
    const finish = (v: boolean) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      resolve(v);
    };
    const timer = setTimeout(() => {
      try {
        child.kill("SIGKILL");
      } catch {
        /* already gone */
      }
      finish(false);
    }, timeoutMs);
    // Launch failure (ENOENT/EACCES): nothing ran.
    child.on("error", () => finish(false));
    child.on("exit", (code) => finish(code === 0));
  });
  if (ok) return "refreshed";
  // Failed: make the next attempt due after retryMs, not a full interval.
  try {
    const retry = opts.retryMs ?? PI_MODELS_REFRESH_RETRY_MS;
    const due = new Date(now - interval + retry);
    utimesSync(marker, due, due);
  } catch {
    /* marker gone — next heartbeat sees no marker and retries; fine */
  }
  return "failed";
}

/**
 * Re-run `__pi <args>` as a child with PI_PACKAGE_DIR set before pi's module
 * graph loads, and resolve to its exit code (128+signal if it was killed).
 * stdio is inherited, so pi's TUI owns the terminal exactly as before. The
 * parent ignores SIGINT (the TTY delivers it to the child too, which decides
 * what Ctrl-C means) and forwards SIGTERM/SIGHUP. `spawnFn` is a test seam.
 */
export function reexecEmbeddedPi(
  args: string[],
  packageDir: string,
  spawnFn: typeof spawn = spawn,
): Promise<number> {
  const [cmd, ...pre] = embeddedPiCommand();
  const child = spawnFn(cmd!, [...pre, ...args], {
    stdio: "inherit",
    env: { ...process.env, PI_PACKAGE_DIR: packageDir },
  });
  const ignoreInt = () => {};
  const forward = (sig: NodeJS.Signals) => () => { child.kill(sig); };
  const onTerm = forward("SIGTERM");
  const onHup = forward("SIGHUP");
  process.on("SIGINT", ignoreInt);
  process.on("SIGTERM", onTerm);
  process.on("SIGHUP", onHup);
  const cleanup = () => {
    process.off("SIGINT", ignoreInt);
    process.off("SIGTERM", onTerm);
    process.off("SIGHUP", onHup);
  };
  return new Promise((resolveExit) => {
    child.once("error", (err) => {
      cleanup();
      process.stderr.write(`phantombot __pi: re-exec failed: ${err.message}\n`);
      resolveExit(1);
    });
    child.once("exit", (code, signal) => {
      cleanup();
      if (code !== null) return resolveExit(code);
      const n = signal ? (osConstants.signals as Record<string, number>)[signal] : undefined;
      resolveExit(n ? 128 + n : 1);
    });
  });
}

/**
 * The `__pi` entry: become the pi CLI for this process. Called from
 * src/index.ts before anything else loads.
 */
export async function runEmbeddedPi(args: string[]): Promise<void> {
  if (isCompiledBinary() && !process.env.PI_PACKAGE_DIR) {
    // Normally the harness already set this. A hand-run `phantombot __pi`
    // resolves the default data dir itself — but setting it HERE is too late:
    // phantombot's static import graph (piBashDescription.ts) already loaded
    // pi's config.js, which read package.json at module load and froze
    // VERSION at 0.0.0 (pi.dev then refuses the catalogue). So re-exec this
    // binary with the dir in its env from the first instruction.
    const { xdgDataHome } = await import("../config.ts");
    const dir = ensureEmbeddedPiAssets(embeddedPiPackageDir(xdgDataHome())).dir;
    process.exitCode = await reexecEmbeddedPi(args, dir);
    return;
  }
  if (!process.env[ENV_PHANTOMBOT_PI_COMMAND]) {
    process.env[ENV_PHANTOMBOT_PI_COMMAND] = JSON.stringify(embeddedPiCommand());
  }
  // ISOLATION for hand-runs too: `phantombot __pi` IS the embedded engine, so
  // it gets the same phantombot-owned agent dir the harness gives it (the
  // harness sets this per-spawn; a hand-run would otherwise fall back to the
  // user's ~/.pi). An explicit override wins. PER-PERSONA (lib/nativeAgentDir.ts):
  // a hand-run inside a persona's context (PHANTOMBOT_PERSONA set) resolves
  // that persona's own store; a bare hand-run gets the legacy host-level dir.
  if (!process.env[ENV_PI_AGENT_DIR]) {
    // nativeAgentEnv ensures (mkdir + legacy absorb) and returns the dir.
    const persona = process.env.PHANTOMBOT_PERSONA;
    process.env[ENV_PI_AGENT_DIR] = nativeAgentEnv(undefined, persona)[ENV_PI_AGENT_DIR];
  }
  // Pi reads process.argv in places besides the args it is handed; make it
  // look exactly like `pi <args>`.
  process.argv.splice(2, process.argv.length - 2, ...args);
  // Image support: photon's WASM path is baked to the build machine, so serve
  // it from the binary before pi can try to load it (see embeddedPhoton.ts).
  if (isCompiledBinary()) {
    const { installEmbeddedPhotonWasm } = await import("./embeddedPhoton.ts");
    installEmbeddedPhotonWasm();
  }
  const { setupCli } = await piDistModule("cli/setup.js");
  const { main } = await piDistModule("main.js");
  setupCli();
  await main(args, {
    extensionFactories: embeddedPiExtensionFactories() as never[],
  });
}

/**
 * Load one of pi's unbundled `dist/` entry modules (see fact 1 above).
 * Compiled: the literal specifiers are what the bundler inlines. From source:
 * the same file, located from pi's real package root.
 */
// eslint-disable-next-line @typescript-eslint/no-explicit-any
async function piDistModule(rel: "cli/setup.js" | "main.js"): Promise<any> {
  if (isCompiledBinary()) {
    return rel === "main.js"
      ? await import("../../node_modules/@earendil-works/pi-coding-agent/dist/main.js")
      : await import("../../node_modules/@earendil-works/pi-coding-agent/dist/cli/setup.js");
  }
  return await import(pathToFileURL(join(piPackageRoot(), "dist", rel)).href);
}
