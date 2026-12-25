/**
 * The permanent `phantombot` alias of `phantomyard-ai` (S-last) — the
 * TypeScript half of `app/engine/src/migrate/alias.rs`.
 *
 * `phantombot` becomes a permanent alias of `phantomyard-ai` so existing
 * scripts, tasks, prompts and muscle memory keep working; it is never
 * removed. On Linux and macOS it is a symlink beside the binary; on Windows,
 * where creating a symlink needs admin rights, a hard link to the console
 * launcher `phantomyard-ai.com`, beside it in the folder the installer puts on
 * PATH (`<install dir>\bin\phantombot.com`) — so `phantombot` is a console
 * program cmd and PowerShell wait on, like `phantomyard-ai` itself. Every
 * update calls {@link ensureAlias}: it creates the alias when it is missing
 * and repairs it when it dangles. A different program that happens to sit at
 * the alias path is never overwritten ({@link AliasError} `conflict`); the
 * migration removes an old `phantombot` only after the switch to the new
 * binary is proven.
 */

import { link, lstat, readlink, realpath, rename, stat, symlink, unlink } from "node:fs/promises";
import { join, resolve } from "node:path";

/** The binary the alias points at. */
export const TARGET_NAME = "phantomyard-ai";

/** The alias's file name on POSIX. */
export const ALIAS_NAME = "phantombot";

/** The alias's file name on Windows: a console program cmd/PowerShell wait on. */
export const WINDOWS_ALIAS_NAME = "phantombot.com";

/** The Windows console launcher the `phantombot.com` alias hard-links to. */
const LAUNCHER_NAME = "phantomyard-ai.com";

/** The folder the installer puts the launcher in and adds to PATH (Windows). */
const BIN_DIR = "bin";

export type AliasState = "created" | "present" | "repaired";

export type AliasError =
  /** A different file sits at the alias path. It is left untouched. */
  | { kind: "conflict"; path: string }
  | { kind: "io"; path: string; message: string };

export type AliasResult =
  | { ok: true; state: AliasState; aliasPath: string }
  | { ok: false; error: AliasError };

/** The file name of `p`, accepting both POSIX and Windows separators. */
function baseName(p: string): string {
  const i = Math.max(p.lastIndexOf("/"), p.lastIndexOf("\\"));
  return i >= 0 ? p.slice(i + 1) : p;
}

/** The folder of `p` (`.` when there is none), accepting both separators. */
function dirName(p: string): string {
  const i = Math.max(p.lastIndexOf("/"), p.lastIndexOf("\\"));
  if (i < 0) return ".";
  return i === 0 ? p.slice(0, 1) : p.slice(0, i);
}

/** Whether `target` is the alias target (`phantomyard-ai`, `.exe` allowed). */
export function isAliasTarget(target: string): boolean {
  const name = baseName(target).toLowerCase();
  const stem = name.endsWith(".exe") ? name.slice(0, -4) : name;
  return stem === TARGET_NAME;
}

/** The alias path for the binary at `target`: beside it (or beside the Windows launcher). */
export function aliasPath(
  target: string,
  procPlatform: string = process.platform,
): string {
  return procPlatform === "win32"
    ? join(dirName(launcherFor(target)), WINDOWS_ALIAS_NAME)
    : join(dirName(target), ALIAS_NAME);
}

/**
 * The Windows console launcher for the app at `target`: `target` itself when
 * it already is the launcher, else `<target's folder>\bin\phantomyard-ai.com`
 * (the installed layout: `<install dir>\phantomyard-ai.exe` with the launcher
 * in `<install dir>\bin`).
 */
function launcherFor(target: string): string {
  if (baseName(target).toLowerCase() === LAUNCHER_NAME) return target;
  return join(dirName(target), BIN_DIR, LAUNCHER_NAME);
}

function ioErr(path: string, e: unknown): AliasError {
  const err = e as NodeJS.ErrnoException;
  return { kind: "io", path, message: err.code ?? err.message };
}

function isNotFound(e: unknown): boolean {
  return (e as NodeJS.ErrnoException).code === "ENOENT";
}

/** Whether the file at `a` and the file at `b` are the same inode (dev+ino). */
async function sameFile(a: string, b: string): Promise<boolean> {
  try {
    const [sa, sb] = await Promise.all([
      stat(a, { bigint: true }),
      stat(b, { bigint: true }),
    ]);
    return sa.dev === sb.dev && sa.ino === sb.ino;
  } catch {
    return false;
  }
}

