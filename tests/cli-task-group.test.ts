/**
 * Group-bound task loops: `task add --group`, the `group post` primitive and
 * the resolvers they share.
 *
 * The point of the feature: when the owner @mentions a phantom with work in a
 * PhantomChat group, the phantom can open ONE timer loop bound to that group
 * (`task add --group … --every 10m --trusted`), and every fire posts its final
 * reply into the group — no nudging, no second loop, and the loop dies when the
 * phantom is removed from the group.
 */
import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

import {
  groupAddRefusal,
  runTaskAdd,
  runTaskList,
  runTaskShow,
} from "../src/cli/task.ts";
import { runGroupPost } from "../src/cli/group.ts";
import { postGroupMessage } from "../src/cli/groupPost.ts";
import {
  groupConversation,
  resolveGroupTarget,
} from "../src/channels/phantomchat/groupPost.ts";
import { GroupStateStore } from "../src/channels/phantomchat/groupState.ts";
import type { Config } from "../src/config.ts";
import { generateIdentity } from "../src/lib/nostrIdentity.ts";
import { openTaskStore, type TaskStore } from "../src/lib/tasks.ts";
import type { LocalToolsPool } from "../src/channels/phantomchat/localTools.ts";

class CaptureStream {
  chunks: string[] = [];
  write(s: string | Uint8Array): boolean {
    this.chunks.push(typeof s === "string" ? s : new TextDecoder().decode(s));
    return true;
  }
  get text(): string {
    return this.chunks.join("");
  }
}

const CONVERSATION = "phantomchat:group:abc123";

let workdir: string;
let store: TaskStore;
let config: Config;
let agentDir: string;

beforeEach(async () => {
  workdir = await mkdtemp(join(tmpdir(), "phantombot-group-task-"));
  process.env.XDG_DATA_HOME = join(workdir, "xdg-data");
  agentDir = join(workdir, "personas", "phantom");
  await mkdir(agentDir, { recursive: true });
  // A persona with a PhantomChat channel and one remembered group (two other
  // members: the principal and a teammate).
  await writeFile(join(agentDir, "identity.json"), JSON.stringify({ nsec: generateIdentity().nsec }));
  await writeFile(
    join(agentDir, "phantomchat.json"),
    JSON.stringify({ relays: ["wss://relay.example"], allowed_npubs: [generateIdentity().npub] }),
  );
  await writeFile(
    join(agentDir, "phantomchat-groups.json"),
    JSON.stringify({ [CONVERSATION]: { name: "Rust port", seen: ["aa".repeat(32), "bb".repeat(32)] } }),
  );
  store = await openTaskStore(join(workdir, "tasks.sqlite"));
  config = {
    defaultPersona: "phantom",
    harnessIdleTimeoutMs: 1000, harnessHardTimeoutMs: 1000, harnessStartupTimeoutMs: 1000,
    personasDir: join(workdir, "personas"),
    memoryDbPath: join(workdir, "tasks.sqlite"),
    configPath: join(workdir, "config.toml"),
    harnesses: {
      chain: ["claude"],
      claude: { bin: "claude", model: "opus", fallbackModel: "sonnet" },
      pi: { bin: "pi", maxPayloadBytes: 1 },
    },
    channels: {},
  } as unknown as Config;
});

afterEach(async () => {
  store.close();
  await rm(workdir, { recursive: true, force: true });
});

const add = (over: Record<string, unknown> = {}, env: NodeJS.ProcessEnv = {}) => {
  const out = new CaptureStream();
  const err = new CaptureStream();
  return runTaskAdd({
    config,
    store,
    every: "10m",
    prompt: "next step",
    description: "rust port loop",
    trusted: true,
    env,
    out,
    err,
    ...over,
  }).then((code) => ({ code, out: out.text, err: err.text }));
};

describe("groupConversation", () => {
  test("accepts a conversation key or a bare group id, and nothing else", () => {
    expect(groupConversation(CONVERSATION)).toBe(CONVERSATION);
    expect(groupConversation("abc123")).toBe(CONVERSATION);
    expect(groupConversation("  abc123 ")).toBe(CONVERSATION);
    // A DM or another channel is not a group, and neither is a path.
    expect(groupConversation("phantomchat:dm:xyz")).toBeUndefined();
    expect(groupConversation("a/b")).toBeUndefined();
    expect(groupConversation("phantomchat:group:")).toBeUndefined();
    expect(groupConversation("")).toBeUndefined();
    expect(groupConversation(undefined)).toBeUndefined();
  });
});

