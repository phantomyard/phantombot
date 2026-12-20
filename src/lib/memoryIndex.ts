/**
 * SQLite FTS5 index over a persona's memory/ and kb/ directories, plus
 * derived conversation-turn rows.
 *
 * One file per persona at <dataDir>/memory-index.sqlite, holding:
 *   - notes      FTS5 virtual table (BM25-ranked content search)
 *   - files      mtime + size cache for stale detection on incremental rebuild
 *   - note_embeddings   (reserved — populated in phase 25, schema here so we
 *                       don't have to migrate later)
 *   - turn_docs / turn_embeddings / turn_index_state
 *                       (derived conversation continuity index)
 *
 * Updates: any phantombot memory search call does a quick stale-check
 * (compare on-disk mtime with the index's recorded mtime per file) and
 * incrementally re-indexes anything that changed. Cheap because FTS5
 * insert is fast and we typically touch < 10 files per invocation.
 *
 * The vector embeddings (note_embeddings) are NOT touched here — they're
 * managed by the nightly cycle (phase 25 onwards).
 */

import { Database } from "bun:sqlite";
import { existsSync, readdirSync, statSync } from "node:fs";
import { readFile } from "node:fs/promises";
import { mkdir } from "node:fs/promises";
import { dirname, join, relative } from "node:path";
import { posix } from "node:path";
import type { FactSource } from "../config.ts";
import type { Turn, TurnOrigin } from "../memory/store.ts";
import { log } from "./logger.ts";
import { normaliseOkfType, parseOkf } from "./okf.ts";
import {
  embeddingSpaceSqlPredicate,
  embeddingRowMatchesSpace,
  type EmbeddingSpace,
} from "./embeddingSpace.ts";
import { QUARANTINE_SHA } from "../orchestrator/turnIndexer.ts";

export type Scope = "memory" | "kb" | "turns";

/**
 * Audience class of a conversation turn — who was in the room when the
 * content was produced. Indexed with every turn so the retrieval layer can
 * enforce the confidentiality boundary IN SQL, not in prompt text:
 *
 *   a memory may surface only in a room at least as wide as the audience
 *   it was originally spoken to.
 *
 * private → private ✅ · multi-party → private ✅ · private → multi-party ❌
 * ("public" is reserved for future channels with an open audience.)
 */
export type TurnAudience = "private" | "multi-party" | "public";

/** Higher = more private. A candidate may surface in a room whose rank is
 * >= the candidate's own (see TurnAudience). */
export function audienceRank(a: TurnAudience): number {
  return a === "private" ? 2 : a === "multi-party" ? 1 : 0;
}

/** Audience classes eligible to surface in a room of `room` class. */
export function allowedAudiencesForRoom(room: TurnAudience): TurnAudience[] {
  const r = audienceRank(room);
  return (["private", "multi-party", "public"] as const).filter(
    (a) => audienceRank(a) <= r,
  );
}

/**
 * Classify a conversation's audience from its key shape, or `undefined` when
 * the shape is not one we recognise.
 *
 * Returning `undefined` rather than guessing is the point. The old single
 * `conversationAudience()` defaulted unknown shapes to `private`, which is
 * fail-CLOSED when classifying a stored turn but fail-OPEN when classifying
 * the ROOM being spoken into: a future multi-party channel with an
 * unrecognised key shape would be treated as a private room and every
 * private memory in the persona would become eligible to surface in it,
 * silently, with no test failing. The two call sites need opposite defaults,
 * so the defaulting decision belongs to them (`turnAudience` /
 * `roomAudience`), not here.
 *
 * Recognised shapes:
 *   `*:group:*`          → multi-party (phantomchat groups)
 *   `telegram:-<id>`     → multi-party (group/supergroup chat ids are negative)
 *   `telegram:<id>`      → private (DM)
 *   `phantomchat:<hex>`  → private (DM)
 *   `cli` / `cli:*`      → private (operator terminal)
 *   `acp` / `acp:*`      → private (editor/agent client, principal-driven)
 *   `tick:*`             → private (scheduled task wake)
 *   `system:*`           → private (heartbeat / nightly)
 */
export function classifyConversationAudience(
  conversation: string,
): TurnAudience | undefined {
  if (conversation.includes(":group:")) return "multi-party";
  // Telegram chat ids are signed: negative = group/supergroup, positive =
  // DM. Matched on the id segment alone rather than the whole key, so a
  // suffixed variant (forum topics arrive as `telegram:<id>:topic:<n>`)
  // still classifies instead of falling through to the unknown default.
  const tg = /^telegram:(-?\d+)(?::|$)/.exec(conversation);
  if (tg) return tg[1]!.startsWith("-") ? "multi-party" : "private";
  if (/^phantomchat:[0-9a-f]+(?::|$)/i.test(conversation)) return "private";
  if (/^(cli|acp)(?::|$)/.test(conversation)) return "private";
  if (/^(tick|system):/.test(conversation)) return "private";
  return undefined;
}

/**
 * Audience to STAMP on a turn at index time. Unknown shape → `private`: the
 * narrowest classification, so an unclassifiable turn is the least likely to
 * surface somewhere it should not.
 */
/** Conversation keys of an embedding application (see `src/engine/`). */
export const APP_CONVERSATION_PREFIX = "app:";

export function turnAudience(conversation: string): TurnAudience {
  return classifyConversationAudience(conversation) ?? "private";
}

/**
 * Audience of the ROOM currently being spoken into, used to compute which
 * stored audiences may surface. Unknown shape → `multi-party`: assume other
 * people can read this room, so private memories stay out of it.
 *
 * This is the deliberate asymmetry with `turnAudience`. Both defaults are
 * restrictive; they just point in opposite directions because the two
 * questions are different ("who heard this?" vs "who is listening now?").
 * The unknown case is logged so a new channel shows up as a line in the log
 * rather than as a silent behaviour change — add it to
 * `classifyConversationAudience` when it does.
 */
export function roomAudience(conversation: string): TurnAudience {
  const known = classifyConversationAudience(conversation);
  if (known) return known;
  // An embedding application's conversation (src/engine/, `app:*`) is
  // deliberately NOT in the classifier: its turns must stamp `private` (they
  // belong to one end user and must never surface in anyone else's room)
  // while its room must read `multi-party` (the application's users are third
  // parties, so the persona's private memories stay out). That is exactly the
  // unknown-shape asymmetry, so it takes the same defaults — minus the warning,
  // since this shape is known and intended.
  if (conversation.startsWith(APP_CONVERSATION_PREFIX)) return "multi-party";
  if (!warnedUnknownRooms.has(conversation)) {
    warnedUnknownRooms.add(conversation);
    log.warn(
      "retrieval: unrecognised conversation key shape; treating room as multi-party",
      { conversation },
    );
  }
  return "multi-party";
}

/** One warn per conversation key per process — this sits on the hot path. */
const warnedUnknownRooms = new Set<string>();

/**
 * SQL-side filter for conversation-turn candidate queries. Lets callers
 * exclude the current conversation and the tier-2 exclude list BEFORE the
 * LIMIT is applied (post-filtering a capped pool starves exactly the chats
 * tier 2 exists for), and restrict which audience classes may surface in
 * the current room.
 */
export interface TurnFilter {
  /** Exclude this exact conversation key (typically the current one). */
  excludeConversation?: string;
  /**
   * Tier-2 exclude list: an entry matches the full conversation key or a
   * channel prefix ("telegram" → every "telegram:*" conversation).
   */
  exclude?: readonly string[];
  /** Audience classes eligible to surface in the current room. */
  allowedAudiences?: readonly TurnAudience[];
}

/**
 * Time-decay parameters for raw conversation-turn ranking. Passed down from the
 * retrieval settings; when omitted, ranking is purely relevance-based (the
 * historical behaviour, still used by the CLI `memory search`). Decay applies
 * ONLY to `turns` — curated memory/ + kb/ notes are never aged.
 */
export interface TurnDecay {
  /** Half-life in days; `<= 0` disables (factor stays 1). */
  halfLifeDays: number;
  /** Lower bound on the multiplier so ancient turns damp but never hit 0. */
  floor: number;
  /** Injectable clock for tests; defaults to Date.now() at call time. */
  nowMs?: number;
}

/**
 * Multiplicative time-decay factor for a turn `ageDays` old: `0.5^(age/half)`,
 * clamped to `[floor, 1]`. A half-life of 0 (or less) disables decay → 1.
 * Exported for testing.
 */
export function turnDecayFactor(ageDays: number, decay: TurnDecay): number {
  if (decay.halfLifeDays <= 0) return 1;
  const f = Math.pow(0.5, Math.max(0, ageDays) / decay.halfLifeDays);
  return Math.max(decay.floor, Math.min(1, f));
}

/**
 * Extract the turn's creation time from an indexed `turn_docs.content` string.
 * renderTurnForIndex writes `[<role> <ISO8601>]\n<text>`, so the ISO timestamp
 * is the second whitespace-delimited token inside the leading bracket. Returns
 * undefined if the prefix doesn't match (older/hand-written rows) — callers
 * treat that as "no decay" rather than guessing an age. Exported for testing.
 */
export function parseTurnCreatedAtMs(content: string): number | undefined {
  const m = /^\[\S+ (\S+)\]/.exec(content);
  if (!m) return undefined;
  const t = Date.parse(m[1]!);
  return Number.isFinite(t) ? t : undefined;
}

/**
 * BM25F field weights for the `notes` table. A term hit in a concept's title,
 * tags, or aliases is worth far more than the same term buried in the body —
 * this is the lexical-precision half of the OKF superpowers, and it makes the
 * frontmatter the index actually leans on. Positionally these map to the
 * `notes` columns: [path, scope, type, title, tags, aliases, headings, body].
 * The two UNINDEXED columns get weight 0 (ignored by bm25 anyway).
 *
 * `type` sits below tags/aliases deliberately: it is a CLOSED vocabulary of a
 * dozen values, so it is a coarse filter rather than a distinguishing term —
 * matching "runbook" should promote a note among its peers, never outrank a
 * note whose actual title is the thing you searched for.
 */
export const NOTE_FIELD_WEIGHTS = [0, 0, 4.0, 8.0, 6.0, 6.0, 3.0, 1.0] as const;

/**
 * Column index of `body` in `notes` (for snippet()). FTS5 takes a bare integer
 * and does NOT validate it against the column name — point it at the wrong
 * column and snippets silently come back empty. Adding a column before `body`
 * shifts this; keep it in step with the DDL and NOTE_FIELD_WEIGHTS.
 */
const NOTES_BODY_COL = 7;

/**
 * What actually goes in the `type` column: the canonical type PLUS the raw
 * value when the two differ.
 *
 * Storing both is what makes the vocabulary a recall win instead of a rename.
 * Canonical alone would make a note typed `atomic-note` findable as "concept"
 * but NOT as "atomic-note" — punishing the notes that predate the vocabulary,
 * which is exactly the migration this design set out to avoid. Raw alone would
 * fragment the column into the near-synonyms the vocabulary exists to merge.
 *
 * An unrecognised type still gets indexed on its own (normalised) spelling:
 * `normaliseOkfType` returns "" for unknowns, and dropping them would make
 * drift invisible to the very search you would use to find it.
 */
export function indexedNoteType(raw: string): string {
  const slug = raw.trim().toLowerCase().replace(/[\s_]+/g, "-");
  if (!slug) return "";
  const canonical = normaliseOkfType(slug);
  if (!canonical) return slug;
  return canonical === slug ? canonical : `${canonical} ${slug}`;
}

/**
 * How many raw-BM25 turn candidates to pull before decay re-ranks them (per
 * search when decay is active). Wider than the usual `limit` so a fresh turn
 * that BM25 ranks just outside the top-N can climb in once older front-runners
 * are damped. 25 matches hybridSearch's internal candidate pool.
 */
const DECAY_CANDIDATE_POOL = 25;

