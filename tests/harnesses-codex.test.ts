import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { chmod } from "node:fs/promises";
import { resolve } from "node:path";
import {
  CodexHarness,
  codexToolBoundary,
  isCodexSubagentActivity,
  parseCodexEvent,
  PHANTOMBOT_INJECTED_CODEX_FLAGS,
  PHANTOMBOT_JUDGE_CODEX_FLAGS,
  renderStdinPayload,
} from "../src/harnesses/codex.ts";
import type { HarnessChunk, HarnessRequest } from "../src/harnesses/types.ts";
import { isReasoningCapture } from "../src/harnesses/reasoningReplay.ts";

const FAKE_CODEX = resolve(__dirname, "fixtures/fake-codex.sh");

test("codex tool boundaries pair parallel item ids and ignore unmatched events", () => {
  expect(codexToolBoundary({ type: "item.started", item: { id: "a", type: "tool_call" } })).toEqual({ phase: "start", id: "a" });
  expect(codexToolBoundary({ type: "item.started", item: { id: "b", type: "tool_call" } })).toEqual({ phase: "start", id: "b" });
  expect(codexToolBoundary({ type: "item.completed", item: { id: "b", type: "tool_call" } })).toEqual({ phase: "end", id: "b" });
  expect(codexToolBoundary({ type: "item.completed", item: { type: "tool_call" } })).toBeUndefined();
  expect(codexToolBoundary({ type: "item.started", item: { id: "exec", type: "command_execution" } })).toEqual({ phase: "start", id: "exec" });
});

function newRequest(overrides: Partial<HarnessRequest> = {}): HarnessRequest {
  return {
    systemPrompt: "you are codex",
    userMessage: "hi",
    history: [],
    workingDir: process.cwd(),
    idleTimeoutMs: 5_000, hardTimeoutMs: 5_000,
    ...overrides,
  };
}

async function collect(
  iter: AsyncIterable<HarnessChunk>,
): Promise<HarnessChunk[]> {
  const chunks: HarnessChunk[] = [];
  for await (const c of iter) chunks.push(c);
  return chunks;
}

beforeEach(async () => {
  await chmod(FAKE_CODEX, 0o755);
});

afterEach(() => {
  delete process.env.FAKE_CODEX_MODE;
});

describe("renderStdinPayload (Codex)", () => {
  test("includes system prompt and wraps assistant history", () => {
    const out = renderStdinPayload(newRequest({
      history: [
        { role: "user", text: "q1" },
        { role: "assistant", text: "a1" },
      ],
      userMessage: "q2",
    }));
    expect(out).toContain("you are codex");
    expect(out).toContain("q1");
    expect(out).toContain("<previous_response>\na1\n</previous_response>");
    expect(out).toContain("q2");
  });
});

describe("parseCodexEvent", () => {
  test("agent_message -> text", () => {
    expect(parseCodexEvent({
      type: "item.completed",
      item: { type: "agent_message", text: "hello" },
    })).toEqual({ type: "text", text: "hello" });
  });

  test("turn.started -> heartbeat", () => {
    expect(parseCodexEvent({ type: "turn.started" })).toEqual({ type: "heartbeat" });
  });

  test("item.started tool -> progress (now captures the tool name; #218)", () => {
    expect(parseCodexEvent({
      type: "item.started",
      item: { type: "tool_call", name: "shell" },
    })).toEqual({
      type: "progress",
      note: "tool: shell",
      tool: { title: "tool: shell", name: "shell", kind: "execute", locations: [] },
    });
  });

  test("item.started tool with a command surfaces it in the title (#218)", () => {
    expect(parseCodexEvent({
      type: "item.started",
      item: { type: "tool_call", name: "shell", command: ["git", "status"] },
    })).toEqual({
      type: "progress",
      note: "shell: git status",
      tool: { title: "shell: git status", name: "shell", kind: "execute", locations: [], program: "git", phrase: "Checking git status" },
    });
  });

  test("turn.completed -> done-shaped stats carrier", () => {
    const c = asChunk(parseCodexEvent({ type: "turn.completed", usage: { output_tokens: 2 } }));
    expect(c?.type).toBe("done");
  });
});


