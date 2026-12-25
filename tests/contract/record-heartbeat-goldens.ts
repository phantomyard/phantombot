// R1e part 3: records the TypeScript heartbeat/nightly mechanical steps
// (drawer ingest/sync/export/retire/index, journal ingest/render, heartbeat
// promote/staleness, commitment hygiene) for fixed inputs so the Rust port
// is tested byte for byte. Run: bun tests/contract/record-heartbeat-goldens.ts
// TS test tooling: deleted with TypeScript at R9; the goldens stay.
import { Database } from "bun:sqlite";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  statSync,
  utimesSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { MemoryIndex } from "../../src/lib/memoryIndex.ts";
import {
  checkStaleness,
  expireSchedulerCommitments,
  extractRecentSection,
  promoteTaggedLines,
  runHeartbeat,
} from "../../src/lib/heartbeat.ts";
import {
  expireJunkCommitments,
  normaliseCommitment,
  runMemoryMaintenance,
} from "../../src/lib/nightlyMaintenance.ts";
import { syncDrawerIndex } from "../../src/memory/drawerIndex.ts";
import { parseDrawer } from "../../src/memory/drawerIngest.ts";
import {
  renderClosedDays,
  indexOpenDay,
  journalDayPath,
} from "../../src/memory/journalRender.ts";
import {
  absorbDay,
  ingestJournalMarkdown,
  openJournalStore,
  parseJournalLine,
} from "../../src/memory/journalIngest.ts";
import {
  exportDrawerMarkdown,
  renderEntryMarkdown,
  verifyDrawerRoundTrip,
} from "../../src/memory/drawerExport.ts";
import { retireDrawers } from "../../src/memory/drawerRetire.ts";
import {
  drawerSection,
  openDrawerStore,
  renderDrawer,
  syncDrawers,
} from "../../src/memory/drawerSync.ts";

const outDir = process.env.HEARTBEAT_GOLDENS_OUT ?? "app/engine/tests/fixtures/heartbeat";
mkdirSync(outDir, { recursive: true });

const NOW = new Date("2026-12-21T14:00:00.000Z");
const MTIME = new Date("2026-10-01T00:00:00.000Z");
const PERSONA = "p";

const tmp = mkdtempSync(join(tmpdir(), "hb-goldens-"));

function dump(db: Database, sql: string): unknown[] {
  return db.query(sql).all();
}

// Deterministic file mtime so undated entries assert the same instant.
function writeAt(path: string, text: string) {
  mkdirSync(dirname(path), { recursive: true });
  writeFileSync(path, text, "utf8");
  utimesSync(path, MTIME, MTIME);
}

function dirFiles(root: string, rel = ""): string[] {
  const out: string[] = [];
  const abs = join(root, rel);
  if (!existsSync(abs)) return out;
  for (const name of readdirSync(abs).sort()) {
    const childRel = rel ? `${rel}/${name}` : name;
    const st = statSync(join(abs, name));
    if (st.isDirectory()) out.push(...dirFiles(root, childRel));
    else out.push(childRel);
  }
  return out;
}

// ---------------------------------------------------------------------------
// Parsing samples (pure)
// ---------------------------------------------------------------------------
const parseSamples: { name: string; text: string }[] = [
  {
    name: "mixed",
    text: [
      "# People",
      "> a preamble blockquote",
      "plain preamble",
      "",
      "## 2026-06-04",
      "### A person entry",
      "Body line one",
      "  indented detail",
      "- detail bullet",
      "",
      "- [person] flat captured entry",
      "  continued flat line",
      "",
      "not an entry",
      "",
      "## Family",
      "### Undated entry",
      "body",
      "",
      "- - [norm] doubled dash entry",
      "---",
      "<!-- id: norms:0123456789abcdef -->",
    ].join("\n"),
  },
  {
    name: "markers-blocks",
    text: [
      "## 2026-06-01",
      "### Lesson with marker",
      "body line",
      "<!-- id: lessons:aaaaaaaaaaaaaaaa -->",
      "",
      "- [lesson] flat with marker",
      "<!-- id: lessons:bbbbbbbbbbbbbbbb -->",
      "",
      "### Second block",
      "text",
      "### Third header inside body?",
      "- col0 bullet no blank",
      "",
      "- col0 bullet after blank",
      "   indented inside bullet",
      "after",
    ].join("\n"),
  },
  {
    name: "empty-and-crlf",
    text: "\r\n## 2026-01-02 \r\n### x  \r\n### y\r\n- - - [norm] three\r\n- [norm] one\r\n",
  },
];

