/**
 * A group-bound task's fire posts its final reply into the group it is bound
 * to, and the loop stops itself when the group is gone.
 *
 * The rule this serves: work @mentioned to a phantom in a PhantomChat group
 * runs on a timer, and the group gets an update card each fire (the runtime
 * posts the final text) until the work is done, the phantom is removed, or the
 * owner says stop.
 */
import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { runTaskWake, runTick } from "../src/cli/tick.ts";
import type { PostGroupMessageInput, PostGroupMessageResult } from "../src/cli/groupPost.ts";
import type { Config } from "../src/config.ts";
import type { Harness, HarnessChunk, HarnessRequest } from "../src/harnesses/types.ts";
import { openTaskStore, type TaskStore } from "../src/lib/tasks.ts";
import { openMemoryStore, type MemoryStore } from "../src/memory/store.ts";

const CONVERSATION = "phantomchat:group:abc123";

class ScriptedHarness implements Harness {
  invocations = 0;
  constructor(
    public readonly id: string,
    private readonly script: HarnessChunk[],
  ) {}
  async available(): Promise<boolean> {
    return true;
  }
  async *invoke(_req: HarnessRequest): AsyncGenerator<HarnessChunk> {
    this.invocations++;
    for (const c of this.script) yield c;
  }
}

const PASS_SCREEN = async () => ({ action: "pass" as const, score: 0, reason: "test" });

let workdir: string;
let store: TaskStore;
let memory: MemoryStore;
let config: Config;
let agentDir: string;
const posts: PostGroupMessageInput[] = [];

beforeEach(async () => {
  workdir = await mkdtemp(join(tmpdir(), "phantombot-group-tick-"));
  process.env.XDG_STATE_HOME = workdir;
  store = await openTaskStore(join(workdir, "tasks.sqlite"));
  memory = await openMemoryStore(join(workdir, "memory.sqlite"));
  agentDir = join(workdir, "personas", "phantom");
  await mkdir(agentDir, { recursive: true });
  await writeFile(join(agentDir, "BOOT.md"), "# Phantom\n", "utf8");
  // The persona remembers the group (two other members) — that member list is
  // what a group post is gift-wrapped for.
  await writeFile(
    join(agentDir, "phantomchat-groups.json"),
    JSON.stringify({ [CONVERSATION]: { name: "Rust port", seen: ["aa".repeat(32), "bb".repeat(32)] } }),
  );
  config = {
    defaultPersona: "phantom",
    harnessIdleTimeoutMs: 5000, harnessHardTimeoutMs: 5000, harnessStartupTimeoutMs: 5000,
    personasDir: join(workdir, "personas"),
    memoryDbPath: join(workdir, "memory.sqlite"),
    configPath: join(workdir, "config.toml"),
    harnesses: {
      chain: ["claude"],
      claude: { bin: "claude", model: "opus", fallbackModel: "sonnet" },
      pi: { bin: "pi", maxPayloadBytes: 1 },
    },
    channels: {},
    embeddings: { provider: "none" },
    voice: { provider: "none" },
  } as unknown as Config;
  posts.length = 0;
});

afterEach(async () => {
  store.close();
  await memory.close();
  await rm(workdir, { recursive: true, force: true });
});

const postSeam = async (input: PostGroupMessageInput): Promise<PostGroupMessageResult> => {
  posts.push(input);
  return { ok: true, conversation: input.conversation, members: 2 };
};

const failingSeam = (reason: "left" | "unknown-group" | "send-failed") =>
  async (input: PostGroupMessageInput): Promise<PostGroupMessageResult> => {
    posts.push(input);
    return { ok: false, reason, error: `${input.conversation}: ${reason}` };
  };

function boundTask(
  now: Date,
  opts: { deliverTo?: string | null; trusted?: boolean } = {},
) {
  const deliverTo = opts.deliverTo === undefined ? CONVERSATION : opts.deliverTo;
  const r = store.add({
    persona: "phantom",
    schedule: "*/10 * * * *",
    prompt: "do the next step",
    description: "group loop",
    now,
    trusted: opts.trusted ?? true,
    ...(deliverTo ? { deliverTo } : {}),
  });
  if (!r.ok) throw new Error(r.error);
  return r.task;
}

function wakeInput(harness: Harness, postGroup?: typeof postSeam) {
  return {
    config,
    taskStore: store,
    memory,
    harnesses: [harness],
    screen: PASS_SCREEN,
    postGroup: postGroup ?? postSeam,
    out: { write() {} },
    err: { write() {} },
  };
}

