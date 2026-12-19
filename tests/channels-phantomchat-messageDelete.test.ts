/**
 * Delete for everyone (PhantomChat `delete-notification`) reaches memory:
 * the inbound message ledger, the channel parse, the purge helper and the
 * server end to end.
 */

import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { existsSync } from "node:fs";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { generateSecretKey, getPublicKey } from "nostr-tools/pure";

import type { Config } from "../src/config.ts";
import type { Harness, HarnessChunk, HarnessRequest } from "../src/harnesses/types.ts";
import { openMemoryStore, type MemoryStore, type Turn } from "../src/memory/store.ts";
import {
  DELETED_PLACEHOLDER,
  findHashedBlocks,
  sha256Hex,
} from "../src/memory/messageLedger.ts";
import { formatGroupContext, formatGroupContextLine } from "../src/channels/core/routing.ts";
import { createPhantomchatChannel } from "../src/channels/phantomchat/channel.ts";
import {
  drainRedactionCleanup,
  isInside,
  purgeDeletedMessages,
} from "../src/channels/phantomchat/messageDelete.ts";
import { runPhantomchatServer } from "../src/channels/phantomchat/server.ts";
import {
  SimplePoolPhantomchatTransport,
  type NostrFilter,
  type RelayPool,
} from "../src/channels/phantomchat/transport.ts";
import { wrapNip17Message, type NTNostrEvent } from "../src/lib/nostrCrypto.ts";

const PERSONA = "phantom";
const ALICE = "a".repeat(64);
const MALLORY = "b".repeat(64);
const CONV = `phantomchat:${ALICE}`;

let memory: MemoryStore;
let workdir: string;

beforeEach(async () => {
  memory = await openMemoryStore(":memory:");
  workdir = await mkdtemp(join(tmpdir(), "phantombot-del-"));
});

afterEach(async () => {
  await memory.close();
  await rm(workdir, { recursive: true, force: true });
});

async function persistPair(user: string, conversation = CONV): Promise<void> {
  await memory.appendTurnPair(
    { persona: PERSONA, conversation, role: "user", text: user, source: "principal" },
    { persona: PERSONA, conversation, role: "assistant", text: "ok", source: "unverified" },
  );
}

async function userTurns(conversation = CONV): Promise<string[]> {
  const rows = await memory.turnsAfterId(PERSONA, conversation, 0, 100);
  return rows.filter((t) => t.role === "user").map((t) => t.text);
}

describe("findHashedBlocks", () => {
  test("finds every whole-line block with the hash", () => {
    const block = "token=abc";
    const text = `before\n${block}\nmiddle\n${block}`;
    const found = findHashedBlocks(text, sha256Hex(block), block.length);
    expect(found).toHaveLength(2);
    for (const [s, e] of found) expect(text.slice(s, e)).toBe(block);
  });

  test("never matches inside a longer line", () => {
    const text = "it looks ok to me\nok?\nnot ok";
    expect(findHashedBlocks(text, sha256Hex("ok"), 2)).toEqual([]);
    expect(findHashedBlocks("ok\nok", sha256Hex("ok"), 2)).toEqual([[0, 2], [3, 5]]);
  });

  test("returns nothing for a longer block or no match", () => {
    expect(findHashedBlocks("abc", sha256Hex("abcd"), 4)).toEqual([]);
    expect(findHashedBlocks("abc", sha256Hex("zz"), 2)).toEqual([]);
  });
});