const parsed = parseSamples.map((s) => ({ ...s, entries: parseDrawer(s.text) }));

// ---------------------------------------------------------------------------
// Drawer files → persona dir
// ---------------------------------------------------------------------------
const personaDir = join(tmp, "personas", PERSONA);
const drawerTexts: Record<string, string> = {
  people: parseSamples[0]!.text,
  lessons: parseSamples[1]!.text,
  decisions: [
    "## 2026-05-01",
    "### Decision one",
    "First line",
    "### Decision two",
    "body of two",
    "",
    "- [decision] flat decision",
    // Title truncation is a UTF-16 slice: an astral char straddles position 80.
    `- [decision] ${"a".repeat(68)}😀 tail after the cut`,
  ].join("\n"),
  norms: "## 2026-04-01\n- [norm] keep it short\n- [norm] an old norm\n",
  commitments: "## 2026-03-01\n- [commitment] finish the rust port\n",
};
for (const [kind, text] of Object.entries(drawerTexts)) {
  writeAt(join(personaDir, "memory", `${kind}.md`), text);
}
const memoryMdText = [
    "# MEMORY.md",
    "",
    "## Recent",
    "",
    "- a stale item 2026-12-10 with text",
    "- a fresh item 2026-12-21",
    "- an undated item",
    "- 2026-12-18 another stale",
    "",
    "## About",
    "- a 2020-01-01 line outside Recent",
  ].join("\n");
writeAt(join(personaDir, "MEMORY.md"), memoryMdText);

const dbPath = join(tmp, "memory.sqlite");
const { store, db } = await openDrawerStore(dbPath);

// syncDrawers #1 (all files new)
const sync1 = await syncDrawers({ store, db, personaDir, persona: PERSONA, now: NOW });
// syncDrawers #2 (unchanged)
const sync2 = await syncDrawers({ store, db, personaDir, persona: PERSONA, now: NOW });
// syncDrawers #3 (forced)
const sync3 = await syncDrawers({
  store,
  db,
  personaDir,
  persona: PERSONA,
  now: NOW,
  force: true,
});

const rowsAfterSync = dump(db, "SELECT * FROM drawer_entries ORDER BY kind, id");
const syncState = dump(db, "SELECT * FROM drawer_sync_state ORDER BY path");

// Exports + round trips (every status)
const exportKinds = ["people", "decisions", "lessons", "commitments", "norms"] as const;
const exportsOut: Record<string, unknown> = {};
for (const kind of exportKinds) {
  const markdown = exportDrawerMarkdown(store, PERSONA, kind);
  const withId = exportDrawerMarkdown(store, PERSONA, kind, { withId: true });
  const trip = verifyDrawerRoundTrip(store, PERSONA, kind);
  exportsOut[kind] = {
    markdown,
    withId,
    roundTrip: {
      rows: trip.rows,
      parsed: trip.parsed,
      missing: trip.missing,
      extra: trip.extra,
      ok: trip.ok,
      markdown: trip.markdown,
    },
  };
}
const renderedEntries = store
  .list(PERSONA)
  .slice(0, 6)
  .map((e) => ({ id: e.id, one: renderEntryMarkdown(e), withId: renderEntryMarkdown(e, { withId: true }) }));

