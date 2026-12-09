/**
 * engine.harnesses.detect: the built-in native brain plus each host harness
 * CLI, found through the same detector the wizard and daemon use. Binaries
 * are fake executables in a temp dir put on PATH. The home/Homebrew sweep is
 * replaced through `_setHarnessSearchPathForTesting`: Bun caches
 * `os.homedir()` at startup, so reassigning HOME would NOT stop a CLI
 * installed on the test box from deciding the result. The `--version` spawn
 * is replaced too, except in the narrow-PATH test, which runs it for real.
 */

import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { chmodSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createEngine, type Engine } from "../src/engine/index.ts";
import { _setHarnessVersionProbeForTesting } from "../src/engine/harnesses.ts";
import { _setHarnessSearchPathForTesting } from "../src/lib/harnessAvailability.ts";

const posix = process.platform !== "win32";
let root: string;
let bin: string;
let engine: Engine;
let savedPath: string | undefined;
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
  // Only the fake bin dir, on PATH and as the whole sweep.
  process.env.PATH = bin;
  _setHarnessSearchPathForTesting(async () => [bin]);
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
  _setHarnessSearchPathForTesting(undefined);
  process.env.PATH = savedPath;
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
      loginHint: "claude auth login",
    });
    expect(probed).toEqual([claude]);
  });

  test("missing CLIs are listed as not found, with no path, and are not spawned", async () => {
    fakeCli("pi");
    const list = await engine.harnesses.detect();
    const byId = Object.fromEntries(list.map((h) => [h.id, h]));
    expect(byId.claude).toMatchObject({ found: false, loginHint: "claude auth login" });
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

  test("the real version probe finds an `env node` CLI's adjacent node on a narrow PATH", async () => {
    // A Dock/launchd PATH has no node. An npm/Homebrew install puts `node`
    // beside the CLI, which launches via `#!/usr/bin/env node`; the probe must
    // get the launch PATH (the binary's own dir) or the version is lost.
    _setHarnessVersionProbeForTesting(undefined);
    const tools = join(root, "tools");
    mkdirSync(tools);
    const node = join(tools, "node");
    writeFileSync(node, '#!/bin/sh\necho "pi 1.8.0"\n');
    chmodSync(node, 0o755);
    const pi = join(tools, "pi");
    writeFileSync(pi, '#!/usr/bin/env node\nconsole.log("pi 1.8.0");\n');
    chmodSync(pi, 0o755);
    process.env.PATH = bin; // no node anywhere on it
    _setHarnessSearchPathForTesting(async () => [tools]);
    const p = (await engine.harnesses.detect()).find((h) => h.id === "pi-host")!;
    expect(p).toMatchObject({ found: true, path: pi, version: "pi 1.8.0" });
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