describe("runTaskAdd --group", () => {
  test("the owner's shell binds a loop to a group", async () => {
    const r = await add({ group: "abc123" }, {});
    expect(r.code).toBe(0);
    expect(r.out).toContain(`delivery:    ${CONVERSATION}`);
    expect(store.get(1)!.deliverTo).toBe(CONVERSATION);
  });

  test("a trusted turn binds one too", async () => {
    const r = await add({ group: CONVERSATION }, { PHANTOMBOT_CONVERSATION: CONVERSATION, PHANTOMBOT_TRUSTED: "1" });
    expect(r.code).toBe(0);
    expect(store.get(1)!.deliverTo).toBe(CONVERSATION);
  });

  test.each([
    ["an untrusted turn", { PHANTOMBOT_TURN_ID: "t1" }],
    ["a sandboxed turn", { PHANTOMBOT_SECURITY_SESSION: "s", PHANTOMBOT_TRUSTED: "1" }],
    ["a command task (poller)", { PHANTOMBOT_COMMAND_TASK: "1" }],
  ] as const)("%s is refused and files nothing", async (_label, env) => {
    // Not trusted: --group alone must refuse these callers too.
    const r = await add({ group: CONVERSATION, trusted: false }, { ...env });
    expect(r.code).toBe(2);
    expect(r.err).toContain("--group");
    expect(store.list("phantom")).toHaveLength(0);
  });

  test("a reference that is not a group is refused", async () => {
    const r = await add({ group: "phantomchat:dm:x" }, {});
    expect(r.code).toBe(2);
    expect(r.err).toContain("not a PhantomChat group");
    expect(store.list("phantom")).toHaveLength(0);
  });

  test("--group on a --command task is refused from the shell too", async () => {
    const r = await add({ group: CONVERSATION, command: "/bin/job", trusted: false }, {});
    expect(r.code).toBe(2);
    expect(r.err).toContain("--group");
    expect(r.err).toContain("command task");
    expect(store.list("phantom")).toHaveLength(0);
  });

  test("a second loop for the same group is refused, naming the live one", async () => {
    await add({ group: CONVERSATION });
    const r = await add({ group: "abc123" }, {});
    expect(r.code).toBe(2);
    expect(r.err).toContain("already bound");
    expect(r.err).toContain("task 1");
    expect(store.list("phantom")).toHaveLength(1);
  });

  test("--replace cancels the live one and takes over", async () => {
    await add({ group: CONVERSATION });
    const r = await add({ group: CONVERSATION, replace: true }, {});
    expect(r.code).toBe(0);
    expect(r.out).toContain("cancelled task 1");
    expect(store.get(1)!.active).toBe(false);
    expect(store.get(2)!.deliverTo).toBe(CONVERSATION);
    expect(store.activeForDelivery("phantom", CONVERSATION).map((t) => t.id)).toEqual([2]);
  });

  test("a loop for another group is not blocked", async () => {
    await add({ group: CONVERSATION });
    const r = await add({ group: "phantomchat:group:other" }, {});
    expect(r.code).toBe(0);
  });

  test("list and show mark the delivery target", async () => {
    await add({ group: CONVERSATION });
    const list = new CaptureStream();
    await runTaskList({ config, store, out: list, err: new CaptureStream() });
    expect(list.text).toContain(`group=${CONVERSATION}`);
    const show = new CaptureStream();
    await runTaskShow({ id: 1, store, out: show, err: new CaptureStream() });
    expect(show.text).toContain(`delivery:     ${CONVERSATION}`);
  });
});

describe("groupAddRefusal", () => {
  test("allowed from the owner's shell and a trusted turn only", () => {
    expect(groupAddRefusal({}, undefined)).toBeUndefined();
    expect(groupAddRefusal({ PHANTOMBOT_TRUSTED: "1", PHANTOMBOT_TURN_ID: "t" }, undefined)).toBeUndefined();
    expect(groupAddRefusal({ PHANTOMBOT_TURN_ID: "t" }, undefined)).toContain("trusted turn");
    expect(groupAddRefusal({ PHANTOMBOT_SECURITY_SESSION: "s" }, undefined)).toContain("sandboxed");
    expect(groupAddRefusal({ PHANTOMBOT_COMMAND_TASK: "1" }, undefined)).toContain("command task");
  });

  // Lena's #877 finding: the env gate only fires inside a command fire, so
  // `task add --command … --group …` from the owner's shell used to be
  // accepted, storing deliver_to that no fire would ever post to (and holding
  // the one-loop-per-group slot).
  test("a command task is refused even from the owner's shell", () => {
    expect(groupAddRefusal({}, "/bin/job")).toContain("command task");
  });
});