// renderDrawer + drawerSection
const renderDrawerOut = {
  decisions: renderDrawer(store, PERSONA, "decisions", { now: NOW }),
  empty: renderDrawer(store, PERSONA, "commitments", { now: NOW, limit: 1 }),
};
const sectionOut = await drawerSection(store, personaDir, PERSONA, "decisions", { now: NOW });

// syncDrawerIndex into a fresh memory index
const indexPath = join(tmp, "index.sqlite");
const ix = await MemoryIndex.open(indexPath);
const drawerIndexSync = syncDrawerIndex(ix, store, PERSONA);
const drawerIndexSyncAgain = syncDrawerIndex(ix, store, PERSONA);
const indexMeta = {
  upserted: drawerIndexSync.upserted,
  removed: drawerIndexSync.removed,
  again: drawerIndexSyncAgain,
};
ix.close();
const idxDb = new Database(indexPath, { readonly: true });
const virtualNotes = idxDb
  .query(
    "SELECT f.path AS path, f.scope AS scope, f.title AS title, n.title AS noteTitle, n.body AS body, f.virtual AS virtual FROM files f JOIN notes n ON n.path = f.path ORDER BY f.path",
  )
  .all();
idxDb.close();

// Journal side: parse samples + ingest
const journalLines = [
  "# 2026-12-21",
  "",
  "- [decision] shipped the port · 09:05Z",
  "- [lesson,commitment] two tags · 23:59Z",
  "- - [norm] doubled dash",
  "* [person] star bullet · 07:18Z",
  "- [decision] [lesson] stacked markers",
  "- task 577: [commitment] fires 2026-12-22 · 08:00Z",
  "- plain line",
  "---",
  "not a bullet marker: [decision] x",
  "- [decision]",
  "- [decision] empty after stamp · 10:00Z",
  "- \t leading tab · 01:02Z",
];
const parsedLines = journalLines.map((l) => ({ line: l, parsed: parseJournalLine(l) }));

const jPath = join(tmp, "journal.sqlite");
const { store: jstore, db: jdb } = await openJournalStore(jPath);
const ingest1 = ingestJournalMarkdown(
  jstore,
  PERSONA,
  "2026-12-21",
  journalLines.join("\n"),
);
const ingest2 = ingestJournalMarkdown(
  jstore,
  PERSONA,
  "2026-12-21",
  journalLines.join("\n"),
);

// absorbDay: a file for a day with rows already present (merge path)
writeAt(join(personaDir, "memory", "2026-12-20.md"), "# 2026-12-20\n- [lesson] from a file · 11:11Z\n- [lesson] from a file · 11:11Z\n");
const absorbed = await absorbDay(jstore, personaDir, PERSONA, "2026-12-20");
const absorbedAgain = await absorbDay(jstore, personaDir, PERSONA, "2026-12-20");
const absorbMissing = await absorbDay(jstore, personaDir, PERSONA, "1999-01-01");

// indexOpenDay → virtual note for the open day
await indexOpenDay(jstore, PERSONA, "2026-12-21", indexPath);
const ix2 = await MemoryIndex.open(indexPath);
ix2.close();
const idxDb2 = new Database(indexPath, { readonly: true });
const openDayNote = idxDb2
  .query("SELECT f.path AS path, f.title AS title, f.virtual AS virtual, n.body AS body FROM files f JOIN notes n ON n.path = f.path WHERE f.path = ?")
  .all(journalDayPath("2026-12-21"));
idxDb2.close();

const journalRowsAfterIngest = dump(
  jdb,
  "SELECT id, persona, date, content, content_norm, tags, source, conversation, created_at FROM journal_entries ORDER BY date, created_at, id",
);

