import { describe, expect, test } from "bun:test";
import {
  ACTIVITY_KEEPALIVE_MS,
  ActivityFeed,
  friendlyToolName,
  hasActivityCap,
  MAX_LINE_CHARS,
  MAX_DESCRIPTION_CHARS,
  MAX_LINES,
  safeDescription,
  shouldFlushActivity,
  TOOL_STEP_MIN_MS,
  toolActivityLine,
  usefulToolActivityLine,
} from "../src/channels/phantomchat/activity.ts";
import { buildToolCall, commandInfo, PHRASEBOOK, programOfCommand } from "../src/harnesses/toolNote.ts";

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

  test("step text: model description first, then phrasebook, then program, then generic", () => {
    const fromInput = (name: string, input: Record<string, unknown>) =>
      toolActivityLine(buildToolCall(name, input));
    expect(fromInput("Bash", { command: "gh pr checks 539 --repo x/y", description: "Show CI status for PR 539." }))
      .toBe("Show CI status for PR 539");
    expect(fromInput("Bash", { command: "cd /tmp/pc && GH_TOKEN=ghp_abc gh pr view 1" })).toBe("Checking a PR");
    expect(fromInput("Bash", { command: "timeout 25 /usr/local/bin/kubectl get pods" })).toBe("Checking the cluster");
    expect(fromInput("shell", { command: ["bash", "-lc", "git status"] })).toBe("Checking git status");
    // Not in the phrasebook: the program name.
    expect(fromInput("Bash", { command: "cd /x && mytool --go" })).toBe("Running mytool");
    expect(fromInput("Bash", { command: "$(cat secret) --flag" })).toBe("Running a command");
    expect(fromInput("Bash", { command: "" })).toBe("Running a command");
    // A description is redacted and clipped.
    const leaky = fromInput("Bash", { command: "curl x", description: "Call API with ghp_0123456789abcdefghijABCDEFGHIJ0123456789" });
    expect(leaky).not.toContain("ghp_0123456789");
    expect(fromInput("Bash", { command: "ls", description: "x".repeat(200) }).length).toBeLessThanOrEqual(MAX_DESCRIPTION_CHARS);
    expect(safeDescription("  `rm`  <b>hi</b>\u202e ")).toBe("rm bhi/b");
  });

  test("vault runs never show the model's text or the secret names", () => {
    const line = toolActivityLine(buildToolCall("mcp__phantombot__pbot_vault", {
      action: "exec", secrets: ["GITHUB_CLASSIC_TOKEN"], command: "gh pr view 837", description: "Use GITHUB_CLASSIC_TOKEN",
    }));
    expect(line).toBe("Running gh with vault secrets");
    expect(line).not.toContain("GITHUB");
    expect(toolActivityLine(buildToolCall("mcp__phantombot__pbot_vault", { action: "list" }))).toBe("Using vault");
  });

  test("program extraction keeps identifiers only", () => {
    expect(programOfCommand("FOO=1 BAR=2 sudo npm test")).toBe("npm");
    expect(programOfCommand("cd a; cd b && pnpm exec tsc")).toBe("pnpm");
    expect(programOfCommand("echo hi | tee f")).toBe("echo");
    expect(programOfCommand("'/opt/my tool/run'")).toBeUndefined();
    expect(programOfCommand("https://evil/x?token=abc")).toBeUndefined();
    expect(programOfCommand("timeout 20 gh pr view 539")).toBe("gh");
    expect(programOfCommand("env FOO=1 gh pr view 539")).toBe("gh");
  });

  test("wrapper option operands and URLs never become the program (#838 review)", () => {
    const leaks = [
      "env -u PRIVATE_SENTINEL gh pr view 539",
      "sudo -u account_sentinel gh pr view 539",
      "timeout -s TERM 20 gh pr view 539",
      "nice -n 10 SENTINEL_PROG",
      "xargs -I SENTINEL_X echo",
      "https://example.test/PRIVATE_SENTINEL",
      "user@sentinel-host:PRIVATE_SENTINEL",
      "bash -lc 'env -u PRIVATE_SENTINEL gh'",
    ];
    for (const command of leaks) {
      expect(programOfCommand(command)).toBeUndefined();
      const line = toolActivityLine(buildToolCall("Bash", { command }));
      expect(line).toBe("Running a command");
      expect(line.toLowerCase()).not.toContain("sentinel");
      expect(line).not.toContain("TERM");
    }
  });

  test("quoted, escaped or substituted assignments never become the program (#838 review 2)", () => {
    const leaks = [
      'env FOO="hello PRIVATE_SENTINEL world" gh pr view',
      'FOO="hello PRIVATE_SENTINEL world" gh pr view',
      "FOO='hello PRIVATE_SENTINEL world' gh pr view",
      "FOO=hello\\ PRIVATE_SENTINEL gh pr view",
      "FOO=$(cat PRIVATE_SENTINEL) gh pr view",
      'FOO="a; PRIVATE_SENTINEL b" gh pr view',
      'cd "x && PRIVATE_SENTINEL y" && gh pr view',
      'cd "unterminated && PRIVATE_SENTINEL',
    ];
    for (const command of leaks) {
      const program = programOfCommand(command);
      expect(program === undefined || program === "gh").toBe(true);
      const line = toolActivityLine(buildToolCall("Bash", { command }));
      expect(line.toLowerCase()).not.toContain("sentinel");
    }
    expect(programOfCommand('FOO="a b" gh pr view')).toBeUndefined();
    expect(programOfCommand('cd "x && y" && gh pr view')).toBe("gh");
    expect(programOfCommand("FOO=plain gh pr view")).toBe("gh");
  });

  test("shell comments never become the program (#838 review 3)", () => {
    const leaks = [
      "cd /work # ; PRIVATE_SENTINEL",
      "cd /work #; PRIVATE_SENTINEL",
      "cd /work && # && PRIVATE_SENTINEL",
      "cd /work;# | PRIVATE_SENTINEL",
      "# PRIVATE_SENTINEL",
      "cd /work # x\nPRIVATE_SENTINEL",
      "bash -lc 'cd /work # ; PRIVATE_SENTINEL'",
    ];
    for (const command of leaks) {
      expect(programOfCommand(command)).toBeUndefined();
      const line = toolActivityLine(buildToolCall("Bash", { command }));
      expect(line.toLowerCase()).not.toContain("sentinel");
    }
    // `#` that does not start a word is not a comment.
    expect(programOfCommand("gh pr view 838 --json a#b")).toBe("gh");
    expect(programOfCommand('echo "${#x}" && gh pr view')).toBe("echo");
    expect(programOfCommand("cd /work && gh pr view")).toBe("gh");
  });

  test("leading redirections never become the program (#838 review 4)", () => {
    const leaks = [
      "2>/tmp/PRIVATE_SENTINEL gh pr view",
      ">/tmp/PRIVATE_SENTINEL gh pr view",
      "&>/tmp/PRIVATE_SENTINEL gh pr view",
      "2>>/tmp/PRIVATE_SENTINEL gh pr view",
      "</etc/PRIVATE_SENTINEL gh pr view",
      "> /tmp/PRIVATE_SENTINEL gh pr view",
      "env 2>/tmp/PRIVATE_SENTINEL gh pr view",
      "cd /work && 2>/tmp/PRIVATE_SENTINEL gh",
      "cd /work >| /tmp/PRIVATE_SENTINEL gh",
      "bash -lc '2>/tmp/PRIVATE_SENTINEL gh'",
    ];
    for (const command of leaks) {
      expect(programOfCommand(command)).toBeUndefined();
      const line = toolActivityLine(buildToolCall("Bash", { command }));
      expect(line).toBe("Running a command");
      expect(line.toLowerCase()).not.toContain("sentinel");
    }
    // Redirections AFTER the program, or inside a skipped `cd`, are fine.
    expect(programOfCommand("gh pr view 838 > /tmp/out 2>&1")).toBe("gh");
    expect(programOfCommand("cd /work 2>/dev/null && gh pr view")).toBe("gh");
  });

  test("heredoc and here-string data never become the program (#839 review)", () => {
    const leaks = [
      ": <<'EOF'\nPRIVATE_SENTINEL; PRIVATE_SENTINEL\nEOF",
      "true <<'EOF'\nPRIVATE_SENTINEL; PRIVATE_SENTINEL\nEOF",
      ": <<EOF\nx && PRIVATE_SENTINEL\nEOF",
      "cd /work && : <<-'EOF'\n\tPRIVATE_SENTINEL | PRIVATE_SENTINEL\nEOF",
      ": <<< 'x; PRIVATE_SENTINEL'",
      "<<EOF PRIVATE_SENTINEL\nx\nEOF",
      "bash -lc ': <<EOF\nPRIVATE_SENTINEL; PRIVATE_SENTINEL\nEOF'",
      // every skipped head, not just `:`/`true` (#428 review)
      "cd /work <<'EOF'\nPRIVATE_SENTINEL; PRIVATE_SENTINEL\nEOF",
      "test -f x <<'EOF'\nPRIVATE_SENTINEL | PRIVATE_SENTINEL\nEOF",
      "local x <<'EOF'\nPRIVATE_SENTINEL; PRIVATE_SENTINEL\nEOF",
      "set -e <<'EOF'\nPRIVATE_SENTINEL && PRIVATE_SENTINEL\nEOF",
    ];
    for (const command of leaks) {
      expect(programOfCommand(command)).toBeUndefined();
      const line = toolActivityLine(buildToolCall("Bash", { command }));
      expect(line).toBe("Running a command");
      expect(line.toLowerCase()).not.toContain("sentinel");
    }
    // The words BEFORE the heredoc still name the program.
    expect(programOfCommand("cat > /tmp/f <<'EOF'\nPRIVATE_SENTINEL; x\nEOF")).toBe("cat");
    expect(programOfCommand("cd /work && gh pr create --body-file - <<EOF\nPRIVATE_SENTINEL; x\nEOF")).toBe("gh");
  });

  test("friendly names are tidied and clipped", () => {
    expect(friendlyToolName("pbot_vault")).toBe("vault");
    expect(friendlyToolName("x$(rm -rf)`y`")).toBe("xrm -rfy");
    expect(friendlyToolName("a".repeat(100))!.length).toBeLessThanOrEqual(40);
    expect(friendlyToolName(undefined)).toBeUndefined();
  });

  test("a call with only its kind or name to show is not useful", () => {
    // Generic fallbacks: never worth a line in the bubble.
    expect(usefulToolActivityLine(tool("execute", "Bash"))).toBeUndefined();
    expect(usefulToolActivityLine(tool("other"))).toBeUndefined();
    expect(usefulToolActivityLine(tool("search", "Grep"))).toBeUndefined();
    expect(usefulToolActivityLine(tool("fetch", "WebFetch"))).toBeUndefined();
    expect(usefulToolActivityLine(tool("read", "Read"))).toBeUndefined();
    // Named descriptions: shown.
    expect(usefulToolActivityLine(tool("read", "Read", "/home/x/.ssh/config"))).toBe("Reading config");
    expect(usefulToolActivityLine(tool("other", "mcp__phantombot__pbot_memory"))).toBe("Using memory");
    expect(usefulToolActivityLine(buildToolCall("Bash", { command: "git push" }))).toBe("Pushing a branch");
    expect(usefulToolActivityLine(buildToolCall("Bash", { command: "mytool --go" }))).toBe("Running mytool");
    // The vault never shows the model's description: only a program names it.
    expect(usefulToolActivityLine(buildToolCall("mcp__phantombot__pbot_vault", {
      action: "exec", secrets: ["X"], command: "gh pr view 1", description: "Checking",
    }))).toBe("Running gh with vault secrets");
    expect(usefulToolActivityLine(buildToolCall("mcp__phantombot__pbot_vault", {
      action: "exec", secrets: ["X"], description: "Checking",
    }))).toBe("Using vault");
  });
});