describe("inbound message ledger", () => {
  test("redacts only the deleted message inside a multi-message turn", async () => {
    const secret = "ghp_thisIsASecretToken123";
    await memory.recordInboundMessage({
      persona: PERSONA,
      sender: ALICE,
      messageIds: ["app-1", "rumor-1"],
      conversation: CONV,
      text: secret,
    });
    await persistPair(`Works?\n\n${secret}\n\nThanks`);

    const r = await memory.redactInboundMessage({
      persona: PERSONA,
      sender: ALICE,
      messageId: "rumor-1",
    });
    expect(r.known).toBe(true);
    expect(r.turns).toHaveLength(1);
    const [text] = await userTurns();
    expect(text).toBe(`Works?\n\n${DELETED_PLACEHOLDER}\n\nThanks`);
    expect(text).not.toContain("ghp_");
  });

  test("another sender cannot delete the message", async () => {
    await memory.recordInboundMessage({
      persona: PERSONA,
      sender: ALICE,
      messageIds: ["m1"],
      conversation: CONV,
      text: "keep me",
    });
    await persistPair("keep me");
    const r = await memory.redactInboundMessage({
      persona: PERSONA,
      sender: MALLORY,
      messageId: "m1",
    });
    expect(r.known).toBe(false);
    expect(await userTurns()).toEqual(["keep me"]);
  });

  test("a delete before the turn persists leaves a tombstone and applies later", async () => {
    await memory.recordInboundMessage({
      persona: PERSONA,
      sender: ALICE,
      messageIds: ["m2"],
      conversation: CONV,
      text: "secret-later",
    });
    const early = await memory.redactInboundMessage({
      persona: PERSONA,
      sender: ALICE,
      messageId: "m2",
    });
    expect(early.known).toBe(true);
    expect(early.turns).toHaveLength(0);
    expect(await memory.isInboundMessageDeleted(PERSONA, ALICE, ["x", "m2"])).toBe("m2");
    expect(await memory.isInboundMessageDeleted(PERSONA, MALLORY, ["m2"])).toBeUndefined();

    await persistPair("secret-later");
    const late = await memory.redactInboundMessage({
      persona: PERSONA,
      sender: ALICE,
      messageId: "m2",
    });
    expect(late.turns).toHaveLength(1);
    expect(await userTurns()).toEqual([DELETED_PLACEHOLDER]);
  });

  test("a short message is not redacted inside a later, longer line", async () => {
    await memory.recordInboundMessage({
      persona: PERSONA,
      sender: ALICE,
      messageIds: ["s1"],
      conversation: CONV,
      text: "ok",
    });
    await persistPair("ok");
    await persistPair("that looks ok to me\nok");
    await memory.redactInboundMessage({ persona: PERSONA, sender: ALICE, messageId: "s1" });
    expect(await userTurns()).toEqual([DELETED_PLACEHOLDER, "that looks ok to me\nok"]);
  });

  test("the same text sent twice: each delete redacts its own message only", async () => {
    await memory.recordInboundMessage({
      persona: PERSONA,
      sender: ALICE,
      messageIds: ["first"],
      conversation: CONV,
      text: "yes",
    });
    await persistPair("yes");
    await memory.recordInboundMessage({
      persona: PERSONA,
      sender: ALICE,
      messageIds: ["second"],
      conversation: CONV,
      text: "yes",
    });
    await persistPair("yes");

    await memory.redactInboundMessage({ persona: PERSONA, sender: ALICE, messageId: "second" });
    expect(await userTurns()).toEqual(["yes", DELETED_PLACEHOLDER]);
    const r = await memory.redactInboundMessage({ persona: PERSONA, sender: ALICE, messageId: "first" });
    expect(r.turns).toHaveLength(1);
    expect(await userTurns()).toEqual([DELETED_PLACEHOLDER, DELETED_PLACEHOLDER]);
  });

  test("a catch-up line is redacted by its own rendition", async () => {
    const GROUP = "phantomchat:group:HQ";
    const line = formatGroupContextLine({ from: "Alice", text: "kai: key is\nghp_x" });
    await memory.recordInboundMessage({
      persona: PERSONA,
      sender: ALICE,
      messageIds: ["q1"],
      conversation: GROUP,
      text: line,
      kind: "context",
    });
    const preamble = formatGroupContext([
      { from: "Alice", text: "kai: key is\nghp_x" },
      { from: "Bob", text: "thanks" },
    ]);
    await persistPair(`${preamble}\n\nlena, status?`, GROUP);
    const r = await memory.redactInboundMessage({ persona: PERSONA, sender: ALICE, messageId: "q1" });
    expect(r.turns).toHaveLength(1);
    const [text = ""] = await userTurns(GROUP);
    expect(text).not.toContain("ghp_x");
    expect(text).toContain(`\n${DELETED_PLACEHOLDER}\nBob: thanks\n]`);
    expect(text.endsWith("lena, status?")).toBe(true);
  });

  test("drops durable facts taken from a redacted turn", async () => {
    await memory.recordInboundMessage({
      persona: PERSONA,
      sender: ALICE,
      messageIds: ["m3"],
      conversation: CONV,
      text: "my pin is 1234",
    });
    await persistPair("my pin is 1234");
    const [turn] = (await memory.turnsAfterId(PERSONA, CONV, 0, 10)) as Turn[];
    await memory.upsertDurableFact({
      persona: PERSONA,
      conversation: CONV,
      fact: "The principal's pin is 1234.",
      confidence: 0.9,
      source: "principal",
      sourceTurnId: turn!.id,
    });
    expect(await memory.countDurableFacts(PERSONA)).toBe(1);
    const r = await memory.redactInboundMessage({
      persona: PERSONA,
      sender: ALICE,
      messageId: "m3",
    });
    expect(r.factsDropped).toBe(1);
    expect(await memory.countDurableFacts(PERSONA)).toBe(0);
  });
});