// renderClosedDays: seed an earlier rendered day (matching file), a stale
// rendered day (mismatching file), plus the absorbing days above.
const seedRender = (date: string) => {
  // rows for a day with a fixed stamp, ordered
  jstore.append({
    persona: PERSONA,
    date,
    content: `held row for ${date}`,
    tags: ["decision"],
    source: "self",
    createdAt: new Date(`${date}T06:30:00.000Z`),
  });
};
seedRender("2026-12-18");
// Render 2026-12-18 with a first pass so the day record + file exist, then
// back-date the record to yesterday so it becomes PRUNABLE on the main run.
const today = "2026-12-21";
const firstPass = await renderClosedDays(jstore, personaDir, PERSONA, today, new Date("2026-12-21T01:00:00.000Z"));
const updateRender = jdb.prepare(
  "UPDATE journal_days SET rendered_at = ? WHERE persona = ? AND date = ?",
);
updateRender.run("2026-12-20T01:00:00.000Z", PERSONA, "2026-12-18");

// A day whose recorded fingerprint does NOT match the disk file.
seedRender("2026-12-17");
jdb
  .prepare(
    "INSERT INTO journal_days (persona, date, rendered_at, fingerprint, entry_count) VALUES (?, ?, ?, ?, ?)",
  )
  .run(PERSONA, "2026-12-17", "2026-12-20T01:00:00.000Z", "deadbeef".repeat(8), 1);
writeAt(join(personaDir, "memory", "2026-12-17.md"), "# 2026-12-17\n- something else entirely\n");

// Seed an unrendered closed day with rows, and one with an empty row set
seedRender("2026-12-16");
const render1 = await renderClosedDays(jstore, personaDir, PERSONA, today, NOW);
const render2 = await renderClosedDays(jstore, personaDir, PERSONA, today, NOW);
const journalDays = dump(jdb, "SELECT * FROM journal_days ORDER BY date");
const dayFiles: Record<string, string | null> = {};
for (const date of ["2026-12-16", "2026-12-17", "2026-12-18", "2026-12-19", "2026-12-20", "2026-12-21"]) {
  const p = join(personaDir, "memory", `${date}.md`);
  dayFiles[date] = existsSync(p) ? readFileSync(p, "utf8") : null;
}
const journalRowsAfterRender = dump(
  jdb,
  "SELECT id, persona, date, content, tags, source, conversation, created_at FROM journal_entries ORDER BY date, created_at, id",
);

// ---------------------------------------------------------------------------
// Heartbeat: promoteTaggedLines + expireSchedulerCommitments + hygiene
// ---------------------------------------------------------------------------
const hbDbPath = join(tmp, "hb.sqlite");
const hb = await openDrawerStore(hbDbPath);
// seed commitments for hygiene + scheduler expiry
const seedFile = (content: string, assertedAt: Date, kind: "commitments" | "decisions" = "commitments") =>
  hb.store.fileEntry({
    persona: PERSONA,
    kind,
    content,
    source: "self",
    origin: "seed",
    assertedAt,
  });
seedFile("[commitment] finish the rust port · 09:00Z", new Date("2026-12-20T09:00:00Z"));
seedFile("[commitment] finish the rust port · 10:00Z", new Date("2026-12-21T10:00:00Z"));
seedFile("[commitment]   Finish the   rust port · 11:00Z", new Date("2026-12-19T11:00:00Z"));
seedFile("!!!", new Date("2026-12-18T00:00:00Z"));
seedFile("[commitment] task 577: foo — fires 2026-12-22T09:00", new Date("2026-12-18T00:00:00Z"));
seedFile("[commitment] a real commitment", new Date("2026-12-18T00:00:00Z"));
seedFile("[decision] not a commitment", new Date("2026-12-18T00:00:00Z"), "decisions");
const expScheduler = expireSchedulerCommitments(hb.store, PERSONA);
const hygiene = expireJunkCommitments(hb.store, PERSONA);
const hygieneAgain = expireJunkCommitments(hb.store, PERSONA);
const hbRows = dump(hb.db, "SELECT id, kind, content, status FROM drawer_entries ORDER BY kind, id");
hb.close();

// promoteTaggedLines needs journal rows with fixed timestamps
const pDbPath = join(tmp, "promote.sqlite");
const { store: pj, close: pclose } = await openJournalStore(pDbPath);
const appendAt = (content: string, tags: string[], source: "self" | "task", at: string, conversation?: string) =>
  pj.append({
    persona: PERSONA,
    date: "2026-12-21",
    content,
    tags,
    source,
    conversation,
    createdAt: new Date(at),
  });
