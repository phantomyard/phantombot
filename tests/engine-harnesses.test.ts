/**
 * engine.harnesses.detect: the built-in native brain plus each host harness
 * CLI, found through the same detector the wizard and daemon use. The
 * `--version` spawn is replaced through the test seam; binaries are fake
 * executables in a temp dir put on PATH.
 */

import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { chmodSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createEngine, type Engine } from "../src/engine/index.ts";
import { _setHarnessVersionProbeForTesting } from "../src/engine/harnesses.ts";

const posix = process.platform !== "win32";
let root: string;
let bin: string;
let engine: Engine;
let savedPath: string | undefined;
let savedHome: string | undefined;
const probed: string[] = [];

function fakeCli(name: string): string {
  const p = join(bin, name);
  writeFileSync(p, "#!/bin/sh\necho fake\n");
  chmodSync(p, 0o755);
  return p;
}

beforeEach(async () => {
  root = mkdtempSync(join(tmpdir(), "phantombot-engine-harnesses-"));
  bin = join(root, "bin");
  mkdirSync(bin);
  savedPath = process.env.PATH;
  savedHome = process.env.HOME;
  // Only the fake bin dir: the search-path sweep also looks under HOME, so
  // point HOME at an empty dir so a real install on the test box can't leak in.
  process.env.PATH = bin;
  process.env.HOME = join(root, "home");
  mkdirSync(process.env.HOME);
  probed.length = 0;
  _setHarnessVersionProbeForTesting(async (p) => {
    probed.push(p);
    return p.endsWith("claude") ? "2.1.0 (Claude Code)" : undefined;
  });
  engine = await createEngine({ root, log: "silent" });
});

afterEach(async () => {
  await engine.close();
  _setHarnessVersionProbeForTesting(undefined);
  process.env.PATH = savedPath;
  process.env.HOME = savedHome;
  rmSync(root, { recursive: true, force: true });
});

describe.if(posix)("engine.harnesses.detect", () => {
  test("native is always first, built in and found", async () => {
    const list = await engine.harnesses.detect();
    expect(list.map((h) => h.id)).toEqual(["native", "claude", "codex", "pi-host"]);
    expect(list[0]).toMatchObject({ id: "native", builtIn: true, found: true });
    expect(list[0]!.version).toStartWith("pi ");
  });

  test("a CLI on PATH is found with its path and version", async () => {
    const claude = fakeCli("claude");
    const list = await engine.harnesses.detect();
    const c = list.find((h) => h.id === "claude")!;
    expect(c).toEqual({
      id: "claude",
      label: "Claude Code",
      builtIn: false,
      found: true,
      path: claude,
      version: "2.1.0 (Claude Code)",
      loginHint: "claude login",
    });
    expect(probed).toEqual([claude]);
  });

  test("missing CLIs are listed as not found, with no path, and are not spawned", async () => {
    fakeCli("pi");
    const list = await engine.harnesses.detect();
    const byId = Object.fromEntries(list.map((h) => [h.id, h]));
    expect(byId.claude).toMatchObject({ found: false, loginHint: "claude login" });
    expect(byId.claude!.path).toBeUndefined();
    expect(byId.codex).toMatchObject({ found: false });
    expect(byId["pi-host"]).toMatchObject({ found: true, path: join(bin, "pi") });
    expect(byId["pi-host"]!.version).toBeUndefined();
    expect(probed).toEqual([join(bin, "pi")]);
  });

  test("a detected harness is a chain configure accepts", async () => {
    fakeCli("codex");
    const p = await engine.personas.create("tester");
    const codex = (await engine.harnesses.detect()).find((h) => h.id === "codex")!;
    expect(codex.found).toBe(true);
    await p.configure({ brain: { chain: [codex.id] } });
  });
});

describe("harnessSearchPath on macOS", () => {
  test("adds Homebrew dirs a Finder-launched app's PATH lacks", async () => {
    const { harnessSearchPath } = await import("../src/lib/harnessAvailability.ts");
    const mac = await harnessSearchPath("/nonexistent-home", "darwin");
    expect(mac).toContain("/opt/homebrew/bin");
    expect(mac).toContain("/usr/local/bin");
    const linux = await harnessSearchPath("/nonexistent-home", "linux");
    expect(linux).not.toContain("/opt/homebrew/bin");
  });
});