/**
 * Slack allowed when comparing a file's mtime against a virtual row's
 * `indexed_at`.
 *
 * The two stamps come from DIFFERENT CLOCKS. `mtimeMs` is whatever the
 * filesystem recorded, which on Linux is the coarse kernel clock — updated
 * once per tick, so it can lag the wall clock by a few milliseconds.
 * `indexed_at` is an in-process `new Date()`, i.e. the fine clock. A file
 * written strictly AFTER a virtual note is published therefore lands with an
 * mtime a tick EARLIER than the note's timestamp, routinely and on every
 * filesystem measured.
 *
 * Without slack, "a strict comparison hands a tie to the file" is true of the
 * operator and false of the data: the guard would be biased against the file
 * by up to one tick, which is the non-recoverable direction — a stand-in that
 * should have stood down shadows the real artefact for good. This is a
 * clock-skew allowance, not a policy knob: it only decides the window in
 * which the ordering of the two stamps carries no information.
 */
const FS_CLOCK_GRACE_MS = 50;

export interface IndexedFile {
  path: string; // relative to personaDir
  scope: Scope;
  mtimeMs: number;
  size: number;
}

export interface SearchHit {
  path: string;
  scope: Scope;
  /** BM25-derived score; higher = more relevant. Only set if FTS5 matched. */
  ftsScore?: number;
  /** Cosine similarity (-1..1); only set if vector search matched. */
  vecScore?: number;
  /** Reciprocal-rank-fusion score combining FTS + vec ranks. */
  rrfScore?: number;
  /**
   * True when this hit was not itself a lexical match but was pulled in by
   * graph-walk expansion from a hit that was (OKF link-graph recall). Lets
   * callers label or down-weight expanded neighbours.
   */
  expanded?: boolean;
  /**
   * Set by the auto-retrieval layer (orchestrator/retrieval.ts) when this
   * hit was surfaced from a DIFFERENT conversation than the current one
   * (tier-2 cross-conversation retrieval). Carries the decoded source
   * conversation key so the formatter can attribute it. Never set by the
   * index itself.
   */
  crossConversation?: string;
  /**
   * Provenance tier of a turn hit (who produced the content), carried from
   * the turn_docs.source column so the retrieval layer can weigh where a
   * memory came from. Only set for conversation-turn hits.
   */
  source?: FactSource;
  /**
   * ORIGIN of a turn hit (how it was produced — channel / task /
   * notification / internal), carried from the turn_docs.origin column.
   * Distinct from `source`, which is a trust tier: this is what lets tier 2
   * tell the persona's own unreviewed task output apart from a message a
   * human actually sent. Only set for conversation-turn hits.
   */
  origin?: TurnOrigin;
  /**
   * Audience class of a turn hit (who was in the room), carried from the
   * turn_docs.audience column so retrieval can enforce the cross-room
   * confidentiality boundary. Only set for conversation-turn hits.
   */
  audience?: TurnAudience;
  /**
   * Multiplicative time-decay factor applied to this hit's ordering inside
   * hybridSearch (see turnDecayFactor), when decay was requested. Carried
   * on the hit — separately from the RAW `ftsScore`/`rrfScore`, which stay
   * undecayed for callers that threshold on relevance — so a downstream
   * re-rank (e.g. tier-2 provenance weighting in retrieval.ts) can factor
   * decay back in instead of silently dropping it once the hit has left
   * hybridSearch's own decay-ordered slice. Always populated by
   * hybridSearch (1 = no decay, when decay wasn't requested or the turn's
   * age was unavailable). Only meaningful for conversation-turn hits.
   */
  decayFactor?: number;
  snippet: string;
}

export interface StoredEmbedding {
  path: string;
  chunkIdx: number;
  vec: Float32Array;
  textSha: string;
  spaceFingerprint?: string;
}

export interface TurnIndexState {
  persona: string;
  conversation: string;
  lastTurnId: number;
  userTurnsIndexed: number;
  indexedAt: string;
}

/** Brute-force cosine similarity. Both vectors must be the same length. */
export function cosineSimilarity(a: Float32Array, b: Float32Array): number {
  if (a.length !== b.length) return 0;
  const len = Math.min(a.length, b.length);
  let dot = 0;
  let na = 0;
  let nb = 0;
  for (let i = 0; i < len; i++) {
    const ai = a[i]!;
    const bi = b[i]!;
    dot += ai * bi;
    na += ai * ai;
    nb += bi * bi;
  }
  const denom = Math.sqrt(na) * Math.sqrt(nb);
  return denom > 0 ? dot / denom : 0;
}

/**
 * Reciprocal Rank Fusion. Each input is an ordered list of paths
 * (best-first). Returns a Map<path, rrfScore> combining the lists.
 * The standard k=60 from Cormack et al.
 */
export function rrfMerge(
  lists: ReadonlyArray<readonly string[]>,
  k = 60,
): Map<string, number> {
  const scores = new Map<string, number>();
  for (const list of lists) {
    list.forEach((path, idx) => {
      scores.set(path, (scores.get(path) ?? 0) + 1 / (k + idx + 1));
    });
  }
  return scores;
}

/**
 * Bump when the on-disk schema of derived-from-disk tables changes (notes /
 * files / note_links). On open, a mismatch drops and rebuilds JUST those
 * tables — they're fully reconstructable by walking memory/ + kb/, so this is
 * a safe, automatic, no-migration self-heal. The turn_docs / *_embeddings
 * tables are NOT versioned here: they carry Gemini vectors and turn-index
 * state that aren't cheaply rebuildable, so they're left untouched.
 *
 * v1 → v2: `notes` went from a single `content` column to OKF field columns
 * (title / tags / aliases / headings / body) for BM25F, and `note_links` was
 * added for graph-walk expansion.
 *
 * v3 → v4: `type` added as its own BM25F column, holding the canonical OKF
 * type with legacy aliases folded in at index time (see `indexedNoteType`).
 * Existing databases carry rows written without it, so the bump is what makes
 * the controlled vocabulary reach retrieval rather than just the prompts —
 * the drop-and-rebuild below repopulates every note from disk on next open.
 *
 * v4 → v5: `files.virtual` — a note whose text lives in a table rather than in
 * a file on disk. The open journal day (#461) is the first: its entries are
 * rows until the nightly renders them, and without this flag the deletion
 * sweep in refreshStale would evict them on sight for not existing on disk.
 */
export const NOTES_SCHEMA_VERSION = 5;

/**
 * Version of the turn_docs schema. Unlike the notes tables, turn rows are
 * derived from the turns STORE (not from files on disk), so a schema bump
 * drops turn_docs and clears turn_index_state — the next turn-indexer run
 * re-walks the store and repopulates. turn_embeddings SURVIVES: the
 * indexer reuses any embedding whose text_sha still matches, so a rebuild
 * costs no embed API calls.
 *
 * v1 → v2: `source` (provenance tier) and `audience` (room class) columns
 * added so cross-conversation retrieval can enforce the audience boundary
 * and weigh provenance in SQL instead of prompt text (PR #378 review).
 *
 * v2 → v3: `origin` (how the turn was produced — channel / task /
 * notification / internal) added so tier-2 can down-weight and label the
 * persona's own unreviewed output instead of surfacing it with the same
 * standing as something the principal actually said.
 */
export const TURN_SCHEMA_VERSION = 3;

/**
 * One version for the whole index FILE, kept in SQLite's `user_version`
 * (#852 S3 memory, D; invariant 103). It covers everything a reader relies on:
 * the tables and indexes in SCHEMA, the notes and turn layouts above
 * (NOTES_SCHEMA_VERSION / TURN_SCHEMA_VERSION) and the embedding provenance
 * columns. Only TypeScript writes or migrates this file; the Rust engine reads
 * it only when the stamp is exactly the number it was built for. Bump it with
 * any change to SCHEMA or to either version above, and pin the new shape in
 * tests/memory-index-schema.test.ts.
 */
export const MEMORY_INDEX_SCHEMA_VERSION = 1;

/**
 * 0-based ordinal of `content` in the turn_docs column list, for
 * `snippet(turn_docs, <col>, …)`. FTS5 takes a bare integer here and does
 * NOT validate it against the column name — point it at an UNINDEXED
 * column and every snippet silently comes back empty, which reads as "no
 * results" rather than as an error. Adding a column before `content` shifts
 * this; keep it adjacent to the DDL so the two move together.
 */
const TURN_DOCS_CONTENT_COL = 8;

const SCHEMA = `
CREATE TABLE IF NOT EXISTS meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE VIRTUAL TABLE IF NOT EXISTS notes USING fts5(
  path UNINDEXED,
  scope UNINDEXED,
  type,
  title,
  tags,
  aliases,
  headings,
  body,
  tokenize = 'porter unicode61'
);

CREATE TABLE IF NOT EXISTS files (
  path        TEXT PRIMARY KEY,
  scope       TEXT NOT NULL,
  mtime_ms    INTEGER NOT NULL,
  size        INTEGER NOT NULL,
  title       TEXT NOT NULL DEFAULT '',
  aliases     TEXT NOT NULL DEFAULT '',
  indexed_at  TEXT NOT NULL,
  -- 1 when the text was supplied from a table instead of read from disk.
  -- Virtual rows are exempt from the "not on disk any more" deletion sweep,
  -- and are the source of their own embedding text.
  virtual     INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_files_scope ON files(scope);

CREATE TABLE IF NOT EXISTS note_links (
  src_path     TEXT NOT NULL,
  target_raw   TEXT NOT NULL,
  kind         TEXT NOT NULL,
  target_path  TEXT
);
CREATE INDEX IF NOT EXISTS idx_note_links_src ON note_links(src_path);
CREATE INDEX IF NOT EXISTS idx_note_links_target ON note_links(target_path);

CREATE TABLE IF NOT EXISTS note_embeddings (
  path         TEXT NOT NULL,
  chunk_idx    INTEGER NOT NULL,
  vec          BLOB NOT NULL,
  text_sha     TEXT NOT NULL,
  space_fingerprint TEXT,
  embedded_at  TEXT NOT NULL,
  PRIMARY KEY (path, chunk_idx)
);
CREATE INDEX IF NOT EXISTS idx_note_embeddings_sha ON note_embeddings(text_sha);

CREATE VIRTUAL TABLE IF NOT EXISTS turn_docs USING fts5(
  path UNINDEXED,
  persona UNINDEXED,
  conversation UNINDEXED,
  role UNINDEXED,
  turn_id UNINDEXED,
  source UNINDEXED,
  audience UNINDEXED,
  origin UNINDEXED,
  content,
  tokenize = 'porter unicode61'
);

CREATE TABLE IF NOT EXISTS turn_embeddings (
  path         TEXT PRIMARY KEY,
  vec          BLOB NOT NULL,
  text_sha     TEXT NOT NULL,
  space_fingerprint TEXT,
  embedded_at  TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_turn_embeddings_sha ON turn_embeddings(text_sha);

CREATE TABLE IF NOT EXISTS turn_index_state (
  persona            TEXT NOT NULL,
  conversation       TEXT NOT NULL,
  last_turn_id       INTEGER NOT NULL,
  user_turns_indexed INTEGER NOT NULL,
  indexed_at         TEXT NOT NULL,
  PRIMARY KEY (persona, conversation)
);
`;

/**
 * matchPathsUnder: a term stops counting once it appears in more than this
 * share of the rows under the prefix. Measured per persona and per call, so
 * each persona's own filler ("the", "que", "het", a capture label, a project
 * name on every row) drops out in any language, with no word list.
 */
const MATCH_MAX_DOC_FRACTION = 0.1;
/** ...but a term in this many rows or fewer always counts (tiny drawers). */
const MATCH_MIN_DOC_CAP = 2;
const MATCH_MIN_TERM_LENGTH = 3;
const MATCH_MIN_SHARED_TERMS = 2;

export class MemoryIndex {
  /**
   * Runs a closure inside one IMMEDIATE write transaction.
   *
   * Immediate (not deferred) because the read that opens the critical
   * section — the virtual-note snapshot in `rebuild()` — has to hold the
   * write lock from its first statement. A deferred transaction takes only a
   * read lock there and upgrades on the first write, which is precisely the
   * window a concurrent publisher slips through. Nesting is safe: bun:sqlite
   * turns an inner call into a SAVEPOINT.
   */
  private readonly inWriteTx: <T>(fn: () => T) => T;

