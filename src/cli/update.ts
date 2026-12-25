/**
 * `phantombot update` — fetch latest GitHub Release, verify, atomically
 * swap the running binary, optionally restart the service.
 *
 * Flag matrix:
 *   (none)           interactive TUI; confirm before installing; prompt for restart
 *   --check          print "X newer than Y" or "up to date"; exit 0/2/1
 *   --force          skip the install confirm (cron-friendly)
 *   --restart        skip the restart prompt and just restart
 *   --force --restart  fully unattended; ideal for cron
 *
 * Exit codes (chosen to be cron-alertable):
 *   0   — updated successfully, OR already on the latest version
 *   1   — error (network, checksum mismatch, write-permission, etc.)
 *   2   — update available but not installed (only with --check)
 */

import { defineCommand } from "citty";
import { realpath } from "node:fs/promises";
import { basename } from "node:path";
import * as p from "@clack/prompts";

import {
  applyUpdate,
  checkWritable,
  downloadAndVerify,
} from "../lib/binaryUpdate.ts";
import { installCompletions } from "../lib/completionInstall.ts";
import {
  detectExternalUpdateManager,
  externalUpdateMessage,
} from "../lib/externalUpdates.ts";
import {
  BunCommandRunner,
  resignAfterUpdate,
  type ResignAfterUpdateResult,
} from "../lib/macSigning.ts";
import {
  DEFAULT_UPDATE_CHANNEL,
  detectSupportedTarget,
  findLatestRelease,
  type LatestRelease,
  type UpdateChannel,
} from "../lib/githubReleases.ts";
import { loadConfig, servedPersonasOf } from "../config.ts";
import {
  defaultServiceControl,
  restartCommand,
  type ServiceControl,
} from "../lib/platform.ts";
import {
  BunSystemctlRunner,
  buildSystemctlEnv,
  ensureSystemdUnitsCurrent,
  ensureUserSystemdEnv,
  type EnsureUnitsCurrentResult,
} from "../lib/systemd.ts";
import type { WriteSink } from "../lib/io.ts";
import { VERSION } from "../version.ts";

export interface RunUpdateInput {
  check?: boolean;
  force?: boolean;
  restart?: boolean;
  /** Defaults to process.execPath. Tests override. */
  binPath?: string;
  /**
   * Raw arch string (matches `process.arch`); converted via
   * detectSupportedTarget internally. Defaults to process.arch. Tests
   * pass a value like "ia32" to exercise the unsupported-arch refusal.
   */
  procArch?: string;
  /**
   * Raw platform string (matches `process.platform`). Defaults to
   * process.platform. Tests use this to exercise darwin / linux / unsupported.
   */
  procPlatform?: string;
  /** Defaults to VERSION constant. Tests override. */
  currentVersion?: string;
  /**
   * Release ring to install from (#432). Defaults to the host's configured
   * channel (`update_channel` in config.toml / PHANTOMBOT_UPDATE_CHANNEL),
   * falling back to "stable" if the config cannot be read — an update must
   * never be blocked by an unreadable config, and stable is the safe ring.
   */
  channel?: UpdateChannel;
  /** Inject for testing. */
  fetchImpl?: typeof fetch;
  serviceControl?: ServiceControl;
  /** Inject confirm to bypass @clack's TTY-only prompt in tests. */
  confirmInstall?: (release: LatestRelease) => Promise<boolean>;
  confirmRestart?: () => Promise<boolean>;
  /**
   * Test seam — override the post-swap "re-stitch systemd units" step.
   * Pass `false` to skip entirely (the common case for tests that don't
   * care about the heal pass). Pass a function to substitute a fake. In
   * production this is undefined and runUpdate uses the real systemd
   * runner via `defaultHealUnits`.
   */
  healSystemdUnits?:
    | false
    | ((binPath: string) => Promise<EnsureUnitsCurrentResult | null>);
  /**
   * Override, or disable with `false`, the shell-completion refresh that runs
   * after a successful binary swap. Defaults to installCompletions.
   */
  refreshCompletions?: false | ((opts: { out: WriteSink }) => Promise<unknown>);
  /**
   * Test seam — override the post-swap editor-extension install. Pass `false`
   * to skip. In production this is undefined and runUpdate shells out to the
   * freshly-installed binary via `defaultInstallEditorExtensions`.
   */
  installEditorExtensions?:
    | false
    | ((binPath: string) => Promise<EditorExtensionInstallResult>);
  /**
   * Test seam — override the post-swap macOS re-sign step. Pass `false` to skip
   * entirely (the common case for tests that don't exercise signing). In
   * production this is undefined and runUpdate uses `defaultResignBinary`, which
   * automatically applies the stable signing identity on every macOS update.
   */
  resignBinary?:
    | false
    | ((binPath: string) => Promise<ResignAfterUpdateResult>);
  /**
   * Environment used to detect an external package manager (MISE_DATA_DIR).
   * Defaults to process.env. Tests override.
   */
  env?: Record<string, string | undefined>;
  out?: WriteSink;
  err?: WriteSink;
}