// Narrow a widened ParseEventResult to a plain chunk (parsers return
// ReasoningCapture for thinking events; these legacy assertions only
// exercise pure-chunk paths).
const asChunk = (r: ReturnType<typeof parseCodexEvent>) => {
  if (isReasoningCapture(r)) throw new Error("unexpected reasoning capture");
  return r;
};

describe("CodexHarness.invoke", () => {
  const mkHarness = (model = "") => new CodexHarness({ bin: FAKE_CODEX, model });

  test("normal: emits text then done", async () => {
    process.env.FAKE_CODEX_MODE = "normal";
    const chunks = await collect(mkHarness("gpt-5.3-codex").invoke(newRequest()));
    const done = chunks.find((c) => c.type === "done");
    expect(chunks.some((c) => c.type === "text")).toBe(true);
    expect(done).toBeDefined();
    if (done?.type !== "done") return;
    expect(done.finalText).toContain("hello codex");
    expect(done.meta?.harnessId).toBe("codex");
  });

  test("narration-only exit 0 (no turn.completed) is a recoverable error, never a succeeded turn (#598)", async () => {
    process.env.FAKE_CODEX_MODE = "narration_only";
    const chunks = await collect(
      mkHarness().invoke(newRequest({ idleTimeoutMs: 2_000, hardTimeoutMs: 5_000 })),
    );
    expect(chunks.filter((c) => c.type === "done")).toHaveLength(0);
    const errors = chunks.filter((c) => c.type === "error");
    expect(errors).toHaveLength(1);
    expect(errors[0]).toMatchObject({ type: "error", recoverable: true });
    expect((errors[0] as { error: string }).error).toContain(
      "without a completion signal",
    );
  });

  test("toolsMode 'none' uses --sandbox read-only, NOT the YOLO bypass", async () => {
    process.env.FAKE_CODEX_MODE = "argv";
    const chunks = await collect(mkHarness().invoke(newRequest({ toolsMode: "none" })));
    const argv = chunks
      .filter((c) => c.type === "text")
      .map((c) => (c as { text: string }).text)
      .join("");
    expect(argv).toContain("--sandbox");
    expect(argv).toContain("read-only");
    expect(argv).not.toContain("--dangerously-bypass-approvals-and-sandbox");
  });

  test("a normal turn uses the YOLO bypass, NOT read-only", async () => {
    process.env.FAKE_CODEX_MODE = "argv";
    const chunks = await collect(mkHarness().invoke(newRequest()));
    const argv = chunks
      .filter((c) => c.type === "text")
      .map((c) => (c as { text: string }).text)
      .join("");
    expect(argv).toContain("--dangerously-bypass-approvals-and-sandbox");
    expect(argv).not.toContain("read-only");
  });

  test("a normal turn LOADS user config (no --ignore-user-config) so MCP connectors work, but keeps --ignore-rules", async () => {
    process.env.FAKE_CODEX_MODE = "argv";
    const chunks = await collect(mkHarness().invoke(newRequest()));
    const argv = chunks
      .filter((c) => c.type === "text")
      .map((c) => (c as { text: string }).text)
      .join("");
    // Workspace connectors live in ~/.codex/config.toml — must NOT be skipped.
    expect(argv).not.toContain("--ignore-user-config");
    // Persona stays authoritative: local rules/memory still ignored.
    expect(argv).toContain("--ignore-rules");
  });

  test("the tool-less judge stays fully isolated (--ignore-user-config)", async () => {
    process.env.FAKE_CODEX_MODE = "argv";
    const chunks = await collect(mkHarness().invoke(newRequest({ toolsMode: "none" })));
    const argv = chunks
      .filter((c) => c.type === "text")
      .map((c) => (c as { text: string }).text)
      .join("");
    expect(argv).toContain("--ignore-user-config");
  });

  test("non-zero exit -> recoverable error", async () => {
    process.env.FAKE_CODEX_MODE = "error";
    const chunks = await collect(mkHarness().invoke(newRequest()));
    const err = chunks.find((c) => c.type === "error");
    expect(err).toBeDefined();
    if (err?.type !== "error") return;
    expect(err.recoverable).toBe(true);
  });

  test("exit 127 -> terminal error", async () => {
    process.env.FAKE_CODEX_MODE = "notfound";
    const chunks = await collect(mkHarness().invoke(newRequest()));
    const err = chunks.find((c) => c.type === "error");
    if (err?.type !== "error") throw new Error("expected error chunk");
    expect(err.recoverable).toBe(false);
  });

  test("timeout path emits error and no done", async () => {
    process.env.FAKE_CODEX_MODE = "hang";
    const chunks = await collect(
      mkHarness().invoke(newRequest({ idleTimeoutMs: 100, hardTimeoutMs: 100 })),
    );
    expect(chunks.find((c) => c.type === "done")).toBeUndefined();
    const err = chunks.find((c) => c.type === "error");
    if (err?.type !== "error") throw new Error("expected error chunk");
    expect(err.error).toContain("timed out");
  });

  test("model heartbeats reset idle -> completes", async () => {
    process.env.FAKE_CODEX_MODE = "heartbeats";
    const chunks = await collect(
      mkHarness().invoke(
        newRequest({ idleTimeoutMs: 800, hardTimeoutMs: 10_000 }),
      ),
    );
    expect(chunks.some((c) => c.type === "heartbeat")).toBe(true);
    expect(chunks.some((c) => c.type === "error")).toBe(false);
    const done = chunks.find((c) => c.type === "done");
    if (done?.type !== "done") throw new Error("expected done chunk");
    expect(done.finalText).toContain("late finish");
  });

  test("silent in-flight tool suspends idle until completion", async () => {
    process.env.FAKE_CODEX_MODE = "tool-heartbeats";
    const chunks = await collect(
      mkHarness().invoke(
        newRequest({ idleTimeoutMs: 800, hardTimeoutMs: 10_000 }),
      ),
    );
    expect(chunks.some((c) => c.type === "heartbeat")).toBe(true);
    expect(chunks.some((c) => c.type === "progress")).toBe(true);
    expect(chunks.some((c) => c.type === "done")).toBe(true);
    expect(
      chunks.some((c) => c.type === "text" && c.text.includes("late finish")),
    ).toBe(true);
    expect(chunks.some((c) => c.type === "error")).toBe(false);
  });

  // Counterpart to the heartbeat test: productive text spaced under the idle
  // window must keep resetting the timer, so a turn that streams steadily for
  // longer than idleTimeoutMs still completes cleanly rather than idle-dying.
  test("steady productive output keeps resetting idle -> completes", async () => {
    process.env.FAKE_CODEX_MODE = "productive";
    const chunks = await collect(
      mkHarness().invoke(
        newRequest({ idleTimeoutMs: 800, hardTimeoutMs: 10_000 }),
      ),
    );
    expect(chunks.some((c) => c.type === "error")).toBe(false);
    const done = chunks.find((c) => c.type === "done");
    if (done?.type !== "done") throw new Error("expected done chunk");
    expect(done.finalText).toContain("chunk1");
    expect(done.finalText).toContain("chunk6");
  });

  test("argv includes injected memory override flags", async () => {
    process.env.FAKE_CODEX_MODE = "argv";
    const chunks = await collect(mkHarness("gpt-5.3-codex").invoke(newRequest()));
    const text = chunks
      .filter((c): c is Extract<HarnessChunk, { type: "text" }> => c.type === "text")
      .map((c) => c.text)
      .join(" ");
    for (const flag of PHANTOMBOT_INJECTED_CODEX_FLAGS) {
      expect(text).toContain(flag);
    }
    expect(text).toContain("-m gpt-5.3-codex");
  });
});

