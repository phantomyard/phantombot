// R1e part 1: records the TypeScript search-index WRITER (src/lib/memoryIndex.ts
// write half + src/lib/okf.ts) for fixed inputs, so the Rust port
// (app/engine/src/memory/index_write.rs, okf.rs) is tested against it. The Rust
// test replays `ops` on its own persona dir and index and must reach the same
// table contents and results after every step.
// TS test tooling: deleted with TypeScript at R9; the goldens stay.
// Run: bun tests/contract/record-index-goldens.ts
import { Database } from "bun:sqlite";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, unlinkSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { makeEmbeddingSpace, type EmbeddingSpace } from "../../src/lib/embeddingSpace.ts";
import {
  classifyConversationAudience,
  indexedNoteType,
  MemoryIndex,
  renderTurnForIndex,
  resolveMdLink,
  turnAudience,
  turnPath,
} from "../../src/lib/memoryIndex.ts";
import { parseOkf } from "../../src/lib/okf.ts";
import type { Turn } from "../../src/memory/store.ts";

const out = process.env.INDEX_GOLDENS_OUT ?? "app/engine/tests/fixtures/index";
const schemaOut = process.env.INDEX_SCHEMA_OUT ?? "app/engine/src/memory/index_schema.sql";

// --- SCHEMA, byte for byte (not exported: read from the source text) ------
const src = readFileSync("src/lib/memoryIndex.ts", "utf8");
const m = /\nconst SCHEMA = `([\s\S]*?)`;\n/.exec(src);
if (!m) throw new Error("SCHEMA literal not found in memoryIndex.ts");
writeFileSync(schemaOut, m[1]!);

// --- parser cases ------------------------------------------------------------
const notes: string[] = [
  "",
  "plain body, no frontmatter",
  "\uFEFFbom body\n# Heading One\n",
  "---\ntitle: My Concept\ntype: Concept\ndescription: what it is\ntags: [infra, \"#DNS\", networking, Infra]\naliases:\n  - name resolution\n  - DNS\n  - dns\n---\n# Ignored H1\nbody [[DNS Runbook]] and [[kb/x|shown]] and [a](../ops/ns) [b](https://x.y) [c](#top) [d](x.md#sec \"T\")\n",
  "\uFEFF---\r\ntitle: 'quoted'\r\ntag: one, two ,  three\r\nalias: solo\r\n---\r\nSetext Title\r\n============\r\nbody\r\n",
  "---\nname: from name\nsummary: from summary\ntype: troubleshooting\n# comment: no\nbad line\nTAGS: Upper\nempty_list:\nnested:\n  key: v\n---\n## Two ##  \nText\n---\nNot setext? \n-\n- dash line\n---\n",
  "---\ntype: atomic_note\ntitle:\n---\n# First\n### Third ###\n#NoSpace\n####### seven\n",
  "---\ntype:   Model Research  \ntitle: [a, b]\n---\nlinks [x]( spaced target ) [y](Mailto:me) [[ ]] [[Same]] [[same]] [z](same) [w](Same)\n",
  "---\ntype: unknownthing\n---\n\u2028line sep\u2029para\nTitle\u00a0\n---\n",
  "---\ntitle: no close\nbody",
  "---\n---\nempty frontmatter",
  "---\ntitle: x\n---",
  "---  \ntitle: trailing ws fence\n---\t\nbody",
  "Heading\n===\n- not\n---\n",
  "[[a|b|c]] [[ multi\nline ]] [q](a b \"title\" more) [r](tel:123) [s](FTP:x) [t](./rel/path)",
];
const okf = notes.map((raw) => ({ raw, doc: parseOkf(raw) }));
const types = ["", " Concept ", "atomic_note", "Atomic Note", "MOC", "foo bar", "runbook", "Incident", "infra\tstructure", "people"].map(
  (raw) => ({ raw, indexed: indexedNoteType(raw) }),
);
const mdLinks: Array<[string, string]> = [
  ["kb/infra/dns.md", "../ops/ns"],
  ["kb/infra/dns.md", "x.MD"],
  ["kb/a.md", "../../escape"],
  ["kb/a.md", "./b"],
  ["kb/a.md", "sub/"],
  ["top.md", "y"],
  ["kb/a.md", "http://x"],
  ["kb/a.md", "/abs"],
  ["kb\\win\\a.md", "..\\b"],
  ["kb/a.md", "c//d/./e"],
  ["kb/a.md", "..foo"],
  ["top.md", "..foo"],
  ["top.md", "./..bar/x"],
  ["kb/a.md", "Svn+ssh://h"],
];
const links = mdLinks.map(([s, t]) => ({ src: s, target: t, resolved: resolveMdLink(s, t) }));
const conversations = [
  "phantomchat:group:abc",
  "telegram:-100123",
  "telegram:7995070089",
  "telegram:12:topic:3",
  "telegram:x",
  "phantomchat:DEADbeef",
  "phantomchat:xyz",
  "cli",
  "cli:tui",
  "acp:1",
  "acpx",
  "tick:5",
  "system:heartbeat",
  "app:user1",
  "weird",
  "",
];
const audiences = conversations.map((c) => ({
  conversation: c,
  classified: classifyConversationAudience(c) ?? null,
  turn: turnAudience(c),
}));