export interface EditorExtensionInstallResult {
  ok: boolean;
  /** The new binary's own one-line report, surfaced verbatim. */
  message: string;
}

export async function runUpdate(input: RunUpdateInput = {}): Promise<number> {
  const out = input.out ?? process.stdout;
  const err = input.err ?? process.stderr;
  const currentVersion = input.currentVersion ?? VERSION;
  const procArch = input.procArch ?? process.arch;
  const procPlatform = input.procPlatform ?? process.platform;
  const target = detectSupportedTarget(procPlatform, procArch);
  const channel = input.channel ?? (await resolveHostChannel());

  if (!target) {
    err.write(
      `phantombot is only released for linux-x64, linux-arm64, darwin-arm64, ` +
        `windows-x64, and windows-arm64; ` +
        `this machine reports platform=${procPlatform} arch=${procArch}\n`,
    );
    return 1;
  }

  // Resolve symlinks so target swaps land on the real file. Without this,
  // a `~/.local/bin/phantombot → /opt/phantombot/bin/phantombot` symlink
  // would have its symlink replaced by a regular binary.
  const rawBinPath = input.binPath ?? process.execPath;
  let binPath: string;
  try {
    binPath = await realpath(rawBinPath);
  } catch {
    binPath = rawBinPath;
  }

  // Accept both the POSIX `phantombot` and the Windows `phantombot.exe`.
  const binBase = basename(binPath).toLowerCase();
  const binStem = binBase.endsWith(".exe") ? binBase.slice(0, -4) : binBase;
  if (binStem !== "phantombot") {
    err.write(
      `not a phantombot binary at ${binPath} (basename=${basename(binPath)}). ` +
        `Are you running from source via 'bun src/index.ts'? ` +
        `Build a release binary with 'bun run build' first.\n`,
    );
    return 1;
  }

  // A package manager (mise) owns this binary: swapping it in place would
  // desync the manager's record of what is installed. `--check` still
  // reports, so a user can see a release exists; installing is refused.
  const manager = detectExternalUpdateManager(rawBinPath, input.env);
  if (manager && !input.check) {
    err.write(`${externalUpdateMessage(manager)}\n`);
    return 1;
  }

  // 1. Discover latest release.
  const r = await findLatestRelease({
    target,
    channel,
    fetchImpl: input.fetchImpl,
  });
  if (!r.ok) {
    err.write(`update check failed (${channel} channel): ${r.error}\n`);
    return 1;
  }
  const release = r.release;

  // 2. Compare versions. Deliberately EQUALITY, not "is newer": on the
  //    preview ring a host that wants out flips update_channel back to
  //    stable, and the stable release it should land on has a LOWER version
  //    number than the preview build it is running. A `>` compare here would
  //    strand that host on the bad build. See lib/githubReleases.ts.
  if (release.version === currentVersion) {
    out.write(`Already on ${release.tag}${channelSuffix(channel, release)}.\n`);
    return 0;
  }

  // 3. --check just reports.
  if (input.check) {
    out.write(
      `Update available: ${currentVersion} → ${release.version}` +
        `${channelSuffix(channel, release)}\n`,
    );
    out.write(`  asset:  ${release.binary.name} (${formatBytes(release.binary.size)})\n`);
    if (manager) out.write(`  install: ${manager.upgradeCommand}\n`);
    return 2;
  }

  // 4. Confirm install (skip with --force).
  if (!input.force) {
    const confirm =
      input.confirmInstall ??
      (async (rel) => defaultConfirmInstall(rel, currentVersion));
    const proceed = await confirm(release);
    if (!proceed) {
      out.write("update cancelled.\n");
      return 0;
    }
  }

  // 5. Permission precheck — fail fast before downloading 100MB.
  const writable = await checkWritable(binPath);
  if (!writable.ok) {
    err.write(`cannot install update: ${writable.reason}\n`);
    return 1;
  }

  // 6. Download + SHA256 verify.
  const tempPath = `${binPath}.update.tmp`;
  out.write(`downloading ${release.binary.name}…\n`);
  const dl = await downloadAndVerify({
    binaryUrl: release.binary.url,
    checksumsUrl: release.checksums.url,
    expectedAssetName: release.binary.name,
    destPath: tempPath,
    fetchImpl: input.fetchImpl,
  });
  if (!dl.ok) {
    err.write(`download failed: ${dl.error}\n`);
    return 1;
  }
  out.write(`verified ${formatBytes(dl.bytes)} (sha256 ok).\n`);

  // 7. Atomic swap (rename-over on POSIX; rename-aside on Windows). The
  // S-last `phantombot` alias hook runs inside applyUpdate; like the Rust
  // update flow (update/action.rs) its state is not reported here — an alias
  // error never fails an update whose binary is already swapped.
  const swap = await applyUpdate({ tempPath, targetPath: binPath, procPlatform });
  if (!swap.ok) {
    err.write(`install failed: ${swap.error}\n`);
    return 1;
  }
  out.write(`installed ${release.tag} at ${binPath}.\n`);

  // 7.5. Re-stitch systemd unit files so the new binary's templates land
  // on disk and any timer whose enabled/active state has rotted gets
  // re-armed. Without this step a previous bad update can leave broken
  // symlinks in ~/.config/systemd/user/timers.target.wants/ that
  // silently strand all scheduled tasks — the runs=0 bug we shipped in
  // 2026-05. Idempotent: nothing changes when units already match.
  // Non-fatal on failure: the binary swap is the critical step, and
  // `phantombot install` is still available as a manual fallback.
  if (input.healSystemdUnits !== false && procPlatform === "linux") {
    try {
      const heal = input.healSystemdUnits
        ? await input.healSystemdUnits(binPath)
        : await defaultHealUnits(binPath);
      if (heal) {
        if (heal.rewrote.length > 0) {
          out.write(
            `re-rendered systemd units: ${heal.rewrote.join(", ")}\n`,
          );
        }
        if (heal.repairedTimers.length > 0) {
          out.write(
            `re-armed timers: ${heal.repairedTimers.join(", ")}\n`,
          );
        }
        if (heal.rewrote.length === 0 && heal.repairedTimers.length === 0) {
          out.write("systemd units already current.\n");
        }
      }
    } catch (e) {
      err.write(
        `warning: could not re-stitch systemd units: ${(e as Error).message} — ` +
          `run 'phantombot install' manually if scheduled tasks stop firing.\n`,
      );
      // Non-fatal — fall through to restart handling.
    }
  }

  // 7.55. macOS only: give the freshly-swapped binary a STABLE code-signing
  // identity so TCC stops re-prompting for home / Documents / Full Disk Access
  // after every auto-update. This runs AUTOMATICALLY for everyone on macOS —
  // no opt-in — because the whole point is to stop the OS scaring external
  // users we never hear from, not just the people who know to ask. The safety
  // comes from the step being fail-safe, not from gating it: resignAfterUpdate
  // ensures the identity (creating it on the first update), re-signs, verifies,
  // and on ANY failure restores the pre-sign binary and tears down anything it
  // created this run — degrading to exactly today's behaviour (working binary,
  // still nags). It can never leave a broken binary and never hangs (every
  // command runs under a timeout). Non-fatal.
  const resign =
    input.resignBinary ?? (defaultResignEnabled() ? defaultResignBinary : false);
  if (resign !== false && procPlatform === "darwin") {
    try {
      const r = await resign(binPath);
      if (r.status === "resigned") {
        out.write("re-applied stable code signature.\n");
      } else if (r.status === "failed") {
        err.write(
          `warning: could not apply stable code signature: ${r.reason} — ` +
            `phantombot still works; macOS may re-prompt for permissions once. ` +
            `Run 'phantombot fix-signing' to repair.\n`,
        );
      }
    } catch (e) {
      err.write(
        `warning: stable-signing step errored: ${(e as Error).message} — ` +
          `update itself is fine; run 'phantombot fix-signing' if macOS nags.\n`,
      );
      // Non-fatal — fall through.
    }
  }

  // 7.6. Refresh shell tab-completion for the freshly-installed binary. This
  // runs only after a real swap (never on --check or an up-to-date exit), so it
  // also back-fills completion for anyone who installed an older build.
  // Best-effort and non-fatal.
  if (input.refreshCompletions !== false) {
    try {
      await (input.refreshCompletions ?? installCompletions)({ out });
    } catch (e) {
      err.write(
        `warning: could not refresh shell completion: ${(e as Error).message}\n`,
      );
    }
  }

  // 7.7. Install/refresh the bundled editor extensions (VS Code today).
  //
  // `phantombot update` is the ONLY update path most users will ever run —
  // nobody should need to know what a .vsix is, or hand-install anything, to
  // pick up an editor fix. The daemon already reconciles editors at startup,
  // but that only helps if the service is running AND gets restarted; a user
  // who just runs `phantombot update` would otherwise keep a stale extension
  // indefinitely.
  //
  // This MUST shell out to the freshly-swapped binary rather than call
  // installVscode() in-process: this process was loaded from the OLD binary
  // and still holds the OLD embedded .vsix in memory, so an in-process call
  // would dutifully install the previous extension over the new one.
  //
  // Best-effort and non-fatal — the binary swap is the critical step, and
  // `phantombot acp install vscode` remains available by hand.
  if (input.installEditorExtensions !== false) {
    try {
      const r = input.installEditorExtensions
        ? await input.installEditorExtensions(binPath)
        : await defaultInstallEditorExtensions(binPath);
      if (r.message) out.write(`${r.message}\n`);
      if (!r.ok) {
        err.write(
          `warning: could not install the VS Code extension — ` +
            `run 'phantombot acp install vscode' manually.\n`,
        );
      }
    } catch (e) {
      err.write(
        `warning: could not install the VS Code extension: ` +
          `${(e as Error).message} — run 'phantombot acp install vscode' manually.\n`,
      );
      // Non-fatal — fall through to restart handling.
    }
  }

  // 8. Restart handling. The running phantombot process keeps its
  // in-memory binary, so restart is needed to actually load the new bits.
  const svc = input.serviceControl ?? defaultServiceControl();
  let shouldRestart = input.restart ?? false;
  if (!input.restart && !input.force) {
    const confirmRestart =
      input.confirmRestart ?? defaultConfirmRestart;
    if (await svc.isActive()) {
      shouldRestart = await confirmRestart();
    }
  }
  if (shouldRestart) {
    const r = await svc.restart();
    if (r.ok) {
      out.write("restarted phantombot.service.\n");
    } else {
      err.write(
        `restart failed: ${r.stderr ?? "unknown"} — run '${await restartCommand()}' manually.\n`,
      );
      // Don't fail the whole command; the binary swap succeeded. The
      // user just needs to restart by hand.
    }
  } else if (!input.force) {
    out.write(`restart with: ${await restartCommand()}\n`);
  }

  return 0;
}