appendAt("do the thing", ["decision"], "self", "2026-12-21T09:05:00.000Z");
appendAt("scheduled commitment", ["commitment"], "task", "2026-12-21T08:00:00.000Z");
appendAt("two tags row", ["commitment", "lesson"], "self", "2026-12-21T10:00:00.000Z");
appendAt("tick chatter", ["norm", "commitment"], "self", "2026-12-21T11:00:00.000Z", "tick:99");
appendAt("misc tag only", ["misc"], "self", "2026-12-21T12:00:00.000Z");
appendAt("person tags", ["person"], "self", "2026-12-21T23:59:00.000Z");
const pStore = await openDrawerStore(join(tmp, "promote-drawers.sqlite"));
const promoted = await promoteTaggedLines(personaDir, "2026-12-21", {
  store: pStore.store,
  persona: PERSONA,
  now: NOW,
  journal: pj,
});
const promotedAgain = await promoteTaggedLines(personaDir, "2026-12-21", {
  store: pStore.store,
  persona: PERSONA,
  now: NOW,
  journal: pj,
});
const promotedRows = dump(pStore.db, "SELECT id, kind, content, source, origin, asserted_at, last_reaffirmed_at, status FROM drawer_entries ORDER BY kind, id");
pStore.close();
pclose();

// staleness + recent section
const recentSection = extractRecentSection(readFileSync(join(personaDir, "MEMORY.md"), "utf8"));
const stale = await checkStaleness(personaDir, NOW);
const staleCustom = await checkStaleness(personaDir, NOW, 24);

// retireDrawers on a copy of the persona dir (all five retire)
const retireDir = join(tmp, "retire", "personas", PERSONA);
mkdirSync(join(retireDir, "memory"), { recursive: true });
for (const kind of exportKinds) {
  writeAt(join(retireDir, "memory", `${kind}.md`), drawerTexts[kind]!);
}
const retireDbPath = join(tmp, "retire.sqlite");
const rStore = await openDrawerStore(retireDbPath);
// pre-ingest so coverage passes (retireDrawers ingests again, idempotent)
await syncDrawers({ store: rStore.store, db: rStore.db, personaDir: retireDir, persona: PERSONA, now: NOW });
const retired = await retireDrawers({ store: rStore.store, db: rStore.db, personaDir: retireDir, persona: PERSONA, now: NOW });
const retiredAgain = await retireDrawers({ store: rStore.store, db: rStore.db, personaDir: retireDir, persona: PERSONA, now: NOW });
const retireFiles = dirFiles(retireDir).map((f) =>
  f.replace(`${retireDir}/`, "").replace(/[0-9a-f]{8,}/g, "<hex>"),
);
const retireHolds = dump(rStore.db, "SELECT * FROM drawer_hold_state ORDER BY path");
rStore.close();


// ---------------------------------------------------------------------------
// Retire held path: GATE 2 (round trip) failure, repeat, and clear.
// ---------------------------------------------------------------------------
const heldDir = join(tmp, "held", "personas", PERSONA);
mkdirSync(join(heldDir, "memory"), { recursive: true });
for (const kind of exportKinds) {
  writeAt(join(heldDir, "memory", `${kind}.md`), drawerTexts[kind]!);
}
const hStore = await openDrawerStore(join(tmp, "held.sqlite"));
await syncDrawers({ store: hStore.store, db: hStore.db, personaDir: heldDir, persona: PERSONA, now: NOW });
// A multi-line row whose body contains an id-marker line: exporting it
// indents the marker, and the parser still reads it as a marker, so the
// round trip loses that line -> the id changes -> GATE 2 holds the file.
const badContent = "body with a hidden marker\n<!-- id: lessons:0123456789abcdef -->\nlast line";
const bad = hStore.store.fileEntry({
  persona: PERSONA,
  kind: "lessons",
  content: badContent,
  source: "self",
  origin: "seed",
  assertedAt: NOW,
});
const normHeld = (list: ReturnType<typeof retireDrawers> extends Promise<infer R> ? R : never) =>
  list.map((r) => ({
    kind: r.kind,
    path: r.path,
    status: r.status,
    ...(r.entries !== undefined ? { entries: r.entries } : {}),
    ...(r.archivedTo !== undefined
      ? { archivedTo: r.archivedTo.split("/").slice(-2).join("/") }
      : {}),
    ...(r.reason !== undefined ? { reason: r.reason } : {}),
    ...(r.firstHold !== undefined ? { firstHold: r.firstHold } : {}),
    ...(r.heldSince !== undefined ? { heldSince: r.heldSince } : {}),
  }));
