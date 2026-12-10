import { describe, expect, test } from "bun:test";
import {
  ACTIVITY_KEEPALIVE_MS,
  ActivityFeed,
  friendlyToolName,
  hasActivityCap,
  MAX_LINE_CHARS,
  MAX_LINES,
  shouldFlushActivity,
  toolActivityLine,
} from "../src/channels/phantomchat/activity.ts";

const tool = (kind: Parameters<typeof toolActivityLine>[0]["kind"], name?: string, path?: string) => ({
  title: `${name ?? "tool"}: secret-args --token=abc`,
  ...(name ? { name } : {}),
  kind,
  locations: path ? [{ path }] : [],
});

describe("activity capability", () => {
  test("reads activity:1 from a caps tag next to openui:1", () => {
    expect(hasActivityCap([["caps", "openui:1", "activity:1"]])).toBe(true);
    expect(hasActivityCap([["caps", "activity:1"]])).toBe(true);
    expect(hasActivityCap([["caps", "openui:1"]])).toBe(false);
    expect(hasActivityCap([["activity", "1"]])).toBe(false);
    expect(hasActivityCap(undefined)).toBe(false);
  });
});

describe("tool lines never carry arguments", () => {
  test("per kind", () => {
    expect(toolActivityLine(tool("execute", "Bash"))).toBe("Running a command");
    expect(toolActivityLine(tool("read", "Read", "/home/x/.ssh/config"))).toBe("Reading config");
    expect(toolActivityLine(tool("edit", "Edit", "src/a.ts"))).toBe("Editing a.ts");
    expect(toolActivityLine(tool("read", "Read"))).toBe("Reading a file");
    expect(toolActivityLine(tool("search", "Grep"))).toBe("Searching");
    expect(toolActivityLine(tool("fetch", "WebFetch"))).toBe("Fetching from the web");
    expect(toolActivityLine(tool("other", "mcp__phantombot__pbot_memory"))).toBe("Using memory");
    expect(toolActivityLine(tool("other", "mcp__github__create_pull_request"))).toBe("Using github create pull request");
    expect(toolActivityLine(tool("other"))).toBe("Using a tool");
    for (const k of ["execute", "read", "other"] as const) {
      expect(toolActivityLine(tool(k, "Bash"))).not.toContain("secret");
    }
  });

  test("friendly names are tidied and clipped", () => {
    expect(friendlyToolName("pbot_vault")).toBe("vault");
    expect(friendlyToolName("x$(rm -rf)`y`")).toBe("xrm -rfy");
    expect(friendlyToolName("a".repeat(100))!.length).toBeLessThanOrEqual(40);
    expect(friendlyToolName(undefined)).toBeUndefined();
  });
});

describe("ActivityFeed", () => {
  test("counts steps and decisions, merges repeats, clears dirty on snapshot", () => {
    const f = new ActivityFeed("t1", 1000);
    expect(f.isEmpty).toBe(true);
    f.tool(tool("search", "Grep"));
    f.tool(tool("search", "Grep"));
    f.note("Decided: hold prod.");
    f.note("◆ decided - ship tonight");
    expect(f.isDirty).toBe(true);
    const s = f.snapshot(false, 4000);
    expect(f.isDirty).toBe(false);
    expect(s).toMatchObject({ v: 1, id: "t1", seq: 1, done: false, steps: 2, decisions: 2, ms: 3000 });
    expect(s.lines).toEqual([
      { k: "tool", t: "Searching", n: 2 },
      { k: "decision", t: "hold prod." },
      { k: "decision", t: "ship tonight" },
    ]);
  });

  test("notes are clipped, redacted and one line per paragraph", () => {
    const f = new ActivityFeed("t2");
    f.note(`Using GITHUB_TOKEN=ghp_${"x".repeat(30)} now\n\n${"word ".repeat(80)}`);
    const { lines } = f.snapshot();
    expect(lines).toHaveLength(2);
    expect(lines[0]!.t).not.toContain("xxxxxxxx");
    expect(lines[1]!.t.length).toBeLessThanOrEqual(MAX_LINE_CHARS);
  });

  test("keeps the newest MAX_LINES lines but counts every step", () => {
    const f = new ActivityFeed("t3");
    for (let i = 0; i < MAX_LINES + 5; i++) {
      f.tool(tool("edit", "Edit", `f${i}.ts`));
    }
    const s = f.snapshot();
    expect(s.lines).toHaveLength(MAX_LINES);
    expect(s.lines.at(-1)!.t).toBe(`Editing f${MAX_LINES + 4}.ts`);
    expect(s.steps).toBe(MAX_LINES + 5);
  });

  test("nothing is added after done", () => {
    const f = new ActivityFeed("t4");
    f.tool(tool("execute", "Bash"));
    f.snapshot(true);
    f.tool(tool("execute", "Bash"));
    f.note("late");
    expect(f.isDirty).toBe(false);
    expect(f.snapshot(true).steps).toBe(1);
  });
});

describe("activity flush decision (keepalive)", () => {
  const base = { done: false, empty: false, dirty: false, msSinceLastSend: 0 };
  test("an empty feed is never sent, not even as done", () => {
    expect(shouldFlushActivity({ ...base, empty: true, done: true, dirty: true })).toBe(false);
  });
  test("changed state and the final done event go out at once", () => {
    expect(shouldFlushActivity({ ...base, dirty: true })).toBe(true);
    expect(shouldFlushActivity({ ...base, done: true })).toBe(true);
  });
  test("unchanged state is re-sent once the keepalive is due, so one long tool call keeps the bubble alive", () => {
    expect(shouldFlushActivity({ ...base, msSinceLastSend: ACTIVITY_KEEPALIVE_MS - 1 })).toBe(false);
    expect(shouldFlushActivity({ ...base, msSinceLastSend: ACTIVITY_KEEPALIVE_MS })).toBe(true);
  });
  test("the keepalive stays well inside the app's 45s live-stale TTL", () => {
    expect(ACTIVITY_KEEPALIVE_MS * 2).toBeLessThan(45_000);
  });
});