  constructor(private readonly db: Database) {
    // Pragmas must already be applied on `db` before this runs (see open()).
    // busy_timeout in particular has to be set before the very first
    // statement, or schema setup itself can throw SQLITE_BUSY when another
    // process touches the index DB concurrently.
    db.exec(SCHEMA);
    this.selfHealEmbeddingSchema();
    this.selfHealNotesSchema();
    this.selfHealTurnSchema();
    this.stampIndexSchemaVersion();
    const tx = db.transaction((fn: () => unknown) => fn());
    this.inWriteTx = ((fn: () => unknown) => tx.immediate(fn)) as <T>(
      fn: () => T,
    ) => T;
  }

  /** Add per-row space provenance without dropping legacy vectors. */
  private selfHealEmbeddingSchema(): void {
    for (const table of ["note_embeddings", "turn_embeddings"] as const) {
      const cols = this.db
        .query(`PRAGMA table_info(${table})`)
        .all() as Array<{ name: string }>;
      if (!cols.some((c) => c.name === "space_fingerprint")) {
        this.db.exec(`ALTER TABLE ${table} ADD COLUMN space_fingerprint TEXT;`);
      }
    }
    this.db.exec(
      "CREATE INDEX IF NOT EXISTS idx_note_embeddings_space ON note_embeddings(space_fingerprint);" +
        "CREATE INDEX IF NOT EXISTS idx_turn_embeddings_space ON turn_embeddings(space_fingerprint);",
    );
  }

  /**
   * If the persisted notes-schema version is older than NOTES_SCHEMA_VERSION
   * (or absent, i.e. a pre-versioning v1 index), drop the derived-from-disk
   * tables and let the next refreshStale() rebuild them from memory/ + kb/.
   * Turn and embedding tables are untouched. Cheap and idempotent.
   */
  private selfHealNotesSchema(): void {
    const row = this.db
      .query("SELECT value FROM meta WHERE key = 'notes_schema_version'")
      .get() as { value?: string } | null;
    const have = row?.value ? Number(row.value) : 0;
    // A fresh DB has the current `notes` columns already (just created), but
    // no meta row and no rows yet — stamp it and move on.
    const isEmpty =
      (this.db.query("SELECT COUNT(*) AS c FROM files").get() as { c: number })
        .c === 0;
    // ...unless the columns are NOT current. `CREATE TABLE IF NOT EXISTS` is a
    // no-op against a pre-existing table of the wrong shape, so a database
    // whose `files` happened to be empty at the moment of an upgrade got
    // stamped with the new version while keeping the OLD `notes` columns —
    // and every later open trusted the stamp and skipped the rebuild. The
    // symptom is an insert failing with "table notes has no column named
    // type" on a database that claims to be current. Check the shape, not
    // just the stamp.
    if (have === NOTES_SCHEMA_VERSION && this.notesColumnsAreCurrent()) return;
    if (have === 0 && isEmpty && this.notesColumnsAreCurrent()) {
      this.stampNotesSchemaVersion();
      return;
    }
    // Stale derived tables: drop and recreate so the new column layout sticks
    // (CREATE ... IF NOT EXISTS won't alter an existing table's columns). All
    // three are fully rebuilt from disk by the next refreshStale().
    this.db.exec(
      "DROP TABLE IF EXISTS notes;" +
        "DROP TABLE IF EXISTS files;" +
        "DROP TABLE IF EXISTS note_links;",
    );
    this.db.exec(SCHEMA);
    this.stampNotesSchemaVersion();
  }

  /** True when `notes` carries the columns the current SCHEMA declares. */
  private notesColumnsAreCurrent(): boolean {
    const cols = (
      this.db.query("PRAGMA table_info(notes)").all() as Array<{ name: string }>
    ).map((c) => c.name);
    return ["type", "title", "tags", "aliases", "headings", "body"].every((c) =>
      cols.includes(c),
    );
  }

  private stampNotesSchemaVersion(): void {
    this.db
      .prepare(
        "INSERT INTO meta (key, value) VALUES ('notes_schema_version', ?) " +
          "ON CONFLICT(key) DO UPDATE SET value = excluded.value",
      )
      .run(String(NOTES_SCHEMA_VERSION));
  }

  /**
   * If the persisted turn-schema version is older than TURN_SCHEMA_VERSION
   * (or absent while turn_docs holds rows, i.e. a pre-versioning index),
   * drop turn_docs and clear turn_index_state: the next turn-indexer run
   * re-walks the turns store and repopulates with the new columns.
   * turn_embeddings is deliberately NOT dropped — the indexer reuses any
   * embedding whose text_sha still matches, so the rebuild costs no embed
   * API calls. Cheap and idempotent.
   */
  private selfHealTurnSchema(): void {
    const row = this.db
      .query("SELECT value FROM meta WHERE key = 'turn_schema_version'")
      .get() as { value?: string } | null;
    const have = row?.value ? Number(row.value) : 0;
    if (have >= TURN_SCHEMA_VERSION) return;
    // Meta rows are only written by versions that already self-heal, so a
    // missing/low stamp alone isn't proof of an old layout — an old EMPTY
    // index has no meta row either. The authoritative check is the column
    // set itself: if `origin` is present the table is already v3-shaped
    // (fresh DBs land here) and only needs the stamp.
    const cols = this.db
      .query("PRAGMA table_info(turn_docs)")
      .all() as Array<{ name: string }>;
    if (cols.some((c) => c.name === "origin")) {
      this.stampTurnSchemaVersion();
      return;
    }
    // FTS5 cannot ALTER, so a schema bump means DROP + recreate: turn_docs
    // comes back EMPTY and the lexical half of turn search is briefly blind.
    //
    // This self-heals, and the mechanism is worth spelling out because it is
    // not obvious and it has been misread once already. Clearing
    // turn_index_state resets every conversation's cursor to 0, which makes
    // the entire store look like an unindexed tail. The next ordinary
    // flushDueConversationTurns sweep therefore finds every conversation due
    // on its NORMAL triggers and re-indexes the lot — no force flag, no
    // operator step, no embed cost (turn_embeddings survives the rebuild and
    // every vector is reused on a text_sha match).
    //
    // Worst-case blindness is one heartbeat interval (30 min). Do NOT
    // "fix" this with a forced backfill: the cursor reset already is the
    // backfill, and a force flag on top only duplicates it.
    this.db.exec("DROP TABLE IF EXISTS turn_docs;");
    this.db.exec(SCHEMA);
    this.db.exec("DELETE FROM turn_index_state;");
    this.stampTurnSchemaVersion();
  }

  private stampTurnSchemaVersion(): void {
    this.db
      .prepare(
        "INSERT INTO meta (key, value) VALUES ('turn_schema_version', ?) " +
          "ON CONFLICT(key) DO UPDATE SET value = excluded.value",
      )
      .run(String(TURN_SCHEMA_VERSION));
  }

  /**
   * Stamp the whole file once every self-heal above has run (invariant 103).
   * Never lowers it: a rolled-back build leaves a newer stamp alone, and the
   * Rust reader (app/engine/src/memory/index.rs) then hands every search to
   * TypeScript until the builds agree again. A stamped file costs one read.
   */
  private stampIndexSchemaVersion(): void {
    const row = this.db.query("PRAGMA user_version").get() as {
      user_version: number;
    } | null;
    if ((row?.user_version ?? 0) < MEMORY_INDEX_SCHEMA_VERSION) {
      this.db.exec(`PRAGMA user_version = ${MEMORY_INDEX_SCHEMA_VERSION}`);
    }
  }

  static async open(indexPath: string): Promise<MemoryIndex> {
    if (indexPath !== ":memory:") {
      await mkdir(dirname(indexPath), { recursive: true });
    }
    const db = new Database(indexPath, { create: true });
    // Apply pragmas BEFORE constructing (which runs schema setup). The index
    // DB is shared across processes (tick reindex vs. run query); without
    // busy_timeout the first concurrent writer — including schema setup —
    // gets an immediate SQLITE_BUSY throw instead of block-and-retry.
    // See store.ts for the same ordering.
    db.exec("PRAGMA journal_mode = WAL");
    db.exec("PRAGMA busy_timeout = 5000");
    return new MemoryIndex(db);
  }

  close(): void {
    this.db.close();
  }

  /**
   * Rebuild from scratch — drop all rows in `notes` and `files` and
   * re-walk personaDir/memory/ and personaDir/kb/. Safe to call on a
   * fresh persona with no memory/kb dirs yet (returns 0 indexed).
   *
   * VIRTUAL notes survive. Everything else here is derived from disk and so
   * costs nothing to throw away, but a virtual note is the index's only copy
   * of text that lives in a TABLE — today's journal, whose file does not
   * exist until the nightly renders it. Dropping and re-walking would delete
   * the open day and find nothing to put back, so `memory index --rebuild`,
   * documented as the repair for a damaged index, would silently make the
   * persona's own morning unsearchable until the next capture happened to
   * republish it. Carry them across the delete instead: they are few, they
   * are small, and if the real file has since appeared AND POSTDATES the note,
   * `forceAll` indexes it over the top at the same path, which is the ordinary
   * cutover. The snapshot carries each note's original `indexed_at` for
   * exactly that comparison — re-dating it here would make every restored
   * note look newer than the artefact that superseded it.
   *
   * Snapshot, delete and restore run in ONE immediate transaction. Carrying
   * the notes across is a read-modify-write on rows another process is also
   * writing: `writeJournalEntry` republishes the open day from the daemon and
   * task paths against this same shared index DB. Split into three
   * autocommitted steps, a capture that lands between the SELECT and the
   * restore is overwritten by the older snapshot and stops being searchable
   * until something else happens to republish it — a lost update on the one
   * kind of note that cannot be recovered by re-walking the disk. Holding the
   * write lock for the whole section makes the concurrent publisher wait
   * (busy_timeout, set in open()) and then write its newer body over ours.
   *
   * refreshStale stays OUTSIDE the transaction: it reads the filesystem and
   * embeds, so it is far too slow to hold a write lock across, and it is
   * re-derivable work — a crash there costs a second rebuild, not data.
   */
  async rebuild(personaDir: string): Promise<{ indexed: number }> {
    this.inWriteTx(() => {
      const virtuals = this.db
        .query(
          "SELECT n.path AS path, f.scope AS scope, n.title AS title, n.body AS body, " +
            "f.indexed_at AS indexedAt " +
            "FROM files f JOIN notes n ON n.path = f.path WHERE f.virtual = 1",
        )
        .all() as Array<{
        path: string;
        scope: Scope;
        title: string;
        body: string;
        indexedAt: string;
      }>;
      this.db.exec("DELETE FROM notes; DELETE FROM files;");
      for (const v of virtuals)
        this.upsertVirtualNote(v);
    });
    return this.refreshStale(personaDir, /* forceAll */ true);
  }