/**
 * May runUpdate fall back to the REAL re-sign step when no seam is injected?
 * On unless explicitly turned off — except under `bun test`.
 *
 * The test signal is PHANTOMBOT_TEST_ISOLATION_ROOT, which the bunfig preload
 * (tests/testEnvIsolation.ts) sets unconditionally and no shipped binary ever
 * sets. NODE_ENV alone is not enough: bun inherits an ambient NODE_ENV, so
 * `NODE_ENV=production bun test` would otherwise reach the real re-sign. The
 * marker wins over PHANTOMBOT_UPDATE_RESIGN too — a test never re-signs for
 * real; tests that exercise signing inject the seam.
 *
 * defaultResignBinary opens the live persona vault under the real HOME and
 * runs real `security`/`codesign` against the user's signing keychain. A test
 * that drives runUpdate with procPlatform "darwin" (or omits it on a Mac) and
 * forgets `resignBinary: false` would otherwise touch that keychain from a
 * test run — and when the vault's keychain password has drifted, macOS pops a
 * password dialog mid-suite. CI on Linux never sees it, so the leak stays
 * invisible there. Tests that exercise signing inject the seam explicitly.
 */
export function defaultResignEnabled(): boolean {
  if (process.env.PHANTOMBOT_TEST_ISOLATION_ROOT) return false;
  const v = process.env.PHANTOMBOT_UPDATE_RESIGN;
  if (v !== undefined) return !/^(0|off|false|no)$/i.test(v.trim());
  return process.env.NODE_ENV !== "test";
}