describe("ActivityFeed", () => {
  // A useful step: an edit naming its file.
  const edit = (file = "a.ts") => tool("edit", "Edit", file);

  test("counts steps and decisions, clears dirty on snapshot", () => {
    let now = 1000;
    const f = new ActivityFeed("t1", 1000, () => now);
    expect(f.isEmpty).toBe(true);
    f.tool(edit("a.ts"));
    f.note("Decided: hold prod.");
    f.note("◆ decided - ship tonight");
    expect(f.isDirty).toBe(true);
    now = 4000;
    const s = f.snapshot();
    expect(f.isDirty).toBe(false);
    expect(s).toMatchObject({ v: 1, id: "t1", seq: 1, done: false, steps: 1, decisions: 2, ms: 3000 });
    expect(s.lines).toEqual([
      { k: "decision", t: "hold prod." },
      { k: "decision", t: "ship tonight" },
      { k: "tool", t: "Editing a.ts" },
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

  test("a quick tool call never shows, however many run", () => {
    let now = 0;
    const f = new ActivityFeed("t-quick", 0, () => now);
    for (let i = 0; i < 5; i++) {
      f.tool(edit(`f${i}.ts`));
      now += TOOL_STEP_MIN_MS - 1; // just under the threshold
      f.toolDone();
      f.tool(edit(`g${i}.ts`));
      f.toolDone();
    }
    const s = f.snapshot();
    expect(s.lines).toEqual([]);
    expect(s.steps).toBe(10);
  });

  test("a long-running call appears at 3s and is not repeated when it ends", () => {
    let now = 0;
    const f = new ActivityFeed("t-long", 0, () => now);
    f.tool(edit("b.ts"));
    now = TOOL_STEP_MIN_MS - 1;
    expect(f.isDirty).toBe(false);
    expect(f.isEmpty).toBe(true);
    now = TOOL_STEP_MIN_MS;
    expect(f.isDirty).toBe(true);
    expect(f.isEmpty).toBe(false);
    expect(f.snapshot().lines).toEqual([{ k: "tool", t: "Editing b.ts" }]);
    expect(f.isDirty).toBe(false);
    now = TOOL_STEP_MIN_MS * 3;
    f.toolDone();
    expect(f.snapshot().lines).toEqual([{ k: "tool", t: "Editing b.ts" }]);
  });

  test("a generic line never shows, however long it runs", () => {
    let now = 0;
    const f = new ActivityFeed("t-generic", 0, () => now);
    for (const d of [tool("execute", "Bash"), tool("other"), tool("search", "Grep")]) {
      f.tool(d);
      now += TOOL_STEP_MIN_MS * 2;
      f.toolDone();
    }
    const s = f.snapshot();
    expect(s.lines).toEqual([]);
    expect(s.steps).toBe(3);
  });

  test("a call still running when the turn ends shows only if it ran long enough", () => {
    let now = 0;
    const short = new ActivityFeed("t-end-short", 0, () => now);
    short.tool(edit("a.ts"));
    expect(short.snapshot(true, TOOL_STEP_MIN_MS - 1).lines).toEqual([]);
    const long = new ActivityFeed("t-end-long", 0, () => now);
    long.tool(edit("b.ts"));
    expect(long.snapshot(true, TOOL_STEP_MIN_MS).lines).toEqual([{ k: "tool", t: "Editing b.ts" }]);
  });

  test("repeats of one shown line merge into a count", () => {
    let now = 0;
    const f = new ActivityFeed("t-merge", 0, () => now);
    for (let i = 0; i < 2; i++) {
      f.tool(edit("a.ts"));
      now += TOOL_STEP_MIN_MS;
      f.toolDone();
    }
    expect(f.snapshot().lines).toEqual([{ k: "tool", t: "Editing a.ts", n: 2 }]);
  });

  test("keeps the newest MAX_LINES lines but counts every step", () => {
    let now = 0;
    const f = new ActivityFeed("t3", 0, () => now);
    for (let i = 0; i < MAX_LINES + 5; i++) {
      f.tool(edit(`f${i}.ts`));
      now += TOOL_STEP_MIN_MS;
      f.toolDone();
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

describe("phrasebook and shell keywords (every-harness step text)", () => {
  const line = (command: string) => toolActivityLine(buildToolCall("Bash", { command }));

  test("shell loop and if keywords are never the program", () => {
    expect(line("for f in a b c; do curl -s https://x/$f; done")).toBe("Fetching from the web");
    expect(line("for f in *.ts; do mytool $f; done")).toBe("Running mytool");
    expect(line("while read l; do echo $l; done < f")).toBe("Running read");
    expect(line("if [ -f x ]; then gh pr view 1; fi")).toBe("Checking a PR");
    expect(line("[[ -d /w ]] && git status")).toBe("Checking git status");
    expect(line("! grep -q x f")).toBe("Searching files");
    expect(line("until gh run view 5; do sleep 5; done")).toBe("Checking a CI run");
    for (const kw of ["for", "do", "done", "if", "then", "fi", "while", "until", "elif", "else", "case", "esac", "select"]) {
      expect(programOfCommand(`${kw} x y z`)).not.toBe(kw);
    }
    // A case statement is too loose to read: say nothing.
    expect(line("case $x in a) PRIVATE_SENTINEL ;; esac")).toBe("Running a command");
  });

  test("known commands get plain-English lines", () => {
    expect(line("gh run list --limit 5")).toBe("Listing CI runs");
    expect(line("gh -R phantomyard/phantombot pr checks 839")).toBe("Checking PR CI");
    expect(line("git push -u origin feat/x")).toBe("Pushing a branch");
    expect(line("kubectl --kubeconfig ~/.k logs deploy/x")).toBe("Reading pod logs");
    expect(line("bun test tests/a.test.ts")).toBe("Running tests");
    expect(line("journalctl --user -u phantombot -n 50")).toBe("Reading service logs");
    expect(line("gh frobnicate")).toBe("Using GitHub");
  });

  test("a phrase is always a phrasebook string, never command text", () => {
    const allowed = new Set(Object.values(PHRASEBOOK));
    const sentinel = "PRIVATE_SENTINEL";
    const programs = [...new Set(Object.keys(PHRASEBOOK).map((k) => k.split(" ")[0]!))];
    const shapes = (p: string) => [
      `${p} ${sentinel}`,
      `${p} ${sentinel} ${sentinel}`,
      `${p} pr ${sentinel}`,
      `${p} --token ${sentinel} view`,
      `${p} -x ${sentinel}=1 run ${sentinel}`,
      `cd /w && ${p} "${sentinel} view"`,
      `for x in ${sentinel}; do ${p} ${sentinel}; done`,
    ];
    for (const p of programs) {
      for (const command of shapes(p)) {
        const info = commandInfo(command);
        if (info.phrase !== undefined) expect(allowed.has(info.phrase)).toBe(true);
        expect(line(command).toLowerCase()).not.toContain("sentinel");
      }
    }
  });

  test("a phrase cannot come from a description-less vault run's secrets", () => {
    const l = toolActivityLine(buildToolCall("mcp__phantombot__pbot_vault", {
      action: "exec", secrets: ["PRIVATE_SENTINEL"], command: "gh pr view 1",
    }));
    expect(l).toBe("Running gh with vault secrets");
  });
});