  /**
   * Incremental refresh — re-index any file whose mtime differs from the
   * recorded mtime. Removes index entries for files that have been deleted
   * from disk. Returns count of (re)indexed files.
   */
  async refreshStale(
    personaDir: string,
    forceAll = false,
  ): Promise<{ indexed: number; removed: number }> {
    const live = walkMarkdown(personaDir);
    let indexed = 0;
    let removed = 0;

    const recorded = new Map<
      string,
      { mtimeMs: number; virtual: boolean; indexedAtMs: number }
    >();
    for (const row of this.db
      .query("SELECT path, mtime_ms, virtual, indexed_at FROM files")
      .all() as Array<{
      path: string;
      mtime_ms: number;
      virtual: number;
      indexed_at: string;
    }>) {
      const indexedAtMs = Date.parse(row.indexed_at);
      recorded.set(row.path, {
        mtimeMs: row.mtime_ms,
        virtual: row.virtual === 1,
        // An unparseable timestamp reads as "published at the dawn of time",
        // so a file at that path always wins. Losing a virtual row to a real
        // artefact is recoverable — the next capture republishes it — while
        // keeping one that should have been relinquished is not.
        indexedAtMs: Number.isNaN(indexedAtMs) ? -Infinity : indexedAtMs,
      });
    }

    const livePathSet = new Set(live.map((f) => f.path));
    for (const [recordedPath, rec] of recorded) {
      // A virtual note has no file to go missing, so "not on disk" is its
      // normal state, not evidence of a delete. Its owner (the journal) drops
      // it explicitly when the rows behind it are rendered or pruned.
      if (rec.virtual) continue;
      if (!livePathSet.has(recordedPath)) {
        this.deletePath(recordedPath);
        removed++;
      }
    }

    for (const f of live) {
      const prev = recorded.get(f.path);
      // A VIRTUAL row owns its path against a file that is older than it.
      //
      // The virtual note is written with mtime_ms = -1 so that no "unchanged"
      // shortcut can skip it. When a file also exists at that path — today's
      // memory/<date>.md, left on disk after absorbDay turned it into rows —
      // that sentinel guarantees the opposite of what it was for: every
      // refresh re-indexes the stale file over the live rows and downgrades
      // virtual = 1 to 0. refreshStale runs on the heartbeat, on `memory
      // index`, on rebuild and on retrieval turns, so the publisher wins for
      // seconds after each capture and loses permanently, leaving the day's
      // newest entries unsearchable while recall still advertises them.
      //
      // Ownership is not unconditional: a file MODIFIED SINCE the virtual row
      // was published is the nightly artefact taking over, which is the
      // ordinary cutover. That keeps the handover self-healing even when the
      // journal's explicit `dropOpenDayIndex` never ran.
      //
      // It is checked BEFORE forceAll on purpose: a rebuild passes forceAll
      // to re-derive everything from disk, but a virtual note is not derived
      // from disk — that is the whole reason rebuild() carries it across the
      // delete.
      //
      // The comparison carries FS_CLOCK_GRACE_MS of slack because the two
      // stamps come from different clocks: an mtime is the coarse kernel
      // clock, indexed_at is an in-process Date, so inside that window their
      // ordering carries no information. The two mistakes are not symmetric —
      // losing the row to a file is repaired by the next capture, which
      // republishes the note with a later timestamp and takes the path
      // straight back, while keeping a stand-in that should have stood down
      // shadows the artefact for good, and the rows behind it are pruned once
      // the render verifies. So an ambiguous ordering hands the path to the
      // file.
      if (prev?.virtual && f.mtimeMs < prev.indexedAtMs - FS_CLOCK_GRACE_MS)
        continue;
      if (!forceAll && prev && prev.mtimeMs === f.mtimeMs) continue;
      const content = await readFile(join(personaDir, f.path), "utf8");
      const doc = parseOkf(content);
      this.deletePath(f.path);
      this.db
        .prepare(
          "INSERT INTO notes (path, scope, type, title, tags, aliases, headings, body) " +
            "VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .run(
          f.path,
          f.scope,
          indexedNoteType(doc.type),
          doc.title,
          doc.tags.join(" "),
          doc.aliases.join(" "),
          doc.headings.join(" \n "),
          // Body keeps title/desc folded in so a query that matches them still
          // returns a usable snippet, and so BM25 term-frequency stays sane on
          // notes that put everything in frontmatter.
          [doc.title, doc.description, doc.body].filter(Boolean).join("\n"),
        );
      this.db
        .prepare(
          "INSERT INTO files (path, scope, mtime_ms, size, title, aliases, indexed_at) " +
            "VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .run(
          f.path,
          f.scope,
          f.mtimeMs,
          f.size,
          doc.title,
          // Newline-delimited (not space-joined) so multi-word aliases like
          // "credential cycling" survive intact for wiki-target resolution.
          doc.aliases.join("\n").toLowerCase(),
          new Date().toISOString(),
        );
      for (const link of doc.links) {
        this.db
          .prepare(
            "INSERT INTO note_links (src_path, target_raw, kind, target_path) " +
              "VALUES (?, ?, ?, ?)",
          )
          .run(
            f.path,
            link.target,
            link.kind,
            link.kind === "md"
              ? resolveMdLink(f.path, link.target)
              : null,
          );
      }
      indexed++;
    }
    // Resolve wikilink targets to concrete paths now that every changed note
    // is in the files table. Done as a post-pass (not inline) so forward
    // references — a note that [[links]] to one indexed later — still resolve,
    // and so both outbound and inbound lookups can rely on target_path. Only
    // runs when something changed, since unchanged runs can't add new targets.
    if (indexed > 0 || removed > 0) this.resolveWikiLinks();
    return { indexed, removed };
  }

  /**
   * Fill in `target_path` for every wikilink by matching its raw target
   * against indexed notes' basename, title, or aliases. (Markdown links are
   * resolved by relative path inline at insert time.) Idempotent: re-resolves
   * the whole wiki link set so links that pointed at a now-renamed/-deleted
   * note get repaired or cleared. This is what lets a note pull in the notes
   * that wikilink *to* it — inbound lookup keys on target_path, so unresolved
   * wikilinks are invisible to it.
   */
  private resolveWikiLinks(): void {
    const nameIndex = this.buildNameIndex();
    const rows = this.db
      .query(
        "SELECT rowid, target_raw FROM note_links WHERE kind = 'wiki'",
      )
      .all() as Array<{ rowid: number; target_raw: string }>;
    const upd = this.db.prepare(
      "UPDATE note_links SET target_path = ? WHERE rowid = ?",
    );
    for (const r of rows) {
      const key = r.target_raw.trim().toLowerCase().replace(/\.md$/, "");
      upd.run(key ? (nameIndex.get(key) ?? null) : null, r.rowid);
    }
  }

  /**
   * Lowercased name → indexed path map for wiki-target resolution. Built once
   * per resolve pass (not per link) to avoid an O(files) scan per wikilink.
   * Precedence basename > title > alias; first writer wins for stable results.
   */
  private buildNameIndex(): Map<string, string> {
    const map = new Map<string, string>();
    const rows = this.db
      .query("SELECT path, title, aliases FROM files")
      .all() as Array<{ path: string; title: string; aliases: string }>;
    const add = (key: string, path: string) => {
      const k = key.trim().toLowerCase();
      if (k && !map.has(k)) map.set(k, path);
    };
    for (const r of rows) {
      add(
        posix.basename(r.path.replace(/\\/g, "/")).replace(/\.md$/i, ""),
        r.path,
      );
    }
    for (const r of rows) if (r.title) add(r.title, r.path);
    for (const r of rows) {
      // files.aliases is newline-delimited so multi-word aliases stay intact.
      for (const a of r.aliases.split("\n")) if (a) add(a, r.path);
    }
    return map;
  }

  // -------------------------------------------------------------
  // Embedding storage
  // -------------------------------------------------------------

  upsertEmbedding(
    path: string,
    chunkIdx: number,
    vec: Float32Array,
    textSha: string,
    space?: EmbeddingSpace,
  ): void {
    const buf = Buffer.from(vec.buffer, vec.byteOffset, vec.byteLength);
    this.db
      .prepare(
        "INSERT OR REPLACE INTO note_embeddings " +
          "(path, chunk_idx, vec, text_sha, space_fingerprint, embedded_at) " +
          "VALUES (?, ?, ?, ?, ?, ?)",
      )
      .run(
        path,
        chunkIdx,
        buf,
        textSha,
        space?.fingerprint ?? null,
        new Date().toISOString(),
      );
  }

  upsertTurn(
    turn: Turn,
    vec?: Float32Array,
    textSha?: string,
    space?: EmbeddingSpace,
  ): void {
    const path = turnPath(turn);
    // Delete ONLY the turn_docs row. Turn paths are id-keyed and turn text
    // is immutable, so a surviving turn_embeddings row for this path always
    // matches the content being (re-)inserted — keeping it is what makes a
    // turn-schema rebuild cost zero embed API calls. A stale embedding can
    // only be orphaned if the embed call fails on a genuinely changed text,
    // which the id-keyed path makes impossible.
    this.db.prepare("DELETE FROM turn_docs WHERE path = ?").run(path);
    this.db
      .prepare(
        "INSERT INTO turn_docs (path, persona, conversation, role, turn_id, source, audience, origin, content) " +
          "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
      )
      .run(
        path,
        turn.persona,
        turn.conversation,
        turn.role,
        turn.id,
        turn.source,
        turnAudience(turn.conversation),
        turn.origin,
        renderTurnForIndex(turn),
      );

    if (vec && textSha) {
      const buf = Buffer.from(vec.buffer, vec.byteOffset, vec.byteLength);
      this.db
        .prepare(
          "INSERT OR REPLACE INTO turn_embeddings " +
            "(path, vec, text_sha, space_fingerprint, embedded_at) VALUES (?, ?, ?, ?, ?)",
        )
        .run(
          path,
          buf,
          textSha,
          space?.fingerprint ?? null,
          new Date().toISOString(),
        );
    }
  }

  turnEmbeddingSha(path: string, space?: EmbeddingSpace): string | undefined {
    const row = this.db
      .prepare(
        "SELECT text_sha, space_fingerprint FROM turn_embeddings WHERE path = ?",
      )
      .get(path) as {
      text_sha?: string;
      space_fingerprint?: string | null;
    } | null;
    if (!row || !space) return row?.text_sha;
    if (!embeddingRowMatchesSpace(row.space_fingerprint, space)) return undefined;
    return row?.text_sha;
  }

  /**
   * #634: tombstone a turn whose content the embedding provider PERMANENTLY
   * rejects (oversized input, malformed request). Writes an embedding row
   * with an EMPTY vector and the QUARANTINE_SHA sentinel so the repair
   * pass's anti-join scan stops finding it — otherwise one permanently-
   * rejected turn retries every sweep forever and the queue behind it
   * starves.
   *
   * The row is inert by construction: an empty Float32Array has zero norm,
   * so cosineSimilarity scores 0 against everything and it wins no
   * vector-search slot. FTS search is untouched — the turn stays fully
   * searchable lexically.
   *
   * QUARANTINE_SHA as text_sha also means a later upsertTurn/upsertTurnEmbedding
   * with a real vector naturally overwrites the tombstone (INSERT OR REPLACE,
   * primary key = path) — quarantine is the terminal state only while the
   * content itself is unembeddable.
   */
  quarantineTurnEmbedding(path: string, space?: EmbeddingSpace): void {
    const buf = Buffer.alloc(0);
    this.db
      .prepare(
        "INSERT OR REPLACE INTO turn_embeddings " +
          "(path, vec, text_sha, space_fingerprint, embedded_at) VALUES (?, ?, ?, ?, ?)",
      )
      .run(path, buf, QUARANTINE_SHA, space?.fingerprint ?? null, new Date().toISOString());
  }

  /**
   * Write ONLY the embedding row for an already-indexed turn. Unlike
   * upsertTurn this never touches turn_docs, so the repair pass can add a
   * missing vector without rewriting (or accidentally duplicating) the FTS
   * row that is already there and correct.
   */
  upsertTurnEmbedding(
    path: string,
    vec: Float32Array,
    textSha: string,
    space?: EmbeddingSpace,
  ): void {
    const buf = Buffer.from(vec.buffer, vec.byteOffset, vec.byteLength);
    this.db
      .prepare(
        "INSERT OR REPLACE INTO turn_embeddings " +
          "(path, vec, text_sha, space_fingerprint, embedded_at) VALUES (?, ?, ?, ?, ?)",
      )
      .run(
        path,
        buf,
        textSha,
        space?.fingerprint ?? null,
        new Date().toISOString(),
      );
  }