// ---------------------------------------------------------------------------
// Subagent lockdown. Product policy: no subagents, ever. codex's multi_agent
// feature is stable and ON by default, so every spawn disables it via -c
// overrides, and the parser tripwire turns any collab/sub-agent item into a
// recoverable error.
// ---------------------------------------------------------------------------

describe("codex subagent lockdown flags", () => {
  test("normal-turn flags disable multi_agent and multi_agent_v2", () => {
    const flags = PHANTOMBOT_INJECTED_CODEX_FLAGS.join(" ");
    expect(flags).toContain("-c features.multi_agent=false");
    expect(flags).toContain("-c features.multi_agent_v2=false");
  });

  test("judge flags disable multi_agent and multi_agent_v2 too", () => {
    const flags = PHANTOMBOT_JUDGE_CODEX_FLAGS.join(" ");
    expect(flags).toContain("-c features.multi_agent=false");
    expect(flags).toContain("-c features.multi_agent_v2=false");
  });
});

// ---------------------------------------------------------------------------
// Non-interactive hook trust. A `codex exec` spawn has no one to answer a hook
// trust prompt, so BOTH flag sets bypass it. `--ask-for-approval` is not a
// valid `codex exec` flag (exit 2) and must never be added.
// ---------------------------------------------------------------------------

