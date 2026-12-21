// R1e part 2: records the TypeScript embedding job (src/lib/embedJob.ts) for
// fixed inputs, so the Rust port (app/engine/src/memory/embed_job.rs) is
// tested against it. One script of ops; the Rust test replays it on its own
// persona dir + index and must reach the same result objects, progress events
// and table contents.
// TS test tooling: deleted with TypeScript at R9; the goldens stay.
// Run: bun tests/contract/record-embed-goldens.ts
import { Database } from "bun:sqlite";
import { mkdirSync, mkdtempSync, rmSync, unlinkSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { makeEmbeddingSpace } from "../../src/lib/embeddingSpace.ts";
import {
  chunkText,
  runEmbedJob,
  runEmbeddingPreflight,
  runTurnEmbedJob,
  sha256,
  type Embedder,
} from "../../src/lib/embedJob.ts";
import { MemoryIndex, renderTurnForIndex, turnPath } from "../../src/lib/memoryIndex.ts";
import type { Turn } from "../../src/memory/store.ts";

const out = process.env.EMBED_GOLDENS_OUT ?? "app/engine/tests/fixtures/embed";

const space = makeEmbeddingSpace({
  provider: "openai-compatible",
  model: "m",
  dimensions: 3,
  documentPrefix: "d: ",
});

/** Deterministic stub: text length (UTF-16), 1, -2.5 — or a scripted failure. */
function stubEmbedder(mode: string): Embedder {
  const fn = (async (text: string) => {
    if (mode === "fail") return { ok: false as const, error: "provider down" };
    if (mode === "reject") {
      return { ok: false as const, error: "HTTP 400: maximum context length exceeded" };
    }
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

// --- chunkText / sha256 ------------------------------------------------------
const chunks: Array<{ text: string; maxChars: number; chunks?: string[]; error?: string }> = [];
const chunkCases: Array<[string, number]> = [
  ["", 10],
  ["short", 10],
  ["exactly ten", 10],
  ["exactly 10", 10],
  ["a".repeat(30), 10],
  ["aaaa\nbbbb\ncccc\ndddd\n", 10],
  ["aaaa\n\nbbbb\ncccc\n\n", 10],
  ["aaaaa\n\nbbbbb\n\nccccc", 8],
  ["line\nline\nline\nline\nline", 6],
  ["\n\n\n\n\n\n\n\n\n\n", 4],
  ["0123456789\n0123456789\n0123456789", 10],
  ["01234567890123456789", 5],
  ["😀😀😀😀😀😀", 4],
  ["a😀b😀c😀d😀e😀f", 3],
  ["x".repeat(5) + "\r\n" + "y".repeat(5) + "\r\n", 7],
  ["é".repeat(20), 7],
  ["para one\n\npara two\n\npara three", 12],
  ["word ".repeat(20), 17],
  ["abcdefghij\n", 10],
  ["abcdefghij\n\n", 10],
  ["abcdefghij", 1],
  ["abc", 0],
  ["abc", -5],
  ["abc", 2.7],
];
for (const [text, maxChars] of chunkCases) {
  try {
    chunks.push({ text, maxChars, chunks: chunkText(text, maxChars) });
  } catch (e) {
    chunks.push({ text, maxChars, error: (e as Error).message });
  }
}
const shas = ["", "a", "é", "😀", "hello world", "x".repeat(100)].map((s) => ({
  s,
  sha: sha256(s),
}));

// --- the job script ----------------------------------------------------------
type Op =
  | { op: "write"; path: string; content: string; mtimeMs?: number }
  | { op: "delete"; path: string }
  | { op: "refresh" }
  | { op: "upsertVirtual"; path: string; title: string; body: string }
  | { op: "upsertEmbedding"; path: string; chunk: number; vec: number[]; sha: string }
  | { op: "upsertTurn"; turn: TurnIn; vec?: number[]; sha?: string }
  | {
      op: "embedJob";
      maxChunkChars: number;
      force?: boolean;
      embedder: string;
      space?: boolean;
    }
  | { op: "turnEmbedJob"; embedder: string; space?: boolean }
  | { op: "preflight"; maxChunkChars: number; embedder: string };

interface TurnIn {
  id: number;
  persona: string;
  conversation: string;
  role: "user" | "assistant";
  text: string;
  createdAt: string;
  source: string;
  origin: string;
}

const S = 1_700_000_000_000;
const asTurn = (t: TurnIn): Turn =>
  ({
    id: t.id,
    persona: t.persona,
    conversation: t.conversation,
    role: t.role,
    text: t.text,
    createdAt: new Date(t.createdAt),
    embeddable: true,
    source: t.source,
    origin: t.origin,
  }) as Turn;

const turn = (id: number, conversation: string, text: string, role: "user" | "assistant" = "user"): TurnIn => ({
  id,
  persona: "p",
  conversation,
  role,
  text,
  createdAt: new Date(Date.UTC(2026, 11, 20, 10, id)).toISOString(),
  source: role === "user" ? "principal" : "unverified",
  origin: "channel",
});

const ops: Op[] = [
  // Notes on disk + a virtual note + a stale index row.
  { op: "write", path: "kb/a.md", content: "---\ntitle: A\ntype: concept\n---\nbody of a\n", mtimeMs: S },
  { op: "write", path: "kb/b.md", content: "x".repeat(30), mtimeMs: S + 1000 },
  { op: "write", path: "memory/2026-12-20.md", content: "rendered day\n", mtimeMs: S + 2000 },
  { op: "refresh" },
  { op: "write", path: "kb/gone.md", content: "deleted after refresh\n", mtimeMs: S + 3000 },
  { op: "refresh" },
  { op: "delete", path: "kb/gone.md" },
  { op: "upsertVirtual", path: "memory/2026-12-21.md", title: "2026-12-21", body: "today's virtual body" },
  { op: "upsertTurn", turn: turn(1, "telegram:1", "first turn about Vesuvius") },
  { op: "upsertTurn", turn: turn(2, "telegram:1", "second turn", "assistant"), vec: [1, 2, 3], sha: "keep" },
  // First run: embeds every chunk (small maxChunkChars so kb/b.md chunks).
  { op: "embedJob", maxChunkChars: 10, embedder: "ok" },
  // Second run: every chunk sha matches → all skipped, no API call.
  { op: "embedJob", maxChunkChars: 10, embedder: "ok" },
  // Force: re-embeds everything.
  { op: "embedJob", maxChunkChars: 10, embedder: "ok", force: true },
  // Stale chunk rows beyond the current chunk count are pruned.
  { op: "upsertEmbedding", path: "kb/a.md", chunk: 7, vec: [9, 9, 9], sha: "stale" },
  { op: "embedJob", maxChunkChars: 1000, embedder: "ok" },
  // A failing provider: every chunk is counted and reported, job still ends.
  { op: "write", path: "kb/c.md", content: "FAILME please\n", mtimeMs: S + 4000 },
  { op: "refresh" },
  { op: "embedJob", maxChunkChars: 10, embedder: "text" },
  // Turn embed job: ignores cursor state, embeds every turn doc.
  { op: "turnEmbedJob", embedder: "ok" },
  { op: "turnEmbedJob", embedder: "fail" },
  { op: "turnEmbedJob", embedder: "text" },
  // Preflight: first readable indexed note probes the provider.
  { op: "preflight", maxChunkChars: 10, embedder: "ok" },
  { op: "preflight", maxChunkChars: 10, embedder: "fail" },
];

function snapshot(db: Database): Record<string, unknown[]> {
  const tables: Record<string, string> = {
    note_embeddings:
      "SELECT path, chunk_idx, hex(vec), text_sha, space_fingerprint, embedded_at FROM note_embeddings ORDER BY path, chunk_idx",
    turn_embeddings:
      "SELECT path, hex(vec), text_sha, space_fingerprint, embedded_at FROM turn_embeddings ORDER BY path",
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

const dir = mkdtempSync(join(tmpdir(), "embed-goldens-"));
const persona = join(dir, "persona");
mkdirSync(persona);
const steps: Array<{ result: unknown; tables: Record<string, unknown[]> | null }> = [];
let last = "";
try {
  const indexPath = join(dir, "idx", "p.sqlite");
  const ix = await MemoryIndex.open(indexPath);
  const db = new Database(indexPath, { readonly: true });
  for (const o of ops) {
    let result: unknown = null;
    switch (o.op) {
      case "write": {
        const p = join(persona, o.path);
        mkdirSync(dirname(p), { recursive: true });
        writeFileSync(p, o.content);
        const m = (o.mtimeMs ?? S) / 1000;
        utimesSync(p, m, m);
        break;
      }
      case "delete":
        unlinkSync(join(persona, o.path));
        break;
      case "refresh":
        await ix.refreshStale(persona, false);
        break;
      case "upsertVirtual":
        ix.upsertVirtualNote({
          path: o.path,
          scope: "memory",
          title: o.title,
          body: o.body,
        });
        break;
      case "upsertEmbedding":
        ix.upsertEmbedding(o.path, o.chunk, new Float32Array(o.vec), o.sha, space);
        break;
      case "upsertTurn":
        ix.upsertTurn(asTurn(o.turn), o.vec ? new Float32Array(o.vec) : undefined, o.sha, space);
        result = { path: turnPath(asTurn(o.turn)), rendered: renderTurnForIndex(asTurn(o.turn)) };
        break;
      case "embedJob": {
        const progress: Array<{ done: number; total: number; path: string }> = [];
        const emb = stubEmbedder(o.embedder);
        const r = await runEmbedJob({
          personaDir: persona,
          index: ix,
          embedder: emb,
          maxChunkChars: o.maxChunkChars,
          force: o.force,
          space: o.space === false ? undefined : emb.space,
          onProgress: (p) => progress.push({ ...p }),
        });
        result = { ...r, progress };
        break;
      }
      case "turnEmbedJob": {
        const progress: Array<{ done: number; total: number; path: string }> = [];
        const emb = stubEmbedder(o.embedder);
        const r = await runTurnEmbedJob({
          index: ix,
          embedder: emb,
          space: o.space === false ? undefined : emb.space,
          onProgress: (p) => progress.push({ ...p }),
        });
        result = { ...r, progress };
        break;
      }
      case "preflight":
        result = await runEmbeddingPreflight({
          personaDir: persona,
          index: ix,
          embedder: stubEmbedder(o.embedder),
          maxChunkChars: o.maxChunkChars,
        });
        break;
    }
    const now = snapshot(db);
    const key = JSON.stringify(now);
    steps.push({ result, tables: key === last ? null : now });
    last = key;
  }
  db.close();
  ix.close();
} finally {
  rmSync(dir, { recursive: true, force: true });
}

// --- preflight on its own small layouts -------------------------------------
interface PreflightCase {
  name: string;
  notes: string[];
  indexed: string[];
  turn?: TurnIn;
  embedder: string;
  result: unknown;
}
const preflightCases: PreflightCase[] = [];
for (const c of [
  { name: "no notes, one turn", notes: [], indexed: [], turn: turn(1, "telegram:1", "a turn to probe"), embedder: "ok" },
  { name: "no notes, one turn, failing", notes: [], indexed: [], turn: turn(1, "telegram:1", "a turn to probe"), embedder: "fail" },
  { name: "nothing at all", notes: [], indexed: [], embedder: "ok" },
  { name: "disk note only", notes: ["kb/disk.md"], indexed: [], embedder: "ok" },
  { name: "indexed note only", notes: ["kb/idx.md"], indexed: ["kb/idx.md"], embedder: "fail" },
] as Array<Omit<PreflightCase, "result">>) {
  const d = mkdtempSync(join(tmpdir(), "embed-pf-"));
  try {
    const pdir = join(d, "persona");
    mkdirSync(pdir);
    for (const n of c.notes) {
      const p = join(pdir, n);
      mkdirSync(dirname(p), { recursive: true });
      writeFileSync(p, `---\ntitle: ${n}\n---\n${n} body\n`);
    }
    const ix = await MemoryIndex.open(join(d, "idx", "p.sqlite"));
    if (c.indexed.length > 0) await ix.refreshStale(pdir, false);
    if (c.turn) ix.upsertTurn(asTurn(c.turn));
    const result = await runEmbeddingPreflight({
      personaDir: pdir,
      index: ix,
      embedder: stubEmbedder(c.embedder),
      maxChunkChars: 10,
    });
    ix.close();
    preflightCases.push({ ...c, result });
  } finally {
    rmSync(d, { recursive: true, force: true });
  }
}

mkdirSync(out, { recursive: true });
writeFileSync(
  join(out, "embed.json"),
  JSON.stringify(
    { space: space.fingerprint, chunks, shas, ops, steps, preflightCases },
    null,
    2,
  ) + "\n",
);
console.log("wrote", join(out, "embed.json"));