  /**
   * Turns that made it into the FTS index but have no embedding — i.e. the
   * embed call failed at index time. Found by scanning for the *absence* of
   * an embedding row rather than by walking the turn cursor, which is the
   * whole point: these rows sit behind `last_turn_id`, so every cursor-driven
   * path skips them permanently.
   *
   * Quarantined turns (embeddable=0) are structurally excluded — the indexer
   * never writes a turn_docs row for them at all, so a scan rooted in
   * turn_docs cannot reach one. The repair pass therefore cannot resurrect a
   * held untrusted payload into the vector index, by construction and not by
   * a filter someone could later drop.
   *
   * `content` is returned straight from the FTS row, so the text we re-embed
   * is byte-identical to the text that is searchable — no round-trip to the
   * raw turn store, and no risk of the two drifting.
   */
  turnsMissingEmbeddings(
    persona: string,
    limit: number,
    space?: EmbeddingSpace,
  ): Array<{ path: string; content: string }> {
    if (limit <= 0) return [];
    const compatibility = space
      ? embeddingSpaceSqlPredicate(space, "e.space_fingerprint")
      : undefined;
    const join = compatibility
      ? `LEFT JOIN turn_embeddings e ON e.path = d.path AND ${compatibility.sql}`
      : "LEFT JOIN turn_embeddings e ON e.path = d.path";
    const params = compatibility?.params ?? [];
    return this.db
      .prepare(
        `SELECT d.path AS path, d.content AS content
           FROM turn_docs d
           ${join}
          WHERE d.persona = ? AND e.path IS NULL
          LIMIT ?`,
      )
      .all(...params, persona, Math.floor(limit)) as Array<{
      path: string;
      content: string;
    }>;
  }

  turnIndexState(
    persona: string,
    conversation: string,
  ): TurnIndexState | undefined {
    const row = this.db
      .prepare(
        `SELECT persona, conversation, last_turn_id, user_turns_indexed, indexed_at
         FROM turn_index_state
         WHERE persona = ? AND conversation = ?`,
      )
      .get(persona, conversation) as
      | {
          persona: string;
          conversation: string;
          last_turn_id: number;
          user_turns_indexed: number;
          indexed_at: string;
        }
      | undefined;
    if (!row) return undefined;
    return {
      persona: row.persona,
      conversation: row.conversation,
      lastTurnId: row.last_turn_id,
      userTurnsIndexed: row.user_turns_indexed,
      indexedAt: row.indexed_at,
    };
  }

  updateTurnIndexState(
    persona: string,
    conversation: string,
    lastTurnId: number,
    userTurnsIndexed: number,
  ): void {
    this.db
      .prepare(
        `INSERT INTO turn_index_state
           (persona, conversation, last_turn_id, user_turns_indexed, indexed_at)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(persona, conversation) DO UPDATE SET
           last_turn_id = excluded.last_turn_id,
           user_turns_indexed = excluded.user_turns_indexed,
           indexed_at = excluded.indexed_at`,
      )
      .run(
        persona,
        conversation,
        Math.max(0, Math.floor(lastTurnId)),
        Math.max(0, Math.floor(userTurnsIndexed)),
        new Date().toISOString(),
      );
  }

  /**
   * Re-index a turn whose text was REDACTED (a sender deleted a message in
   * it — see memory/messageLedger.ts). The id-keyed path normally means turn
   * text never changes, so this is the one place it does: drop the old
   * embedding (it encodes the deleted text) and replace the FTS row with the
   * redacted text, unembedded. A turn that was never indexed stays out.
   * Returns true when an indexed row was rewritten.
   */
  redactTurn(turn: Turn): boolean {
    const path = turnPath(turn);
    const had = this.db
      .query("SELECT 1 FROM turn_docs WHERE path = ?")
      .get(path);
    this.db.prepare("DELETE FROM turn_embeddings WHERE path = ?").run(path);
    if (!had) return false;
    this.upsertTurn(turn);
    return true;
  }

  deleteConversationTurns(persona: string, conversation: string): void {
    const rows = this.db
      .query(
        "SELECT path FROM turn_docs WHERE persona = ? AND conversation = ?",
      )
      .all(persona, conversation) as Array<{ path: string }>;
    for (const row of rows) this.deleteTurnPath(row.path);
    this.db
      .prepare(
        "DELETE FROM turn_index_state WHERE persona = ? AND conversation = ?",
      )
      .run(persona, conversation);
  }

  /** Return the recorded text_sha for a (path, chunk_idx) or undefined. */
  embeddingSha(
    path: string,
    chunkIdx: number,
    space?: EmbeddingSpace,
  ): string | undefined {
    const row = this.db
      .prepare(
        "SELECT text_sha, space_fingerprint FROM note_embeddings WHERE path = ? AND chunk_idx = ?",
      )
      .get(path, chunkIdx) as {
      text_sha?: string;
      space_fingerprint?: string | null;
    } | null;
    if (!row || !space) return row?.text_sha;
    if (
      !embeddingRowMatchesSpace(row.space_fingerprint, space)
    ) return undefined;
    return row?.text_sha;
  }

  /** Walk every stored embedding. Loads all into memory — fine up to ~50K rows. */
  allEmbeddings(space?: EmbeddingSpace): StoredEmbedding[] {
    const compatibility = space
      ? embeddingSpaceSqlPredicate(space)
      : undefined;
    const notePredicate = compatibility ? ` WHERE ${compatibility.sql}` : "";
    const noteRows = this.db
      .prepare(
        `SELECT path, chunk_idx, vec, text_sha, space_fingerprint FROM note_embeddings${notePredicate}`,
      )
      .all(...(compatibility?.params ?? [])) as Array<{
      path: string;
      chunk_idx: number;
      vec: Buffer | Uint8Array;
      text_sha: string;
      space_fingerprint: string | null;
    }>;
    const turnPredicate = compatibility ? ` WHERE ${compatibility.sql}` : "";
    const turnRows = this.db
      .prepare(
        `SELECT path, vec, text_sha, space_fingerprint FROM turn_embeddings${turnPredicate}`,
      )
      .all(...(compatibility?.params ?? [])) as Array<{
      path: string;
      vec: Buffer | Uint8Array;
      text_sha: string;
      space_fingerprint: string | null;
    }>;
    const rows: StoredEmbedding[] = [
      ...noteRows.map((r) => ({
      path: r.path,
      chunkIdx: r.chunk_idx,
      vec: blobToFloat32(r.vec),
      textSha: r.text_sha,
      spaceFingerprint: r.space_fingerprint ?? undefined,
      })),
      ...turnRows.map((r) => ({
        path: r.path,
        chunkIdx: 0,
        vec: blobToFloat32(r.vec),
        textSha: r.text_sha,
        spaceFingerprint: r.space_fingerprint ?? undefined,
      })),
    ];
    return space
      ? rows.filter((r) => embeddingRowMatchesSpace(r.spaceFingerprint, space))
      : rows;
  }

  embeddingCount(space?: EmbeddingSpace): number {
    if (space) {
      const predicate = embeddingSpaceSqlPredicate(space);
      const notes = (
        this.db
          .prepare(`SELECT COUNT(*) AS c FROM note_embeddings WHERE ${predicate.sql}`)
          .get(...predicate.params) as { c: number }
      ).c;
      const turns = (
        this.db
          .prepare(`SELECT COUNT(*) AS c FROM turn_embeddings WHERE ${predicate.sql}`)
          .get(...predicate.params) as { c: number }
      ).c;
      return notes + turns;
    }
    const notes = (
      this.db
        .prepare("SELECT COUNT(*) AS c FROM note_embeddings")
        .get() as { c: number }
    ).c;
    const turns = (
      this.db
        .prepare("SELECT COUNT(*) AS c FROM turn_embeddings")
        .get() as { c: number }
    ).c;
    return notes + turns;
  }

  /** Remove only derived vectors; FTS, turn docs, and index cursors survive. */
  clearEmbeddings(): void {
    this.db.exec("DELETE FROM note_embeddings; DELETE FROM turn_embeddings;");
  }

  /** Delete only rows that cannot belong to the completed current rebuild. */
  removeObsoleteEmbeddingSpaces(space: EmbeddingSpace): void {
    this.db
      .prepare(
        "DELETE FROM note_embeddings WHERE space_fingerprint IS NULL OR space_fingerprint <> ?",
      )
      .run(space.fingerprint);
    this.db
      .prepare(
        "DELETE FROM turn_embeddings WHERE space_fingerprint IS NULL OR space_fingerprint <> ?",
      )
      .run(space.fingerprint);
  }

  /** Remove tail chunks after the current chunk list has been computed. */
  pruneNoteEmbeddingChunks(path: string, currentChunkCount: number): void {
    this.db
      .prepare(
        "DELETE FROM note_embeddings WHERE path = ? AND chunk_idx >= ?",
      )
      .run(path, Math.max(0, Math.floor(currentChunkCount)));
  }

  allNotePaths(): string[] {
    return (
      this.db.query("SELECT path FROM files ORDER BY path").all() as Array<{
        path: string;
      }>
    ).map((r) => r.path);
  }

  /** Every already-indexed eligible historical turn, independent of cursors. */
  allTurnDocuments(): Array<{ path: string; content: string }> {
    return this.db
      .query("SELECT path, content FROM turn_docs ORDER BY path")
      .all() as Array<{ path: string; content: string }>;
  }

  // -------------------------------------------------------------
  // Search
  // -------------------------------------------------------------

  /**
   * Compile a TurnFilter into SQL AND-clauses (with bound params) for the
   * turn_docs queries. Filtering in SQL — before ORDER BY … LIMIT — means
   * every slot in the candidate pool is an ELIGIBLE hit; post-filtering a
   * capped pool in JS starves tier 2 exactly when the current chat matches
   * its own query best (Kai's PR #378 review).
   */
  private turnFilterSql(filter: TurnFilter | undefined): {
    where: string;
    params: string[];
  } {
    if (!filter) return { where: "", params: [] };
    const clauses: string[] = [];
    const params: string[] = [];
    if (filter.excludeConversation !== undefined) {
      clauses.push("conversation != ?");
      params.push(filter.excludeConversation);
    }
    for (const e of filter.exclude ?? []) {
      // Full-key match OR channel-prefix match, mirroring
      // isConversationExcluded. substr() instead of LIKE so `_`/`%` in a
      // key can never act as wildcards.
      clauses.push("conversation != ? AND substr(conversation, 1, ?) != ?");
      params.push(e, String(e.length + 1), `${e}:`);
    }
    if (filter.allowedAudiences && filter.allowedAudiences.length > 0) {
      clauses.push(
        `audience IN (${filter.allowedAudiences.map(() => "?").join(", ")})`,
      );
      params.push(...filter.allowedAudiences);
    }
    return {
      where: clauses.length > 0 ? ` AND ${clauses.join(" AND ")}` : "",
      params,
    };
  }