const held1 = await retireDrawers({ store: hStore.store, db: hStore.db, personaDir: heldDir, persona: PERSONA, now: NOW });
const holdsAfterFirst = dump(hStore.db, "SELECT * FROM drawer_hold_state ORDER BY path");
const held2 = await retireDrawers({ store: hStore.store, db: hStore.db, personaDir: heldDir, persona: PERSONA, now: NOW });
const holdsAfterAgain = dump(hStore.db, "SELECT * FROM drawer_hold_state ORDER BY path");
hStore.db.prepare("DELETE FROM drawer_entries WHERE id = ?").run(bad.entry.id);
const held3 = await retireDrawers({ store: hStore.store, db: hStore.db, personaDir: heldDir, persona: PERSONA, now: NOW });
const holdsAfterClear = dump(hStore.db, "SELECT * FROM drawer_hold_state ORDER BY path");
hStore.close();

// ---------------------------------------------------------------------------
// runHeartbeat over a fresh persona (sync -> absorb -> promote -> retire ->
// drawer index -> FTS refresh -> staleness).
// ---------------------------------------------------------------------------
const runDir = join(tmp, "heartbeat-run", "personas", PERSONA);
for (const [kind, text] of Object.entries(drawerTexts)) {
  writeAt(join(runDir, "memory", `${kind}.md`), text);
}
writeAt(join(runDir, "MEMORY.md"), memoryMdText);
// A daily file for today: one new line + one that matches an existing row.
writeAt(
  join(runDir, "memory", "2026-12-21.md"),
  "# 2026-12-21\n- [decision] shipped the port · 09:05Z\n- [lesson] brand new from a file · 12:30Z\n",
);
const runDb = join(tmp, "run.sqlite");
const runJournal = await openJournalStore(runDb);
const rj = runJournal.store;
rj.append({ persona: PERSONA, date: "2026-12-21", content: "shipped the port", tags: ["decision"], source: "self", createdAt: new Date("2026-12-21T09:05:00.000Z") });
rj.append({ persona: PERSONA, date: "2026-12-21", content: "machine commitment", tags: ["commitment"], source: "task", createdAt: new Date("2026-12-21T08:00:00.000Z") });
rj.append({ persona: PERSONA, date: "2026-12-21", content: "tick norm", tags: ["norm"], source: "self", conversation: "tick:7", createdAt: new Date("2026-12-21T11:00:00.000Z") });
runJournal.close();
const runIndex = join(tmp, "run-index.sqlite");
const runRes = await runHeartbeat({
  personaDir: runDir,
  today: "2026-12-21",
  now: NOW,
  indexPath: runIndex,
  memoryDbPath: runDb,
  persona: PERSONA,
});
const runDbRo = new Database(runDb, { readonly: true });
const runRows = dump(runDbRo, "SELECT id, kind, content, status, origin, source, asserted_at, last_reaffirmed_at FROM drawer_entries ORDER BY kind, id");
const runJournalRows = dump(runDbRo, "SELECT id, date, content, tags, source, conversation, created_at FROM journal_entries ORDER BY date, created_at, id");
runDbRo.close();
const runIndexDb = new Database(runIndex, { readonly: true });
const runNotes = dump(runIndexDb, "SELECT f.path AS path, f.virtual AS virtual, f.title AS title, n.body AS body FROM files f JOIN notes n ON n.path = f.path ORDER BY f.path");
runIndexDb.close();
const runOut = {
  promoted: runRes.promoted,
  drawerSync: runRes.drawerSync,
  drawerRetirement: normHeld(runRes.drawerRetirement ?? []),
  journalIngest: runRes.journalIngest,
  staleRecent: runRes.staleRecent,
  indexedFiles: runRes.indexedFiles,
  rows: runRows,
  journalRows: runJournalRows,
  notes: runNotes,
};