describe("codex hook-trust bypass", () => {
  test("normal-turn flags bypass hook trust", () => {
    expect(PHANTOMBOT_INJECTED_CODEX_FLAGS).toContain("--dangerously-bypass-hook-trust");
  });

  test("judge flags bypass hook trust while KEEPING the read-only sandbox", () => {
    expect(PHANTOMBOT_JUDGE_CODEX_FLAGS).toContain("--dangerously-bypass-hook-trust");
    expect(PHANTOMBOT_JUDGE_CODEX_FLAGS).toContain("--sandbox");
    expect(PHANTOMBOT_JUDGE_CODEX_FLAGS).toContain("read-only");
    expect(PHANTOMBOT_JUDGE_CODEX_FLAGS).not.toContain(
      "--dangerously-bypass-approvals-and-sandbox",
    );
  });

  test("neither flag set passes --ask-for-approval (invalid on `codex exec`)", () => {
    for (const flags of [PHANTOMBOT_INJECTED_CODEX_FLAGS, PHANTOMBOT_JUDGE_CODEX_FLAGS]) {
      expect(flags.join(" ")).not.toContain("--ask-for-approval");
    }
  });
});

describe("isCodexSubagentActivity", () => {
  test("flags collab_* item types", () => {
    for (const t of [
      "collab_agent_spawn_begin",
      "collab_agent_spawn_end",
      "collab_agent_interaction_begin",
      "collab_agent_tool_call",
      "collab_waiting_begin",
    ]) {
      expect(isCodexSubagentActivity(t, undefined)).toBe(true);
    }
    expect(isCodexSubagentActivity("sub_agent_activity", undefined)).toBe(true);
  });

  test("flags the agent tool names regardless of item type", () => {
    for (const n of ["spawn_agent", "resume_agent", "close_agent", "wait_agent"]) {
      expect(isCodexSubagentActivity("tool_call", n)).toBe(true);
    }
  });

  test("ignores ordinary items", () => {
    expect(isCodexSubagentActivity("agent_message", undefined)).toBe(false);
    expect(isCodexSubagentActivity("command_execution", "bash")).toBe(false);
    expect(isCodexSubagentActivity(undefined, undefined)).toBe(false);
  });
});

describe("parseCodexEvent subagent tripwire", () => {
  const tripwireChunk = (r: ReturnType<typeof parseCodexEvent>) => {
    if (isReasoningCapture(r)) throw new Error("unexpected reasoning capture");
    return r;
  };

  test("a collab_agent_spawn item becomes a recoverable error", () => {
    const chunk = tripwireChunk(parseCodexEvent({
      type: "item.started",
      item: { type: "collab_agent_spawn_begin", name: "spawn_agent" },
    }));
    expect(chunk?.type).toBe("error");
    if (chunk?.type === "error") {
      expect(chunk.recoverable).toBe(true);
      expect(chunk.terminal).toBe(true);
      expect(chunk.error).toContain("subagent activity");
    }
  });

  test("a spawn_agent tool call becomes a recoverable error, not progress", () => {
    const chunk = tripwireChunk(parseCodexEvent({
      type: "item.started",
      item: { type: "tool_call", name: "spawn_agent" },
    }));
    expect(chunk?.type).toBe("error");
    if (chunk?.type === "error") {
      expect(chunk.recoverable).toBe(true);
      expect(chunk.terminal).toBe(true);
    }
  });

  test("a completed sub_agent_activity item is caught too", () => {
    const chunk = tripwireChunk(parseCodexEvent({
      type: "item.completed",
      item: { type: "sub_agent_activity" },
    }));
    expect(chunk?.type).toBe("error");
  });

  test("ordinary items are unaffected by the tripwire", () => {
    const msg = parseCodexEvent({
      type: "item.completed",
      item: { type: "agent_message", text: "hello" },
    });
    expect(msg).toEqual({ type: "text", text: "hello" });
    const hb = parseCodexEvent({ type: "turn.started" });
    expect(hb).toEqual({ type: "heartbeat" });
  });
});