/**
 * Production wiring for the post-swap editor-extension install: run the
 * NEWLY-INSTALLED binary's own `acp install vscode`.
 *
 * Shelling out is the whole point — see the call site. The new binary carries
 * the new embedded .vsix; this process carries the old one.
 *
 * The subcommand is idempotent, version-aware, and exits 0 with a "not
 * detected" message when VS Code isn't on the box, so this is safe to run
 * unconditionally on every update. Never throws: a non-zero exit or a missing
 * `code` CLI is reported, not raised.
 */
async function defaultInstallEditorExtensions(
  binPath: string,
): Promise<EditorExtensionInstallResult> {
  const proc = Bun.spawn([binPath, "acp", "install", "vscode"], {
    stdout: "pipe",
    stderr: "pipe",
    // Don't let a wedged `code` CLI hang the whole update.
    timeout: 120_000,
  });
  const [stdout, stderr, code] = await Promise.all([
    new Response(proc.stdout).text(),
    new Response(proc.stderr).text(),
    proc.exited,
  ]);
  // Surface the subcommand's full report verbatim — it's already
  // user-facing prose, and it carries the "restart VS Code" hint on its
  // second line when an install actually happened.
  return { ok: code === 0, message: (stdout.trim() || stderr.trim()).trim() };
}