// ---------------------------------------------------------------------------
// runMemoryMaintenance orchestration (skipSnapshot: dbBackup is the next PR).
// ---------------------------------------------------------------------------
const mDir = join(tmp, "maint", "personas", PERSONA);
writeAt(join(mDir, "MEMORY.md"), memoryMdText);
const mDbPath = join(tmp, "maint.sqlite");
const mOpen = await openDrawerStore(mDbPath);
// a dormant-able belief (old + weight 0), junk commitments, journal rows
mOpen.db.prepare(
  "INSERT INTO drawer_entries (id, persona, kind, content, content_norm, weight, status, source, asserted_at, last_reaffirmed_at) VALUES (?, ?, 'lessons', ?, ?, 0, 'active', 'self', ?, ?)",
).run("0000000000000001", PERSONA, "an old lesson", "an old lesson", "2024-01-01T00:00:00.000Z", "2024-01-01T00:00:00.000Z");
mOpen.db.prepare(
  "INSERT INTO drawer_entries (id, persona, kind, content, content_norm, weight, status, source, asserted_at, last_reaffirmed_at) VALUES (?, ?, 'commitments', ?, ?, 1, 'active', 'self', ?, ?)",
).run("0000000000000002", PERSONA, "[commitment] task 9: x — fires 2026-12-22", "[commitment] task 9: x — fires 2026-12-22", "2024-01-01T00:00:00.000Z", "2024-01-01T00:00:00.000Z");
mOpen.close();
const mJournal = await openJournalStore(mDbPath);
mJournal.store.append({ persona: PERSONA, date: "2026-12-19", content: "closed day row", tags: ["decision"], source: "self", createdAt: new Date("2026-12-19T06:30:00.000Z") });
mJournal.close();
const prevXdg = process.env.XDG_DATA_HOME;
process.env.XDG_DATA_HOME = join(tmp, "maint-xdg");
const maint = await runMemoryMaintenance({
  dbPath: mDbPath,
  persona: PERSONA,
  personaDir: mDir,
  now: NOW,
  skipSnapshot: true,
});
if (prevXdg === undefined) delete process.env.XDG_DATA_HOME;
else process.env.XDG_DATA_HOME = prevXdg;
const maintDb = new Database(mDbPath, { readonly: true });
const maintDays = dump(maintDb, "SELECT * FROM journal_days ORDER BY date");
const maintRows = dump(maintDb, "SELECT id, kind, status FROM drawer_entries ORDER BY kind, id");
maintDb.close();

rmSync(tmp, { recursive: true, force: true });

const drawerJson = {
  drawerFiles: drawerTexts,
  memoryMd: memoryMdText,
  now: NOW.toISOString(),
  mtime: MTIME.toISOString(),
  persona: PERSONA,
  parseSamples: parsed,
  sync: {
    first: sync1,
    second: sync2,
    forced: sync3,
  },
  rowsAfterSync,
  syncState,
  exports: exportsOut,
  renderedEntries,
  renderDrawer: renderDrawerOut,
  section: sectionOut,
  drawerIndex: indexMeta,
  virtualNotes,
  retire: {
    first: retired.map((r) => ({ ...r, archivedTo: r.archivedTo?.split("/").slice(-2).join("/") })),
    again: retiredAgain,
    files: retireFiles,
    holds: retireHolds,
  },
  retireHeld: {
    badId: bad.entry.id,
    badContent,
    first: normHeld(held1),
    again: normHeld(held2),
    cleared: normHeld(held3),
    holdsAfterFirst,
    holdsAfterAgain,
    holdsAfterClear,
  },
  run: runOut,
};

