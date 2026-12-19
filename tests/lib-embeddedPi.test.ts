/**
 * The pi engine embedded in the phantombot binary (the `native` harness).
 *
 * Pins the contract the harness and the release build rely on: the exact pi
 * pin, the self-exec argv, the attribution (native only — it lives in the
 * `__pi` entry, which only native spawns), the extracted PI_PACKAGE_DIR assets,
 * and that the real engine actually runs through `__pi`.
 */

import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { EventEmitter } from "node:events";
import pkg from "../package.json" with { type: "json" };
import {
  attributionHeaders,
  EMBEDDED_PI_ASSETS_HASH,
  EMBEDDED_PI_SUBCOMMAND,
  EMBEDDED_PI_VERSION,
  embeddedPiAssetFiles,
  embeddedPiAssetsStatus,
  embeddedPiChildEnv,
  embeddedPiCommand,
  embeddedPiExtensionFactories,
  embeddedPiPackageDir,
  ENV_PHANTOMBOT_PI_COMMAND,
  ensureEmbeddedPiAssets,
  isCompiledBinary,
  PHANTOMBOT_APP_TITLE,
  PHANTOMBOT_APP_URL,
  phantombotAttributionExtension,
  reexecEmbeddedPi,
} from "../src/lib/embeddedPi.ts";

describe("embedded pi: pin and entry", () => {
  test("the engine version is pinned EXACTLY in package.json (no range)", () => {
    const deps = pkg.dependencies as Record<string, string>;
    expect(deps["@earendil-works/pi-coding-agent"]).toBe(EMBEDDED_PI_VERSION);
    expect(EMBEDDED_PI_VERSION).toMatch(/^\d+\.\d+\.\d+$/);
  });

  test("the CLI entry dispatches the embedded subcommand before the CLI", async () => {
    // The entry body lives in src/cliMain.ts (also the desktop engine's CLI).
    const entry = await readFile(join(import.meta.dir, "..", "src", "cliMain.ts"), "utf8");
    const dispatch = entry.indexOf("process.argv[2] === EMBEDDED_PI_SUBCOMMAND");
    expect(dispatch).toBeGreaterThan(-1);
    expect(dispatch).toBeLessThan(entry.indexOf("runMain("));
    expect(EMBEDDED_PI_SUBCOMMAND).toBe("__pi");
  });

  test("isCompiledBinary: bunfs / ~BUN module urls are compiled, a file url is not", () => {
    expect(isCompiledBinary("file:///$bunfs/root/phantombot")).toBe(true);
    expect(isCompiledBinary("file:///B:/~BUN/root/phantombot.exe")).toBe(true);
    expect(isCompiledBinary("file:///B:/%7EBUN/root/phantombot.exe")).toBe(true);
    expect(isCompiledBinary("file:///home/dev/phantombot/src/lib/embeddedPi.ts")).toBe(false);
  });

  test("embeddedPiCommand: compiled re-enters the binary; from source re-runs the entry", () => {
    expect(
      embeddedPiCommand({ execPath: "/usr/local/bin/phantombot", moduleUrl: "file:///$bunfs/root/x" }),
    ).toEqual(["/usr/local/bin/phantombot", "__pi"]);
    expect(
      embeddedPiCommand({ execPath: "/usr/bin/bun", moduleUrl: "file:///src/x.ts", entry: "/src/index.ts" }),
    ).toEqual(["/usr/bin/bun", "/src/index.ts", "__pi"]);
    const fromHere = embeddedPiCommand();
    expect(fromHere[fromHere.length - 1]).toBe("__pi");
    expect(fromHere[1]).toEndWith(join("src", "index.ts"));
  });
});