/**
 * Production wiring for the post-swap macOS re-sign step. Opens the active
 * persona's vault (where the dedicated signing keychain's generated password is
 * stored so re-signs stay headless) and delegates to resignAfterUpdate, which
 * ensures the stable identity and re-signs fail-safely. Never throws —
 * resignAfterUpdate catches internally, and a vault-open failure is caught here
 * and reported as a `failed` (not a crash) so a swap can never be undone by a
 * signing hiccup; the update path only warns.
 */
async function defaultResignBinary(
  binPath: string,
): Promise<ResignAfterUpdateResult> {
  const { openPersonaVault } = await import("../lib/vault.ts");
  const { resolveVaultPersonaDir } = await import("./vault.ts");
  let vault: Awaited<ReturnType<typeof openPersonaVault>> | undefined;
  try {
    const dir = await resolveVaultPersonaDir();
    vault = await openPersonaVault(dir);
    return await resignAfterUpdate({
      runner: new BunCommandRunner(),
      vault,
      binPath,
    });
  } catch (e) {
    return { status: "failed", reason: `vault unavailable: ${(e as Error).message}` };
  } finally {
    vault?.close();
  }
}

/**
 * Production wiring for the post-swap "heal units" step. Returns null
 * when the user-systemd bus isn't reachable (no linger, dev workstation,
 * etc.) — the update succeeded, we just have nothing to repair.
 */