  search(
    query: string,
    opts: {
      scope?: Scope | "all";
      limit?: number;
      /**
       * When set, conversation-turn rows are restricted to this conversation.
       * memory/ + kb/ notes stay global to the persona regardless. Omitted →
       * turns are searched across all conversations (the CLI `memory search`
       * behaviour); the auto-retrieval hot path always passes it so chat A
       * never surfaces chat B's turns. (Kai's review on PR #132.)
       */
      conversation?: string;
      /**
       * Time-decay for turn hits (see TurnDecay). When set, turn scores are
       * multiplied by a half-life factor before the final sort/slice, so a
       * fresh turn beyond the raw-BM25 top-N can still surface over a stale
       * ghost. Omitted → relevance-only ranking (CLI `memory search`).
       */
      decay?: TurnDecay;
      /**
       * SQL-side candidate filter for turn rows (see TurnFilter). Applied
       * before LIMIT so the pool contains only eligible hits. Combinable
       * with `conversation` (both clauses apply).
       */
      turnFilter?: TurnFilter;
    } = {},
  ): SearchHit[] {
    const limit = Math.max(1, Math.min(opts.limit ?? 5, 50));
    const scope = opts.scope ?? "all";
    if (!query.trim()) return [];

    const ftsQuery = sanitizeFtsQuery(query);

    // When decay is active, pull a wider pool of turn candidates than `limit`
    // before re-ranking: a fresh turn that BM25 puts just outside the top-N
    // should be able to climb in once the stale front-runners are damped.
    // Notes are unaffected (immune to decay), so their pool stays at `limit`.
    const turnLimit = opts.decay ? Math.max(limit, DECAY_CANDIDATE_POOL) : limit;

    // BM25F: weight title/tags/aliases/headings above body. Weights are SQL
    // literals (bm25() doesn't bind them), sourced from NOTE_FIELD_WEIGHTS.
    const bm = `bm25(notes, ${NOTE_FIELD_WEIGHTS.join(", ")})`;
    const snip = `snippet(notes, ${NOTES_BODY_COL}, '«', '»', ' … ', 12)`;

    const noteRows =
      scope === "all"
        ? (this.db
            .query(
              `SELECT path, scope, ${bm} AS rank, ${snip} AS snip ` +
                "FROM notes WHERE notes MATCH ? " +
                "ORDER BY rank LIMIT ?",
            )
            .all(ftsQuery, limit) as Array<{
            path: string;
            scope: Scope;
            rank: number;
            snip: string;
          }>)
        : (this.db
            .query(
              `SELECT path, scope, ${bm} AS rank, ${snip} AS snip ` +
                "FROM notes WHERE notes MATCH ? AND scope = ? " +
                "ORDER BY rank LIMIT ?",
            )
            .all(ftsQuery, scope, limit) as Array<{
            path: string;
            scope: Scope;
            rank: number;
            snip: string;
          }>);

    const tf = this.turnFilterSql(opts.turnFilter);
    const turnRows =
      scope === "all" || scope === "turns"
        ? opts.conversation !== undefined
          ? (this.db
              .query(
                "SELECT path, source, audience, origin, bm25(turn_docs) AS rank, " +
                  `snippet(turn_docs, ${TURN_DOCS_CONTENT_COL}, '«', '»', ' … ', 16) AS snip ` +
                  "FROM turn_docs WHERE content MATCH ? AND conversation = ? " +
                  tf.where +
                  " ORDER BY rank LIMIT ?",
              )
              .all(ftsQuery, opts.conversation, ...tf.params, turnLimit) as Array<{
              path: string;
              source: FactSource;
              audience: TurnAudience;
              origin: TurnOrigin;
              rank: number;
              snip: string;
            }>)
          : (this.db
              .query(
                "SELECT path, source, audience, origin, bm25(turn_docs) AS rank, " +
                  `snippet(turn_docs, ${TURN_DOCS_CONTENT_COL}, '«', '»', ' … ', 16) AS snip ` +
                  "FROM turn_docs WHERE content MATCH ? " +
                  tf.where +
                  " ORDER BY rank LIMIT ?",
              )
              .all(ftsQuery, ...tf.params, turnLimit) as Array<{
              path: string;
              source: FactSource;
              audience: TurnAudience;
              origin: TurnOrigin;
              rank: number;
              snip: string;
            }>)
        : [];

    // Turn scores get time-decayed (curated notes are immune); look up each
    // candidate turn's age once, in a single batched query.
    const decayFactors = opts.decay
      ? this.turnDecayFactors(
          turnRows.map((r) => r.path),
          opts.decay,
        )
      : undefined;

    return [
      ...noteRows.map((r) => ({
      path: r.path,
      scope: r.scope,
      // bm25() in FTS5 is "lower is better"; flip the sign so callers can
      // sort/threshold consistently with cosine sim later (higher = better).
      ftsScore: -r.rank,
      snippet: r.snip,
      })),
      ...turnRows.map((r) => ({
        path: r.path,
        scope: "turns" as const,
        // Decay damps stale turns (factor in [floor,1]); default 1 when decay
        // is off or the turn's age couldn't be parsed.
        ftsScore: -r.rank * (decayFactors?.get(r.path) ?? 1),
        source: r.source ?? undefined,
        audience: r.audience ?? undefined,
        origin: r.origin ?? undefined,
        snippet: r.snip,
      })),
    ]
      .sort((a, b) => (b.ftsScore ?? 0) - (a.ftsScore ?? 0))
      .slice(0, limit);
  }

  /**
   * Paths under `prefix` sharing at least 2 distinct distinctive terms with
   * `query`, best BM25 first (#761, #763). A term is distinctive when it
   * appears in at most max(MATCH_MIN_DOC_CAP, 10%) of the rows under `prefix`:
   * words that are on most rows say nothing about which row a message is
   * about, whatever the language. Letters are matched as Unicode, so accented
   * and non-Latin words survive tokenization. Fewer than 2 distinctive terms
   * in the query: no hits.
   */
  matchPathsUnder(prefix: string, query: string, limit = 20): string[] {
    const terms = [
      ...new Set(
        query
          .toLowerCase()
          .normalize("NFKC")
          .replace(/[^\p{L}\p{N}_\- ]+/gu, " ")
          .split(/\s+/)
          .filter((t) => [...t].length >= MATCH_MIN_TERM_LENGTH && /[\p{L}\p{N}]/u.test(t)),
      ),
    ].slice(0, 32);
    if (terms.length < MATCH_MIN_SHARED_TERMS) return [];
    const scoped = `AND substr(path, 1, ?) = ?`;
    const { n } = this.db
      .query(`SELECT count(*) AS n FROM notes WHERE substr(path, 1, ?) = ?`)
      .get(prefix.length, prefix) as { n: number };
    const cap = Math.max(MATCH_MIN_DOC_CAP, Math.floor(n * MATCH_MAX_DOC_FRACTION));
    const perTerm = this.db.query(`SELECT path FROM notes WHERE notes MATCH ? ${scoped}`);
    const distinctive: string[] = [];
    const shared = new Map<string, number>();
    for (const t of terms) {
      const rows = perTerm.all(`"${t}"`, prefix.length, prefix) as Array<{ path: string }>;
      if (rows.length === 0 || rows.length > cap) continue;
      distinctive.push(t);
      for (const r of rows) shared.set(r.path, (shared.get(r.path) ?? 0) + 1);
    }
    if (distinctive.length < MATCH_MIN_SHARED_TERMS) return [];
    return (
      this.db
        .query(
          `SELECT path FROM notes WHERE notes MATCH ? ${scoped} ` +
            `ORDER BY bm25(notes, ${NOTE_FIELD_WEIGHTS.join(", ")})`,
        )
        .all(distinctive.map((t) => `"${t}"`).join(" OR "), prefix.length, prefix) as Array<{
        path: string;
      }>
    )
      .map((r) => r.path)
      .filter((p) => (shared.get(p) ?? 0) >= MATCH_MIN_SHARED_TERMS)
      .slice(0, limit);
  }

  /**
   * BM25F search PLUS OKF link-graph expansion — the no-embeddings superpower.
   *
   * Runs the normal fielded BM25 search, then walks the link graph one or more
   * hops out from the lexical hits and folds in directly-connected neighbour
   * concepts that didn't match on their own. This is the keyword-only stand-in
   * for the "semantic spread" embeddings give you: instead of a learned vector
   * space, it uses the author's own explicit links to surface related concepts
   * a bare term query would miss.
   *
   * Expanded neighbours are appended after the lexical hits (never displacing a
   * real match) and flagged `expanded: true`. Only memory/ + kb/ notes
   * participate — conversation turns aren't part of the concept graph.
   */
  searchExpanded(
    query: string,
    opts: {
      scope?: Scope | "all";
      limit?: number;
      conversation?: string;
      /** Hops to walk out from each lexical hit. Default 1. */
      hops?: number;
      /** Max neighbours to fold in. Default 3. */
      maxAdd?: number;
      /** Time-decay for turn hits (see TurnDecay); forwarded to search(). */
      decay?: TurnDecay;
      /** SQL-side turn candidate filter; forwarded to search(). */
      turnFilter?: TurnFilter;
    } = {},
  ): SearchHit[] {
    const limit = Math.max(1, Math.min(opts.limit ?? 5, 50));
    const hits = this.search(query, {
      scope: opts.scope,
      limit,
      conversation: opts.conversation,
      decay: opts.decay,
      turnFilter: opts.turnFilter,
    });
    const maxAdd = Math.max(0, opts.maxAdd ?? 3);
    if (maxAdd === 0) return hits;

    // Only note hits (memory/kb) seed graph expansion; turns aren't concepts.
    const seeds = hits.filter((h) => h.scope !== "turns").map((h) => h.path);
    if (seeds.length === 0) return hits;

    const present = new Set(hits.map((h) => h.path));
    const neighbours = this.graphNeighbours(
      seeds,
      Math.max(1, opts.hops ?? 1),
      present,
      maxAdd,
    );

    const extra: SearchHit[] = [];
    for (const path of neighbours) {
      const hit = this.hitForPath(path);
      if (hit) extra.push({ ...hit, expanded: true });
    }
    return [...hits, ...extra];
  }

  /**
   * Breadth-first walk over note_links from the seed paths. Follows both
   * outbound links (seed → target) and inbound links (other → seed), and
   * resolves wikilink/markdown targets to concrete indexed paths. Returns up
   * to `maxAdd` neighbour paths not already in `exclude`, nearest first.
   */
  private graphNeighbours(
    seeds: string[],
    hops: number,
    exclude: Set<string>,
    maxAdd: number,
  ): string[] {
    const found: string[] = [];
    const visited = new Set<string>(seeds);
    let frontier = [...seeds];

    for (let hop = 0; hop < hops && found.length < maxAdd; hop++) {
      const next: string[] = [];
      for (const src of frontier) {
        for (const path of this.linkedPaths(src)) {
          if (visited.has(path)) continue;
          visited.add(path);
          next.push(path);
          if (!exclude.has(path)) {
            found.push(path);
            if (found.length >= maxAdd) return found;
          }
        }
      }
      frontier = next;
    }
    return found;
  }

  /**
   * Concrete indexed paths linked to/from `src` (outbound + inbound). Both
   * markdown and wikilink targets are resolved to concrete paths at index time
   * (see resolveWikiLinks), so both directions simply key on target_path — no
   * per-query table scan, and inbound wikilinks resolve symmetrically.
   */
  private linkedPaths(src: string): string[] {
    const out = new Set<string>();

    // Outbound: this note's links whose target resolved to an indexed note.
    const outboundRows = this.db
      .query(
        "SELECT target_path FROM note_links WHERE src_path = ? AND target_path IS NOT NULL",
      )
      .all(src) as Array<{ target_path: string }>;
    for (const r of outboundRows) {
      if (this.pathExists(r.target_path)) out.add(r.target_path);
    }

    // Inbound: notes whose (markdown OR wiki) link resolved to this one.
    const inboundRows = this.db
      .query("SELECT src_path FROM note_links WHERE target_path = ?")
      .all(src) as Array<{ src_path: string }>;
    for (const r of inboundRows) out.add(r.src_path);

    out.delete(src);
    return [...out];
  }

  private pathExists(path: string): boolean {
    return (
      this.db.prepare("SELECT 1 FROM files WHERE path = ? LIMIT 1").get(path) !=
      null
    );
  }

  /** Build a SearchHit for a known indexed path (no lexical scores). */
  private hitForPath(path: string): SearchHit | undefined {
    const scope = this.lookupScope(path);
    if (!scope) return undefined;
    return { path, scope, snippet: this.snippetForPath(path) };
  }