describe("attribution (native mode only)", () => {
  test("reports as Phantomyard's Phantombot, linking to phantombot.bot", () => {
    expect(PHANTOMBOT_APP_TITLE).toBe("Phantomyard's Phantombot");
    expect(PHANTOMBOT_APP_URL).toBe("https://phantombot.bot");
    expect(attributionHeaders()).toEqual({
      "HTTP-Referer": "https://phantombot.bot",
      "X-OpenRouter-Title": "Phantomyard's Phantombot",
      "X-Title": "Phantomyard's Phantombot",
    });
  });

  test("the extension stamps the headers IN PLACE (pi ignores the handler's return value)", () => {
    let handler: ((e: { headers?: Record<string, string | null | undefined> }) => unknown) | undefined;
    phantombotAttributionExtension({
      on: (event, h) => {
        expect(event).toBe("before_provider_headers");
        handler = h;
      },
    });
    const headers: Record<string, string | null | undefined> = {
      Authorization: "Bearer k",
      "X-Title": "pi",
    };
    handler!({ headers });
    expect(headers).toEqual({ Authorization: "Bearer k", ...attributionHeaders() });
  });
});

describe("PI_PACKAGE_DIR assets", () => {
  let dir: string;
  beforeEach(async () => {
    dir = await mkdtemp(join(tmpdir(), "phantombot-embedded-pi-"));
  });
  afterEach(async () => {
    await rm(dir, { recursive: true, force: true });
  });

  test("pi's package.json and both themes, in a version+hash stamped dir", () => {
    const files = embeddedPiAssetFiles();
    expect([...files.keys()].sort()).toEqual(["package.json", "theme/dark.json", "theme/light.json"]);
    expect(JSON.parse(files.get("package.json")!).version).toBe(EMBEDDED_PI_VERSION);
    expect(embeddedPiPackageDir("/data")).toBe(
      join("/data", "phantombot", "embedded-pi", `${EMBEDDED_PI_VERSION}-${EMBEDDED_PI_ASSETS_HASH}`),
    );
  });

  test("extract, detect drift, repair — and a no-op run writes nothing", async () => {
    expect(embeddedPiAssetsStatus(dir).drifted.sort()).toEqual([
      "package.json",
      "theme/dark.json",
      "theme/light.json",
    ]);
    expect(ensureEmbeddedPiAssets(dir).wrote.length).toBe(3);
    expect(embeddedPiAssetsStatus(dir).drifted).toEqual([]);
    expect(ensureEmbeddedPiAssets(dir).wrote).toEqual([]);

    await writeFile(join(dir, "theme", "dark.json"), "{}", "utf8");
    expect(embeddedPiAssetsStatus(dir).drifted).toEqual(["theme/dark.json"]);
    expect(ensureEmbeddedPiAssets(dir).wrote).toEqual(["theme/dark.json"]);
    expect(await readFile(join(dir, "theme", "dark.json"), "utf8")).toBe(
      embeddedPiAssetFiles().get("theme/dark.json")!,
    );
  });

  test("child env from source: delegate command set, no PI_PACKAGE_DIR (pi finds its real package)", () => {
    const env = embeddedPiChildEnv(dir);
    expect(JSON.parse(env[ENV_PHANTOMBOT_PI_COMMAND]!)).toEqual(embeddedPiCommand());
    expect(env.PI_PACKAGE_DIR).toBeUndefined();
  });
});

describe("the real engine", () => {
  test("`__pi --version` runs the embedded pi and prints its version", async () => {
    const home = await mkdtemp(join(tmpdir(), "phantombot-pi-home-"));
    try {
      const proc = Bun.spawn([...embeddedPiCommand(), "--version"], {
        stdout: "pipe",
        stderr: "pipe",
        env: { ...process.env, HOME: home, PI_OFFLINE: "1" },
      });
      const out = await new Response(proc.stdout).text();
      expect(await proc.exited).toBe(0);
      // What this pins: the embedded engine actually RUNS through `__pi` and
      // reports a release version. It deliberately does NOT compare against
      // EMBEDDED_PI_VERSION (the package.json pin), because upstream's published
      // artifact misreports its own version: @earendil-works/pi-coding-agent
      // 1.4.0 prints "1.0.4" from its CLI. That is upstream's bug, and equality
      // would turn it into a permanent red gate with no action available to us.
      expect(out.trim()).toMatch(/^\d+\.\d+\.\d+/);
    } finally {
      await rm(home, { recursive: true, force: true });
    }
  }, 60_000);
});