// --- scripted index operations ----------------------------------------------
const legacy = makeEmbeddingSpace({ provider: "gemini", model: "gemini-embedding-001", dimensions: 1536 });
const other = makeEmbeddingSpace({ provider: "openai-compatible", model: "m", dimensions: 3, documentPrefix: "doc: " });
const spaces: Record<string, EmbeddingSpace> = { legacy, other };
const spaceOut = Object.fromEntries(
  Object.entries(spaces).map(([k, s]) => [k, { fingerprint: s.fingerprint, legacy: k === "legacy" }]),
);

type TurnIn = { id: number; persona: string; conversation: string; role: "user" | "assistant"; text: string; createdAt: string; source: string; origin: string };
type Op =
  | { op: "write"; path: string; content: string; mtimeMs: number; hex?: string }
  | { op: "delete"; path: string }
  | { op: "refresh"; force: boolean }
  | { op: "rebuild" }
  | { op: "upsertVirtual"; path: string; scope: string; title: string; body: string; indexedAt?: string }
  | { op: "removeVirtual"; path: string }
  | { op: "virtualText"; path: string }
  | { op: "virtualBodies"; prefix?: string }
  | { op: "sync"; prefix: string; desired: Array<[string, { scope: string; title: string; body: string }]> }
  | { op: "upsertTurn"; turn: TurnIn; vec?: number[]; sha?: string; space?: string }
  | { op: "redact"; turn: TurnIn }
  | { op: "deleteConversation"; persona: string; conversation: string }
  | { op: "turnSha"; path: string; space?: string }
  | { op: "quarantine"; path: string; space?: string }
  | { op: "missing"; persona: string; limit: number; space?: string }
  | { op: "state"; persona: string; conversation: string }
  | { op: "setState"; persona: string; conversation: string; last: number; users: number }
  | { op: "upsertEmbedding"; path: string; chunk: number; vec: number[]; sha: string; space?: string }
  | { op: "embeddingSha"; path: string; chunk: number; space?: string }
  | { op: "count"; space?: string }
  | { op: "prune"; path: string; count: number }
  | { op: "removeObsolete"; space: string }
  | { op: "clear" }
  | { op: "paths" }
  | { op: "turnDocs" };

