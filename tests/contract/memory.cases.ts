/**
 * Contract cases for `phantombot memory search`, ported read-only to Rust
 * (S3 memory, D; app/engine/src/memory/). Expectations: memory.expected.json,
 * recorded from the TypeScript engine.
 *
 * Every case starts from a persona with notes under memory/ and kb/ (OKF
 * frontmatter, wikilinks, markdown links, an archive/ dir and files the walk
 * skips), drawer rows in memory.sqlite, and an index the TypeScript engine has
 * refreshed (`runTs` in setup): that is the state a real host is in, and the
 * only state Rust searches in. Turn rows and vectors are added to the index
 * directly, as the turn indexer and the embed job would have.
 *
 * What is observable: the JSON, the exit code, the stderr (log lines starting
 * "memory index"), and what the index holds afterwards — its version stamp
 * and its files rows — which proves Rust never writes it.
 *
 * Scores are compared at 12 significant digits. bm25() is computed inside
 * SQLite, and SQLite builds disagree in the last bit (Bun's 3.53, the 3.50
 * Rust bundles and a system 3.45 each disagree with one another on real
 * data); orders and every other byte are compared exactly.
 *
 * Three search modes, as the configuration picks them: link-graph expansion
 * (the default, no embeddings), plain BM25 (expansion off), and hybrid BM25 +
 * vectors against a local mock embedder (mockEmbed.ts).
 *
 * The last group changes the index (an edited note, a new drawer row, an
 * unstamped file, none at all) or reports a problem. Under the contract gate
 * the bare Rust engine answers those too; ungated, a packaged app still hands
 * them to TypeScript until R9.
 */

import { Database } from "bun:sqlite";
import { spawn, type ChildProcess } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, readdirSync, rmSync, utimesSync } from "node:fs";
import { join } from "node:path";

import { makeEmbeddingSpace } from "../../src/lib/embeddingSpace.ts";
import { ensureMemoryDbSchema } from "../../src/memory/dbSchema.ts";
import { MOCK_DIMS, mockVector } from "./mockVector.ts";
import { type Ctx, runTs, type Suite } from "./runner.ts";

const dataDir = (c: Ctx) => join(c.home, "data", "phantombot");
const pdir = (c: Ctx, persona: string) => join(dataDir(c), "personas", persona);
const indexPath = (c: Ctx, persona: string) => join(dataDir(c), "memory-index", `${persona}.sqlite`);
const memoryDb = (c: Ctx) => join(dataDir(c), "memory.sqlite");

const MOCK_MODEL = "mock-embed";
const SPACE = makeEmbeddingSpace({ provider: "openai-compatible", model: MOCK_MODEL, dimensions: MOCK_DIMS });

const okf = (fm: Record<string, string>, body: string) =>
  `---\n${Object.entries(fm).map(([k, v]) => `${k}: ${v}`).join("\n")}\n---\n\n${body}\n`;

/** Prose, then an emoji whose surrogate pair straddles the 240-unit snippet cut. */
const LONG_BODY =
  "Restart notes. ".repeat(15) + "x".repeat(3) + "😀😀 tail after the cut that no snippet shows.";

function writeNotes(c: Ctx, persona: string): void {
  const d = pdir(c, persona);
  c.write(join(d, "memory"), "2026-12-01.md", "# 2026-12-01\n\n- Deployed the rustacean gateway; kospel boiler held at 65 C.\n- café señal ünïcode probe.\n");
  c.write(
    join(d, "kb", "concepts"),
    "gateway.md",
    okf(
      { type: "concept", title: "Rustacean Gateway", description: "What the front door is", tags: "[gateway, proxy]", aliases: "[front door, edge proxy]" },
      "# Gateway\n\nThe rustacean gateway sits before everything. See [[Heat Pump]] and [restart](../runbooks/restart.md).\n\n## Limits\n\nKeep it small.",
    ),
  );
  c.write(
    join(d, "kb", "concepts"),
    "heat-pump.md",
    okf({ type: "concept", title: "Heat Pump", tags: "[heating]" }, "The kospel boiler and the heat pump quotes. Links to [[long-notes]]."),
  );
  c.write(join(d, "kb", "runbooks"), "restart.md", okf({ type: "runbook", title: "Restart" }, "Restart steps for the box."));
  c.write(join(d, "kb", "runbooks"), "long-notes.md", okf({ type: "procedure", title: "Long notes" }, LONG_BODY));
  c.write(join(d, "kb", "runbooks"), "orphan.md", okf({ type: "atomic-note", title: "Orphan" }, "Nothing links here; gateway word once."));
  // Never indexed: the archive at a scope root, dot-names, non-markdown.
  c.write(join(d, "memory", "archive"), "old.md", "rustacean gateway in the archive\n");
  c.write(join(d, "kb"), ".hidden.md", "rustacean gateway hidden\n");
  c.write(join(d, "kb"), "notes.txt", "rustacean gateway text\n");
  // ...but an archive/ below the root is an ordinary note.
  c.write(join(d, "kb", "projects", "archive"), "kept.md", "rustacean gateway kept\n");
}

