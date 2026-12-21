// R1e part 2: records the TypeScript turn indexer (src/orchestrator/turnIndexer.ts)
// for fixed inputs, so the Rust port (app/engine/src/memory/turn_index.rs) is
// tested against it. One script of ops per scenario; the Rust test replays each
// scenario on its own memory DB + index and must reach the same result objects
// and table contents.
// TS test tooling: deleted with TypeScript at R9; the goldens stay.
// Run: bun tests/contract/record-turnindex-goldens.ts
import { Database } from "bun:sqlite";
import { mkdirSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DEFAULT_RETRIEVAL, memoryIndexPath, type Config } from "../../src/config.ts";
import { makeEmbeddingSpace } from "../../src/lib/embeddingSpace.ts";
import type { Embedder } from "../../src/lib/embedJob.ts";
import { MemoryIndex } from "../../src/lib/memoryIndex.ts";
import { openMemoryStore, type MemoryStore } from "../../src/memory/store.ts";
import {
  flushDueConversationTurns,
  indexConversationTurnsIfDue,
  isContentRejection,
  repairMissingTurnEmbeddings,
  turnEmbedMaxChars,
  type FlushDueConversationsInput,
  type RepairMissingTurnEmbeddingsInput,
} from "../../src/orchestrator/turnIndexer.ts";

const out = process.env.TURNINDEX_GOLDENS_OUT ?? "app/engine/tests/fixtures/turnindex";

const space = makeEmbeddingSpace({
  provider: "openai-compatible",
  model: "m",
  dimensions: 3,
  documentPrefix: "d: ",
});

function stubEmbedder(mode: string): Embedder {
  const fn = (async (text: string) => {
    if (mode === "fail") return { ok: false as const, error: "provider down" };
    if (mode === "text") {
      if (text.includes("REJECTME")) {
        return { ok: false as const, error: "HTTP 413 payload too large" };
      }
      if (text.includes("FAILME")) {
        return { ok: false as const, error: "provider down" };
      }
    }
    return { ok: true as const, values: new Float32Array([text.length, 1, -2.5]) };
  }) as Embedder;
  if (mode === "ok-nospace") return fn;
  fn.space = space;
  return fn;
}

const config: Config = {
  defaultPersona: "phantom",
  embeddings: { provider: "none" },
  retrieval: DEFAULT_RETRIEVAL,
} as unknown as Config;

// --- pure functions ---------------------------------------------------------
const rejectErrors = [
  "HTTP 400: maximum context length exceeded",
  "http 413 payload too large",
  "Http 422: invalid input",
  "HTTP 400: bad request",
  "HTTP 429: too many requests",
  "HTTP 500: exceeds capacity",
  "xhttp 400: too large",
  "HTTP 4001: too large",
  "http 4000: invalid input",
  "network error: too long",
  "maximum context length exceeded",
  "",
  "HTTP 400: INPUT IS INVALID",
  "http 400: invalid 'input' provided",
  "http 422: input too large",
  "http 400: exceeds the model limit",
  "HTTP 400: input too long",
  "HTTP 422: too large",
  "http 413: maximum context length",
  "HTTP 400: invalid 'input'",
  "http 400: input is invalid",
  "HTTP 400: exceeds",
  "http éé too large",
  "HTTP 400: é too large",
  "http 4é0 too large",
  "íhttp 400: too large",
  "http 400\u0000: too large",
];
const reject = rejectErrors.map((error) => ({ error, rejected: isContentRejection(error) }));

const maxChars = [
  { chunkChars: null, value: turnEmbedMaxChars() },
  { chunkChars: 0, value: turnEmbedMaxChars({ embeddings: { provider: "none" } } as Config) },
  { chunkChars: 18_000, value: turnEmbedMaxChars({ embeddings: { provider: "gemini", gemini: { model: "g", dims: 3, apiKey: "k" } } } as Config) },
  {
    chunkChars: 5_000,
    value: turnEmbedMaxChars({
      embeddings: {
        provider: "openai-compatible",
        openaiCompatible: { baseUrl: "http://x", model: "m", dims: 3 },
      },
    } as Config),
  },
  {
    chunkChars: 777,
    value: turnEmbedMaxChars({
      embeddings: {
        provider: "openai-compatible",
        openaiCompatible: { baseUrl: "http://x", model: "m", dims: 3, maxChunkChars: 777 },
      },
    } as Config),
  },
];

