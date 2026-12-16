/**
 * Heartbeat-driven pi model-catalog refresh (lib/embeddedPi.ts
 * `refreshPiModelsIfStale`).
 *
 * Phantombot runs pi `--offline`, so without this a headless host never writes
 * `models-store.json` and new OpenRouter models stay invisible until the next
 * binary. The guards pinned here:
 *
 *   - THROTTLE: `update --models` always forces a download, and the heartbeat
 *     fires every 30 min, so the interval must be enforced here — by the store
 *     mtime AND an attempt marker touched before the spawn (an unreachable
 *     registry never writes the store, and must not mean a spawn per heartbeat).
 *   - NEVER CREATES the agent dir (it would make the first turn skip the legacy
 *     absorb).
 *   - NEVER THROWS, and survives an async ENOENT `error` event.
 */

import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { EventEmitter } from "node:events";
import { existsSync, mkdirSync, mkdtempSync, rmSync, statSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import {
  ENV_PI_MODELS_SYNC_OFF,
  PI_MODELS_REFRESH_INTERVAL_MS,
  PI_MODELS_REFRESH_MARKER,
  refreshPiModelsIfStale,
} from "../src/lib/embeddedPi.ts";
import { ENV_PI_AGENT_DIR, nativeAgentDir } from "../src/lib/nativeAgentDir.ts";

class FakeChild extends EventEmitter {
  unrefed = false;
  unref(): void {
    this.unrefed = true;
  }
}

function recorder(opts: { throwSync?: boolean } = {}) {
  const calls: { cmd: string; args: string[]; opts: Record<string, unknown> }[] = [];
  const children: FakeChild[] = [];
  const spawnImpl = (cmd: string, args: string[], o: object) => {
    calls.push({ cmd, args, opts: o as Record<string, unknown> });
    if (opts.throwSync) throw new Error("EACCES");
    const c = new FakeChild();
    children.push(c);
    return c;
  };
  return { spawnImpl, calls, children };
}

const ENV: NodeJS.ProcessEnv = { PATH: "/usr/bin", HOME: "/home/x" };
const H = PI_MODELS_REFRESH_INTERVAL_MS;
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

function run(r: ReturnType<typeof recorder>, now: number, env: NodeJS.ProcessEnv = ENV, persona = "kai") {
  return refreshPiModelsIfStale({ persona, dataHome, env, now, spawnImpl: r.spawnImpl });
}

function age(path: string, ms: number) {
  const t = new Date(ms);
  utimesSync(path, t, t);
}

describe("refreshPiModelsIfStale", () => {
  test("no store yet → spawns `update --models` scoped to the persona's agent dir", () => {
    const r = recorder();
    expect(run(r, T0)).toBe(true);
    const { args, opts } = r.calls[0]!;
    expect(args.slice(-2)).toEqual(["update", "--models"]);
    expect((opts.env as Record<string, string>)[ENV_PI_AGENT_DIR]).toBe(agentDir);
    expect(opts.detached).toBe(true);
    expect(r.children[0]!.unrefed).toBe(true);
    expect(statSync(join(agentDir, PI_MODELS_REFRESH_MARKER)).mtimeMs).toBe(T0);
  });

  test("a fresh models-store.json skips the refresh", () => {
    const store = join(agentDir, "models-store.json");
    writeFileSync(store, "{}");
    age(store, T0 - H + 60_000);
    const r = recorder();
    expect(run(r, T0)).toBe(false);
    expect(r.calls).toHaveLength(0);
  });

  test("a stale models-store.json is refreshed", () => {
    const store = join(agentDir, "models-store.json");
    writeFileSync(store, "{}");
    age(store, T0 - H - 1);
    const r = recorder();
    expect(run(r, T0)).toBe(true);
  });

  test("failed refresh (store never written) retries once per interval, not every heartbeat", () => {
    const r = recorder();
    expect(run(r, T0)).toBe(true);
    // Heartbeats every 30 min: none spawn until the interval has passed.
    for (let t = T0 + 30 * 60_000; t < T0 + H; t += 30 * 60_000) expect(run(r, t)).toBe(false);
    expect(r.calls).toHaveLength(1);
    expect(run(r, T0 + H)).toBe(true);
    expect(r.calls).toHaveLength(2);
  });

  test("never creates a missing agent dir", () => {
    const r = recorder();
    expect(run(r, T0, ENV, "jake")).toBe(false);
    expect(existsSync(nativeAgentDir(dataHome, "jake"))).toBe(false);
    expect(r.calls).toHaveLength(0);
  });

  test("opt-outs: PI_OFFLINE and the sync-off switch", () => {
    for (const env of [{ ...ENV, PI_OFFLINE: "1" }, { ...ENV, [ENV_PI_MODELS_SYNC_OFF]: "1" }]) {
      const r = recorder();
      expect(run(r, T0, env)).toBe(false);
      expect(r.calls).toHaveLength(0);
    }
  });

  test("never throws: sync spawn failure and async ENOENT are swallowed", () => {
    expect(run(recorder({ throwSync: true }), T0)).toBe(false);
    const r = recorder();
    expect(run(r, T0 + 2 * H)).toBe(true);
    expect(() => r.children[0]!.emit("error", new Error("ENOENT"))).not.toThrow();
  });
});