// Statements here use db.query(), never db.prepare(): Bun releases a
// prepare()d statement only when it is finalized, so close() leaves the file
// open and Windows then cannot delete the case's temp home (EBUSY).
function seedDrawers(c: Ctx, persona: string, rows: Array<[string, string, string, string]>): void {
  mkdirSync(dataDir(c), { recursive: true });
  const db = new Database(memoryDb(c));
  ensureMemoryDbSchema(db);
  const ins = db.query(
    "INSERT INTO drawer_entries (id, persona, kind, content, content_norm, status, asserted_at, last_reaffirmed_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
  );
  for (const [id, kind, content, status] of rows) {
    ins.run(id, persona, kind, content, content.toLowerCase(), status, "2026-12-01T00:00:00.000Z", "2026-12-01T00:00:00.000Z");
  }
  db.close();
}

const DRAWERS: Array<[string, string, string, string]> = [
  ["aaaa000000000001", "lessons", "  Always check the rustacean gateway health before a deploy.  ", "active"],
  ["aaaa000000000002", "decisions", "Kospel comfort stays at 65 C max.", "active"],
  ["aaaa000000000003", "commitments", "Closed: rustacean gateway audit done.", "discharged"],
];

function writeConfig(c: Ctx, body: string): void {
  c.write(join(c.home, "config", "phantombot"), "config.toml", body);
}

/** Notes, drawers, config, then one TypeScript search to build the index. */
function seed(c: Ctx, config = "", env: Record<string, string> = {}): void {
  writeNotes(c, "phantom");
  seedDrawers(c, "phantom", DRAWERS);
  if (config) writeConfig(c, config);
  runTs(c, ["memory", "search", "prime"], env);
}

function addTurns(c: Ctx, persona: string): void {
  const db = new Database(indexPath(c, persona));
  const ins = db.query(
    "INSERT INTO turn_docs (path, persona, conversation, role, turn_id, source, audience, origin, content) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
  );
  ins.run(`turns/${persona}/telegram%3A1/1`, persona, "telegram:1", "user", 1, "principal", "private", "channel", "[user 2026-12-01T10:00:00.000Z]\nIs the rustacean gateway up?");
  ins.run(`turns/${persona}/telegram%3A1/2`, persona, "telegram:1", "assistant", 2, "self", "private", "channel", "[assistant 2026-12-01T10:00:05.000Z]\nThe rustacean gateway is up; kospel too.");
  ins.run(`turns/${persona}/phantomchat%3Agroup%3Ax/3`, persona, "phantomchat:group:x", "user", 3, null, null, null, "[user 2026-12-02T10:00:00.000Z]\nheat pump quotes in the group");
  db.close();
}

const f32 = (v: number[]) => Buffer.from(new Float32Array(v).buffer);

