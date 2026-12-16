/**
 * Send a secret straight into the vault from PhantomChat: the parsers, the
 * name gate, the vault write, and the server end to end (no turn, no value in
 * memory or in a reply).
 */

import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { generateSecretKey, getPublicKey } from "nostr-tools/pure";

import type { Config } from "../src/config.ts";
import type { Harness, HarnessChunk, HarnessRequest } from "../src/harnesses/types.ts";
import { openMemoryStore, type MemoryStore } from "../src/memory/store.ts";
import { createPhantomchatChannel } from "../src/channels/phantomchat/channel.ts";
import { runPhantomchatServer } from "../src/channels/phantomchat/server.ts";
import {
  parseSecretCommand,
  parseSecretEnvelope,
  SECRET_GROUP_REFUSAL,
  SECRET_NOT_OWNER,
  SECRET_USAGE,
  secretNameRefusal,
  storeVaultSecret,
} from "../src/channels/phantomchat/vaultSecret.ts";
import {
  SimplePoolPhantomchatTransport,
  type NostrFilter,
  type RelayPool,
} from "../src/channels/phantomchat/transport.ts";
import { openPersonaVault } from "../src/lib/vault.ts";
import {
  unwrapNip17Message,
  unwrapV2,
  wrapNip17Message,
  type NTNostrEvent,
} from "../src/lib/nostrCrypto.ts";

const PERSONA = "phantom";
const SECRET = "ghp_neverInMemory0000000000000000";

let memory: MemoryStore;
let workdir: string;

beforeEach(async () => {
  memory = await openMemoryStore(":memory:");
  workdir = await mkdtemp(join(tmpdir(), "phantombot-secret-"));
});

afterEach(async () => {
  await memory.close();
  await rm(workdir, { recursive: true, force: true });
});

describe("parseSecretCommand", () => {
  test("reads the name and a value that may span lines", () => {
    expect(parseSecretCommand(`/secret GITHUB_TOKEN ${SECRET}`)).toEqual({
      name: "GITHUB_TOKEN",
      value: SECRET,
    });
    expect(parseSecretCommand("  /secret@miles KEY line1\nline2\n")).toEqual({
      name: "KEY",
      value: "line1\nline2",
    });
  });

  test("a command without a name or a value is a usage problem", () => {
    expect(parseSecretCommand("/secret")).toEqual({ name: "", problem: "usage" });
    expect(parseSecretCommand("/secret KEY   ")).toEqual({ name: "KEY", problem: "usage" });
  });

  test("other text is not a secret", () => {
    expect(parseSecretCommand("/secrets list")).toBeUndefined();
    expect(parseSecretCommand("my /secret KEY v")).toBeUndefined();
    expect(parseSecretCommand("hello")).toBeUndefined();
  });
});

describe("parseSecretEnvelope", () => {
  test("reads {name, value} from a JSON string or an object", () => {
    expect(parseSecretEnvelope(JSON.stringify({ name: "K", value: " v " }))).toEqual({
      name: "K",
      value: "v",
    });
    expect(parseSecretEnvelope({ name: "K", value: "v" })).toEqual({ name: "K", value: "v" });
  });

  test("anything else is a usage problem, never undefined", () => {
    expect(parseSecretEnvelope("not json")).toEqual({ name: "", problem: "usage" });
    expect(parseSecretEnvelope(JSON.stringify({ name: "K" }))).toEqual({
      name: "K",
      problem: "usage",
    });
    expect(parseSecretEnvelope(undefined)).toEqual({ name: "", problem: "usage" });
  });
});