/**
 * Ensure the `phantombot` alias beside `target` points at `target`.
 *
 * The alias is never deleted: a dangling symlink is replaced atomically, and
 * anything that resolves to a live file that is not the binary — a regular
 * file, a hard link to something else, a symlink to another program — is
 * reported as a `conflict` rather than overwritten.
 */
export async function ensureAlias(
  target: string,
  procPlatform: string = process.platform,
): Promise<AliasResult> {
  if (procPlatform === "win32") return ensureAliasWindows(target);
  return ensureAliasPosix(target);
}

async function ensureAliasPosix(target: string): Promise<AliasResult> {
  const alias = aliasPath(target, "linux");
  const want = baseName(target);
  let meta;
  try {
    meta = await lstat(alias);
  } catch (e) {
    if (isNotFound(e)) {
      try {
        await symlink(want, alias);
        return { ok: true, state: "created", aliasPath: alias };
      } catch (err) {
        return { ok: false, error: ioErr(alias, err) };
      }
    }
    return { ok: false, error: ioErr(alias, e) };
  }
  if (meta.isSymbolicLink()) {
    let current: string;
    try {
      current = await readlink(alias);
    } catch (e) {
      return { ok: false, error: ioErr(alias, e) };
    }
    if (await pointsAt(current, want, target)) {
      return { ok: true, state: "present", aliasPath: alias };
    }
    // The link resolves to a file that is not our binary: another live
    // program (an old install may be packaged as a symlink). Only a dangling
    // link is ours to repair.
    let resolves = true;
    try {
      await stat(alias);
    } catch {
      resolves = false;
    }
    if (resolves) return { ok: false, error: { kind: "conflict", path: alias } };
    try {
      await replaceSymlink(alias, want);
      return { ok: true, state: "repaired", aliasPath: alias };
    } catch (e) {
      return { ok: false, error: ioErr(alias, e) };
    }
  }
  // A hard link to the binary already is the alias; anything else is
  // somebody's program.
  if (await sameFile(alias, target)) {
    return { ok: true, state: "present", aliasPath: alias };
  }
  return { ok: false, error: { kind: "conflict", path: alias } };
}

/** Whether the symlink at `alias` (read as `current`) ends at `target`. */
async function pointsAt(
  current: string,
  want: string,
  target: string,
): Promise<boolean> {
  if (current === want) return true;
  // An absolute or `../` link to the same binary is just as good.
  let aliasResolved: string;
  let targetResolved: string;
  try {
    [aliasResolved, targetResolved] = await Promise.all([
      realpath(resolve(dirName(target), current)),
      realpath(target),
    ]);
  } catch {
    return false;
  }
  return aliasResolved === targetResolved;
}

/** Replace the symlink at `alias` to point at `want`, atomically. */
async function replaceSymlink(alias: string, want: string): Promise<void> {
  const tmp = join(dirName(alias), `.${ALIAS_NAME}.${process.pid}.tmp`);
  await unlink(tmp).catch(() => {});
  try {
    await symlink(want, tmp);
    await rename(tmp, alias);
  } catch (e) {
    await unlink(tmp).catch(() => {});
    throw e;
  }
}

/**
 * Ensure the `phantombot.com` console program beside the Windows launcher is a
 * hard link to that launcher (`phantomyard-ai.com`).
 */
async function ensureAliasWindows(target: string): Promise<AliasResult> {
  const launcher = launcherFor(target);
  const alias = aliasPath(target, "win32");
  try {
    await lstat(alias);
  } catch (e) {
    if (isNotFound(e)) {
      try {
        await link(launcher, alias);
        return { ok: true, state: "created", aliasPath: alias };
      } catch (err) {
        return { ok: false, error: ioErr(alias, err) };
      }
    }
    return { ok: false, error: ioErr(alias, e) };
  }
  if (await sameFile(alias, launcher)) {
    return { ok: true, state: "present", aliasPath: alias };
  }
  return { ok: false, error: { kind: "conflict", path: alias } };
}

/**
 * Whether the alias for `target` exists AND is ours: on POSIX a symlink or
 * hard link that resolves to `target` itself; on Windows a hard link to the
 * console launcher.
 */
export async function isAliasOf(
  target: string,
  procPlatform: string = process.platform,
): Promise<boolean> {
  const alias = aliasPath(target, procPlatform);
  if (procPlatform === "win32") return sameFile(alias, launcherFor(target));
  let meta;
  try {
    meta = await lstat(alias);
  } catch {
    return false;
  }
  if (meta.isSymbolicLink()) {
    try {
      const [a, t] = await Promise.all([realpath(alias), realpath(target)]);
      return a === t;
    } catch {
      return false;
    }
  }
  return sameFile(alias, target);
}
