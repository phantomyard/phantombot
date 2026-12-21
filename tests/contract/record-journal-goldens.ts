// R1d: records the TypeScript journal (src/memory/journal.ts) and daily
// recall (src/lib/dailyRecall.ts) for fixed inputs so the Rust port
// (app/engine/src/memory/journal.rs) is tested byte for byte.
// TS test tooling: deleted with TypeScript at R9; the goldens stay.
// Run: bun tests/contract/record-journal-goldens.ts
import { mkdirSync, mkdtempSync, rmSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { buildDailyRecall } from "../../src/lib/dailyRecall.ts";
import { inertBlock } from "../../src/lib/promptSafeText.ts";
import {
  dayFingerprint,
  journalEntryId,
  normalizeTags,
  renderDay,
  renderEntry,
  renderRecall,
  renderStub,
  selectForRecall,
  type JournalEntry,
  type JournalSource,
} from "../../src/memory/journal.ts";
import { openJournalStore } from "../../src/memory/journalIngest.ts";

const out = process.env.JOURNAL_GOLDENS_OUT ?? "app/engine/tests/fixtures/journal";
const base = Date.UTC(2026, 11, 21, 6, 0, 0, 0);
const words = (n: number, seed: number) =>
  Array.from({ length: n }, (_, i) => ["deploy", "rust", "kospel", "Größe", "café", "日本", "lena", "x"][(i * 7 + seed) % 8]).join(" ");

type Spec = { content: string; tags: string[]; source: JournalSource; at: number; conversation?: string };
const specs: Spec[] = [];
const tagSets = [[], ["decision"], ["lesson"], ["commitment"], ["norm", "person"], ["person"], ["decision", "lesson"], ["misc"], [],
  ["a-very-long-tag-name-number-one", "another-quite-long-tag", "third", "fourth"], ["x".repeat(50)]];
for (let i = 0; i < 40; i++) {
  const len = [3, 12, 40, 90, 6, 250, 20][i % 7]!;
  specs.push({
    content: i % 13 === 5 ? `multi\nline\t capture  ${words(len, i)}` : `entry ${i}: ${words(len, i)}`,
    tags: tagSets[i % tagSets.length]!,
    source: (i % 9 === 4 ? "task" : i % 11 === 3 ? "heartbeat" : "self") as JournalSource,
    at: base + i * 17 * 60_000 + (i % 3) * 1234,
  });
}
specs.push({ content: "oversize " + words(3000, 1), tags: ["decision"], source: "self", at: base + 3 * 3_600_000 });

const entries: JournalEntry[] = specs.map((s) => ({
  id: journalEntryId("p", "2026-12-21", s.content),
  persona: "p", date: "2026-12-21", content: s.content, tags: normalizeTags(s.tags),
  source: s.source, createdAt: new Date(s.at),
}));

const selections = [];
for (const n of [41, 12, 5]) {
  for (const budget of [65536, 16384, 4000, 1500, 600, 300, 161, 40, 0]) {
    for (const includeMechanical of [false, true]) {
      const sel = selectForRecall(entries.slice(0, n), budget, { includeMechanical });
      selections.push({
        n, budget, includeMechanical,
        rendered: renderRecall(sel),
        kept: sel.entries.map((e) => e.id), stubbed: sel.stubbed.map((e) => e.id),
        droppedForBudget: sel.droppedForBudget, droppedEntirely: sel.droppedEntirely,
        droppedOversize: sel.droppedOversize, withheldMechanical: sel.withheldMechanical, bytes: sel.bytes,
      });
    }
  }
}

const inertCases = [
  "", "plain", "# heading\n## two\n####### seven\n  ### indented\n#nospace\n#\n\t# tab", "a\r\nb\rc\u0000d\u0007e​f g‮h⁦i\u0085j\u009fk",
  "  \n\n# x  \n ", "　## ideographic", "line `tick` kept", "# nbsp heading",
];

const ids = [
  ["p", "2026-12-21", "Hello World."], ["robbie", "2026-01-01", "  \"Quoted\"  "], ["p", "2026-12-21", "日本 Größe!"],
];

writeFileSync(`${out}/selection.json`, JSON.stringify({
  entries: specs.map((s, i) => ({ ...s, id: entries[i]!.id, tags: entries[i]!.tags })),
  rendered: entries.map(renderEntry),
  stubs: entries.map(renderStub),
  day: renderDay("2026-12-21", entries.slice(0, 6)),
  fingerprint: dayFingerprint(renderDay("2026-12-21", entries.slice(0, 6))),
  selections,
  inert: inertCases.map((v) => ({ in: v, out: inertBlock(v) })),
  ids: ids.map(([p, d, c]) => ({ persona: p, date: d, content: c, id: journalEntryId(p!, d!, c!) })),
  tags: { in: [" Decision", "lesson", "DECISION", "", "  ", "Norm "], out: normalizeTags([" Decision", "lesson", "DECISION", "", "  ", "Norm "]) },
}, null, 1) + "\n");

// --- buildDailyRecall scenarios --------------------------------------------
const now = new Date(Date.UTC(2026, 11, 21, 9, 30, 0, 0));
const MTIME = Date.UTC(2026, 11, 21, 1, 2, 3, 0);
type Scenario = {
  name: string; rows?: { date: string; spec: number }[]; files?: Record<string, string>;
  ledger?: Record<string, unknown>; maxBytes?: number; combinedMaxBytes?: number; journal: boolean;
};
const big = Array.from({ length: 80 }, (_, i) => `- line ${i} ${words(12, i)}`).join("\n");
const scenarios: Scenario[] = [
  { name: "rows-today-and-undistilled-yesterday", journal: true,
    rows: [...[0, 1, 2, 3, 4, 5].map((s) => ({ date: "2026-12-21", spec: s })), ...[6, 7, 8].map((s) => ({ date: "2026-12-20", spec: s }))] },
  { name: "rows-over-budget-with-stubs", journal: true, maxBytes: 1200,
    rows: Array.from({ length: 30 }, (_, s) => ({ date: "2026-12-21", spec: s })) },
  { name: "file-today-truncated-yesterday-distilled", journal: true, maxBytes: 900,
    files: { "2026-12-21": `# 2026-12-21\n${big}\n`, "2026-12-20": "# 2026-12-20\n- done\n" },
    ledger: { "2026-12-20": { mtime_ms: MTIME, size: Buffer.byteLength("# 2026-12-20\n- done\n"), hash: "h", stages_done: ["distill", "kb"], completed_at: "x", status: "ok" } } },
  { name: "yesterday-file-partial", journal: false,
    files: { "2026-12-20": "# 2026-12-20\n- ## heading-looking line\n- ​zero width\n" },
    ledger: { "2026-12-20": { mtime_ms: MTIME, size: 1, hash: "h", stages_done: ["distill"], completed_at: "x", status: "partial" } } },
  { name: "yesterday-changed-since-sweep", journal: true,
    files: { "2026-12-20": "# 2026-12-20\n- later append\n" },
    ledger: { "2026-12-20": { mtime_ms: MTIME - 5, size: 29, hash: "h", stages_done: ["distill", "kb"], completed_at: "x", status: "ok" } } },
  { name: "stage-missing-and-combined-cap", journal: true, combinedMaxBytes: 300,
    rows: [0, 1, 2, 3].map((s) => ({ date: "2026-12-21", spec: s })),
    files: { "2026-12-20": `# 2026-12-20\n${big}\n` },
    ledger: { "2026-12-20": { mtime_ms: MTIME, size: 1, hash: "h", stages_done: ["kb"], completed_at: "x", status: "ok" } } },
  { name: "task-rows-only-fall-back-to-file", journal: true,
    rows: [4, 13, 22].map((s) => ({ date: "2026-12-21", spec: s })),
    files: { "2026-12-21": "# today file\n- from markdown\n" } },
  { name: "yesterday-empty-file", journal: true, files: { "2026-12-20": "  \n\n" } },
  { name: "nothing", journal: true },
];
const recalls = [];
for (const sc of scenarios) {
  const dir = mkdtempSync(join(tmpdir(), "pb-journal-"));
  try {
    mkdirSync(join(dir, "memory"), { recursive: true });
    for (const [date, text] of Object.entries(sc.files ?? {})) {
      const p = join(dir, "memory", `${date}.md`);
      writeFileSync(p, text);
      utimesSync(p, MTIME / 1000, MTIME / 1000);
    }
    if (sc.ledger) writeFileSync(join(dir, "memory", ".nightly-state.json"), JSON.stringify({ processed: sc.ledger }));
    const dbPath = join(dir, "memory.sqlite");
    if (sc.rows) {
      const { store, close } = await openJournalStore(dbPath);
      for (const r of sc.rows) {
        const s = specs[r.spec]!;
        store.append({ persona: "p", date: r.date, content: s.content, tags: s.tags, source: s.source,
          createdAt: new Date(s.at - (r.date === "2026-12-20" ? 86_400_000 : 0)) });
      }
      close();
    }
    const d = await buildDailyRecall(dir, now, sc.maxBytes, sc.combinedMaxBytes,
      sc.journal ? { dbPath, persona: "p" } : undefined);
    recalls.push({ ...sc, decision: d });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}
writeFileSync(`${out}/recall.json`, JSON.stringify({ now: now.getTime(), mtime: MTIME, specs, scenarios: recalls }, null, 1) + "\n");