/** Vectors in the mock space for every note and turn, plus one of the wrong size. */
function addVectors(c: Ctx, persona: string): void {
  const db = new Database(indexPath(c, persona));
  const paths = (db.query("SELECT path FROM files ORDER BY path").all() as Array<{ path: string }>).map((r) => r.path);
  const note = db.query(
    "INSERT INTO note_embeddings (path, chunk_idx, vec, text_sha, space_fingerprint, embedded_at) VALUES (?, ?, ?, 'sha', ?, 't')",
  );
  for (const p of paths) {
    note.run(p, 0, f32(mockVector(`doc:${p}`)), SPACE.fingerprint);
    note.run(p, 1, f32(mockVector(`doc2:${p}`)), SPACE.fingerprint);
  }
  // Another space, and a quarantine tombstone: neither may count.
  note.run("kb/runbooks/restart.md", 7, f32(mockVector("other")), "v1:other");
  note.run("kb/runbooks/orphan.md", 9, Buffer.alloc(0), SPACE.fingerprint);
  const turn = db.query(
    "INSERT INTO turn_embeddings (path, vec, text_sha, space_fingerprint, embedded_at) VALUES (?, ?, 'sha', ?, 't')",
  );
  for (const r of db.query("SELECT path FROM turn_docs ORDER BY path").all() as Array<{ path: string }>) {
    turn.run(r.path, f32(mockVector(`turn:${r.path}`)), SPACE.fingerprint);
  }
  db.close();
}

function addWrongSizeVector(c: Ctx, persona: string): void {
  const db = new Database(indexPath(c, persona));
  db.query(
    "INSERT INTO note_embeddings (path, chunk_idx, vec, text_sha, space_fingerprint, embedded_at) VALUES (?, 5, ?, 'sha', ?, 't')",
  ).run("kb/concepts/gateway.md", f32([0.5, 0.5, 0.5, 0.5]), SPACE.fingerprint);
  db.close();
}

const mocks = new Map<string, ChildProcess>();

/** Start the mock embedder for this case; returns its base URL. */
function startMock(c: Ctx): string {
  const portFile = join(c.home, "mock-port");
  const child = spawn(process.execPath, [join(import.meta.dir, "mockEmbed.ts"), portFile], { stdio: "ignore" });
  mocks.set(c.home, child);
  const deadline = Date.now() + 15_000;
  while (!existsSync(portFile) || readFileSync(portFile, "utf8") === "") {
    if (Date.now() > deadline) throw new Error("mock embedder did not start");
    Bun.sleepSync(20);
  }
  return `http://127.0.0.1:${readFileSync(portFile, "utf8")}`;
}

function stopMock(c: Ctx): void {
  mocks.get(c.home)?.kill();
  mocks.delete(c.home);
}

const hybridConfig = (base: string, extra = "") =>
  `[embeddings]\nprovider = "openai-compatible"\n[embeddings.openai_compatible]\nbase_url = "${base}"\nmodel = "${MOCK_MODEL}"\ndims = ${MOCK_DIMS}\nquery_prefix = "query: "\n${extra}`;

/** A hybrid case: the mock, the index, turns and vectors. */
function seedHybrid(c: Ctx, path = "/v1"): void {
  const base = startMock(c) + path;
  writeNotes(c, "phantom");
  seedDrawers(c, "phantom", DRAWERS);
  // Prime BEFORE any vector exists, so priming never needs the embedder.
  writeConfig(c, hybridConfig(base));
  runTs(c, ["memory", "search", "prime"]);
  addTurns(c, "phantom");
  addVectors(c, "phantom");
}

function indexSnapshot(c: Ctx): string[] {
  const dir = join(dataDir(c), "memory-index");
  let names: string[] = [];
  try {
    names = readdirSync(dir).filter((n) => n.endsWith(".sqlite")).sort();
  } catch {}
  const out: string[] = [];
  for (const name of names) {
    // Read-write, never created: a read-only handle on a WAL file whose -shm
    // is gone cannot open with the macOS system SQLite (SQLITE_CANTOPEN), and
    // the snapshot only ever reads.
    const db = new Database(join(dir, name), { readwrite: true, create: false });
    try {
      const v = (db.query("PRAGMA user_version").get() as { user_version: number }).user_version;
      out.push(`${name} user_version=${v}`);
      for (const r of db.query("SELECT path, virtual FROM files ORDER BY path").all() as Array<{
        path: string;
        virtual: number;
      }>) {
        out.push(`  ${r.path}${r.virtual ? " (virtual)" : ""}`);
      }
      const links = (db.query("SELECT count(*) AS n FROM note_links WHERE target_path IS NOT NULL").get() as { n: number }).n;
      out.push(`  resolved links: ${links}`);
    } finally {
      db.close();
    }
  }
  return out;
}

const S = (q: string, ...rest: string[]) => ({ args: () => ["memory", "search", q, ...rest] });

const PLAIN = { NO_COLOR: "1" };

