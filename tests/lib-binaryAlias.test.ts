/**
 * Tests for the S-last `phantombot` alias — the TypeScript twin of
 * `app/engine/src/migrate/alias.rs`'s unit tests. Real filesystem operations
 * in a per-test mkdtemp; the Windows branch is exercised from POSIX via the
 * `procPlatform` override (hard links work there too).
 */

import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { existsSync } from "node:fs";
import {
  link,
  lstat,
  mkdir,
  mkdtemp,
  readFile,
  readlink,
  rm,
  symlink,
  writeFile,
} from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  ALIAS_NAME,
  TARGET_NAME,
  WINDOWS_ALIAS_NAME,
  aliasPath,
  ensureAlias,
  isAliasOf,
  isAliasTarget,
} from "../src/lib/binaryAlias.ts";

let dir: string;

beforeEach(async () => {
  dir = await mkdtemp(join(tmpdir(), "phantombot-alias-"));
});

afterEach(async () => {
  await rm(dir, { recursive: true, force: true });
});

async function binaryIn(d: string): Promise<string> {
  const target = join(d, TARGET_NAME);
  await writeFile(target, "binary");
  return target;
}

describe("isAliasTarget", () => {
  test("only accepts phantomyard-ai, .exe allowed", () => {
    expect(isAliasTarget("/opt/phantomyard/phantomyard-ai")).toBe(true);
    expect(isAliasTarget("C:\\Users\\x\\phantomyard-ai.exe")).toBe(true);
    expect(isAliasTarget("/opt/phantomyard/PHANTOMYARD-AI")).toBe(true);
    // Pre-R9: the binary IS the alias path — the hook is a no-op.
    expect(isAliasTarget("/home/x/.local/bin/phantombot")).toBe(false);
    expect(isAliasTarget("C:\\Users\\x\\phantombot.exe")).toBe(false);
  });
});

describe("aliasPath", () => {
  test("sits beside the binary on POSIX", () => {
    expect(aliasPath("/opt/phantomyard/phantomyard-ai", "linux")).toBe(
      join("/opt/phantomyard", ALIAS_NAME),
    );
    expect(aliasPath("phantomyard-ai", "linux")).toBe(join(".", ALIAS_NAME));
  });

  test("sits beside the Windows launcher in the PATH folder", () => {
    const app = "/inst/phantomyard-ai.exe";
    const launcher = join("/inst", "bin", "phantomyard-ai.com");
    const wanted = join("/inst", "bin", WINDOWS_ALIAS_NAME);
    expect(aliasPath(app, "win32")).toBe(wanted);
    expect(aliasPath(launcher, "win32")).toBe(wanted);
  });
});

describe("ensureAlias (POSIX)", () => {
  test("creates the alias as a relative symlink and is idempotent", async () => {
    const target = await binaryIn(dir);
    const r = await ensureAlias(target, "linux");
    expect(r).toEqual({
      ok: true,
      state: "created",
      aliasPath: join(dir, ALIAS_NAME),
    });
    expect(await readlink(join(dir, ALIAS_NAME))).toBe(TARGET_NAME);
    // A second call neither recreates nor repoints it.
    const again = await ensureAlias(target, "linux");
    expect(again).toEqual({
      ok: true,
      state: "present",
      aliasPath: join(dir, ALIAS_NAME),
    });
    expect(await readlink(join(dir, ALIAS_NAME))).toBe(TARGET_NAME);
  });

  test("repairs a dangling symlink", async () => {
    const target = await binaryIn(dir);
    const alias = join(dir, ALIAS_NAME);
    await symlink("something-else", alias);
    const r = await ensureAlias(target, "linux");
    expect(r.ok && r.state).toBe("repaired");
    expect(await readlink(alias)).toBe(TARGET_NAME);
  });

  test("a live symlink to another program is a conflict", async () => {
    const target = await binaryIn(dir);
    const alias = join(dir, ALIAS_NAME);
    const other = join(dir, "old-phantombot");
    await writeFile(other, "old install");
    await symlink("old-phantombot", alias);
    const r = await ensureAlias(target, "linux");
    expect(r).toEqual({
      ok: false,
      error: { kind: "conflict", path: alias },
    });
    // The other program keeps its link and its file.
    expect(await readlink(alias)).toBe("old-phantombot");
    expect(await readFile(other, "utf8")).toBe("old install");
  });

  test("keeps an absolute symlink to the same binary", async () => {
    const target = await binaryIn(dir);
    const alias = join(dir, ALIAS_NAME);
    await symlink(target, alias);
    const r = await ensureAlias(target, "linux");
    expect(r.ok && r.state).toBe("present");
    expect(await readlink(alias)).toBe(target);
  });

  test("isAliasOf only accepts our alias", async () => {
    const target = await binaryIn(dir);
    const alias = join(dir, ALIAS_NAME);
    expect(await isAliasOf(target, "linux")).toBe(false);
    await ensureAlias(target, "linux");
    expect(await isAliasOf(target, "linux")).toBe(true);
    // A foreign program at the alias path is not ours.
    await rm(alias);
    await writeFile(alias, "someone else's phantombot");
    expect(await isAliasOf(target, "linux")).toBe(false);
  });

  test("a hard link to the binary is already the alias", async () => {
    const target = await binaryIn(dir);
    await link(target, join(dir, ALIAS_NAME));
    const r = await ensureAlias(target, "linux");
    expect(r.ok && r.state).toBe("present");
  });

  test("never overwrites a different program at the alias path", async () => {
    const target = await binaryIn(dir);
    const alias = join(dir, ALIAS_NAME);
    await writeFile(alias, "someone else's phantombot");
    const r = await ensureAlias(target, "linux");
    expect(r).toEqual({
      ok: false,
      error: { kind: "conflict", path: alias },
    });
    expect(await readFile(alias, "utf8")).toBe("someone else's phantombot");
    expect(await readFile(target, "utf8")).toBe("binary");
  });

  test("does not leave a temp symlink behind", async () => {
    const target = await binaryIn(dir);
    const alias = join(dir, ALIAS_NAME);
    await symlink("dead", alias);
    await ensureAlias(target, "linux");
    const entries = await (await import("node:fs/promises")).readdir(dir);
    expect(entries.filter((e) => e.endsWith(".tmp"))).toEqual([]);
    expect((await lstat(alias)).isSymbolicLink()).toBe(true);
  });
});

describe("ensureAlias (Windows layout)", () => {
  test("hard-links the console launcher and never overwrites", async () => {
    const app = join(dir, "phantomyard-ai.exe");
    await writeFile(app, "app");
    const bin = join(dir, "bin");
    await mkdir(bin);
    const launcher = join(bin, "phantomyard-ai.com");
    await writeFile(launcher, "launcher");
    const alias = join(bin, WINDOWS_ALIAS_NAME);

    const created = await ensureAlias(app, "win32");
    expect(created).toEqual({ ok: true, state: "created", aliasPath: alias });
    expect(existsSync(alias)).toBe(true);
    expect(await isAliasOf(app, "win32")).toBe(true);
    expect(await isAliasOf(launcher, "win32")).toBe(true);

    const again = await ensureAlias(app, "win32");
    expect(again.ok && again.state).toBe("present");

    await rm(alias);
    await writeFile(alias, "someone else's phantombot");
    const conflict = await ensureAlias(app, "win32");
    expect(conflict).toEqual({
      ok: false,
      error: { kind: "conflict", path: alias },
    });
  });
});