const S = 1_700_000_000_000;
const turn = (id: number, conversation: string, role: "user" | "assistant", text: string, extra: Partial<TurnIn> = {}): TurnIn => ({
  id,
  persona: "p",
  conversation,
  role,
  text,
  createdAt: new Date(Date.UTC(2026, 11, 20, 10, id)).toISOString(),
  source: role === "user" ? "principal" : "unverified",
  origin: "channel",
  ...extra,
});
const ops: Op[] = [
  { op: "refresh", force: false },
  { op: "write", path: "kb/dns.md", content: notes[3]!, mtimeMs: S },
  { op: "write", path: "kb/DNS Runbook.md", content: "---\ntitle: DNS Runbook\naliases: [Name Resolution Runbook]\n---\nsee [[my concept]] and [n](ns.md)\n", mtimeMs: S + 1000 },
  { op: "write", path: "kb/ns.md", content: "---\ntype: infra\n---\n# NS\nlinks [[DNS]] [[missing]] [[Name Resolution Runbook]] [[dns runbook.md]]\n", mtimeMs: S + 2000 },
  { op: "write", path: "memory/2026-12-19.md", content: notes[4]!, mtimeMs: S + 3000 },
  { op: "write", path: "memory/archive/old.md", content: "archived", mtimeMs: S },
  { op: "write", path: "kb/archive/kept.md", content: "kept archive", mtimeMs: S },
  { op: "write", path: "kb/.hidden.md", content: "hidden", mtimeMs: S },
  { op: "write", path: "kb/notes.txt", content: "not md", mtimeMs: S },
  { op: "write", path: "kb/bad.md", content: "", hex: "62616420ffc32820e282", mtimeMs: S },
  { op: "refresh", force: false },
  { op: "refresh", force: false },
  // Name precedence: two notes share a title; the earlier-indexed one wins.
  { op: "write", path: "kb/z-shared.md", content: "---\ntitle: Shared\naliases: [Twin]\n---\nz", mtimeMs: S },
  { op: "write", path: "kb/linker.md", content: "[[Shared]] [[twin]] [[NS]] [[z-shared]] [[ Shared.md ]] [[Only-A]]", mtimeMs: S },
  { op: "refresh", force: false },
  // Separate refresh: "first writer wins" must not hang on readdir order.
  { op: "write", path: "kb/a-shared.md", content: "---\ntitle: Shared\naliases: [twin, ns, only-a]\n---\na", mtimeMs: S },
  { op: "refresh", force: false },
  // A deletion alone must re-resolve: links to the deleted note clear.
  { op: "delete", path: "kb/a-shared.md" },
  { op: "refresh", force: false },
  { op: "write", path: "kb/ns.md", content: "# NS v2\n[[DNS]]\n", mtimeMs: S + 9000 },
  { op: "delete", path: "kb/bad.md" },
  { op: "refresh", force: false },
  { op: "upsertVirtual", path: "memory/2026-12-21.md", scope: "memory", title: "2026-12-21", body: "today's open day" },
  { op: "write", path: "memory/2026-12-21.md", content: "stale older file", mtimeMs: S },
  { op: "refresh", force: true },
  { op: "upsertVirtual", path: "memory/2026-12-20.md", scope: "memory", title: "2026-12-20", body: "yesterday rows", indexedAt: "2001-01-01T00:00:00.000Z" },
  { op: "write", path: "memory/2026-12-20.md", content: "# rendered 2026-12-20\nartefact", mtimeMs: S },
  { op: "virtualText", path: "memory/2026-12-21.md" },
  { op: "virtualText", path: "kb/ns.md" },
  { op: "refresh", force: false },
  { op: "virtualText", path: "memory/2026-12-20.md" },
  { op: "upsertVirtual", path: "memory/2026-12-22.md", scope: "memory", title: "2026-12-22", body: "carried", indexedAt: "2001-02-02T00:00:00.000Z" },
  { op: "rebuild" },
  { op: "removeVirtual", path: "kb/ns.md" },
  { op: "removeVirtual", path: "memory/2026-12-22.md" },
  { op: "write", path: "kb/drawers-real.md", content: "x", mtimeMs: S },
  {
    op: "sync",
    prefix: "drawers/",
    desired: [
      ["drawers/norms/a.md", { scope: "memory", title: "a", body: "norm a" }],
      ["drawers/norms/b.md", { scope: "memory", title: "b", body: "norm b ü" }],
      ["elsewhere/c.md", { scope: "memory", title: "c", body: "ignored" }],
    ],
  },
  { op: "upsertEmbedding", path: "drawers/norms/a.md", chunk: 0, vec: [0.5, -1], sha: "sa", space: "other" },
  {
    op: "sync",
    prefix: "drawers/",
    desired: [
      ["drawers/norms/a.md", { scope: "memory", title: "a", body: "norm a" }],
      ["drawers/norms/c.md", { scope: "memory", title: "c", body: "norm c" }],
    ],
  },
  { op: "sync", prefix: "drawers/", desired: [["drawers/norms/a.md", { scope: "memory", title: "a", body: "norm a" }], ["drawers/norms/c.md", { scope: "memory", title: "c", body: "norm c" }]] },
  { op: "virtualBodies" },
  { op: "virtualBodies", prefix: "drawers/" },
  { op: "upsertTurn", turn: turn(1, "phantomchat:group:g", "user", "hello group") },
  { op: "upsertTurn", turn: turn(2, "telegram:-5", "assistant", "reply ü", { origin: "task" }), vec: [1, 2, 3], sha: "s2", space: "other" },
  { op: "upsertTurn", turn: turn(3, "telegram:7", "user", "dm", { source: "other" }), vec: [0.25], sha: "s3" },
  { op: "upsertTurn", turn: turn(4, "weird key/é", "user", "unknown shape"), vec: [9], sha: "" },
  { op: "upsertTurn", turn: turn(2, "telegram:-5", "assistant", "reply ü", { origin: "task" }) },
  { op: "turnSha", path: turnPath({ persona: "p", conversation: "telegram:-5", id: 2 }) },
  { op: "turnSha", path: turnPath({ persona: "p", conversation: "telegram:-5", id: 2 }), space: "other" },
  { op: "turnSha", path: turnPath({ persona: "p", conversation: "telegram:7", id: 3 }), space: "legacy" },
  { op: "turnSha", path: turnPath({ persona: "p", conversation: "telegram:7", id: 3 }), space: "other" },
  { op: "missing", persona: "p", limit: 10 },
  { op: "missing", persona: "p", limit: 10, space: "other" },
  { op: "missing", persona: "p", limit: 10, space: "legacy" },
  { op: "missing", persona: "p", limit: 0 },
  { op: "quarantine", path: turnPath({ persona: "p", conversation: "weird key/é", id: 4 }), space: "other" },
  { op: "missing", persona: "p", limit: 1, space: "other" },
  { op: "setState", persona: "p", conversation: "telegram:-5", last: 2.7, users: -3 },
  { op: "setState", persona: "p", conversation: "telegram:-5", last: 7, users: 2 },
  { op: "state", persona: "p", conversation: "telegram:-5" },
  { op: "state", persona: "p", conversation: "nope" },
  { op: "redact", turn: turn(2, "telegram:-5", "assistant", "[deleted]", { origin: "task" }) },
  { op: "redact", turn: turn(99, "telegram:-5", "user", "never indexed") },
  { op: "upsertEmbedding", path: "kb/dns.md", chunk: 0, vec: [0.1, 0.2], sha: "c0", space: "legacy" },
  { op: "upsertEmbedding", path: "kb/dns.md", chunk: 1, vec: [0.3], sha: "c1" },
  { op: "upsertEmbedding", path: "kb/dns.md", chunk: 2, vec: [0.4], sha: "c2", space: "other" },
  { op: "embeddingSha", path: "kb/dns.md", chunk: 1 },
  { op: "embeddingSha", path: "kb/dns.md", chunk: 1, space: "legacy" },
  { op: "embeddingSha", path: "kb/dns.md", chunk: 1, space: "other" },
  { op: "embeddingSha", path: "kb/dns.md", chunk: 9 },
  { op: "count" },
  { op: "count", space: "legacy" },
  { op: "count", space: "other" },
  { op: "prune", path: "kb/dns.md", count: 2 },
  { op: "paths" },
  { op: "turnDocs" },
  { op: "deleteConversation", persona: "p", conversation: "telegram:-5" },
  { op: "removeObsolete", space: "other" },
  { op: "count" },
  { op: "clear" },
  { op: "count" },
];