  /**
   * Hybrid search: BM25 + cosine similarity over stored embeddings,
   * combined via RRF. Falls back to FTS-only when queryVec is undefined.
   */
  hybridSearch(
    query: string,
    queryVec: Float32Array | undefined,
    opts: {
      scope?: Scope | "all";
      limit?: number;
      /** See `search()` — scopes conversation-turn rows to one conversation. */
      conversation?: string;
      /**
       * Time-decay for turn hits (see TurnDecay). Applied ONCE, to the final
       * fused RRF scores of turn paths, before the top-`limit` slice. The inner
       * FTS/vector candidate lists stay relevance-ordered so RRF fuses on merit
       * and decay isn't double-counted.
       */
      decay?: TurnDecay;
      /**
       * SQL-side turn candidate filter (see TurnFilter). Applied to BOTH the
       * inner FTS search and the vector allowed-paths set, so ineligible
      * turns never occupy a candidate slot on either ranking.
      */
      turnFilter?: TurnFilter;
      embeddingSpace?: EmbeddingSpace;
    } = {},
  ): SearchHit[] {
    const limit = Math.max(1, Math.min(opts.limit ?? 5, 50));
    const ftsHits = this.search(query, {
      scope: opts.scope,
      limit: 25,
      conversation: opts.conversation,
      turnFilter: opts.turnFilter,
    });

    // No vector → FTS-only fallback. Still honour decay here (the inner search
    // above is left undecayed so the RRF path below fuses on raw relevance),
    // otherwise a vector-less call would silently skip decay.
    if (!queryVec || queryVec.length === 0) {
      if (!opts.decay) return ftsHits.slice(0, limit);
      const factors = this.turnDecayFactors(
        ftsHits.map((h) => h.path),
        opts.decay,
      );
      return [...ftsHits]
        .sort(
          (a, b) =>
            (b.ftsScore ?? 0) * (factors.get(b.path) ?? 1) -
            (a.ftsScore ?? 0) * (factors.get(a.path) ?? 1),
        )
        .slice(0, limit)
        .map((h) => ({ ...h, decayFactor: factors.get(h.path) ?? 1 }));
    }

    // Vector search. Brute-force cosine over all embeddings.
    const all = this.allEmbeddings(opts.embeddingSpace);
    const vecScores = new Map<string, number>(); // path → max chunk score
    let incompatible = 0;
    for (const emb of all) {
      // #634: an empty vector is a quarantine tombstone (content the provider
      // permanently rejected), not an incompatible dimension — skip silently,
      // it must never trigger the "run memory index --reembed" warning.
      if (emb.vec.length === 0) continue;
      if (emb.vec.length !== queryVec.length) {
        incompatible++;
        continue;
      }
      const s = cosineSimilarity(queryVec, emb.vec);
      const cur = vecScores.get(emb.path);
      if (cur === undefined || s > cur) vecScores.set(emb.path, s);
    }
    if (incompatible > 0) {
      log.warn(
        "memory index contains incompatible embedding dimensions; run `phantombot memory index --reembed`",
        { queryDims: queryVec.length, incompatible },
      );
    }

    // Filter vector hits by scope by joining with the metadata tables —
    // embeddings tables have no scope column, so we look up each path.
    //
    // memory/ + kb/ notes stay GLOBAL to the persona (shared knowledge), but
    // conversation-turn rows are scoped to opts.conversation when given, so
    // chat A never surfaces chat B's turns through the vector path. This
    // mirrors the FTS scoping in search(). (Kai's review on PR #132.)
    const searchScope = opts.scope ?? "all";
    const conversation = opts.conversation;
    if (
      searchScope !== "all" ||
      conversation !== undefined ||
      opts.turnFilter !== undefined
    ) {
      const allowedPaths = new Set<string>();
      // Notes (memory/kb): allowed by scope, never filtered by conversation.
      if (searchScope === "all") {
        for (const r of this.db
          .query("SELECT path FROM files")
          .all() as Array<{ path: string }>)
          allowedPaths.add(r.path);
      } else if (searchScope === "memory" || searchScope === "kb") {
        for (const r of this.db
          .query("SELECT path FROM files WHERE scope = ?")
          .all(searchScope) as Array<{ path: string }>)
          allowedPaths.add(r.path);
      }
      // Conversation turns: scoped to the current conversation when provided,
      // and always through the SQL turn filter (audience/exclusions).
      if (searchScope === "all" || searchScope === "turns") {
        const tf = this.turnFilterSql(opts.turnFilter);
        const turnRows =
          conversation !== undefined
            ? (this.db
                .query(
                  "SELECT path FROM turn_docs WHERE conversation = ?" + tf.where,
                )
                .all(conversation, ...tf.params) as Array<{ path: string }>)
            : (this.db
                .query(
                  "SELECT path FROM turn_docs WHERE 1 = 1" + tf.where,
                )
                .all(...tf.params) as Array<{ path: string }>);
        for (const r of turnRows) allowedPaths.add(r.path);
      }
      for (const path of [...vecScores.keys()]) {
        if (!allowedPaths.has(path)) vecScores.delete(path);
      }
    }

    const vecRanked = [...vecScores.entries()]
      .sort((a, b) => b[1] - a[1])
      .slice(0, 25);

    // RRF merge of FTS + vec ranks.
    const ftsRanked = ftsHits.map((h) => h.path);
    const vecPaths = vecRanked.map(([path]) => path);
    const rrf = rrfMerge([ftsRanked, vecPaths]);

    // Time-decay the fused scores of turn paths (curated notes are immune), so
    // a stale turn that fused high on raw relevance still sinks below a fresher
    // one. Done here — after the merge, before the slice — so decay is applied
    // exactly once and can reorder the whole candidate pool. `rrfScore` in the
    // emitted hit stays the RAW fused score (what callers threshold on); only
    // the ordering key carries the decay multiplier.
    const decayFactors = opts.decay
      ? this.turnDecayFactors([...rrf.keys()], opts.decay)
      : undefined;
    const orderKey = (path: string, rrfScore: number): number =>
      rrfScore * (decayFactors?.get(path) ?? 1);

    // Build the final hit list, ordered by decay-adjusted rrf score, including
    // both sub-scores when available.
    const merged: SearchHit[] = [...rrf.entries()]
      .sort((a, b) => orderKey(b[0], b[1]) - orderKey(a[0], a[1]))
      .slice(0, limit)
      .map(([path, rrfScore]) => {
        const ftsHit = ftsHits.find((h) => h.path === path);
        const scope =
          ftsHit?.scope ??
          this.lookupScope(path) ??
          (path.startsWith("turns/") ? "turns" : ("kb" as Scope)); // best guess
        const turnMeta =
          ftsHit?.source !== undefined
            ? {
                source: ftsHit.source,
                audience: ftsHit.audience,
                origin: ftsHit.origin,
              }
            : this.turnMetaForPath(path);
        return {
          path,
          scope,
          ftsScore: ftsHit?.ftsScore,
          vecScore: vecScores.get(path),
          rrfScore,
          decayFactor: decayFactors?.get(path) ?? 1,
          ...turnMeta,
          snippet: ftsHit?.snippet ?? this.snippetForPath(path),
        };
      });
    // Per-path BM25 lookup: vector-only turn hits (those not in the FTS
    // top-25 pool) have ftsScore === undefined. Fetch their actual BM25
    // score directly so the tier-2 dual-gate (cosine ≥ minVecScore AND
    // fts > 0) works as documented — without this, a vector hit ranked
    // 26th+ lexically is silently dropped by pool truncation, not by the
    // score rule, quietly degrading tier 2 to cosine-only on busy indexes.
    // (Robbie's non-blocking finding on #378, resolved.)
    const vecOnlyTurnPaths = merged
      .filter((h) => h.ftsScore === undefined && h.path.startsWith("turns/"))
      .map((h) => h.path);
    if (vecOnlyTurnPaths.length > 0) {
      const ftsQuery2 = sanitizeFtsQuery(query);
      const ph = vecOnlyTurnPaths.map(() => "?").join(", ");
      const tf2 = this.turnFilterSql(opts.turnFilter);
      const rows2 = this.db
        .query(
          "SELECT path, bm25(turn_docs) AS rank FROM turn_docs " +
            "WHERE content MATCH ? AND path IN (" + ph + ") " +
            tf2.where +
            " ORDER BY rank",
        )
        .all(ftsQuery2, ...vecOnlyTurnPaths, ...tf2.params) as Array<{
        path: string;
        rank: number;
      }>;
      for (const r of rows2) {
        const hit = merged.find((h) => h.path === r.path);
        if (hit) {
          // bm25() is "lower is better"; flip sign. Keep raw — pool hits
          // from search() carry undecayed ftsScore, and the tier-2 floor
          // (minScore: 2.0) is calibrated on raw BM25. Decaying here would
          // inflate the threshold for aged content, narrowing tier 2.
          hit.ftsScore = -r.rank;
        }
      }
    }

    return merged;
  }

  /** Provenance/audience for a turn path (undefined for non-turn paths). */
  private turnMetaForPath(
    path: string,
  ): { source?: FactSource; audience?: TurnAudience; origin?: TurnOrigin } {
    if (!path.startsWith("turns/")) return {};
    const row = this.db
      .query(
        "SELECT source, audience, origin FROM turn_docs WHERE path = ? LIMIT 1",
      )
      .get(path) as
      | {
          source?: FactSource | null;
          audience?: TurnAudience | null;
          origin?: TurnOrigin | null;
        }
      | null;
    return {
      source: row?.source ?? undefined,
      audience: row?.audience ?? undefined,
      origin: row?.origin ?? undefined,
    };
  }

  /**
   * Map each candidate `turns/…` path to its decay multiplier. Non-turn paths
   * are skipped (they're immune → caller defaults them to 1). Ages come from
   * the ISO timestamp renderTurnForIndex bakes into each turn's content, so no
   * schema change or extra column is needed. A single batched query fetches all
   * candidate contents; rows whose age can't be parsed are omitted (→ factor 1,
   * i.e. no decay rather than a guessed age).
   */
  private turnDecayFactors(
    paths: string[],
    decay: TurnDecay,
  ): Map<string, number> {
    const factors = new Map<string, number>();
    const turnPaths = paths.filter((p) => p.startsWith("turns/"));
    if (turnPaths.length === 0) return factors;
    const now = decay.nowMs ?? Date.now();
    const placeholders = turnPaths.map(() => "?").join(", ");
    const rows = this.db
      .query(
        `SELECT path, content FROM turn_docs WHERE path IN (${placeholders})`,
      )
      .all(...turnPaths) as Array<{ path: string; content: string }>;
    for (const r of rows) {
      const createdMs = parseTurnCreatedAtMs(r.content);
      if (createdMs === undefined) continue;
      const ageDays = (now - createdMs) / 86_400_000;
      factors.set(r.path, turnDecayFactor(ageDays, decay));
    }
    return factors;
  }

  private lookupScope(path: string): Scope | undefined {
    if (path.startsWith("turns/")) return "turns";
    const row = this.db
      .prepare("SELECT scope FROM files WHERE path = ?")
      .get(path) as { scope?: Scope } | null;
    return row?.scope;
  }

  /**
   * Index text that lives in a TABLE, at a path that may not exist on disk.
   *
   * This is what closes the recall hole the row-based journal would otherwise
   * open: between a capture at 09:00 and the nightly that renders the day at
   * 03:00, the entry exists only as a row, and a `memory search` rooted in
   * files would not find the thing the persona wrote down that morning. An
   * 18-hour blind spot in your own memory is worse than the duplication we
   * are removing.
   *
   * The path is the one the artefact will EVENTUALLY have
   * (`memory/2026-08-27.md`), deliberately: when the nightly writes that file
   * and refreshStale indexes it for real, the same key is overwritten with
   * `virtual = 0`, so the day never appears twice and no cutover is needed.
   * `mtime_ms = -1` guarantees that overwrite happens — no real file can have
   * that mtime, so the "unchanged since last index" shortcut cannot skip it.
   *
   * `indexed_at` is therefore load-bearing, not bookkeeping: refreshStale
   * compares it against the file's mtime to decide whether a file at this
   * path is the artefact taking over or a stale copy the rows have already
   * superseded. `indexedAt` is overridable only so `rebuild()` can carry the
   * ORIGINAL publish time across its delete — restoring a snapshot must not
   * silently re-date the row and make an artefact written in between look
   * older than the note it replaces.
   */
  upsertVirtualNote(input: {
    path: string;
    scope: Scope;
    title: string;
    body: string;
    indexedAt?: string;
  }): void {
    // Delete-then-insert in one transaction: a reader (or a rebuild taking
    // its snapshot) must never observe the gap where the note exists in
    // neither table.
    this.inWriteTx(() => {
      this.deletePath(input.path);
      this.db
        .prepare(
          "INSERT INTO notes (path, scope, type, title, tags, aliases, headings, body) " +
            "VALUES (?, ?, ?, ?, '', '', '', ?)",
        )
        .run(input.path, input.scope, "journal", input.title, input.body);
      this.db
        .prepare(
          "INSERT INTO files (path, scope, mtime_ms, size, title, aliases, indexed_at, virtual) " +
            "VALUES (?, ?, -1, ?, ?, '', ?, 1)",
        )
        .run(
          input.path,
          input.scope,
          Buffer.byteLength(input.body, "utf8"),
          input.title,
          input.indexedAt ?? new Date().toISOString(),
        );
    });
  }