describe("runTaskWake — group delivery", () => {
  test("a bound task posts its final reply into the group", async () => {
    const now = new Date("2026-12-21T10:00:00Z");
    const task = boundTask(now);
    const harness = new ScriptedHarness("h", [
      { type: "done", finalText: "Loop card: step 2 done." },
    ]);
    const code = await runTaskWake(task.id, wakeInput(harness) as never);
    expect(code).toBe(0);
    expect(posts).toHaveLength(1);
    const first = posts[0]!;
    expect(first.conversation).toBe(CONVERSATION);
    expect(first.persona).toBe("phantom");
    expect(first.text).toBe("Loop card: step 2 done.");
    // The fire is still recorded as usual.
    expect(store.taskRuns(task.id).at(-1)?.status).toBe("ok");
  });

  test("an unbound task posts nothing", async () => {
    const now = new Date("2026-12-21T10:00:00Z");
    const task = boundTask(now, { deliverTo: null });
    const harness = new ScriptedHarness("h", [{ type: "done", finalText: "quiet" }]);
    const code = await runTaskWake(task.id, wakeInput(harness) as never);
    expect(code).toBe(0);
    expect(posts).toHaveLength(0);
  });

  test("a held fire posts nothing and stays bound", async () => {
    const now = new Date("2026-12-21T10:00:00Z");
    // Untrusted: a trusted wake skips the judge, so only this one can be held.
    const task = boundTask(now, { trusted: false });
    const harness = new ScriptedHarness("h", [{ type: "done", finalText: "x" }]);
    const code = await runTaskWake(task.id, {
      ...wakeInput(harness),
      screen: async () => ({ action: "hold", score: 95, reason: "suspicious" }) as never,
    } as never);
    expect(code).toBe(0);
    expect(posts).toHaveLength(0);
    expect(store.get(task.id)!.active).toBe(true);
  });

  test("a delivery failure because the group is gone stops the loop", async () => {
    const now = new Date("2026-12-21T10:00:00Z");
    const task = boundTask(now);
    const harness = new ScriptedHarness("h", [{ type: "done", finalText: "card" }]);
    await runTaskWake(task.id, wakeInput(harness, failingSeam("left") as never) as never);
    expect(store.get(task.id)!.active).toBe(false);
    // The reason is on the record, in task_runs.
    expect(store.taskRuns(task.id).at(-1)?.outputExcerpt).toContain("group task stopped");
  });

  test("a transient send failure does NOT stop the loop", async () => {
    const now = new Date("2026-12-21T10:00:00Z");
    const task = boundTask(now);
    const harness = new ScriptedHarness("h", [{ type: "done", finalText: "card" }]);
    await runTaskWake(task.id, wakeInput(harness, failingSeam("send-failed") as never) as never);
    expect(store.get(task.id)!.active).toBe(true);
  });
});

describe("a group-bound task whose group is gone", () => {
  test("the wake child deactivates it without running the harness", async () => {
    const now = new Date("2026-12-21T10:00:00Z");
    const task = boundTask(now, { deliverTo: "phantomchat:group:never-seen" });
    const harness = new ScriptedHarness("h", [{ type: "done", finalText: "x" }]);
    const code = await runTaskWake(task.id, wakeInput(harness) as never);
    expect(code).toBe(0);
    expect(harness.invocations).toBe(0);
    expect(posts).toHaveLength(0);
    expect(store.get(task.id)!.active).toBe(false);
    expect(store.taskRuns(task.id).at(-1)?.outputExcerpt).toContain("no member list");
  });

  test("the dispatcher stops it at selection, spawning no wake at all", async () => {
    const now = new Date("2026-12-21T10:00:00Z");
    const task = boundTask(now, { deliverTo: "phantomchat:group:never-seen" });
    let spawned = 0;
    const code = await runTick({
      config,
      taskStore: store,
      memory,
      now: new Date(now.getTime() + 11 * 60 * 1000),
      lockPath: join(workdir, "tick.lock"),
      spawnWake: async () => {
        spawned++;
      },
    } as never);
    expect(code).toBe(0);
    expect(spawned).toBe(0);
    expect(store.get(task.id)!.active).toBe(false);
    expect(store.taskRuns(task.id).at(-1)?.outputExcerpt).toContain("no member list");
  });

  test("removal by the admin (left=true) stops the loop too", async () => {
    await writeFile(
      join(agentDir, "phantomchat-groups.json"),
      JSON.stringify({ [CONVERSATION]: { seen: ["aa".repeat(32)], left: true } }),
    );
    const now = new Date("2026-12-21T10:00:00Z");
    const task = boundTask(now);
    const harness = new ScriptedHarness("h", [{ type: "done", finalText: "x" }]);
    const code = await runTaskWake(task.id, wakeInput(harness) as never);
    expect(code).toBe(0);
    expect(harness.invocations).toBe(0);
    expect(store.get(task.id)!.active).toBe(false);
    expect(store.taskRuns(task.id).at(-1)?.outputExcerpt).toContain("removed");
  });
});
