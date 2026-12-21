// R1d part 2: records the TypeScript drawers (src/memory/drawers.ts),
// relevance ordering (drawerRelevance.ts) and standing memory
// (standingMemory.ts) for fixed inputs, so the Rust port
// (app/engine/src/memory/drawers.rs) is tested byte for byte. The Rust test
// replays `ops` against its own store and must reach the same rows, ranks and
// blocks. index.sqlite is the search index the relevance cases read.
// TS test tooling: deleted with TypeScript at R9; the goldens stay.
// Run: bun tests/contract/record-drawer-goldens.ts
import { Database } from "bun:sqlite";
import { copyFileSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { MemoryIndex } from "../../src/lib/memoryIndex.ts";
import { relevanceFirst } from "../../src/memory/drawerRelevance.ts";
import { syncDrawerIndex } from "../../src/memory/drawerIndex.ts";
import {
  DRAWER_KINDS,
  drawerEntryId,
  scoreEntry,
  type DrawerEntry,
  type DrawerKind,
  type DrawerStatus,
} from "../../src/memory/drawers.ts";
import { openDrawerStore } from "../../src/memory/drawerSync.ts";
import {
  buildStandingMemory,
  packDrawerSections,
  renderStandingEntry,
} from "../../src/memory/standingMemory.ts";

const out = process.env.DRAWER_GOLDENS_OUT ?? "app/engine/tests/fixtures/drawers";
const now = Date.UTC(2026, 11, 21, 6, 0, 0, 0);
const day = 86_400_000;
const iso = (ms: number) => new Date(ms).toISOString();

type Op =
  | { op: "file"; persona: string; kind: DrawerKind; content: string; weight?: number; supersedes?: string; source?: string; origin?: string; assertedAt: string }
  | { op: "setStatus"; id: string; status: DrawerStatus }
  | { op: "sweep"; persona: string; now: string }
  | { op: "reviewed"; persona: string; ids: string[]; now: string };

const ops: Op[] = [];
const file = (kind: DrawerKind, content: string, ageDays: number, extra: Partial<Op & { op: "file" }> = {}) => {
  ops.push({ op: "file", persona: "p", kind, content, assertedAt: iso(now - ageDays * day), ...extra } as Op);
  return drawerEntryId((extra as { persona?: string }).persona ?? "p", kind, content);
};

// Beliefs at many ages: some fall under the dormant floor.
for (let i = 0; i < 14; i++) {
  for (const kind of ["norms", "decisions", "lessons"] as const) {
    file(kind, `${kind} entry ${i}: ${"rust kospel deye café 日本 ".repeat((i % 5) + 1).trim()}`, i * 47 + (i % 3) * 0.37,
      { weight: [1, 0.5, 2, 0, 1.25][i % 5], source: ["self", "principal", "other", "unverified"][i % 4] });
  }
}
// Headings, multi-line, CR, control chars: inertBlock + one-line fold.
file("norms", "# not a heading\n  line two  \r\n\tthree", 2);
file("decisions", "## escaped?\u0007 bell and ​ zero-width", 1);
// Re-file: reaffirm (date moves forward only), weight/source only raise.
file("lessons", "lessons entry 3: RUST kospel deye café 日本  rust kospel deye café 日本 rust kospel deye café 日本 rust kospel deye café 日本.", 1, { weight: 0.1 });
file("lessons", "Lessons entry 1: rust kospel deye café 日本 rust kospel deye café 日本", 900, { weight: 3, source: "principal" });
// Supersession within kind, and a wrong-kind supersedes that must miss.
const oldNorm = file("norms", "Old norm to be replaced", 5);
file("norms", "New norm replacing the old one", 1, { supersedes: oldNorm });
file("people", "Person who names a norm id", 1, { supersedes: drawerEntryId("p", "norms", "norms entry 0: rust kospel deye café 日本") });
// Revive a dormant belief by re-filing it.
const revive = "decisions entry 13: rust kospel deye café 日本 rust kospel deye café 日本 rust kospel deye café 日本 rust kospel deye café 日本";
ops.push({ op: "sweep", persona: "p", now: iso(now) });
file("decisions", revive, 0.5);
// Commitments: fade but never drop; ids are shown; distinct terms for relevance.
const commits = [
  "Renew the passport before the trip to Honduras",
  "Ship the drawers port as a pull request into rust",
  "Call the Kospel installer about the boiler thermostat",
  "Pay the Hartleys invoice for website hosting",
  "Rotate the Bitbucket token and update the vault",
  "Book the dentist implant crown appointment",
  "Review Omar's harness runner pull request carefully",
  "Old forgotten obligation from last year about passport photos",
];
const cids = commits.map((c, i) => file("commitments", c, [0, 3, 10, 40, 90, 200, 1, 400][i]!, { weight: i === 4 ? 2 : undefined }));
ops.push({ op: "setStatus", id: cids[3]!, status: "discharged" });
ops.push({ op: "setStatus", id: cids[5]!, status: "expired" });
// People: weight only, no clock.
for (let i = 0; i < 6; i++) file("people", `Person ${i} likes ${["tea", "coffee", "Größe", "日本", "rust", "x"][i]}`, i * 300, { weight: [1, 2, 0.5, 1, 3, 0][i] });
// Another persona: scoping.
file("commitments", "Other persona commitment about the passport trip", 0, { persona: "q" } as never);
ops.push({ op: "reviewed", persona: "p", ids: [cids[0]!, cids[7]!], now: iso(now - day) });

const dir = mkdtempSync(join(tmpdir(), "drawer-goldens-"));
try {
  const dbPath = join(dir, "memory.sqlite");
  const opened = await openDrawerStore(dbPath);
  const { store } = opened;
  const results: unknown[] = [];
  for (const o of ops) {
    if (o.op === "file") {
      const { op: _o, assertedAt, ...rest } = o;
      const r = store.fileEntry({ ...rest, source: rest.source as never, assertedAt: new Date(assertedAt) });
      results.push({ id: r.entry.id, inserted: r.inserted });
    } else if (o.op === "setStatus") {
      results.push(store.setStatus(o.id, o.status)?.status ?? null);
    } else if (o.op === "sweep") {
      results.push(store.sweepDormant(o.persona, new Date(o.now)).map((e) => e.id));
    } else {
      store.markCommitmentsReviewed(o.persona, o.ids, new Date(o.now));
      results.push(null);
    }
  }
  const row = (e: DrawerEntry) => ({
    id: e.id, persona: e.persona, kind: e.kind, content: e.content, weight: e.weight, status: e.status,
    supersedes: e.supersedes ?? null, source: e.source, origin: e.origin ?? null,
    assertedAt: e.assertedAt.toISOString(), lastReaffirmedAt: e.lastReaffirmedAt.toISOString(),
  });
  const errors: string[] = [];
  try { store.fileEntry({ persona: "p", kind: "norms", content: "Self", supersedes: drawerEntryId("p", "norms", "self.") }); } catch (e) { errors.push((e as Error).message); }
  try { store.setStatus(cids[0]!, "dormant"); } catch (e) { errors.push((e as Error).message); }

  const nowD = new Date(now);
  const ranked: Record<string, unknown> = {};
  for (const kind of DRAWER_KINDS) ranked[kind] = store.ranked("p", kind, { now: nowD }).map((e) => ({ id: e.id, score: e.score }));
  const later = new Date(now + 400 * day);
  const rankedLater: Record<string, unknown> = {};
  for (const kind of DRAWER_KINDS) rankedLater[kind] = store.ranked("p", kind, { now: later, limit: 5 }).map((e) => e.id);
  const review = [0, 0.1, 0.5, 1, 7].map((f) => ({ fraction: f, ids: store.commitmentReviewBatch("p", f).map((e) => e.id) }));
  const resolve = [
    ["norms", oldNorm], ["people", oldNorm], ["norms", "0000000000000000"], ["commitments", cids[0]!],
  ].map(([k, id]) => ({ kind: k, id, live: store.resolveLive("p", k as DrawerKind, id!)?.id ?? null }));

  // Search index the relevance cases read.
  const ixPath = join(dir, "index.sqlite");
  const ix = await MemoryIndex.open(ixPath);
  syncDrawerIndex(ix, store, "p");
  const queries = ["", "passport", "passport trip Honduras", "Kospel boiler thermostat installer", "pull request rust drawers", "the and of to", "rotate bitbucket vault token please", "forgotten obligation from last year about passport photos trip"];
  const relevance = [];
  for (const q of queries) {
    const entries = store.ranked("p", "commitments", { now: nowD });
    const ordered = await relevanceFirst(entries, { persona: "p", kind: "commitments", query: q, index: ix });
    relevance.push({ query: q, ids: ordered.map((e) => e.id), matched: ix.matchPathsUnder("drawers/commitments/", q) });
  }
  ix.close();
  opened.close();

  const standing = [];
  for (const cap of [12 * 1024, 4000, 1500, 600, 200, 0]) {
    for (const query of [undefined, "passport trip Honduras"]) {
      standing.push({ cap, query: query ?? null, block: (await buildStandingMemory({ dbPath, persona: "p", capBytes: cap, now: nowD, query, indexPath: ixPath })) ?? null });
    }
  }
  const emptyPersona = (await buildStandingMemory({ dbPath, persona: "nobody", now: nowD })) ?? null;

  const packs = [];
  const sections = [
    { kind: "norms" as const, text: "- a\n- bb\n- ccc" },
    { kind: "decisions" as const, text: Array.from({ length: 40 }, (_, i) => `- decision ${i} Größe 日本`).join("\n") },
    { kind: "people" as const, text: "- p" },
  ];
  for (const cap of [10000, 500, 300, 120, 40, 5, 0]) {
    for (const level of [2, 3]) packs.push({ cap, level, n: 3, text: packDrawerSections(sections, cap, level) ?? null });
  }
  packs.push({ cap: 100, level: 2, n: 0, text: packDrawerSections([], 100) ?? null });

  const store2 = (await openDrawerStore(dbPath));
  const rows = store2.store.list("p").map(row);
  const rowsQ = store2.store.list("q", "commitments").map(row);
  const scores = rows.map((r) => scoreEntry(store2.store.get(r.id)!, nowD));
  const rendered = store2.store.list("p", "commitments").concat(store2.store.list("p", "norms")).map(renderStandingEntry);
  store2.close();
  const ids = [["p", "norms", "Hello World."], ["robbie", "commitments", "  \"Quoted\"  "], ["p", "people", "日本 Größe!"]]
    .map(([p, k, c]) => ({ persona: p, kind: k, content: c, id: drawerEntryId(p!, k as DrawerKind, c!) }));

  writeFileSync(`${out}/drawers.json`, JSON.stringify({
    now: iso(now), ops, results, errors, rows, rowsQ, scores, ranked, rankedLater, review, resolve, rendered, ids,
  }, null, 1) + "\n");
  writeFileSync(`${out}/standing.json`, JSON.stringify({ relevance, standing, emptyPersona, packs }, null, 1) + "\n");
  const ck = new Database(ixPath);
  ck.exec("PRAGMA wal_checkpoint(TRUNCATE)");
  ck.close();
  if (!process.env.DRAWER_GOLDENS_OUT) copyFileSync(ixPath, `${out}/index.sqlite`);
} finally {
  rmSync(dir, { recursive: true, force: true });
}