// runEmbeddedPi hands pi exactly the factory list (PR #706 review).
describe("embedded pi extensions", () => {
  test("the factory list includes the body-path guard (#718)", async () => {
    {
      const handlers: Array<(e: { toolName: string; input: unknown }) => unknown> = [];
      const api = { on: (_event: string, h: (e: { toolName: string; input: unknown }) => unknown) => { handlers.push(h); }, registerTool: () => {} };
      for (const f of embeddedPiExtensionFactories()) (f as (pi: unknown) => unknown)(api);
      const results = await Promise.all(
        handlers.map((h) => h({ toolName: "bash", input: { command: "gh pr review 1 --body @/tmp/r.md" } })),
      );
      expect(results.some((r) => (r as { block?: boolean } | undefined)?.block === true)).toBe(true);
    }
  });

  test("runEmbeddedPi passes embeddedPiExtensionFactories() to pi", async () => {
    const src = await readFile(join(import.meta.dir, "..", "src", "lib", "embeddedPi.ts"), "utf8");
    const body = src.slice(src.indexOf("export async function runEmbeddedPi("));
    const fn = body.slice(0, body.indexOf("\n}\n") + 2);
    expect(fn).toMatch(/extensionFactories:\s*embeddedPiExtensionFactories\(\)/);
  });
});

describe("hand-run __pi re-exec (PI_PACKAGE_DIR before pi loads)", () => {
  type Call = { cmd: string; argv: string[]; opts: { stdio?: unknown; env?: Record<string, string | undefined> } };
  function fakeSpawn(finish: (child: EventEmitter) => void) {
    const calls: Call[] = [];
    const killed: string[] = [];
    const fn = ((cmd: string, argv: string[], opts: Call["opts"]) => {
      calls.push({ cmd, argv, opts });
      const child = Object.assign(new EventEmitter(), {
        kill: (sig: string) => { killed.push(sig); return true; },
      });
      queueMicrotask(() => finish(child));
      return child;
    }) as never;
    return { fn, calls, killed };
  }

  test("re-runs the __pi entry with the args and PI_PACKAGE_DIR in env, inheriting stdio", async () => {
    const f = fakeSpawn((c) => c.emit("exit", 0, null));
    const code = await reexecEmbeddedPi(["--version"], "/data/pkg", f.fn);
    expect(code).toBe(0);
    expect(f.calls).toHaveLength(1);
    const [cmd, ...pre] = embeddedPiCommand();
    expect(f.calls[0]!.cmd).toBe(cmd!);
    expect(f.calls[0]!.argv).toEqual([...pre, "--version"]);
    expect(f.calls[0]!.opts.stdio).toBe("inherit");
    expect(f.calls[0]!.opts.env?.PI_PACKAGE_DIR).toBe("/data/pkg");
  });

  test("passes the child's exit code through", async () => {
    const f = fakeSpawn((c) => c.emit("exit", 3, null));
    expect(await reexecEmbeddedPi([], "/d", f.fn)).toBe(3);
  });

  test("a signal-killed child maps to 128+signal", async () => {
    const f = fakeSpawn((c) => c.emit("exit", null, "SIGTERM"));
    expect(await reexecEmbeddedPi([], "/d", f.fn)).toBe(128 + 15);
  });

  test("a spawn error resolves to 1, not a hang", async () => {
    const f = fakeSpawn((c) => c.emit("error", new Error("ENOENT")));
    const orig = process.stderr.write.bind(process.stderr);
    process.stderr.write = (() => true) as never;
    try {
      expect(await reexecEmbeddedPi([], "/d", f.fn)).toBe(1);
    } finally {
      process.stderr.write = orig;
    }
  });

  test("forwards SIGTERM to the child and removes its handlers afterwards", async () => {
    const before = process.listenerCount("SIGTERM");
    let child!: EventEmitter;
    const f = fakeSpawn((c) => { child = c; });
    const p = reexecEmbeddedPi([], "/d", f.fn);
    await Promise.resolve();
    expect(process.listenerCount("SIGTERM")).toBe(before + 1);
    process.listeners("SIGTERM").at(-1)!("SIGTERM");
    expect(f.killed).toEqual(["SIGTERM"]);
    child.emit("exit", 0, null);
    await p;
    expect(process.listenerCount("SIGTERM")).toBe(before);
  });
});