const asTurn = (t: TurnIn): Turn =>
  ({ ...t, createdAt: new Date(t.createdAt), embeddable: true }) as unknown as Turn;
const sp = (k?: string) => (k ? spaces[k] : undefined);

function snapshot(db: Database): Record<string, unknown[]> {
  const tables: Record<string, string> = {
    meta: "SELECT key, value FROM meta ORDER BY key",
    files: "SELECT path, scope, mtime_ms, size, title, aliases, indexed_at, virtual FROM files ORDER BY path",
    notes: "SELECT path, scope, type, title, tags, aliases, headings, body FROM notes ORDER BY path, body",
    note_links: "SELECT src_path, target_raw, kind, target_path FROM note_links ORDER BY src_path, kind, target_raw",
    note_embeddings: "SELECT path, chunk_idx, hex(vec), text_sha, space_fingerprint, embedded_at FROM note_embeddings ORDER BY path, chunk_idx",
    turn_docs: "SELECT path, persona, conversation, role, turn_id, source, audience, origin, content FROM turn_docs ORDER BY path",
    turn_embeddings: "SELECT path, hex(vec), text_sha, space_fingerprint, embedded_at FROM turn_embeddings ORDER BY path",
    turn_index_state: "SELECT persona, conversation, last_turn_id, user_turns_indexed, indexed_at FROM turn_index_state ORDER BY persona, conversation",
  };
  const outT: Record<string, unknown[]> = {};
  for (const [t, sql] of Object.entries(tables)) {
    outT[t] = (db.query(sql).values() as unknown[][]).map((row) => row.map(norm));
  }
  outT.user_version = [(db.query("PRAGMA user_version").get() as { user_version: number }).user_version];
  return outT;
}
/** Wall-clock stamps vary run to run; the 2001 ones are inputs and stay. */
function norm(v: unknown): unknown {
  if (typeof v === "string" && /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z$/.test(v) && !v.startsWith("2001-")) return "<now>";
  return v;
}

