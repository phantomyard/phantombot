/**
 * Heartbeat-driven pi model-catalog refresh (lib/embeddedPi.ts
 * `refreshPiModelsIfStale`).
 *
 * Phantombot runs pi `--offline`, so without this a headless host never writes
 * `models-store.json` and new OpenRouter models stay invisible until the next
 * binary. The guards pinned here:
 *
 *   - LIFETIME: the child is AWAITED (not detached) with a bounded timeout. The
 *     heartbeat is a systemd oneshot with KillMode=control-group, so a detached
 *     child is killed the moment the heartbeat exits (PR #840 review).
 *   - THROTTLE: `update --models` always forces a download, and the heartbeat
 *     fires every 30 min, so the interval must be enforced here. Success → next
 *     refresh one interval out; failure (non-zero, timeout, ENOENT) → retry
 *     after retryMs, never per heartbeat and never a silent 4 h gap.
 *   - NEVER CREATES the agent dir (it would make the first turn skip the legacy
 *     absorb).
 *   - NEVER REJECTS.
 */

import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { EventEmitter } from "node:events";
import { existsSync, mkdirSync, mkdtempSync, rmSync, statSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import {
  embeddedPiChildEnv,
  ENV_PI_MODELS_SYNC_OFF,
  PI_MODELS_REFRESH_INTERVAL_MS,
  PI_MODELS_REFRESH_MARKER,
  PI_MODELS_REFRESH_RETRY_MS,
  refreshPiModelsIfStale,
} from "../src/lib/embeddedPi.ts";
import { ENV_PI_AGENT_DIR, nativeAgentDir } from "../src/lib/nativeAgentDir.ts";

class FakeChild extends EventEmitter {
  unrefed = false;
  killed: string | undefined;
  unref(): void {
    this.unrefed = true;
  }
  kill(sig?: string): void {
    this.killed = sig ?? "SIGTERM";
  }
}

type Behaviour = { exit: number } | "enoent" | "hang" | "throw";

function recorder(behaviour: Behaviour = { exit: 0 }) {
  const calls: { cmd: string; args: string[]; opts: Record<string, unknown> }[] = [];
  const children: FakeChild[] = [];
  const spawnImpl = (cmd: string, args: string[], o: object) => {
    calls.push({ cmd, args, opts: o as Record<string, unknown> });
    if (behaviour === "throw") throw new Error("EACCES");
    const c = new FakeChild();
    children.push(c);
    setTimeout(() => {
      if (behaviour === "enoent") c.emit("error", new Error("ENOENT"));
      else if (behaviour !== "hang") c.emit("exit", behaviour.exit, null);
    }, 0);
    return c;
  };
  return { spawnImpl, calls, children };
}

const ENV: NodeJS.ProcessEnv = { PATH: "/usr/bin", HOME: "/home/x" };
const H = PI_MODELS_REFRESH_INTERVAL_MS;
const R = PI_MODELS_REFRESH_RETRY_MS;
const HB = 30 * 60_000;
const T0 = Date.UTC(2026, 11, 16, 12, 0, 0);
let dataHome: string;
let agentDir: string;

beforeEach(() => {
  dataHome = mkdtempSync(join(tmpdir(), "pb-pi-refresh-"));
  agentDir = nativeAgentDir(dataHome, "kai");
  mkdirSync(agentDir, { recursive: true });
});
afterEach(() => {
  rmSync(dataHome, { recursive: true, force: true });
});

function run(
  r: ReturnType<typeof recorder>,
  now: number,
  env: NodeJS.ProcessEnv = ENV,
  persona = "kai",
  timeoutMs?: number,
) {
  return refreshPiModelsIfStale({ persona, dataHome, env, now, spawnImpl: r.spawnImpl, timeoutMs });
}

function age(path: string, ms: number) {
  const t = new Date(ms);
  utimesSync(path, t, t);
}

describe("refreshPiModelsIfStale", () => {
  test("no store yet → awaits a NON-detached `update --models` scoped to the persona's agent dir", async () => {
    const r = recorder();
    expect(await run(r, T0)).toBe("refreshed");
    const { args, opts } = r.calls[0]!;
    expect(args.slice(-2)).toEqual(["update", "--models"]);
    expect((opts.env as Record<string, string>)[ENV_PI_AGENT_DIR]).toBe(agentDir);
    // Detached + unref'd would outlive the heartbeat only to be killed by
    // systemd's control-group sweep when the oneshot exits.
    expect(opts.detached).toBe(false);
    expect(r.children[0]!.unrefed).toBe(false);
    expect(statSync(join(agentDir, PI_MODELS_REFRESH_MARKER)).mtimeMs).toBe(T0);
  });

  test("the child gets the native-turn base env (embeddedPiChildEnv), ambient env on top", async () => {
    // Compiled, embeddedPiChildEnv carries PI_PACKAGE_DIR: without it the child
    // pi reports VERSION 0.0.0 and pi.dev refuses it the catalog (404).
    const r = recorder();
    expect(await run(r, T0)).toBe("refreshed");
    const childEnv = r.calls[0]!.opts.env as Record<string, string>;
    for (const [k, v] of Object.entries(embeddedPiChildEnv(dataHome))) expect(childEnv[k]).toBe(v);
    expect(childEnv.PATH).toBe("/usr/bin");
  });

  test("the call does not resolve until the child exits", async () => {
    const r = recorder("hang");
    let settled = false;
    const p = run(r, T0, ENV, "kai", 60_000).then((o) => {
      settled = true;
      return o;
    });
    await new Promise((res) => setTimeout(res, 20));
    expect(settled).toBe(false);
    r.children[0]!.emit("exit", 0, null);
    expect(await p).toBe("refreshed");
  });

  test("a fresh models-store.json skips the refresh", async () => {
    const store = join(agentDir, "models-store.json");
    writeFileSync(store, "{}");
    age(store, T0 - H + 60_000);
    const r = recorder();
    expect(await run(r, T0)).toBe("skipped");
    expect(r.calls).toHaveLength(0);
  });

  test("a stale models-store.json is refreshed", async () => {
    const store = join(agentDir, "models-store.json");
    writeFileSync(store, "{}");
    age(store, T0 - H - 1);
    expect(await run(recorder(), T0)).toBe("refreshed");
  });

  test("success → no further refresh until a full interval has passed", async () => {
    const r = recorder();
    expect(await run(r, T0)).toBe("refreshed");
    for (let t = T0 + HB; t < T0 + H; t += HB) expect(await run(r, t)).toBe("skipped");
    expect(r.calls).toHaveLength(1);
    expect(await run(r, T0 + H)).toBe("refreshed");
  });

  test("failed refresh (non-zero exit) retries after retryMs, not every heartbeat and not 4 h later", async () => {
    const r = recorder({ exit: 1 });
    expect(await run(r, T0)).toBe("failed");
    for (let t = T0 + HB; t < T0 + R; t += HB) expect(await run(r, t)).toBe("skipped");
    expect(r.calls).toHaveLength(1);
    expect(await run(r, T0 + R)).toBe("failed");
    expect(r.calls).toHaveLength(2);
  });

  test("partial success (store written, then non-zero exit) still retries after retryMs", async () => {
    // pi persists each provider that succeeds even when another fails, so a
    // failed attempt can bump models-store.json. That write must not override
    // the backdated retry marker (PR #840 review).
    const store = join(agentDir, "models-store.json");
    const r = recorder({ exit: 1 });
    const orig = r.spawnImpl;
    r.spawnImpl = (cmd: string, args: string[], o: object) => {
      writeFileSync(store, "{\"partial\":true}");
      age(store, T0);
      return orig(cmd, args, o);
    };
    expect(await run(r, T0)).toBe("failed");
    expect(existsSync(store)).toBe(true);
    const ok = recorder();
    expect(await run(ok, T0 + R - 1)).toBe("skipped");
    expect(await run(ok, T0 + R)).toBe("refreshed");
    expect(ok.calls).toHaveLength(1);
  });

  test("partial success then timeout also retries after retryMs", async () => {
    const store = join(agentDir, "models-store.json");
    const r = recorder("hang");
    const orig = r.spawnImpl;
    r.spawnImpl = (cmd: string, args: string[], o: object) => {
      writeFileSync(store, "{}");
      age(store, T0);
      return orig(cmd, args, o);
    };
    expect(await run(r, T0, ENV, "kai", 5)).toBe("failed");
    expect(await run(recorder(), T0 + R)).toBe("refreshed");
  });

  test("a hung child is killed at the timeout and counts as failed", async () => {
    const r = recorder("hang");
    expect(await run(r, T0, ENV, "kai", 10)).toBe("failed");
    expect(r.children[0]!.killed).toBe("SIGKILL");
    expect(statSync(join(agentDir, PI_MODELS_REFRESH_MARKER)).mtimeMs).toBe(T0 - H + R);
  });

  test("never creates a missing agent dir", async () => {
    const r = recorder();
    expect(await run(r, T0, ENV, "jake")).toBe("skipped");
    expect(existsSync(nativeAgentDir(dataHome, "jake"))).toBe(false);
    expect(r.calls).toHaveLength(0);
  });

  test("opt-outs: PI_OFFLINE and the sync-off switch", async () => {
    for (const env of [{ ...ENV, PI_OFFLINE: "1" }, { ...ENV, [ENV_PI_MODELS_SYNC_OFF]: "1" }]) {
      const r = recorder();
      expect(await run(r, T0, env)).toBe("skipped");
      expect(r.calls).toHaveLength(0);
    }
  });

  test("never rejects: sync spawn failure and async ENOENT are absorbed", async () => {
    expect(await run(recorder("throw"), T0)).toBe("skipped");
    expect(await run(recorder("enoent"), T0 + 2 * H)).toBe("failed");
  });
});