describe("purgeDeletedMessages", () => {
  test("rewrites the index and removes the inbox file, inside the root only", async () => {
    const root = join(workdir, "inbox");
    await mkdir(join(root, "conv"), { recursive: true });
    const file = join(root, "conv", "abc.png");
    await writeFile(file, "png");
    await memory.recordInboundMessage({
      persona: PERSONA,
      sender: ALICE,
      messageIds: ["img-1"],
      conversation: CONV,
      text: `look\n\n[attached: ${file}]`,
      attachmentPath: file,
    });
    await persistPair(`look\n\n[attached: ${file}]`);

    const indexed: Turn[] = [];
    const out = await purgeDeletedMessages({
      memory,
      persona: PERSONA,
      sender: ALICE,
      messageIds: ["img-1"],
      inboxRoot: root,
      redactIndex: async (_p, turns) => {
        indexed.push(...turns);
      },
    });
    expect(out).toEqual({
      known: 1,
      turnsRedacted: 1,
      factsDropped: 0,
      filesRemoved: 1,
      cleanupPending: 0,
    });
    expect(await memory.listRedactionCleanup(PERSONA)).toEqual({ turns: [], files: [], gen: { turns: {}, files: {} } });
    expect(existsSync(file)).toBe(false);
    expect(indexed[0]!.text).toBe(DELETED_PLACEHOLDER);
  });

  test("a failed index rewrite is kept and retried by the next delete", async () => {
    // REGRESSION (#841 review): the ledger rows went with the redaction, so a
    // transient index failure stranded the original FTS row and embedding and
    // a retry of the same delete was a no-op.
    const secret = "ghp_indexRetrySecret5";
    await memory.recordInboundMessage({
      persona: PERSONA,
      sender: ALICE,
      messageIds: ["ix-1"],
      conversation: CONV,
      text: secret,
    });
    await persistPair(secret);

    const first = await purgeDeletedMessages({
      memory,
      persona: PERSONA,
      sender: ALICE,
      messageIds: ["ix-1"],
      inboxRoot: join(workdir, "inbox"),
      redactIndex: async () => {
        throw new Error("database is locked");
      },
    });
    expect(first.turnsRedacted).toBe(1);
    expect(first.cleanupPending).toBe(1);
    expect((await memory.listRedactionCleanup(PERSONA)).turns).toHaveLength(1);

    const indexed: Turn[] = [];
    const retry = await purgeDeletedMessages({
      memory,
      persona: PERSONA,
      sender: ALICE,
      messageIds: ["ix-1"],
      inboxRoot: join(workdir, "inbox"),
      redactIndex: async (_p, turns) => {
        indexed.push(...turns);
      },
    });
    expect(retry.known).toBe(0); // the ledger rows are gone...
    expect(indexed.map((t) => t.text)).toEqual([DELETED_PLACEHOLDER]); // ...the index work is not
    expect(retry.cleanupPending).toBe(0);
    expect(await memory.listRedactionCleanup(PERSONA)).toEqual({ turns: [], files: [], gen: { turns: {}, files: {} } });
  });

  test("a failed attachment removal is kept and retried by the next drain", async () => {
    const root = join(workdir, "inbox");
    await mkdir(join(root, "conv"), { recursive: true });
    const file = join(root, "conv", "busy.png");
    await writeFile(file, "png");
    await memory.recordInboundMessage({
      persona: PERSONA,
      sender: ALICE,
      messageIds: ["f-1"],
      conversation: CONV,
      text: `[attached: ${file}]`,
      attachmentPath: file,
    });
    await persistPair(`[attached: ${file}]`);

    const first = await purgeDeletedMessages({
      memory,
      persona: PERSONA,
      sender: ALICE,
      messageIds: ["f-1"],
      inboxRoot: root,
      redactIndex: async () => {},
      removeFile: async () => {
        throw new Error("EBUSY");
      },
    });
    expect(first.filesRemoved).toBe(0);
    expect(first.cleanupPending).toBe(1);
    expect(existsSync(file)).toBe(true);

    const d = await drainRedactionCleanup({ memory, persona: PERSONA, inboxRoot: root });
    expect(d).toEqual({ filesRemoved: 1, pending: 0 });
    expect(existsSync(file)).toBe(false);
    expect(await memory.listRedactionCleanup(PERSONA)).toEqual({ turns: [], files: [], gen: { turns: {}, files: {} } });
  });

  describe("overlapping deletes of two lines in one turn", () => {
    // REGRESSION (#841 review): two drains overlapped. The older one held a
    // snapshot from before the second redaction, wrote it back after the newer
    // drain finished (the second line searchable again), and cleared the
    // cleanup row by turn id, so nothing was left to repair it.
    const SECRET_A = "ghp_overlapSecretAAAA1";
    const SECRET_B = "ghp_overlapSecretBBBB2";

    async function seed(): Promise<void> {
      for (const [id, text] of [["ov-a", SECRET_A], ["ov-b", SECRET_B]] as const) {
        await memory.recordInboundMessage({
          persona: PERSONA,
          sender: ALICE,
          messageIds: [id],
          conversation: CONV,
          text,
        });
      }
      await persistPair(`${SECRET_A}\n\n${SECRET_B}`);
    }

    /** A last-writer-wins stand-in for the turn search index. */
    function fakeIndex() {
      const rows = new Map<number, string>();
      let releaseA!: () => void;
      let enteredA!: () => void;
      const gate = new Promise<void>((r) => (releaseA = r));
      const entered = new Promise<void>((r) => (enteredA = r));
      const heldWriter = async (_p: string, turns: Turn[]) => {
        const snap = turns.map((t) => [t.id, t.text] as const);
        enteredA();
        await gate;
        for (const [id, text] of snap) rows.set(id, text);
      };
      const writer = async (_p: string, turns: Turn[]) => {
        for (const t of turns) rows.set(t.id, t.text);
      };
      return { rows, heldWriter, writer, releaseA, entered };
    }

    test("the older drain never writes stale text over the newer one", async () => {
      await seed();
      const ix = fakeIndex();
      const root = join(workdir, "inbox");
      const a = purgeDeletedMessages({
        memory, persona: PERSONA, sender: ALICE, messageIds: ["ov-a"],
        inboxRoot: root, redactIndex: ix.heldWriter,
      });
      await ix.entered; // A has read the turn with only SECRET_A redacted
      const b = purgeDeletedMessages({
        memory, persona: PERSONA, sender: ALICE, messageIds: ["ov-b"],
        inboxRoot: root, redactIndex: ix.writer,
      });
      await new Promise((r) => setTimeout(r, 10));
      ix.releaseA();
      const [ra, rb] = await Promise.all([a, b]);

      expect([...ix.rows.values()]).toEqual([`${DELETED_PLACEHOLDER}\n\n${DELETED_PLACEHOLDER}`]);
      expect(ra.cleanupPending + rb.cleanupPending).toBe(0);
      expect((await memory.listRedactionCleanup(PERSONA)).turns).toEqual([]);
    });

    test("an older successful drain keeps the newer failed drain's retry", async () => {
      await seed();
      const ix = fakeIndex();
      const root = join(workdir, "inbox");
      const a = purgeDeletedMessages({
        memory, persona: PERSONA, sender: ALICE, messageIds: ["ov-a"],
        inboxRoot: root, redactIndex: ix.heldWriter,
      });
      await ix.entered;
      const b = purgeDeletedMessages({
        memory, persona: PERSONA, sender: ALICE, messageIds: ["ov-b"],
        inboxRoot: root,
        redactIndex: async () => {
          throw new Error("database is locked");
        },
      });
      await new Promise((r) => setTimeout(r, 10));
      ix.releaseA();
      const [, rb] = await Promise.all([a, b]);

      expect(rb.cleanupPending).toBe(1);
      const owed = await memory.listRedactionCleanup(PERSONA);
      expect(owed.turns.map((t) => t.text)).toEqual([
        `${DELETED_PLACEHOLDER}\n\n${DELETED_PLACEHOLDER}`,
      ]);
      const d = await drainRedactionCleanup({
        memory, persona: PERSONA, inboxRoot: root, redactIndex: ix.writer,
      });
      expect(d.pending).toBe(0);
      expect([...ix.rows.values()]).toEqual([`${DELETED_PLACEHOLDER}\n\n${DELETED_PLACEHOLDER}`]);
      expect((await memory.listRedactionCleanup(PERSONA)).turns).toEqual([]);
    });
  });

  test("isInside refuses the root itself and paths outside it", () => {
    expect(isInside("/x/inbox", "/x/inbox/a/b.png")).toBe(true);
    expect(isInside("/x/inbox", "/x/inbox")).toBe(false);
    expect(isInside("/x/inbox", "/x/inbox/../secret")).toBe(false);
    expect(isInside("/x/inbox", "/etc/passwd")).toBe(false);
  });
});