const dir = mkdtempSync(join(tmpdir(), "index-goldens-"));
const persona = join(dir, "persona");
mkdirSync(persona);
// `tables` is null when no table changed since the previous step.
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
        writeFileSync(p, o.hex ? Buffer.from(o.hex, "hex") : o.content);
        utimesSync(p, o.mtimeMs / 1000, o.mtimeMs / 1000);
        break;
      }
      case "delete":
        unlinkSync(join(persona, o.path));
        break;
      case "refresh":
        result = await ix.refreshStale(persona, o.force);
        break;
      case "rebuild":
        result = await ix.rebuild(persona);
        break;
      case "upsertVirtual":
        ix.upsertVirtualNote({ path: o.path, scope: o.scope as "memory", title: o.title, body: o.body, indexedAt: o.indexedAt });
        break;
      case "removeVirtual":
        ix.removeVirtualNote(o.path);
        break;
      case "virtualText":
        result = ix.virtualText(o.path) ?? null;
        break;
      case "virtualBodies":
        result = [...ix.virtualBodies(o.prefix).entries()].sort();
        break;
      case "sync":
        result = ix.syncVirtualNotesUnder(o.prefix, new Map(o.desired as Array<[string, { scope: "memory"; title: string; body: string }]>));
        break;
      case "upsertTurn":
        ix.upsertTurn(asTurn(o.turn), o.vec ? new Float32Array(o.vec) : undefined, o.sha, sp(o.space));
        result = { path: turnPath(o.turn), rendered: renderTurnForIndex(asTurn(o.turn)) };
        break;
      case "redact":
        result = ix.redactTurn(asTurn(o.turn));
        break;
      case "deleteConversation":
        ix.deleteConversationTurns(o.persona, o.conversation);
        break;
      case "turnSha":
        result = ix.turnEmbeddingSha(o.path, sp(o.space)) ?? null;
        break;
      case "quarantine":
        ix.quarantineTurnEmbedding(o.path, sp(o.space));
        break;
      case "missing":
        result = ix.turnsMissingEmbeddings(o.persona, o.limit, sp(o.space)).map((r) => [r.path, r.content]);
        break;
      case "state": {
        const s = ix.turnIndexState(o.persona, o.conversation);
        result = s ? { ...s, indexedAt: "<now>" } : null;
        break;
      }
      case "setState":
        ix.updateTurnIndexState(o.persona, o.conversation, o.last, o.users);
        break;
      case "upsertEmbedding":
        ix.upsertEmbedding(o.path, o.chunk, new Float32Array(o.vec), o.sha, sp(o.space));
        break;
      case "embeddingSha":
        result = ix.embeddingSha(o.path, o.chunk, sp(o.space)) ?? null;
        break;
      case "count":
        result = ix.embeddingCount(sp(o.space));
        break;
      case "prune":
        ix.pruneNoteEmbeddingChunks(o.path, o.count);
        break;
      case "removeObsolete":
        ix.removeObsoleteEmbeddingSpaces(spaces[o.space]!);
        break;
      case "clear":
        ix.clearEmbeddings();
        break;
      case "paths":
        result = ix.allNotePaths();
        break;
      case "turnDocs":
        result = ix.allTurnDocuments().map((r) => [r.path, r.content]);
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