// --- scenarios --------------------------------------------------------------
type Op =
  | { op: "turn"; conversation: string; role: "user" | "assistant"; text: string; embeddable?: boolean }
  | { op: "setCreated"; conversation: string; iso: string }
  | { op: "setCreatedAgo"; conversation: string; hoursAgo: number }
  | {
      op: "index";
      conversation: string;
      force?: boolean;
      embedder?: string;
      space?: boolean;
      settings?: Partial<Settings>;
    }
  | {
      op: "flush";
      force?: boolean;
      embedder?: string;
      space?: boolean;
      settings?: Partial<Settings>;
    }
  | { op: "repair"; settings?: Partial<Settings>; embedder?: string; space?: boolean }
  | { op: "listConversations" }
  | { op: "snapshot" }
  | { op: "setState"; conversation: string; last: number; users: number };

interface Settings {
  enabled: boolean;
  interval: number;
  batchSize: number;
  flushAfterHours: number;
  repairBatchSize: number;
}

interface Scenario {
  name: string;
  settings: Settings;
  ops: Op[];
}

const S0: Settings = {
  enabled: true,
  interval: 2,
  batchSize: 200,
  flushAfterHours: 0,
  repairBatchSize: 32,
};

const T = (i: number) => new Date(Date.UTC(2001, 0, 1, 0, 0, i)).toISOString();

function snapshot(db: Database): Record<string, unknown[]> {
  const tables: Record<string, string> = {
    turn_docs: "SELECT path, persona, conversation, role, turn_id, source, audience, origin, content FROM turn_docs ORDER BY path",
    turn_embeddings: "SELECT path, hex(vec), text_sha, space_fingerprint, embedded_at FROM turn_embeddings ORDER BY path",
    turn_index_state: "SELECT persona, conversation, last_turn_id, user_turns_indexed, indexed_at FROM turn_index_state ORDER BY persona, conversation",
  };
  const outT: Record<string, unknown[]> = {};
  for (const [t, sql] of Object.entries(tables)) {
    outT[t] = (db.query(sql).values() as unknown[][]).map((row) => row.map(norm));
  }
  return outT;
}

function norm(v: unknown): unknown {
  if (typeof v === "string" && /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z$/.test(v) && !v.startsWith("2001-")) return "<now>";
  return v;
}

