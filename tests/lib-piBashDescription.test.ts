import { afterEach, describe, expect, test } from "bun:test";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  createAgentSession,
  DefaultResourceLoader,
  SessionManager,
  SettingsManager,
} from "@earendil-works/pi-coding-agent";
import { createFauxCore, fauxAssistantMessage, fauxToolCall } from "@earendil-works/pi-ai";
import { ModelRuntime } from "@earendil-works/pi-coding-agent";
import {
  BASH_DESCRIPTION_GUIDELINE,
  bashWithDescription,
  phantombotBashDescriptionExtension,
} from "../src/lib/piBashDescription.ts";
import { embeddedPiExtensionFactories } from "../src/lib/embeddedPi.ts";
import { buildToolCall } from "../src/harnesses/toolNote.ts";
import { toolActivityLine } from "../src/channels/phantomchat/activity.ts";
import { ENV_SECURITY_SESSION } from "../src/security/session.ts";

const cleanups: Array<() => Promise<void> | void> = [];
afterEach(async () => {
  while (cleanups.length) await cleanups.pop()!();
});

describe("pi bash description field", () => {
  test("adds an optional description to pi's own bash schema", () => {
    const d = bashWithDescription("/tmp") as {
      name: string;
      parameters: { required?: string[]; properties: Record<string, { type?: string }> };
      promptGuidelines: string[];
      execute: unknown;
    };
    expect(d.name).toBe("bash");
    expect(d.parameters.properties.command?.type).toBe("string");
    expect(d.parameters.properties.timeout?.type).toBe("number");
    expect(d.parameters.properties.description?.type).toBe("string");
    expect(d.parameters.required).toEqual(["command"]);
    expect(d.promptGuidelines).toContain(BASH_DESCRIPTION_GUIDELINE);
    expect(typeof d.execute).toBe("function");
  });

  test("is registered on normal turns and skipped in a sandboxed turn", () => {
    const names: string[] = [];
    const api = { registerTool: (t: Record<string, unknown>) => names.push(String(t.name)) };
    phantombotBashDescriptionExtension(api, {});
    expect(names).toEqual(["bash"]);
    names.length = 0;
    phantombotBashDescriptionExtension(api, { [ENV_SECURITY_SESSION]: "{}" });
    expect(names).toEqual([]);
  });

  test("the embedded engine's factory list includes it", () => {
    expect(embeddedPiExtensionFactories()).toContain(phantombotBashDescriptionExtension as never);
  });

  test("a real pi session sends the field to the model, runs the call, and the bubble shows the description", async () => {
    const dir = await mkdtemp(join(tmpdir(), "pb-bashdesc-"));
    cleanups.push(() => rm(dir, { recursive: true, force: true }));
    const faux = createFauxCore({ provider: "pbfaux", models: [{ id: "pbfaux-1" }] });
    const modelRuntime = await ModelRuntime.create({
      authPath: join(dir, "auth.json"),
      modelsPath: null,
      modelsStorePath: join(dir, "models-store.json"),
      refreshOnCreate: false,
    });
    modelRuntime.registerProvider("pbfaux", {
      api: faux.api as never,
      apiKey: "unused",
      baseUrl: "http://127.0.0.1:9",
      streamSimple: faux.streamSimple as never,
      models: [{ id: "pbfaux-1", name: "pbfaux-1", reasoning: false, input: ["text"], cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 }, contextWindow: 100000, maxTokens: 1000 }] as never,
    });
    let toolsSeen: Array<{ name: string; parameters: { properties: Record<string, unknown> } }> = [];
    faux.setResponses([
      (ctx) => {
        // pi sends the tool list to the provider as `toolsAdded` on a message.
        toolsSeen = ctx.messages.flatMap(
          (m) => ((m as { toolsAdded?: unknown[] }).toolsAdded ?? []) as typeof toolsSeen,
        );
        return fauxAssistantMessage(
          fauxToolCall("bash", { command: "echo pb-bashdesc-ok", description: "Saying hello" }),
          { stopReason: "toolUse" },
        );
      },
      fauxAssistantMessage("done"),
    ]);
    const resourceLoader = new DefaultResourceLoader({
      cwd: dir,
      agentDir: dir,
      noExtensions: true,
      extensionFactories: [(pi) => phantombotBashDescriptionExtension(pi as never, {})],
    });
    await resourceLoader.reload();
    const { session } = await createAgentSession({
      cwd: dir,
      agentDir: dir,
      model: modelRuntime.getModel("pbfaux", "pbfaux-1"),
      modelRuntime,
      resourceLoader,
      sessionManager: SessionManager.inMemory(),
      settingsManager: SettingsManager.inMemory(),
    });
    cleanups.push(() => session.dispose());
    const calls: Array<{ name: string; args: unknown }> = [];
    let output = "";
    session.subscribe((raw) => {
      const e = raw as unknown as { type: string; toolName?: string; args?: unknown; result?: { content?: Array<{ text?: string }> } };
      if (e.type === "tool_execution_start") calls.push({ name: e.toolName!, args: e.args });
      if (e.type === "tool_execution_end") output += e.result?.content?.map((c) => c.text ?? "").join("") ?? "";
    });
    await session.prompt("go");

    const bash = toolsSeen.find((t) => t.name === "bash");
    expect(bash?.parameters.properties).toHaveProperty("description");
    // The override is the tool the session actually runs, not a second one.
    expect(session.getToolDefinition("bash")?.parameters).toHaveProperty("properties.description");
    expect(session.getActiveToolNames().filter((n) => n === "bash")).toHaveLength(1);
    expect(calls).toHaveLength(1);
    expect(output).toContain("pb-bashdesc-ok");
    // The same path pi.ts takes: args -> buildToolCall -> bubble line.
    expect(toolActivityLine(buildToolCall(calls[0]!.name, calls[0]!.args))).toBe("Saying hello");
  }, 30_000);
});