// --- self-heal cases: legacy layouts opened by the current writer -----------
const heals: Array<{ name: string; setup: string }> = [
  { name: "fresh", setup: "" },
  {
    name: "v1 notes with rows, no meta",
    setup:
      "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);" +
      "CREATE VIRTUAL TABLE notes USING fts5(path UNINDEXED, scope UNINDEXED, body);" +
      "CREATE TABLE files (path TEXT PRIMARY KEY, scope TEXT NOT NULL, mtime_ms INTEGER NOT NULL, size INTEGER NOT NULL, indexed_at TEXT NOT NULL);" +
      "INSERT INTO files VALUES ('kb/a.md','kb',1,1,'2001-01-01T00:00:00.000Z');" +
      "CREATE TABLE note_embeddings (path TEXT NOT NULL, chunk_idx INTEGER NOT NULL, vec BLOB NOT NULL, text_sha TEXT NOT NULL, embedded_at TEXT NOT NULL, PRIMARY KEY (path, chunk_idx));" +
      "INSERT INTO note_embeddings VALUES ('kb/a.md',0,x'00000000','s','2001-01-01T00:00:00.000Z');",
  },
  {
    name: "stamped current but wrong notes columns, empty files",
    setup:
      "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);" +
      "INSERT INTO meta VALUES ('notes_schema_version','5'),('turn_schema_version','3');" +
      "CREATE VIRTUAL TABLE notes USING fts5(path UNINDEXED, scope UNINDEXED, body);",
  },
  {
    name: "turn_docs v2 with rows and cursors",
    setup:
      "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);" +
      "INSERT INTO meta VALUES ('turn_schema_version','2');" +
      "CREATE VIRTUAL TABLE turn_docs USING fts5(path UNINDEXED, persona UNINDEXED, conversation UNINDEXED, role UNINDEXED, turn_id UNINDEXED, source UNINDEXED, audience UNINDEXED, content);" +
      "INSERT INTO turn_docs VALUES ('turns/p/c/1','p','c','user',1,'principal','private','x');" +
      "CREATE TABLE turn_index_state (persona TEXT NOT NULL, conversation TEXT NOT NULL, last_turn_id INTEGER NOT NULL, user_turns_indexed INTEGER NOT NULL, indexed_at TEXT NOT NULL, PRIMARY KEY (persona, conversation));" +
      "INSERT INTO turn_index_state VALUES ('p','c',1,1,'2001-01-01T00:00:00.000Z');",
  },
  { name: "newer user_version kept", setup: "PRAGMA user_version = 7;" },
  {
    name: "non-numeric meta versions",
    setup:
      "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);" +
      "INSERT INTO meta VALUES ('notes_schema_version','v5'),('turn_schema_version','');",
  },
];
const healDir = mkdtempSync(join(tmpdir(), "index-heals-"));
const healOut: Array<{ name: string; setup: string; tables: Record<string, unknown[]>; columns: Record<string, string[]> }> = [];
try {
  for (const [i, h] of heals.entries()) {
    const p = join(healDir, `${i}.sqlite`);
    if (h.setup) {
      const pre = new Database(p, { create: true });
      pre.exec(h.setup);
      pre.close();
    }
    const ix = await MemoryIndex.open(p);
    ix.close();
    const db = new Database(p, { readonly: true });
    const columns: Record<string, string[]> = {};
    for (const t of ["notes", "files", "note_links", "note_embeddings", "turn_docs", "turn_embeddings", "turn_index_state"]) {
      columns[t] = (db.query(`PRAGMA table_info(${t})`).all() as Array<{ name: string }>).map((c) => c.name);
    }
    healOut.push({ name: h.name, setup: h.setup, tables: snapshot(db), columns });
    db.close();
  }
} finally {
  rmSync(healDir, { recursive: true, force: true });
}

mkdirSync(out, { recursive: true });
writeFileSync(join(out, "okf.json"), `${JSON.stringify({ okf, types, links, audiences }, null, 2)}\n`);
writeFileSync(join(out, "writer.json"), `${JSON.stringify({ spaces: spaceOut, ops, steps, heals: healOut }, null, 2)}\n`);