  /** Drop a virtual note. No-op if the path is a real, on-disk note. */
  removeVirtualNote(path: string): void {
    const row = this.db
      .prepare("SELECT virtual FROM files WHERE path = ?")
      .get(path) as { virtual?: number } | null;
    if (row?.virtual === 1) this.deletePath(path);
  }

  /**
   * Body text for a virtual note, or undefined for a real one.
   *
   * The embed job reads its text from disk; this is how a virtual note gets
   * embedded anyway, so today's journal is reachable by MEANING and not only
   * by keyword.
   */
  virtualText(path: string): string | undefined {
    const row = this.db
      .prepare(
        "SELECT n.body AS body FROM notes n JOIN files f ON f.path = n.path " +
          "WHERE n.path = ? AND f.virtual = 1 LIMIT 1",
      )
      .get(path) as { body?: string } | null;
    return row?.body ?? undefined;
  }

  /**
   * Every virtual note's body in ONE query, keyed by path, optionally limited
   * to a path prefix.
   *
   * `notes` is FTS5, and FTS5 cannot serve `WHERE path = ?` from an index —
   * every {@link virtualText} call scans the table. Anything that walks many
   * virtual notes (the drawer sync, the embed job) must read them in bulk
   * here instead, or the cost is O(notes × rows) (#759 review).
   */
  virtualBodies(prefix?: string): Map<string, string> {
    const rows = (
      prefix === undefined
        ? this.db
            .query(
              "SELECT n.path AS path, n.body AS body FROM files f " +
                "JOIN notes n ON n.path = f.path WHERE f.virtual = 1",
            )
            .all()
        : this.db
            .query(
              "SELECT n.path AS path, n.body AS body FROM files f " +
                "JOIN notes n ON n.path = f.path " +
                "WHERE f.virtual = 1 AND f.path >= ? AND f.path < ?",
            )
            .all(prefix, prefixUpperBound(prefix))
    ) as Array<{ path: string; body: string }>;
    const out = new Map<string, string>();
    for (const r of rows) out.set(r.path, r.body);
    return out;
  }

  /**
   * Converge every virtual note under `prefix` on `desired`, in ONE write
   * transaction: insert or rewrite the notes whose body differs, and drop the
   * virtual notes under the prefix that `desired` no longer names.
   *
   * Built for bulk publishers (the drawer rows, #758). It reads the existing
   * notes once and deletes FTS rows by rowid, so neither the steady state (no
   * changes) nor a cold publish of thousands of rows pays a table scan per
   * row. A real, on-disk note at a desired path is left alone — only virtual
   * rows are this method's to manage.
   */
  syncVirtualNotesUnder(
    prefix: string,
    desired: Map<string, { scope: Scope; title: string; body: string }>,
  ): { upserted: number; removed: number } {
    const out = { upserted: 0, removed: 0 };
    const upper = prefixUpperBound(prefix);
    const filesRows = this.db
      .query("SELECT path, virtual FROM files WHERE path >= ? AND path < ?")
      .all(prefix, upper) as Array<{ path: string; virtual: number }>;
    const virtualPaths = new Set<string>();
    const realPaths = new Set<string>();
    for (const r of filesRows) {
      (r.virtual === 1 ? virtualPaths : realPaths).add(r.path);
    }
    const noteRows = this.db
      .query(
        "SELECT rowid AS rowid, path, body FROM notes WHERE path >= ? AND path < ?",
      )
      .all(prefix, upper) as Array<{ rowid: number; path: string; body: string }>;
    const rowids = new Map<string, number[]>();
    const bodies = new Map<string, string>();
    for (const r of noteRows) {
      const list = rowids.get(r.path);
      if (list) list.push(r.rowid);
      else rowids.set(r.path, [r.rowid]);
      if (virtualPaths.has(r.path)) bodies.set(r.path, r.body);
    }

    const upserts: Array<[string, { scope: Scope; title: string; body: string }]> = [];
    for (const [path, note] of desired) {
      if (!path.startsWith(prefix) || realPaths.has(path)) continue;
      if (bodies.get(path) === note.body) continue;
      upserts.push([path, note]);
    }
    const removes: string[] = [];
    for (const path of virtualPaths) {
      if (!desired.has(path)) removes.push(path);
    }
    if (upserts.length === 0 && removes.length === 0) return out;

    const delNote = this.db.prepare("DELETE FROM notes WHERE rowid = ?");
    const delFile = this.db.prepare("DELETE FROM files WHERE path = ?");
    const delLinks = this.db.prepare("DELETE FROM note_links WHERE src_path = ?");
    const delEmb = this.db.prepare("DELETE FROM note_embeddings WHERE path = ?");
    const insNote = this.db.prepare(
      "INSERT INTO notes (path, scope, type, title, tags, aliases, headings, body) " +
        "VALUES (?, ?, ?, ?, '', '', '', ?)",
    );
    const insFile = this.db.prepare(
      "INSERT INTO files (path, scope, mtime_ms, size, title, aliases, indexed_at, virtual) " +
        "VALUES (?, ?, -1, ?, ?, '', ?, 1)",
    );
    const drop = (path: string) => {
      for (const id of rowids.get(path) ?? []) delNote.run(id);
      delFile.run(path);
      delLinks.run(path);
      delEmb.run(path);
    };
    const now = new Date().toISOString();
    this.inWriteTx(() => {
      for (const [path, note] of upserts) {
        drop(path);
        insNote.run(path, note.scope, "journal", note.title, note.body);
        insFile.run(
          path,
          note.scope,
          Buffer.byteLength(note.body, "utf8"),
          note.title,
          now,
        );
        out.upserted++;
      }
      for (const path of removes) {
        drop(path);
        out.removed++;
      }
    });
    return out;
  }

  private snippetForPath(path: string): string {
    const isTurn = path.startsWith("turns/");
    const sql = isTurn
      ? "SELECT content AS text FROM turn_docs WHERE path = ? LIMIT 1"
      : "SELECT body AS text FROM notes WHERE path = ? LIMIT 1";
    const row = this.db.prepare(sql).get(path) as { text?: string } | null;
    return (row?.text ?? "").replace(/\s+/g, " ").trim().slice(0, 240);
  }

  private deletePath(path: string): void {
    this.db.prepare("DELETE FROM notes WHERE path = ?").run(path);
    this.db.prepare("DELETE FROM files WHERE path = ?").run(path);
    this.db.prepare("DELETE FROM note_links WHERE src_path = ?").run(path);
    this.db
      .prepare("DELETE FROM note_embeddings WHERE path = ?")
      .run(path);
  }

  private deleteTurnPath(path: string): void {
    this.db.prepare("DELETE FROM turn_docs WHERE path = ?").run(path);
    this.db.prepare("DELETE FROM turn_embeddings WHERE path = ?").run(path);
  }
}

/**
 * Exclusive upper bound for a `path >= prefix AND path < bound` range scan:
 * the prefix with its last code unit bumped by one. A range on the `files`
 * primary key is index-served; `LIKE 'prefix%'` is not (case-insensitive
 * LIKE defeats the index).
 */
function prefixUpperBound(prefix: string): string {
  if (prefix.length === 0) return "\uffff";
  return (
    prefix.slice(0, -1) +
    String.fromCharCode(prefix.charCodeAt(prefix.length - 1) + 1)
  );
}

function blobToFloat32(blob: Buffer | Uint8Array): Float32Array {
  // bun:sqlite may return either Buffer (Node-style) or Uint8Array.
  // Both expose .buffer + .byteOffset + .byteLength so we can construct
  // a Float32Array view without copying.
  return new Float32Array(blob.buffer, blob.byteOffset, blob.byteLength / 4);
}

/**
 * Resolve a relative markdown link target against the linking note's path to a
 * personaDir-relative note path (e.g. src "kb/infra/dns.md" + "../ops/ns" →
 * "kb/ops/ns.md"). Returns null for absolute URLs or links that escape the
 * persona tree. Exported for testing.
 */
export function resolveMdLink(srcPath: string, target: string): string | null {
  if (/^[a-z][a-z0-9+.-]*:\/\//i.test(target) || target.startsWith("/")) {
    return null;
  }
  const dir = posix.dirname(srcPath.replace(/\\/g, "/"));
  let rel = posix.normalize(posix.join(dir, target.replace(/\\/g, "/")));
  if (!/\.md$/i.test(rel)) rel += ".md";
  rel = rel.replace(/^\.\//, "");
  if (rel.startsWith("..")) return null;
  return rel;
}

/**
 * Directories under a scope root that are never indexed.
 *
 * `memory/archive/` holds pre-image copies the nightly compaction stage takes
 * before it rewrites a file. Indexing them would put the PRE-compaction text
 * back into FTS and vector search as a live document — so the stale, dead or
 * superseded facts compaction just removed would be retrieved again, ranked
 * alongside the current ones, and with a rollback copy for every pass the
 * duplicates would compound nightly. The archive is a recovery artefact for a
 * human with `cp`, not memory.
 */
const UNINDEXED_DIRS = new Set(["archive"]);

/** Walk personaDir/memory/ and personaDir/kb/ for .md files. Synchronous. */
export function walkMarkdown(personaDir: string): IndexedFile[] {
  const out: IndexedFile[] = [];
  for (const scope of ["memory", "kb"] as Scope[]) {
    const root = join(personaDir, scope);
    if (!existsSync(root)) continue;
    walk(root, root, scope, out);
  }
  return out;
}

export function turnPath(
  turn: Pick<Turn, "persona" | "conversation" | "id">,
): string {
  return `turns/${turn.persona}/${encodeURIComponent(turn.conversation)}/${turn.id}`;
}

export function renderTurnForIndex(
  turn: Pick<Turn, "role" | "text" | "createdAt">,
): string {
  return `[${turn.role} ${turn.createdAt.toISOString()}]\n${turn.text}`;
}

function walk(
  root: string,
  dir: string,
  scope: Scope,
  out: IndexedFile[],
): void {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    if (entry.name.startsWith(".")) continue;
    const full = join(dir, entry.name);
    if (entry.isDirectory()) {
      // Only at the scope root: a KB note filed under `kb/foo/archive/` is a
      // note the persona chose to write, not a rollback copy.
      if (dir === root && UNINDEXED_DIRS.has(entry.name)) continue;
      walk(root, full, scope, out);
      continue;
    }
    if (!entry.isFile() || !entry.name.endsWith(".md")) continue;
    const st = statSync(full);
    // Store paths posix-style (forward slashes) on every OS. relative()
    // emits the platform separator, so Windows would record backslash
    // paths. That makes the index non-portable: move a persona's memory
    // between Linux and Windows and the first walk finds zero matching
    // rows, so every note is deleted and re-embedded (or, if the source
    // files are missing, the whole index is wiped). Normalising here keys
    // the index the same way everywhere. Downstream reads use join(), and
    // resolveMdLink/buildNameIndex already normalise, so this is safe.
    //
    // The replace is gated to Windows only: on POSIX a backslash is a legal
    // filename character, so rewriting it there could corrupt a path for a
    // note literally named with a backslash. Windows separators are always
    // backslashes, so the guard is safe and leaves Linux/Mac paths untouched.
    const rel = relative(dir.startsWith(root) ? dirname(root) : root, full);
    out.push({
      path: process.platform === "win32" ? rel.replace(/\\/g, "/") : rel,
      scope,
      mtimeMs: Math.floor(st.mtimeMs),
      size: st.size,
    });
  }
}

/**
 * Convert a free-form user query into something safe to pass to FTS5.
 * Strips characters that have special meaning in the FTS query language
 * (quotes, parens, etc.) and joins remaining tokens with implicit AND.
 *
 * Exported for testing.
 */
export function sanitizeFtsQuery(q: string): string {
  // Allow letters, digits, underscore, hyphen, whitespace.
  const cleaned = q
    .replace(/[^A-Za-z0-9_\- ]+/g, " ")
    .split(/\s+/)
    .map((t) => t.trim())
    .filter((t) => t.length > 0);
  if (cleaned.length === 0) return '""';
  // Quote each token so we don't accidentally trigger NEAR/AND/etc.
  return cleaned.map((t) => `"${t}"`).join(" ");
}