describe("secretNameRefusal", () => {
  test("accepts an ordinary secret name", () => {
    expect(secretNameRefusal("GITHUB_TOKEN")).toBeUndefined();
    expect(secretNameRefusal("api_key_2")).toBeUndefined();
  });

  test("refuses bad syntax and names that change how programs start", () => {
    for (const bad of [
      "1KEY", "MY-KEY", "", "PATH", "LD_PRELOAD", "NODE_OPTIONS", "GIT_SSH_COMMAND",
      "PHANTOMBOT_PERSONA", "HTTPS_PROXY", "NODE_EXTRA_CA_CERTS", "ANTHROPIC_BASE_URL",
      "npm_config_registry",
    ]) {
      expect(secretNameRefusal(bad)).toBeString();
    }
  });
});

describe("storeVaultSecret", () => {
  test("writes, reads back and reports a replaced value", async () => {
    const dir = join(workdir, "personas", PERSONA);
    await mkdir(dir, { recursive: true });
    expect(await storeVaultSecret(dir, "K", "one")).toEqual({ ok: true, replaced: false });
    expect(await storeVaultSecret(dir, "K", "two")).toEqual({ ok: true, replaced: true });
    const vault = await openPersonaVault(dir);
    try {
      expect(vault.get("K")).toBe("two");
    } finally {
      vault.close();
    }
  });
});

// ---------------------------------------------------------------- server

class FakePool implements RelayPool {
  published: NTNostrEvent[] = [];
  private onevent?: (event: NTNostrEvent) => void;
  subscribeMany(
    _relays: string[],
    _filter: NostrFilter,
    params: { onevent: (event: NTNostrEvent) => void; oneose?: () => void },
  ): { close(): void } {
    this.onevent = params.onevent;
    params.oneose?.();
    return { close: () => (this.onevent = undefined) };
  }
  publish(_relays: string[], event: NTNostrEvent): Promise<string>[] {
    this.published.push(event);
    return [Promise.resolve("ok")];
  }
  close(_relays: string[]): void {}
  feed(event: NTNostrEvent): void {
    this.onevent?.(event);
  }
}

class CountingHarness implements Harness {
  readonly id = "fake";
  invocations = 0;
  prompts: string[] = [];
  async available(): Promise<boolean> {
    return true;
  }
  async *invoke(req: HarnessRequest): AsyncGenerator<HarnessChunk> {
    this.invocations++;
    this.prompts.push(JSON.stringify(req));
    yield { type: "done", finalText: "noted" };
  }
}