describe("resolveGroupTarget", () => {
  test("a remembered group resolves to its id and members", () => {
    const r = resolveGroupTarget(agentDir, CONVERSATION);
    expect(r.ok).toBe(true);
    if (r.ok) {
      expect(r.target.groupId).toBe("abc123");
      expect(r.target.members).toHaveLength(2);
    }
  });

  test("a group this persona never took a turn in has no member list", () => {
    const r = resolveGroupTarget(agentDir, "phantomchat:group:never-seen");
    expect(r).toEqual({ ok: false, problem: "unknown-group" });
  });

  test("a group this persona was removed from refuses", async () => {
    await writeFile(
      join(agentDir, "phantomchat-groups.json"),
      JSON.stringify({ [CONVERSATION]: { seen: ["aa".repeat(32)], left: true } }),
    );
    expect(resolveGroupTarget(agentDir, CONVERSATION)).toEqual({ ok: false, problem: "left" });
  });

  test("a DM reference is not a group", () => {
    expect(resolveGroupTarget(agentDir, "phantomchat:dm:x")).toEqual({
      ok: false,
      problem: "bad-conversation",
    });
  });

  // Kai's #877 finding: the live listener records group state under the raw
  // channel conversation id (`group:<id>`), while a task carries the
  // persona-facing key (`phantomchat:group:<id>`). Both name one group.
  test("resolves a group from the state the live listener actually writes", async () => {
    const principal = "aa".repeat(32);
    const teammate = "bb".repeat(32);
    await writeFile(
      join(agentDir, "phantomchat-groups.json"),
      JSON.stringify({ "group:abc123": { name: "Rust port", seen: [principal, teammate], roster: [principal, teammate] } }),
    );
    const r = resolveGroupTarget(agentDir, CONVERSATION);
    expect(r.ok).toBe(true);
    if (r.ok) {
      expect(r.target.groupId).toBe("abc123");
      expect(r.target.members).toEqual([principal, teammate]);
    }
    // And `left` recorded under the listener key refuses.
    await writeFile(
      join(agentDir, "phantomchat-groups.json"),
      JSON.stringify({ "group:abc123": { seen: [principal], roster: [principal], left: true } }),
    );
    expect(resolveGroupTarget(agentDir, CONVERSATION)).toEqual({ ok: false, problem: "left" });
  });

  test("the current roster wins over the last-shown snapshot", async () => {
    const principal = "aa".repeat(32);
    const removed = "cc".repeat(32);
    const added = "dd".repeat(32);
    await writeFile(
      join(agentDir, "phantomchat-groups.json"),
      JSON.stringify({
        "group:abc123": { seen: [principal, removed], roster: [principal, added] },
      }),
    );
    const r = resolveGroupTarget(agentDir, CONVERSATION);
    expect(r.ok).toBe(true);
    if (r.ok) expect(r.target.members).toEqual([principal, added]);
  });
});

describe("GroupStateStore key + roster", () => {
  test("both key forms address one entry, and the roster persists", () => {
    const state = new GroupStateStore(agentDir);
    const principal = "aa".repeat(32);
    const teammate = "bb".repeat(32);
    // Written under the listener key, read under the task key.
    state.setRoster("group:abc123", [principal, teammate]);
    expect(state.roster(CONVERSATION)).toEqual([principal, teammate]);
    expect(new GroupStateStore(agentDir).roster(CONVERSATION)).toEqual([principal, teammate]);
    // A membership change between turns updates it.
    state.setRoster("group:abc123", [principal]);
    expect(new GroupStateStore(agentDir).roster(CONVERSATION)).toEqual([principal]);
    // Removal under the task key is visible under the listener key.
    state.markLeft(CONVERSATION);
    expect(new GroupStateStore(agentDir).left("group:abc123")).toBe(true);
    state.clearLeft("group:abc123");
    expect(state.left(CONVERSATION)).toBe(false);
  });
});