// ---------------------------------------------------------------- channel + server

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
  completed = 0;
  async available(): Promise<boolean> {
    return true;
  }
  async *invoke(_req: HarnessRequest): AsyncGenerator<HarnessChunk> {
    this.invocations++;
    yield { type: "done", finalText: "noted" };
    this.completed++;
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

describe("channel parse", () => {
  test("a delete-notification becomes a text-less deletion message", async () => {
    const botSk = generateSecretKey();
    const senderSk = generateSecretKey();
    const botHex = getPublicKey(botSk);
    const pool = new FakePool();
    const transport = new SimplePoolPhantomchatTransport(botSk, ["wss://test.relay"], pool);
    const channel = createPhantomchatChannel({ secretKey: botSk, publicKeyHex: botHex, transport });
    const ac = new AbortController();
    const seen: unknown[] = [];
    const loop = (async () => {
      for await (const m of channel.listen!(ac.signal)) seen.push(m);
    })();
    const { wraps } = wrapNip17Message(
      senderSk,
      botHex,
      JSON.stringify({ type: "delete-notification", eventIds: ["e1", 7, "e2"] }),
    );
    pool.feed(wraps[0] as NTNostrEvent);
    await waitUntil(() => seen.length > 0, "the deletion message");
    ac.abort();
    await loop;
    const senderHex = getPublicKey(senderSk).toLowerCase();
    expect(seen[0]).toEqual({
      conversationId: senderHex,
      senderId: senderHex,
      text: "",
      deletion: { messageIds: ["e1", "e2"] },
    });
  });
});

describe("server end to end", () => {
  test("a message the principal deletes is redacted from the turn history", async () => {
    const botSk = generateSecretKey();
    const senderSk = generateSecretKey();
    const botHex = getPublicKey(botSk);
    const senderHex = getPublicKey(senderSk).toLowerCase();
    const agentDir = join(workdir, "personas", PERSONA);
    await mkdir(agentDir, { recursive: true });
    await writeFile(join(agentDir, "BOOT.md"), "# Phantom", "utf8");
    const config: Config = {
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
    } as Config;

    const pool = new FakePool();
    const transport = new SimplePoolPhantomchatTransport(botSk, ["wss://test.relay"], pool);
    const channel = createPhantomchatChannel({ secretKey: botSk, publicKeyHex: botHex, transport });
    const harness = new CountingHarness();
    const ac = new AbortController();
    const server = runPhantomchatServer({
      config,
      memory,
      harnesses: [harness],
      agentDir,
      persona: PERSONA,
      channel,
      secretKey: botSk,
      allowedHex: [senderHex],
      oneShot: true,
      signal: ac.signal,
    });

    const secret = "ghp_pastedByMistake0000000000";
    const sent = wrapNip17Message(senderSk, botHex, secret);
    pool.feed(sent.wraps[0] as NTNostrEvent);
    await waitUntil(async () => (await userTurns(`phantomchat:${senderHex}`)).length === 1, "the turn to persist");
    expect(await userTurns(`phantomchat:${senderHex}`)).toEqual([secret]);

    const del = wrapNip17Message(
      senderSk,
      botHex,
      JSON.stringify({ type: "delete-notification", eventIds: [sent.rumorId] }),
    );
    pool.feed(del.wraps[0] as NTNostrEvent);
    await waitUntil(
      async () => (await userTurns(`phantomchat:${senderHex}`))[0] === DELETED_PLACEHOLDER,
      "the redaction",
    );
    ac.abort();
    await server;
    expect(harness.invocations).toBe(1); // the delete ran no turn
  });
});