async function waitUntil(cond: () => boolean | Promise<boolean>, what: string): Promise<void> {
  const deadline = Date.now() + 4000;
  for (;;) {
    if (await cond()) return;
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${what}`);
    await new Promise((r) => setTimeout(r, 5));
  }
}

interface Rig {
  pool: FakePool;
  harness: CountingHarness;
  stored: Array<{ name: string; value: string }>;
  botHex: string;
  senderSk: Uint8Array;
  senderHex: string;
  replies: () => string[];
  stop: () => Promise<void>;
}

async function startRig(opts: { allowSender?: boolean; senderIsBot?: boolean } = {}): Promise<Rig> {
  const botSk = generateSecretKey();
  const senderSk = generateSecretKey();
  const botHex = getPublicKey(botSk);
  const senderHex = getPublicKey(senderSk).toLowerCase();
  const agentDir = join(workdir, "personas", PERSONA);
  await mkdir(agentDir, { recursive: true });
  await writeFile(join(agentDir, "BOOT.md"), "# Phantom", "utf8");
  const config = {
    defaultPersona: PERSONA,
    harnessIdleTimeoutMs: 5_000,
    harnessHardTimeoutMs: 5_000,
    harnessStartupTimeoutMs: 5_000,
    personasDir: join(workdir, "personas"),
    memoryDbPath: join(workdir, "memory.sqlite"),
    configPath: join(workdir, "config.toml"),
    harnesses: {
      chain: ["claude"],
      claude: { bin: "claude", model: "opus", fallbackModel: "sonnet" },
      pi: { bin: "pi", maxPayloadBytes: 1_000_000 },
    },
    channels: {},
    embeddings: { provider: "none" },
    retrieval: undefined,
    voice: { provider: "none" },
  } as unknown as Config;
  const pool = new FakePool();
  const transport = new SimplePoolPhantomchatTransport(botSk, ["wss://test.relay"], pool);
  const channel = createPhantomchatChannel({ secretKey: botSk, publicKeyHex: botHex, transport });
  const harness = new CountingHarness();
  const stored: Array<{ name: string; value: string }> = [];
  const ac = new AbortController();
  const server = runPhantomchatServer({
    config,
    memory,
    harnesses: [harness],
    agentDir,
    persona: PERSONA,
    channel,
    secretKey: botSk,
    allowedHex: opts.allowSender === false ? ["c".repeat(64)] : [senderHex],
    oneShot: true,
    signal: ac.signal,
    ...(opts.senderIsBot
      ? {
          fetchProfiles: async (authors: string[]) =>
            new Map(
              authors
                .filter((a) => a.toLowerCase() === senderHex)
                .map((a) => [a.toLowerCase(), { name: "kai", bot: true }] as const),
            ),
        }
      : {}),
    storeVaultSecret: async (_dir, name, value) => {
      stored.push({ name, value });
      return { ok: true, replaced: false };
    },
  });
  // Replies go out as v2 wraps; receipts as NIP-17. Keep only chat text.
  const decoded = new Map<string, string | null>();
  const decode = async (ev: NTNostrEvent): Promise<string | null> => {
    try {
      const r = await unwrapV2(ev, senderSk);
      return typeof r.content === "string" ? r.content : null;
    } catch {
      try {
        unwrapNip17Message(ev, senderSk);
      } catch {
        // not addressed to the sender
      }
      return null;
    }
  };
  const replies = (): string[] => {
    for (const ev of pool.published) {
      if (!decoded.has(ev.id)) {
        decoded.set(ev.id, null);
        void decode(ev).then((t) => decoded.set(ev.id, t));
      }
    }
    return [...decoded.values()].filter((t): t is string => !!t && !t.startsWith("{"));
  };
  return {
    pool,
    harness,
    stored,
    botHex,
    senderSk,
    senderHex,
    replies,
    stop: async () => {
      ac.abort();
      await server;
    },
  };
}

async function allTurnText(conversation: string): Promise<string> {
  const rows = await memory.turnsAfterId(PERSONA, conversation, 0, 100);
  return rows.map((t) => `${t.role}: ${t.text}`).join("\n");
}

describe("server end to end", () => {
  test("a typed /secret goes to the vault, runs no turn and keeps the value out of memory", async () => {
    const rig = await startRig();
    const sent = wrapNip17Message(rig.senderSk, rig.botHex, `/secret GITHUB_TOKEN ${SECRET}`);
    rig.pool.feed(sent.wraps[0] as NTNostrEvent);
    await waitUntil(() => rig.replies().some((r) => r.startsWith("Saved")), "the reply");
    await rig.stop();
    expect(rig.stored).toEqual([{ name: "GITHUB_TOKEN", value: SECRET }]);
    expect(rig.harness.invocations).toBe(0);
    expect(rig.replies()).toContain("Saved GITHUB_TOKEN in the vault.");
    expect(rig.replies().join("\n")).not.toContain(SECRET);
    const turns = await allTurnText(`phantomchat:${rig.senderHex}`);
    expect(turns).toContain("[secret GITHUB_TOKEN sent to the vault");
    expect(turns).not.toContain(SECRET);
  });

  test("the app's vault-secret envelope is stored the same way", async () => {
    const rig = await startRig();
    const sent = wrapNip17Message(
      rig.senderSk,
      rig.botHex,
      JSON.stringify({
        id: "app-1",
        type: "vault-secret",
        content: JSON.stringify({ name: "OPENAI_API_KEY", value: SECRET }),
      }),
    );
    rig.pool.feed(sent.wraps[0] as NTNostrEvent);
    await waitUntil(() => rig.stored.length === 1, "the vault write");
    await waitUntil(() => rig.replies().length > 0, "the reply");
    await rig.stop();
    expect(rig.stored).toEqual([{ name: "OPENAI_API_KEY", value: SECRET }]);
    expect(rig.harness.invocations).toBe(0);
  });

  test("a later message turn does not see the value", async () => {
    const rig = await startRig();
    rig.pool.feed(
      wrapNip17Message(rig.senderSk, rig.botHex, `/secret K ${SECRET}`).wraps[0] as NTNostrEvent,
    );
    await waitUntil(() => rig.stored.length === 1, "the vault write");
    rig.pool.feed(wrapNip17Message(rig.senderSk, rig.botHex, "works?").wraps[0] as NTNostrEvent);
    await waitUntil(() => rig.harness.invocations === 1, "the turn");
    await rig.stop();
    expect(rig.harness.prompts.join("\n")).not.toContain(SECRET);
  });

  test("a stranger is dropped and nothing is stored", async () => {
    const rig = await startRig({ allowSender: false });
    rig.pool.feed(
      wrapNip17Message(rig.senderSk, rig.botHex, `/secret K ${SECRET}`).wraps[0] as NTNostrEvent,
    );
    await new Promise((r) => setTimeout(r, 100));
    await rig.stop();
    expect(rig.stored).toEqual([]);
    expect(rig.harness.invocations).toBe(0);
  });

  test("a secret sent in a group is refused and the sender is told to rotate it", async () => {
    const rig = await startRig();
    const sent = wrapNip17Message(rig.senderSk, rig.botHex, `/secret K ${SECRET}`, [
      ["group", "g1"],
    ]);
    rig.pool.feed(sent.wraps[0] as NTNostrEvent);
    await waitUntil(() => rig.replies().length > 0, "the refusal");
    await rig.stop();
    expect(rig.stored).toEqual([]);
    expect(rig.replies()).toEqual([SECRET_GROUP_REFUSAL]);
    expect(rig.harness.invocations).toBe(0);
  });

  test("a name that changes how programs start is refused", async () => {
    const rig = await startRig();
    rig.pool.feed(
      wrapNip17Message(rig.senderSk, rig.botHex, "/secret LD_PRELOAD /x.so").wraps[0] as NTNostrEvent,
    );
    await waitUntil(() => rig.replies().length > 0, "the refusal");
    await rig.stop();
    expect(rig.stored).toEqual([]);
    expect(rig.replies()[0]).toStartWith("Not saved. LD_PRELOAD controls");
  });

  test("a phantom's /secret line is dropped: nothing stored, no reply", async () => {
    const rig = await startRig({ senderIsBot: true });
    rig.pool.feed(
      wrapNip17Message(rig.senderSk, rig.botHex, `/secret K ${SECRET}`).wraps[0] as NTNostrEvent,
    );
    await new Promise((r) => setTimeout(r, 150));
    await rig.stop();
    expect(rig.stored).toEqual([]);
    expect(rig.replies()).toEqual([]);
    expect(rig.harness.invocations).toBe(0);
  });

  test("a value with a NUL is refused (it would break every harness spawn)", async () => {
    const rig = await startRig();
    rig.pool.feed(
      wrapNip17Message(rig.senderSk, rig.botHex, "/secret K a\u0000b").wraps[0] as NTNostrEvent,
    );
    await waitUntil(() => rig.replies().length > 0, "the refusal");
    await rig.stop();
    expect(rig.stored).toEqual([]);
    expect(rig.replies()).toEqual(["Not saved. The value contains a NUL character."]);
  });

  test("a bare /secret gets the usage line", async () => {
    const rig = await startRig();
    rig.pool.feed(wrapNip17Message(rig.senderSk, rig.botHex, "/secret").wraps[0] as NTNostrEvent);
    await waitUntil(() => rig.replies().length > 0, "the usage line");
    await rig.stop();
    expect(rig.replies()).toEqual([SECRET_USAGE]);
    expect(SECRET_NOT_OWNER).toBeString();
  });
});