const scenarios: Scenario[] = [
  {
    name: "below interval, fresh tail",
    settings: { ...S0, interval: 5, flushAfterHours: 2 },
    ops: [
      { op: "turn", conversation: "c1", role: "user", text: "u1" },
      { op: "turn", conversation: "c1", role: "assistant", text: "a1" },
      { op: "turn", conversation: "c1", role: "user", text: "u2" },
      { op: "index", conversation: "c1", embedder: "ok" },
      { op: "snapshot" },
    ],
  },
  {
    name: "interval trigger, embed ok, then reuse via sha",
    settings: { ...S0, interval: 2 },
    ops: [
      { op: "turn", conversation: "c1", role: "user", text: "u1 about Vesuvius" },
      { op: "turn", conversation: "c1", role: "assistant", text: "a1" },
      { op: "turn", conversation: "c1", role: "user", text: "u2" },
      { op: "turn", conversation: "c1", role: "assistant", text: "a2" },
      { op: "setCreated", conversation: "c1", iso: T(1) },
      { op: "index", conversation: "c1", embedder: "ok" },
      { op: "snapshot" },
      { op: "index", conversation: "c1", embedder: "ok" },
      // Cursor reset: every turn's sha already matches → reused, no API call.
      { op: "setState", conversation: "c1", last: 0, users: 0 },
      { op: "index", conversation: "c1", embedder: "ok" },
      { op: "snapshot" },
    ],
  },
  {
    name: "force flushes sub-threshold tail",
    settings: { ...S0, interval: 10 },
    ops: [
      { op: "turn", conversation: "c1", role: "user", text: "u1" },
      { op: "turn", conversation: "c1", role: "assistant", text: "a1" },
      { op: "setCreated", conversation: "c1", iso: T(1) },
      { op: "index", conversation: "c1", embedder: "ok" },
      { op: "index", conversation: "c1", force: true, embedder: "ok" },
      { op: "snapshot" },
      { op: "index", conversation: "c1", force: true, embedder: "ok" },
    ],
  },
  {
    name: "age flush",
    settings: { ...S0, interval: 10, flushAfterHours: 2 },
    ops: [
      { op: "turn", conversation: "c1", role: "user", text: "u1" },
      { op: "turn", conversation: "c1", role: "assistant", text: "a1" },
      { op: "setCreatedAgo", conversation: "c1", hoursAgo: 5 },
      { op: "index", conversation: "c1", embedder: "ok" },
    ],
  },
  {
    name: "age flush disabled",
    settings: { ...S0, interval: 10, flushAfterHours: 0 },
    ops: [
      { op: "turn", conversation: "c1", role: "user", text: "u1" },
      { op: "turn", conversation: "c1", role: "assistant", text: "a1" },
      { op: "setCreatedAgo", conversation: "c1", hoursAgo: 5 },
      { op: "index", conversation: "c1", embedder: "ok" },
    ],
  },
  {
    name: "fresh tail below age threshold",
    settings: { ...S0, interval: 10, flushAfterHours: 2 },
    ops: [
      { op: "turn", conversation: "c1", role: "user", text: "u1" },
      { op: "turn", conversation: "c1", role: "assistant", text: "a1" },
      { op: "index", conversation: "c1", embedder: "ok" },
    ],
  },
  {
    name: "quarantined turn is skipped but the cursor advances",
    settings: { ...S0, interval: 1 },
    ops: [
      { op: "turn", conversation: "c1", role: "user", text: "held payload", embeddable: false },
      { op: "turn", conversation: "c1", role: "assistant", text: "answer" },
      { op: "turn", conversation: "c1", role: "user", text: "normal" },
      { op: "setCreated", conversation: "c1", iso: T(1) },
      { op: "index", conversation: "c1", embedder: "ok" },
      { op: "snapshot" },
    ],
  },
  {
    name: "embed failure at index time, then repair",
    settings: { ...S0, interval: 1 },
    ops: [
      { op: "turn", conversation: "c1", role: "user", text: "u1" },
      { op: "turn", conversation: "c1", role: "assistant", text: "a1" },
      { op: "setCreated", conversation: "c1", iso: T(1) },
      { op: "index", conversation: "c1", embedder: "fail" },
      { op: "snapshot" },
      { op: "repair", embedder: "ok" },
      { op: "snapshot" },
      { op: "repair", embedder: "ok" },
    ],
  },
  {
    name: "content rejection quarantines, then drops out of the scan",
    settings: { ...S0, interval: 1, repairBatchSize: 10 },
    ops: [
      { op: "turn", conversation: "c1", role: "user", text: "REJECTME huge" },
      { op: "turn", conversation: "c1", role: "assistant", text: "a1" },
      { op: "setCreated", conversation: "c1", iso: T(1) },
      { op: "index", conversation: "c1", embedder: "text" },
      { op: "snapshot" },
      { op: "repair", embedder: "text" },
      { op: "snapshot" },
      { op: "repair", embedder: "text" },
      { op: "snapshot" },
    ],
  },
  {
    name: "repair gives up after three consecutive failures",
    settings: { ...S0, interval: 1, repairBatchSize: 10 },
    ops: [
      { op: "turn", conversation: "c1", role: "user", text: "u1" },
      { op: "turn", conversation: "c1", role: "assistant", text: "a1" },
      { op: "turn", conversation: "c1", role: "user", text: "u2" },
      { op: "turn", conversation: "c1", role: "assistant", text: "a2" },
      { op: "turn", conversation: "c1", role: "user", text: "u3" },
      { op: "setCreated", conversation: "c1", iso: T(1) },
      { op: "index", conversation: "c1", embedder: "fail" },
      { op: "repair", embedder: "fail" },
      { op: "snapshot" },
    ],
  },
  {
    name: "no embedder: FTS only, repair is a no-op",
    settings: { ...S0, interval: 1 },
    ops: [
      { op: "turn", conversation: "c1", role: "user", text: "u1" },
      { op: "turn", conversation: "c1", role: "assistant", text: "a1" },
      { op: "setCreated", conversation: "c1", iso: T(1) },
      { op: "index", conversation: "c1" },
      { op: "snapshot" },
      { op: "repair" },
    ],
  },
  {
    name: "embedder without a space",
    settings: { ...S0, interval: 1 },
    ops: [
      { op: "turn", conversation: "c1", role: "user", text: "u1" },
      { op: "setCreated", conversation: "c1", iso: T(1) },
      { op: "index", conversation: "c1", embedder: "ok-nospace", space: false },
      { op: "snapshot" },
    ],
  },
  {
    name: "batch pagination",
    settings: { ...S0, interval: 1, batchSize: 2 },
    ops: [
      { op: "turn", conversation: "c1", role: "user", text: "u1" },
      { op: "turn", conversation: "c1", role: "assistant", text: "a1" },
      { op: "turn", conversation: "c1", role: "user", text: "u2" },
      { op: "turn", conversation: "c1", role: "assistant", text: "a2" },
      { op: "turn", conversation: "c1", role: "user", text: "u3" },
      { op: "setCreated", conversation: "c1", iso: T(1) },
      { op: "index", conversation: "c1", embedder: "ok" },
      { op: "snapshot" },
    ],
  },
  {
    name: "flush sweep across conversations, then repair",
    settings: { ...S0, interval: 2 },
    ops: [
      { op: "turn", conversation: "telegram:1", role: "user", text: "u1" },
      { op: "turn", conversation: "telegram:1", role: "assistant", text: "a1" },
      { op: "turn", conversation: "telegram:1", role: "user", text: "u2" },
      { op: "turn", conversation: "phantomchat:group:g", role: "user", text: "g1" },
      { op: "turn", conversation: "phantomchat:group:g", role: "assistant", text: "g2" },
      { op: "setCreated", conversation: "telegram:1", iso: T(1) },
      { op: "setCreated", conversation: "phantomchat:group:g", iso: T(2) },
      { op: "listConversations" },
      { op: "flush", embedder: "text" },
      { op: "snapshot" },
    ],
  },
  {
    name: "disabled settings do nothing",
    settings: { ...S0, enabled: false, interval: 1 },
    ops: [
      { op: "turn", conversation: "c1", role: "user", text: "u1" },
      { op: "turn", conversation: "c1", role: "assistant", text: "a1" },
      { op: "setCreated", conversation: "c1", iso: T(1) },
      { op: "index", conversation: "c1", embedder: "ok" },
      { op: "flush", embedder: "ok" },
      { op: "repair", embedder: "ok" },
    ],
  },
];