const journalJson = {
  dailyFiles: {
    "2026-12-20": "# 2026-12-20\n- [lesson] from a file · 11:11Z\n- [lesson] from a file · 11:11Z\n",
    "2026-12-17": "# 2026-12-17\n- something else entirely\n",
  },
  seedRender: ["2026-12-18", "2026-12-17", "2026-12-16"].map((d) => ({ date: d, content: `held row for ${d}`, tags: ["decision"], source: "self", at: `${d}T06:30:00.000Z` })),
  lines: parsedLines,
  ingest: { first: ingest1, again: ingest2 },
  absorb: { absorbed, absorbedAgain, absorbMissing },
  rowsAfterIngest: journalRowsAfterIngest,
  openDayNote,
  render: {
    firstPass: firstPass,
    first: render1,
    second: render2,
    days: journalDays,
    files: dayFiles,
    rowsAfter: journalRowsAfterRender,
  },
};

const heartbeatJson = {
  seedCommitments: [
    { kind: "commitments", content: "[commitment] finish the rust port · 09:00Z", at: "2026-12-20T09:00:00.000Z" },
    { kind: "commitments", content: "[commitment] finish the rust port · 10:00Z", at: "2026-12-21T10:00:00.000Z" },
    { kind: "commitments", content: "[commitment]   Finish the   rust port · 11:00Z", at: "2026-12-19T11:00:00.000Z" },
    { kind: "commitments", content: "!!!", at: "2026-12-18T00:00:00.000Z" },
    { kind: "commitments", content: "[commitment] task 577: foo — fires 2026-12-22T09:00", at: "2026-12-18T00:00:00.000Z" },
    { kind: "commitments", content: "[commitment] a real commitment", at: "2026-12-18T00:00:00.000Z" },
    { kind: "decisions", content: "[decision] not a commitment", at: "2026-12-18T00:00:00.000Z" },
  ],
  promoteAppends: [
    { content: "do the thing", tags: ["decision"], source: "self", at: "2026-12-21T09:05:00.000Z" },
    { content: "scheduled commitment", tags: ["commitment"], source: "task", at: "2026-12-21T08:00:00.000Z" },
    { content: "two tags row", tags: ["commitment", "lesson"], source: "self", at: "2026-12-21T10:00:00.000Z" },
    { content: "tick chatter", tags: ["norm", "commitment"], source: "self", at: "2026-12-21T11:00:00.000Z", conversation: "tick:99" },
    { content: "misc tag only", tags: ["misc"], source: "self", at: "2026-12-21T12:00:00.000Z" },
    { content: "person tags", tags: ["person"], source: "self", at: "2026-12-21T23:59:00.000Z" },
  ],
  promoted,
  promotedAgain,
  promotedRows,
  expireScheduler: expScheduler,
  hygiene,
  hygieneAgain,
  hbRows,
  normalise: [
    "[commitment] finish the rust port · 09:00Z",
    "  Finish   The  Rust  PORT ",
    "[commitment] task 5: x — fires 2026",
  ].map((c) => [c, normaliseCommitment(c)]),
  recentSection,
  stale,
  staleCustom,
  maintenance: {
    dormant: maint.dormant,
    commitmentHygiene: maint.commitmentHygiene,
    journal: maint.journal,
    errors: maint.errors,
    days: maintDays,
    rows: maintRows,
  },
};

writeFileSync(join(outDir, "drawer.json"), JSON.stringify(drawerJson, null, 2));
writeFileSync(join(outDir, "journal.json"), JSON.stringify(journalJson, null, 2));
writeFileSync(join(outDir, "heartbeat.json"), JSON.stringify(heartbeatJson, null, 2));
console.log("wrote goldens to", outDir);