async function defaultHealUnits(
  binPath: string,
): Promise<EnsureUnitsCurrentResult | null> {
  const sysEnv = ensureUserSystemdEnv();
  if (!sysEnv.ready) return null;
  const systemctl = new BunSystemctlRunner(buildSystemctlEnv(sysEnv));
  // The heal arms one heartbeat instance per served persona (#486), so it
  // needs the roster. A config that won't load must not fail the update —
  // skip instance management; the next heartbeat/doctor heal completes it.
  let personas: string[] | undefined;
  try {
    const config = await loadConfig();
    personas = servedPersonasOf(config);
  } catch {
    personas = undefined;
  }
  return ensureSystemdUnitsCurrent({ binPath, systemctl, personas });
}

async function defaultConfirmInstall(
  release: LatestRelease,
  currentVersion: string,
): Promise<boolean> {
  p.intro(`phantombot update`);
  const summary =
    `current:   ${currentVersion}\n` +
    `available: ${release.version} (${release.tag})\n` +
    `asset:     ${release.binary.name} (${formatBytes(release.binary.size)})\n` +
    (release.body
      ? `\n--- release notes ---\n${truncate(release.body, 800)}`
      : "");
  p.note(summary, "Update available");
  const r = await p.confirm({
    message: `Install ${release.tag}?`,
    initialValue: true,
  });
  return !p.isCancel(r) && r === true;
}

async function defaultConfirmRestart(): Promise<boolean> {
  const r = await p.confirm({
    message: "phantombot is currently running. Restart now to load the new binary?",
    initialValue: true,
  });
  return !p.isCancel(r) && r === true;
}

/**
 * Read the host's release ring from config. An unreadable or absent config
 * must never block an update, so any failure degrades to the stable ring
 * (which is also what every pre-#432 host effectively followed).
 */
async function resolveHostChannel(): Promise<UpdateChannel> {
  try {
    const cfg = await loadConfig();
    return cfg.updateChannel ?? DEFAULT_UPDATE_CHANNEL;
  } catch {
    return DEFAULT_UPDATE_CHANNEL;
  }
}

/**
 * " (preview)" / " (preview — promoted to stable)" annotation for the
 * version lines, so a preview host's output always says which ring the
 * number came from. Silent on stable, where it would be noise on every
 * existing install.
 */
function channelSuffix(
  channel: UpdateChannel,
  release: LatestRelease,
): string {
  if (channel !== "preview") return "";
  return release.prerelease ? " (preview)" : " (preview — already promoted)";
}

function formatBytes(n: number): string {
  if (n >= 1024 * 1024) return `${(n / (1024 * 1024)).toFixed(1)} MB`;
  if (n >= 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${n} B`;
}

function truncate(s: string, max: number): string {
  if (s.length <= max) return s;
  return s.slice(0, max) + "\n…[release notes truncated]";
}

export default defineCommand({
  meta: {
    name: "update",
    description:
      "Fetch the latest release, verify its SHA256, swap the binary, optionally restart.",
  },
  args: {
    check: {
      type: "boolean",
      description: "Print whether an update is available without installing. Exit code 2 if available, 0 if up to date.",
      default: false,
    },
    force: {
      type: "boolean",
      description: "Skip the install confirmation (use from cron).",
      default: false,
    },
    restart: {
      type: "boolean",
      description: "Restart phantombot.service after installing. Useful with --force for unattended updates.",
      default: false,
    },
  },
  async run({ args }) {
    process.exitCode = await runUpdate({
      check: args.check as boolean,
      force: args.force as boolean,
      restart: args.restart as boolean,
    });
  },
});