describe("GroupStateStore.left", () => {
  test("records the removal, survives a reload, and clears on a turn in the group", () => {
    const state = new GroupStateStore(agentDir);
    state.setSeen(CONVERSATION, ["aa".repeat(32)]);
    expect(state.left(CONVERSATION)).toBe(false);
    state.markLeft(CONVERSATION);
    expect(state.left(CONVERSATION)).toBe(true);
    // Persisted: a second store reading the same file sees it.
    expect(new GroupStateStore(agentDir).left(CONVERSATION)).toBe(true);
    // Back in the group on a turn (re-added): the mark clears.
    state.setSeen(CONVERSATION, ["aa".repeat(32)]);
    expect(state.left(CONVERSATION)).toBe(false);
  });
});

describe("postGroupMessage", () => {
  const sent: Array<{ groupId: string; members: string[]; text: string }> = [];
  const fakePool = (): LocalToolsPool => ({ close() {} }) as unknown as LocalToolsPool;
  const send = async (args: { groupId: string; members: string[]; text: string }) => {
    sent.push({ groupId: args.groupId, members: args.members, text: args.text });
  };

  beforeEach(() => {
    sent.length = 0;
  });

  test("posts the exact text to the group's members", async () => {
    const r = await postGroupMessage({
      config,
      persona: "phantom",
      conversation: CONVERSATION,
      text: "loop card: step 2 of 5",
      makePool: fakePool,
      send,
    });
    expect(r).toEqual({ ok: true, conversation: CONVERSATION, members: 2 });
    expect(sent).toHaveLength(1);
    const first = sent[0]!;
    expect(first.groupId).toBe("abc123");
    expect(first.text).toBe("loop card: step 2 of 5");
    expect(first.members).toHaveLength(2);
  });

  test("an unknown group is refused, not sent", async () => {
    const r = await postGroupMessage({
      config,
      persona: "phantom",
      conversation: "phantomchat:group:never-seen",
      text: "x",
      makePool: fakePool,
      send,
    });
    expect(r).toMatchObject({ ok: false, reason: "unknown-group" });
    expect(sent).toHaveLength(0);
  });

  test("a removed group is refused, not sent", async () => {
    await writeFile(
      join(agentDir, "phantomchat-groups.json"),
      JSON.stringify({ [CONVERSATION]: { seen: ["aa".repeat(32)], left: true } }),
    );
    const r = await postGroupMessage({
      config,
      persona: "phantom",
      conversation: CONVERSATION,
      text: "x",
      makePool: fakePool,
      send,
    });
    expect(r).toMatchObject({ ok: false, reason: "left" });
  });

  test("a persona without a PhantomChat channel is refused", async () => {
    const r = await postGroupMessage({
      config,
      persona: "nobody",
      conversation: CONVERSATION,
      text: "x",
      makePool: fakePool,
      send,
    });
    expect(r).toMatchObject({ ok: false, reason: "no-channel" });
  });
});

describe("runGroupPost (phantombot group post)", () => {
  const fakePool = (): LocalToolsPool => ({ close() {} }) as unknown as LocalToolsPool;

  test("an untrusted turn may not post into a group", async () => {
    const err: string[] = [];
    const code = await runGroupPost({
      message: "hello",
      group: CONVERSATION,
      config,
      env: { PHANTOMBOT_TURN_ID: "t1" },
      makePool: fakePool,
      send: async () => {},
      out: () => {},
      err: (s) => err.push(s),
    });
    expect(code).toBe(1);
    expect(err.join("")).toContain("refused");
  });

  test("a trusted turn (or the owner's shell) posts, and says where", async () => {
    const out: string[] = [];
    const texts: string[] = [];
    const code = await runGroupPost({
      message: "status: on track",
      group: CONVERSATION,
      config,
      env: { PHANTOMBOT_TRUSTED: "1", PHANTOMBOT_CONVERSATION: CONVERSATION },
      makePool: fakePool,
      send: async (a) => {
        texts.push(a.text);
      },
      out: (s) => out.push(s),
      err: () => {},
    });
    expect(code).toBe(0);
    expect(texts).toEqual(["status: on track"]);
    expect(out.join("")).toContain(CONVERSATION);
  });

  test("an empty message is refused", async () => {
    const err: string[] = [];
    const code = await runGroupPost({
      message: "   ",
      group: CONVERSATION,
      config,
      env: {},
      makePool: fakePool,
      send: async () => {},
      out: () => {},
      err: (s) => err.push(s),
    });
    expect(code).toBe(2);
    expect(err.join("")).toContain("nothing to post");
  });
});