const recorded: Array<{ name: string; settings: Settings; ops: Op[]; results: unknown[] }> = [];

for (const sc of scenarios) {
  const dir = mkdtempSync(join(tmpdir(), "turnindex-goldens-"));
  const savedXdg = process.env.XDG_DATA_HOME;
  process.env.XDG_DATA_HOME = dir;
  const results: unknown[] = [];
  let memory: MemoryStore | undefined;
  try {
    memory = await openMemoryStore(join(dir, "memory.sqlite"));
    const indexPath = memoryIndexPath("p");
    let snapshotDb: Database | undefined;
    const snap = () => {
      snapshotDb ??= new Database(indexPath, { readonly: true });
      return snapshot(snapshotDb);
    };
    for (const o of sc.ops) {
      const settings = { ...sc.settings, ...(("settings" in o && o.settings) || {}) };
      switch (o.op) {
        case "turn":
          await memory.appendTurn({
            persona: "p",
            conversation: o.conversation,
            role: o.role,
            text: o.text,
            embeddable: o.embeddable,
          });
          results.push(null);
          break;
        case "setCreated": {
          const raw = new Database(join(dir, "memory.sqlite"));
          raw.prepare("UPDATE turns SET created_at = ? WHERE persona = 'p' AND conversation = ?").run(o.iso, o.conversation);
          raw.close();
          results.push(null);
          break;
        }
        case "setCreatedAgo": {
          const raw = new Database(join(dir, "memory.sqlite"));
          const iso = new Date(Date.now() - o.hoursAgo * 3_600_000).toISOString();
          raw.prepare("UPDATE turns SET created_at = ? WHERE persona = 'p' AND conversation = ?").run(iso, o.conversation);
          raw.close();
          results.push(null);
          break;
        }
        case "index": {
          const emb = o.embedder ? stubEmbedder(o.embedder) : undefined;
          if (o.space === false && emb) delete emb.space;
          const r = await indexConversationTurnsIfDue({
            config,
            persona: "p",
            conversation: o.conversation,
            memory,
            settings,
            force: o.force,
            embedder: emb,
          });
          results.push(r ?? null);
          break;
        }
        case "flush": {
          const emb = o.embedder ? stubEmbedder(o.embedder) : undefined;
          if (o.space === false && emb) delete emb.space;
          const input: FlushDueConversationsInput = {
            config,
            persona: "p",
            memory,
            settings,
            force: o.force,
            embedder: emb,
          };
          results.push(await flushDueConversationTurns(input));
          break;
        }
        case "repair": {
          const emb = o.embedder ? stubEmbedder(o.embedder) : undefined;
          if (o.space === false && emb) delete emb.space;
          const input: RepairMissingTurnEmbeddingsInput = {
            config,
            persona: "p",
            settings,
            embedder: emb,
          };
          results.push(await repairMissingTurnEmbeddings(input));
          break;
        }
        case "listConversations":
          results.push(await memory.listConversations("p"));
          break;
        case "snapshot":
          results.push(snap());
          break;
        case "setState": {
          const ix = await MemoryIndex.open(indexPath);
          ix.updateTurnIndexState("p", o.conversation, o.last, o.users);
          ix.close();
          results.push(null);
          break;
        }
      }
    }
    snapshotDb?.close();
    void indexPath;
  } finally {
    await memory?.close();
    if (savedXdg === undefined) delete process.env.XDG_DATA_HOME;
    else process.env.XDG_DATA_HOME = savedXdg;
    rmSync(dir, { recursive: true, force: true });
  }
  recorded.push({ name: sc.name, settings: sc.settings, ops: sc.ops, results });
}

mkdirSync(out, { recursive: true });
const { writeFileSync } = await import("node:fs");
writeFileSync(
  join(out, "turns.json"),
  JSON.stringify({ space: space.fingerprint, reject, maxChars, scenarios: recorded }, null, 2) + "\n",
);
console.log("wrote", join(out, "turns.json"));