export const memorySuite: Suite = {
  area: "memory",
  logPrefix: "memory index",
  // `db`: whether the host memory.sqlite exists after the case — a read
  // command must never create it (TS guards existsSync before opening).
  files: (c) => ({ index: indexSnapshot(c), db: existsSync(memoryDb(c)) ? ["memory.sqlite"] : [] }),
  normText: (t) =>
    t
      .replace(/\x1b\[[0-9;]*m/g, "")
      .replace(/("(?:ftsScore|vecScore|rrfScore)": )(-?[0-9][0-9.e+-]*)/g, (_m, k: string, n: string) => `${k}${Number(Number(n).toPrecision(12))}`),
  cases: [
    {
      name: "link-graph mode (the default): BM25F hits, then linked neighbours",
      setup: (c) => seed(c),
      steps: [
        S("rustacean gateway"),
        S("gateway", "--limit", "2"),
        S("front door"),
        S("kospel", "--scope", "kb"),
        S("kospel", "--scope", "memory"),
        S("heat pump", "--limit", "1"),
      ],
    },
    {
      name: "plain BM25 when expansion is off; limits clamp to 1..50, 0 means 5",
      setup: (c) => seed(c, "[retrieval.graph_expansion]\nenabled = false\n"),
      steps: [
        S("rustacean gateway"),
        S("gateway", "--limit", "60"),
        S("gateway", "--limit", "0"),
        S("gateway", "--limit=1"),
        S("restart", "--scope=kb"),
      ],
    },
    {
      name: "graph expansion settings: more hops and neighbours, or none",
      setup: (c) => seed(c, "[retrieval.graph_expansion]\nhops = 3\nmax_add = 20\n"),
      steps: [
        S("front door", "--limit", "1"),
        S("orphan"),
        { ...S("front door", "--limit", "1"), env: { PHANTOMBOT_RETRIEVAL_GRAPH_MAX_ADD: "0" } },
        { ...S("front door", "--limit", "1"), env: { PHANTOMBOT_RETRIEVAL_GRAPH_HOPS: "1" } },
        { ...S("front door", "--limit", "1"), env: { PHANTOMBOT_RETRIEVAL_GRAPH_EXPANSION_ENABLED: "off" } },
      ],
    },
    {
      name: "queries the FTS sanitiser rewrites, and ones that match nothing",
      setup: (c) => seed(c),
      steps: [
        S("café señal"),
        S('"rustacean" AND (gateway) NEAR'),
        S("!!!"),
        S("   "),
        S("zzqx nothing here"),
        S("ünïcode", "--scope", "memory"),
      ],
    },
    {
      name: "active drawer rows are searchable; closed ones are not",
      setup: (c) => seed(c),
      steps: [S("health before a deploy"), S("comfort stays"), S("audit done"), S("rustacean", "--scope", "memory", "--limit", "10")],
    },
    {
      name: "conversation turns: their own scope, with provenance",
      setup: (c) => {
        seed(c, "[retrieval.graph_expansion]\nenabled = false\n");
        addTurns(c, "phantom");
      },
      steps: [S("rustacean gateway", "--scope", "turns"), S("rustacean gateway", "--limit", "10"), S("heat pump quotes")],
    },
    {
      name: "--persona and PHANTOMBOT_PERSONA pick the persona searched",
      setup: (c) => {
        seed(c);
        c.write(join(pdir(c, "kai"), "kb"), "kai.md", okf({ type: "concept", title: "Kai note" }, "Kai's rustacean gateway note."));
        // Launched as kai once, so its identity and vault exist as on a real host.
        runTs(c, ["memory", "search", "prime", "--persona", "kai"], { PHANTOMBOT_PERSONA: "kai" });
      },
      steps: [
        S("rustacean", "--persona", "kai"),
        { ...S("rustacean", "--limit", "1"), env: { PHANTOMBOT_PERSONA: "kai" } },
        S("rustacean", "--limit", "1"),
      ],
    },
    {
      name: "hybrid mode: BM25 and mock-embedder vectors fused by RRF",
      setup: (c) => seedHybrid(c),
      teardown: stopMock,
      steps: [
        S("rustacean gateway"),
        S("kospel", "--limit", "10"),
        S("heat pump quotes", "--scope", "turns"),
        S("restart", "--scope", "kb", "--limit", "3"),
        S("nothing lexical zzqx", "--scope", "memory"),
        S("!!!"),
      ],
    },
    {
      name: "hybrid mode: a vector of another size is skipped with a warning",
      setup: (c) => {
        seedHybrid(c);
        addWrongSizeVector(c, "phantom");
      },
      teardown: stopMock,
      steps: [S("rustacean gateway", "--limit", "3")],
    },
    // ---- an index to refresh, and problems to report --------------------
    {
      name: "an edited note: TypeScript refreshes, then the index is fresh again",
      setup: (c) => {
        seed(c);
        c.write(join(pdir(c, "phantom"), "kb", "runbooks"), "restart.md", okf({ type: "runbook", title: "Restart" }, "Restart steps, now with a zeppelin."));
        const t = new Date(Date.now() + 60_000);
        utimesSync(join(pdir(c, "phantom"), "kb", "runbooks", "restart.md"), t, t);
      },
      steps: [S("zeppelin"), S("zeppelin")],
    },
    {
      name: "a new note and a deleted one",
      setup: (c) => {
        seed(c);
        c.write(join(pdir(c, "phantom"), "kb"), "new.md", "a brand new zeppelin note\n");
        rmSync(join(pdir(c, "phantom"), "kb", "runbooks", "orphan.md"));
      },
      steps: [S("zeppelin"), S("orphan")],
    },
    {
      name: "a drawer row filed after the last index",
      setup: (c) => {
        seed(c);
        seedDrawers(c, "phantom", [["aaaa000000000004", "norms", "Zeppelins are routine here.", "active"]]);
      },
      steps: [S("zeppelins routine"), S("zeppelins routine")],
    },
    {
      name: "an index without the version stamp is stamped by TypeScript",
      setup: (c) => {
        seed(c);
        const db = new Database(indexPath(c, "phantom"));
        db.exec("PRAGMA user_version = 0");
        db.close();
      },
      steps: [S("rustacean", "--limit", "1"), S("rustacean", "--limit", "1")],
    },
    {
      name: "a persona with no index yet",
      setup: (c) => {
        seed(c);
        c.write(join(pdir(c, "kai"), "kb"), "kai.md", "kai rustacean note\n");
      },
      steps: [S("rustacean", "--persona", "kai"), S("rustacean", "--persona", "kai")],
    },
    {
      name: "a failed query embedding is TypeScript's to report",
      setup: (c) => seedHybrid(c, "/fail/v1"),
      teardown: stopMock,
      steps: [S("rustacean gateway", "--limit", "2")],
    },
    {
      name: "a config.toml key that loses to the environment is warned about",
      setup: (c) => seed(c, '[embeddings]\nprovider = "none"\n[embeddings.gemini]\napi_key = "from-toml"\n'),
      steps: [{ ...S("rustacean", "--limit", "1"), env: { PHANTOMBOT_GEMINI_API_KEY: "from-env" } }],
    },
    {
      name: "embeddings on the PhantomOps endpoint are kept or turned off by the brain that pays for them",
      setup: (c) => {
        const emb = '[embeddings]\nprovider = "openai-compatible"\n[embeddings.openai_compatible]\nbase_url = "https://phantomops.app/api/v1"\nmodel = "phantomops/embeddings"\ndims = 8\napi_key = "k"\n';
        seed(c, emb);
        c.write(
          pdir(c, "lena"),
          "config.toml",
          `[harnesses]\nchain = ["pi"]\n[harnesses.pi.routing]\nprovider = "phantomops"\nprimary_model = "m"\n${emb}`,
        );
        writeNotes(c, "lena");
      },
      steps: [
        S("rustacean", "--limit", "1"),
        { ...S("rustacean", "--limit", "1"), env: { PHANTOMBOT_DEFAULT_PERSONA: "lena" } },
      ],
    },
    {
      name: "a persona layer naming a host-only key is warned about, not refused",
      setup: (c) => {
        seed(c);
        c.write(pdir(c, "phantom"), "config.toml", 'memory_db = "/nowhere/else.sqlite"\n');
      },
      steps: [S("kospel", "--limit", "1")],
    },
    {
      name: "loosely typed retrieval and embedding settings are read as loadConfig reads them",
      setup: (c) =>
        seed(c, '[retrieval.graph_expansion]\nenabled = "off"\nhops = "2"\nmax_add = 1.7\n[embeddings]\nprovider = "gemini"\n[embeddings.gemini]\ndims = "768"\n'),
      steps: [
        S("gateway", "--limit", "2"),
        { ...S("gateway", "--limit", "2"), env: { PHANTOMBOT_RETRIEVAL_GRAPH_HOPS: "two", PHANTOMBOT_RETRIEVAL_GRAPH_MAX_ADD: " 2 " } },
        { ...S("gateway", "--limit", "2"), env: { PHANTOMBOT_RETRIEVAL_GRAPH_EXPANSION_ENABLED: "1" } },
      ],
    },
    {
      name: "a persona that does not exist",
      setup: (c) => seed(c),
      steps: [S("rustacean", "--persona", "ghost")],
    },
    {
      name: "help: the command tree, every subcommand, and the usage errors",
      steps: [
        { env: PLAIN, args: () => ["memory", "--help"] },
        { env: PLAIN, args: () => ["memory", "-h"] },
        { env: PLAIN, args: () => ["memory", "search", "--help"] },
        { env: PLAIN, args: () => ["memory", "get", "--help"] },
        { env: PLAIN, args: () => ["memory", "list", "-h"] },
        { env: PLAIN, args: () => ["memory", "today", "--help"] },
        { env: PLAIN, args: () => ["memory", "journal", "--help"] },
        { env: PLAIN, args: () => ["memory", "index", "--help"] },
        { env: PLAIN, args: () => ["memory", "capture", "--help"] },
        { env: PLAIN, args: () => ["memory", "drawers", "--help"] },
        { env: PLAIN, args: () => ["memory", "backup", "--help"] },
        { env: PLAIN, args: () => ["memory", "restore", "--help"] },
        { env: PLAIN, args: () => ["memory"] },
        { env: PLAIN, args: () => ["memory", "bogus"] },
        { env: PLAIN, args: () => ["memory", "get"] },
        { env: { FORCE_COLOR: "1" }, args: () => ["memory", "get", "--help"] },
      ],
    },
    {
      name: "get, list and today read the persona directory and refuse escapes",
      setup: (c) => seed(c),
      steps: [
        { args: () => ["memory", "get", "memory/2026-12-01.md"] },
        { args: () => ["memory", "get", "kb/concepts/heat-pump.md"] },
        { args: () => ["memory", "get", "missing.md"] },
        { args: () => ["memory", "get", "./kb/../memory/2026-12-01.md"] },
        { args: () => ["memory", "get", "/etc/hosts"] },
        { args: () => ["memory", "get", "../../escape.md"] },
        { args: () => ["memory", "get", "memory/2026-12-01.md", "--persona", "kai"] },
        { args: () => ["memory", "get", "drawers/lessons/aaaa000000000001.md"] },
        { args: () => ["memory", "get", "drawers/commitments/aaaa000000000003.md"] },
        { args: () => ["memory", "get", "drawers/lessons/aaaa000000000002.md"] },
        { args: () => ["memory", "get", "drawers/lessons/aaaa000000009999.md"] },
        { args: () => ["memory", "list", "memory/archive"] },
        { args: () => ["memory", "list", "kb/projects"] },
        { args: () => ["memory", "list", "nope"] },
        { args: () => ["memory", "list", "../../../etc"] },
        { args: () => ["memory", "today", "--persona", "ghost"] },
      ],
    },
    {
      // No setup: a host with no memory.sqlite yet. A read must answer "not
      // found" and create nothing (files.db stays empty).
      name: "a read on a host without memory.sqlite creates nothing",
      steps: [
        { env: PLAIN, args: () => ["memory", "get", "drawers/lessons/aaaa000000000001.md"] },
        { env: PLAIN, args: () => ["memory", "list"] },
        { env: PLAIN, args: () => ["memory", "today"] },
      ],
    },
    {
      // A Windows drive path is not absolute on Unix, so the read answers "not
      // found" there; on Windows both engines refuse it as an escape.
      name: "a drive-letter path is not absolute on Unix: read answers not found",
      unixOnly: true,
      steps: [
        { env: PLAIN, args: () => ["memory", "get", "C:foo"] },
      ],
    },
  ],
};
