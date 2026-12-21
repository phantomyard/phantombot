/**
 * The memory database schema, in one place (#852 S3 memory, D0).
 *
 * memory.sqlite is one file shared by several stores — turns and durable
 * facts, the inbound message ledger, the journal, the drawers, drawer sync
 * state and scheduled tasks — and, once the Rust engine reads it, by two
 * engines. Every table and every migration for that file lives here so the
 * shape has a single definition, and the file carries ONE version number:
 * SQLite's `PRAGMA user_version`, stamped by {@link ensureMemoryDbSchema}.
 *
 * The contract between the engines:
 *
 *   - Only TypeScript changes this schema. A change bumps
 *     {@link MEMORY_DB_SCHEMA_VERSION}, and the pinned shape in
 *     tests/memory-db-schema.test.ts fails until it does.
 *   - Changes are additive (new tables, new columns with defaults), so an
 *     older TypeScript build still runs on a newer file after a rollback.
 *     That is also why the stamp never goes DOWN.
 *   - The Rust engine (app/engine/src/memdb.rs) carries the same number and
 *     only touches the file when `user_version` equals it. Anything else —
 *     an unstamped file, a newer schema — and the command runs on
 *     TypeScript instead, which migrates and stamps it.
 *
 * memory-index/<persona>.sqlite is NOT covered: it is a rebuildable cache
 * with its own `notes_schema_version` / `turn_schema_version` keys in `meta`.
 */

import type { Database } from "bun:sqlite";

/** Bump on ANY change to the tables or indexes below. */
export const MEMORY_DB_SCHEMA_VERSION = 3;

// ---- turns, durable facts, conversation resets (store.ts) ----

const STORE_SCHEMA = `
CREATE TABLE IF NOT EXISTS turns (
  id           INTEGER PRIMARY KEY AUTOINCREMENT,
  persona      TEXT NOT NULL,
  conversation TEXT NOT NULL,
  role         TEXT NOT NULL CHECK (role IN ('user','assistant')),
  text         TEXT NOT NULL,
  created_at   TEXT NOT NULL,
  -- 1 = indexable (default), 0 = QUARANTINED untrusted payload that must
  -- replay in history but never reach the search index. See Turn.embeddable.
  embeddable   INTEGER NOT NULL DEFAULT 1,
  -- Provenance tier for durable-fact extraction:
  -- 'principal' | 'self' | 'other' | 'unverified'. New assistant turns land
  -- 'unverified' (own unconfirmed voice); legacy rows default to 'principal'
  -- and the pre-provenance migration backfilled assistant rows to 'self'.
  source       TEXT NOT NULL DEFAULT 'principal',
  -- ORIGIN axis (how the turn was produced), orthogonal to the source
  -- TRUST axis: 'channel' | 'task' | 'notification' | 'internal'.
  -- Legacy rows default to 'channel'. See Turn.origin.
  origin       TEXT NOT NULL DEFAULT 'channel'
);
CREATE INDEX IF NOT EXISTS idx_turns_persona_conv_time
  ON turns (persona, conversation, created_at);
CREATE INDEX IF NOT EXISTS idx_turns_persona_time
  ON turns (persona, created_at);

CREATE TABLE IF NOT EXISTS capture_log (
  id           INTEGER PRIMARY KEY AUTOINCREMENT,
  persona      TEXT NOT NULL,
  conversation TEXT NOT NULL,
  tags         TEXT NOT NULL,
  created_at   TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_capture_persona_conv_time
  ON capture_log (persona, conversation, created_at);

-- Durable facts extracted at the eviction cliff. De-duplicated PER PERSONA
-- (not per conversation) by fact_norm (normalized text): every conversation
-- shares one persona-wide pool. confidence is the best seen, source is the
-- highest-trust asserter seen, last_seen_at tracks recency. The conversation
-- column is retained as origin provenance only — NOT part of key or read scope.
-- Read back per-turn with a plain SELECT — no LLM on the read path.
CREATE TABLE IF NOT EXISTS durable_facts (
  id             INTEGER PRIMARY KEY AUTOINCREMENT,
  persona        TEXT NOT NULL,
  conversation   TEXT NOT NULL,
  fact           TEXT NOT NULL,
  fact_norm      TEXT NOT NULL,
  confidence     REAL NOT NULL DEFAULT 0.5,
  -- Provenance tier: 'principal' | 'self' | 'other' | 'unverified'. Drives
  -- read-path weighting + decay and write-path retirement. Legacy rows →
  -- 'principal'. A fact promotes to a higher tier when re-asserted on a
  -- higher-trust turn (unverified → principal when the owner confirms it).
  source         TEXT NOT NULL DEFAULT 'principal',
  source_turn_id INTEGER,
  created_at     TEXT NOT NULL,
  last_seen_at   TEXT NOT NULL,
  UNIQUE (persona, fact_norm)
);
CREATE INDEX IF NOT EXISTS idx_durable_facts_rank
  ON durable_facts (persona, confidence DESC, last_seen_at DESC);

-- Per-conversation cursor for the durable-fact extractor: the highest
-- turns.id ever CLAIMED, so newly-evicted turns aren't re-claimed from the top
-- each pass. Monotonic — it only ever rises. Retrying a turn that failed after
-- the cursor passed it is driven by durable_fact_pending (below), NOT by
-- lowering this cursor, which is what keeps concurrent passes race-free.
CREATE TABLE IF NOT EXISTS durable_fact_cursor (
  persona                TEXT NOT NULL,
  conversation           TEXT NOT NULL,
  last_extracted_turn_id INTEGER NOT NULL DEFAULT 0,
  updated_at             TEXT NOT NULL,
  PRIMARY KEY (persona, conversation)
);

-- In-flight lease ledger for the durable-fact extractor (claim/commit/release).
-- A row means "turn_id has been CLAIMED but not yet committed". lease_expires_at
-- (epoch ms) is the crash-recovery deadline: once now >= it, the lease is stale
-- and the turn is re-claimable even though it sits below the cursor. On a
-- successful extraction the row is DELETED (commit); on a harness failure it is
-- released (lease set to 0 = immediately re-claimable). This per-turn state is
-- what makes extraction at-least-once under concurrency + failure: a turn is
-- never dropped just because the cursor advanced past it (Kai, PR #320).
-- lease_token: a per-claim ownership token (see claimEvictedTxn). Every
-- commit/release is gated on it, so a write from a pass that no longer holds
-- the lease — because deleteConversation wiped the row, or the lease expired and another
-- pass re-stamped it — is discarded instead of corrupting the store (Kai, #320).
CREATE TABLE IF NOT EXISTS durable_fact_pending (
  persona          TEXT NOT NULL,
  conversation     TEXT NOT NULL,
  turn_id          INTEGER NOT NULL,
  lease_expires_at INTEGER NOT NULL,
  lease_token      TEXT NOT NULL DEFAULT '',
  updated_at       TEXT NOT NULL,
  PRIMARY KEY (persona, conversation, turn_id)
);
CREATE INDEX IF NOT EXISTS idx_durable_fact_pending_conv
  ON durable_fact_pending (persona, conversation, turn_id);

-- Extraction REQUEST queue (issue #626). A row means "a turn in this
-- conversation persisted and wants an eviction-cliff extraction pass". It is
-- written by SHORT-LIVED processes (tick, ask) with a plain awaited INSERT —
-- they must never run the extraction's model call themselves, because their
-- teardown closes this DB under the fire-and-forget pass and the facts are
-- lost silently. The long-lived daemon drains this table: run the pass, then
-- delete the row (a failed pass keeps its row and is retried). Deduped by
-- PRIMARY KEY — N turns in one conversation collapse to one request.
CREATE TABLE IF NOT EXISTS durable_fact_extract_requests (
  persona      TEXT NOT NULL,
  conversation TEXT NOT NULL,
  requested_at TEXT NOT NULL,
  generation   INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (persona, conversation)
);

-- Live-context watermark for /reset. A row means "replay only turns with
-- id > reset_turn_id in this conversation's live history window". The turns
-- themselves are NEVER deleted — /reset draws a line, it does not destroy the
-- record, so retrieval, the turn index, and durable-fact extraction keep
-- seeing the full history. Monotonic: the watermark only ever
-- rises, so a reset can't un-hide turns an earlier reset already hid.
CREATE TABLE IF NOT EXISTS conversation_reset (
  persona       TEXT NOT NULL,
  conversation  TEXT NOT NULL,
  reset_turn_id INTEGER NOT NULL DEFAULT 0,
  updated_at    TEXT NOT NULL,
  PRIMARY KEY (persona, conversation)
);
`;

export function ensureStoreSchema(db: Database): void {
  db.exec(STORE_SCHEMA);
  db.exec(MESSAGE_LEDGER_SCHEMA);
  // Idempotent migration for DBs created before the embeddable column
  // existed: SCHEMA's CREATE TABLE IF NOT EXISTS leaves an old `turns`
  // table untouched, so add the column in place. Existing rows default to
  // 1 (indexable) — the pre-quarantine behaviour, which is correct since
  // nothing written before this column was ever a quarantined payload.
  const hasEmbeddable = (
    db.query("PRAGMA table_info(turns)").all() as Array<{ name: string }>
  ).some((c) => c.name === "embeddable");
  if (!hasEmbeddable) {
    db.exec(
      "ALTER TABLE turns ADD COLUMN embeddable INTEGER NOT NULL DEFAULT 1",
    );
  }
  // Idempotent migration: add turns.source (provenance tier). Existing user
  // turns were the principal and assistant turns were the persona itself, so
  // backfill assistant → 'self' and leave the rest at the 'principal' default.
  const hasTurnSource = (
    db.query("PRAGMA table_info(turns)").all() as Array<{ name: string }>
  ).some((c) => c.name === "source");
  if (!hasTurnSource) {
    db.exec(
      "ALTER TABLE turns ADD COLUMN source TEXT NOT NULL DEFAULT 'principal'",
    );
    db.exec("UPDATE turns SET source = 'self' WHERE role = 'assistant'");
  }
  // Idempotent migration: add turns.origin (origin axis — see Turn.origin).
  // Existing rows default to 'channel'. Two deterministic retro-tags are
  // applied, both keyed on markers the writers emit verbatim rather than on
  // any fuzzy guess:
  //   - notify.ts prefixes every persisted notification with
  //     "[notification] ", so an assistant row with that exact prefix is a
  //     notification and nothing else can be.
  //   - tick task wakes run in a conversation keyed "tick:<id>"; heartbeat
  //     and nightly run under "system:<...>".
  // Anything unmatched stays 'channel', which is the pre-column behaviour.
  const hasTurnOrigin = (
    db.query("PRAGMA table_info(turns)").all() as Array<{ name: string }>
  ).some((c) => c.name === "origin");
  if (!hasTurnOrigin) {
    db.exec(
      "ALTER TABLE turns ADD COLUMN origin TEXT NOT NULL DEFAULT 'channel'",
    );
    db.exec("UPDATE turns SET origin = 'task' WHERE conversation LIKE 'tick:%'");
    db.exec(
      "UPDATE turns SET origin = 'internal' WHERE conversation LIKE 'system:%'",
    );
    db.exec(
      "UPDATE turns SET origin = 'notification' " +
        "WHERE role = 'assistant' AND text LIKE '[notification] %'",
    );
  }
  // Migration: re-scope durable_facts from (persona, conversation) to
  // (persona) + add the `source` provenance column. Changing a UNIQUE
  // constraint needs a table rebuild in SQLite, so we detect the pre-PR shape
  // by the absent `source` column and rebuild in one transaction: collapse
  // duplicate (persona, fact_norm) rows keeping MAX(confidence) + latest
  // last_seen_at, stamp legacy rows 'principal' (they predate provenance), and
  // swap in the persona-wide unique + rank index. A fresh DB already got the
  // new shape from SCHEMA above, so `source` is present and this is skipped.
  const durableFactsExists = (
    db
      .query(
        "SELECT name FROM sqlite_master WHERE type='table' AND name='durable_facts'",
      )
      .all() as Array<{ name: string }>
  ).length > 0;
  const hasFactSource =
    durableFactsExists &&
    (
      db.query("PRAGMA table_info(durable_facts)").all() as Array<{
        name: string;
      }>
    ).some((c) => c.name === "source");
  if (durableFactsExists && !hasFactSource) {
    db.transaction(() => {
      db.exec(`
        CREATE TABLE durable_facts_new (
          id             INTEGER PRIMARY KEY AUTOINCREMENT,
          persona        TEXT NOT NULL,
          conversation   TEXT NOT NULL,
          fact           TEXT NOT NULL,
          fact_norm      TEXT NOT NULL,
          confidence     REAL NOT NULL DEFAULT 0.5,
          source         TEXT NOT NULL DEFAULT 'principal',
          source_turn_id INTEGER,
          created_at     TEXT NOT NULL,
          last_seen_at   TEXT NOT NULL,
          UNIQUE (persona, fact_norm)
        );
        INSERT INTO durable_facts_new
          (persona, conversation, fact, fact_norm, confidence, source,
           source_turn_id, created_at, last_seen_at)
        SELECT persona, MIN(conversation), MIN(fact), fact_norm,
               MAX(confidence), 'principal', MIN(source_turn_id),
               MIN(created_at), MAX(last_seen_at)
        FROM durable_facts
        GROUP BY persona, fact_norm;
        DROP TABLE durable_facts;
        ALTER TABLE durable_facts_new RENAME TO durable_facts;
        CREATE INDEX IF NOT EXISTS idx_durable_facts_rank
          ON durable_facts (persona, confidence DESC, last_seen_at DESC);
      `);
    })();
  }
  // Idempotent migration: add durable_fact_extract_requests.generation (the
  // monotonic CAS token) for DBs created by an earlier revision of the
  // #626 queue, whose CREATE TABLE had requested_at as the only version
  // marker. Existing rows start at generation 1 — they were enqueued
  // before the column existed, so no snapshot can hold a stale 0.
  const hasExtractGeneration = (
    db
      .query("PRAGMA table_info(durable_fact_extract_requests)")
      .all() as Array<{ name: string }>
  ).some((c) => c.name === "generation");
  if (!hasExtractGeneration) {
    db.exec(
      "ALTER TABLE durable_fact_extract_requests " +
        "ADD COLUMN generation INTEGER NOT NULL DEFAULT 1",
    );
  }
}

// ---- inbound message ledger (messageLedger.ts) ----

export const MESSAGE_LEDGER_SCHEMA = `
CREATE TABLE IF NOT EXISTS inbound_messages (
  persona          TEXT NOT NULL,
  sender           TEXT NOT NULL,
  message_id       TEXT NOT NULL,
  kind             TEXT NOT NULL,
  message_key      TEXT NOT NULL,
  conversation     TEXT NOT NULL,
  text_sha256      TEXT NOT NULL,
  text_len         INTEGER NOT NULL,
  attachment_path  TEXT,
  after_turn_id    INTEGER NOT NULL,
  received_at      TEXT NOT NULL,
  PRIMARY KEY (persona, sender, message_id, kind)
);
CREATE INDEX IF NOT EXISTS idx_inbound_messages_time
  ON inbound_messages (persona, received_at);

CREATE TABLE IF NOT EXISTS redaction_cleanup (
  persona      TEXT NOT NULL,
  kind         TEXT NOT NULL,
  ref          TEXT NOT NULL,
  created_at   TEXT NOT NULL,
  gen          INTEGER NOT NULL DEFAULT 1,
  PRIMARY KEY (persona, kind, ref)
);

CREATE TABLE IF NOT EXISTS deleted_messages (
  persona      TEXT NOT NULL,
  sender       TEXT NOT NULL,
  message_id   TEXT NOT NULL,
  deleted_at   TEXT NOT NULL,
  PRIMARY KEY (persona, sender, message_id)
);
`;

// ---- journal (journal.ts) ----

export const JOURNAL_SCHEMA = `
CREATE TABLE IF NOT EXISTS journal_entries (
  -- sha256(persona, date, content_norm), first 16 hex. Content-derived, so a
  -- re-ingest of the same markdown is free and an append is idempotent.
  id            TEXT PRIMARY KEY,
  persona       TEXT NOT NULL,
  date          TEXT NOT NULL,
  content       TEXT NOT NULL,
  -- De-dupe key: normalizeFact(content), the same normalizer the drawers and
  -- the durable-fact pool use. Two restatements differing only in whitespace,
  -- case or trailing punctuation collide here instead of both being stored.
  content_norm  TEXT NOT NULL,
  -- Comma-separated tag SET (e.g. 'decision,lesson'). A COLUMN, not a copy:
  -- this is the field whose absence made a two-tag capture write two rows.
  tags          TEXT NOT NULL DEFAULT '',
  source        TEXT NOT NULL DEFAULT 'self',
  conversation  TEXT,
  created_at    TEXT NOT NULL,
  UNIQUE (persona, date, content_norm)
);
CREATE INDEX IF NOT EXISTS idx_journal_entries_day
  ON journal_entries (persona, date, created_at);
CREATE INDEX IF NOT EXISTS idx_journal_entries_tagged
  ON journal_entries (persona, date, tags);

-- One row per day that has been RENDERED to markdown and verified.
--
-- The rows are the write path; the markdown is a derived artefact the nightly
-- produces once the day is closed. This table is the handshake between them,
-- and it exists so that pruning a day's rows is conditional on evidence that
-- the artefact actually landed — not on the clock. fingerprint is a hash of
-- the markdown as READ BACK FROM DISK, so a truncated write, a full disk or a
-- read-only mount leaves the day unverified and its rows intact.
CREATE TABLE IF NOT EXISTS journal_days (
  persona     TEXT NOT NULL,
  date        TEXT NOT NULL,
  rendered_at TEXT NOT NULL,
  fingerprint TEXT NOT NULL,
  entry_count INTEGER NOT NULL,
  -- NULL until the rows are dropped. Set on the NEXT successful nightly after
  -- the render verified, so there is always at least one full day where the
  -- content exists in both places.
  pruned_at   TEXT,
  PRIMARY KEY (persona, date)
);
`;

export function ensureJournalSchema(db: Database): void {
  db.exec(JOURNAL_SCHEMA);
}

// ---- drawers (drawers.ts) ----

export const DRAWER_SCHEMA = `
CREATE TABLE IF NOT EXISTS drawer_entries (
  id                 TEXT PRIMARY KEY,
  persona            TEXT NOT NULL,
  kind               TEXT NOT NULL,
  content            TEXT NOT NULL,
  -- De-dupe key: normalizeFact(content). Two restatements that differ only in
  -- whitespace, case or trailing punctuation collide here instead of both
  -- being filed. Same normalizer the durable-fact pool uses.
  content_norm       TEXT NOT NULL,
  weight             REAL NOT NULL DEFAULT 1,
  status             TEXT NOT NULL DEFAULT 'active',
  supersedes         TEXT,
  source             TEXT NOT NULL DEFAULT 'self',
  origin             TEXT,
  asserted_at        TEXT NOT NULL,
  last_reaffirmed_at TEXT NOT NULL,
  UNIQUE (persona, kind, content_norm)
);
CREATE INDEX IF NOT EXISTS idx_drawer_entries_rank
  ON drawer_entries (persona, kind, status, last_reaffirmed_at DESC);
CREATE INDEX IF NOT EXISTS idx_drawer_entries_supersedes
  ON drawer_entries (persona, supersedes);
-- Nightly commitment review cursor (#767): when each commitment was last put
-- in front of the review stage, so the walk moves on instead of re-reading
-- the same oldest rows every night. Its own table: drawer_entries is untouched.
CREATE TABLE IF NOT EXISTS commitment_reviews (
  persona     TEXT NOT NULL,
  id          TEXT NOT NULL,
  reviewed_at TEXT NOT NULL,
  PRIMARY KEY (persona, id)
);
`;

export function ensureDrawerSchema(db: Database): void {
  db.exec(DRAWER_SCHEMA);
}

// ---- drawer sync + hold state (drawerSync.ts) ----

/**
 * Content hashes of the markdown files last ingested, so an unchanged drawer
 * costs one read and one hash instead of a full parse-and-upsert pass.
 *
 * Deliberately hashes CONTENT rather than trusting mtime+size: the drawers are
 * appended to by the heartbeat and rewritten wholesale by the nightly
 * compaction stage, and a rewrite that lands in the same millisecond at the
 * same length is exactly the case where a skipped sync would strand the rows
 * on stale text with nothing to signal it.
 */
const DRAWER_SYNC_SCHEMA = `
CREATE TABLE IF NOT EXISTS drawer_sync_state (
  persona     TEXT NOT NULL,
  path        TEXT NOT NULL,
  content_sha TEXT NOT NULL,
  synced_at   TEXT NOT NULL,
  PRIMARY KEY (persona, path)
);

CREATE TABLE IF NOT EXISTS drawer_hold_state (
  persona       TEXT NOT NULL,
  path          TEXT NOT NULL,
  reason        TEXT NOT NULL,
  first_held_at TEXT NOT NULL,
  PRIMARY KEY (persona, path)
);
`;

export function ensureDrawerSyncSchema(db: Database): void {
  db.exec(DRAWER_SYNC_SCHEMA);
}

// ---- scheduled tasks (lib/tasks.ts) ----

const TASK_SCHEMA = `
CREATE TABLE IF NOT EXISTS tasks (
  id              INTEGER PRIMARY KEY AUTOINCREMENT,
  persona         TEXT NOT NULL,
  description     TEXT NOT NULL,
  schedule        TEXT NOT NULL,
  prompt          TEXT NOT NULL,
  created_at      TEXT NOT NULL,
  last_run_at     TEXT,
  next_run_at     TEXT NOT NULL,
  run_count       INTEGER NOT NULL DEFAULT 0,
  next_review_at  TEXT NOT NULL,
  review_count    INTEGER NOT NULL DEFAULT 0,
  active          INTEGER NOT NULL DEFAULT 1,
  one_off         INTEGER NOT NULL DEFAULT 0,
  expires_at      TEXT,
  max_runs        INTEGER,
  silent          INTEGER NOT NULL DEFAULT 0,
  created_by      TEXT NOT NULL DEFAULT '',
  command         TEXT,
  command_secrets TEXT NOT NULL DEFAULT '[]',
  claim           TEXT,
  trusted         INTEGER NOT NULL DEFAULT 0,
  deliver_to      TEXT
);

CREATE TABLE IF NOT EXISTS task_runs (
  id              INTEGER PRIMARY KEY AUTOINCREMENT,
  task_id         INTEGER NOT NULL REFERENCES tasks(id),
  fired_at        TEXT NOT NULL,
  status          TEXT NOT NULL DEFAULT 'ok',
  exit_code       INTEGER NOT NULL DEFAULT 0,
  output_excerpt  TEXT NOT NULL DEFAULT '',
  delivered       INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_tasks_persona_active_next
  ON tasks (persona, active, next_run_at);
CREATE INDEX IF NOT EXISTS idx_tasks_active_next
  ON tasks (active, next_run_at);
CREATE INDEX IF NOT EXISTS idx_task_runs_task_id
  ON task_runs (task_id);
`;

// Migration: add new columns if they don't exist.
const TASK_MIGRATIONS: string[] = [
  // v1 → v2: one-off + expiry + audit columns
  `ALTER TABLE tasks ADD COLUMN one_off INTEGER NOT NULL DEFAULT 0`,
  `ALTER TABLE tasks ADD COLUMN expires_at TEXT`,
  `ALTER TABLE tasks ADD COLUMN max_runs INTEGER`,
  `ALTER TABLE tasks ADD COLUMN silent INTEGER NOT NULL DEFAULT 0`,
  `ALTER TABLE tasks ADD COLUMN created_by TEXT NOT NULL DEFAULT ''`,
  // v2 -> v3: command-backed tasks that do not wake an LLM harness
  `ALTER TABLE tasks ADD COLUMN command TEXT`,
  // v3 -> v4: least-privilege env for command-backed tasks
  `ALTER TABLE tasks ADD COLUMN command_secrets TEXT NOT NULL DEFAULT '[]'`,
  // v4 -> v5 (issue #631): dispatch claim for claim-then-dispatch tick —
  // JSON {claimed_at, host, pid}. Set under the tick lock during selection,
  // cleared by the runner that owns the run. A stale row (pid dead) is
  // reclaimed by the next tick; it is the only thing stopping a second
  // tick from double-firing a one-off once the tick lock stops covering
  // the run itself.
  `ALTER TABLE tasks ADD COLUMN claim TEXT`,
  // v5 -> v6 (schema stamp 2): owner-trusted agent tasks. 1 = the wake runs
  // as a TRUSTED turn (no threat judge, no sandbox). Only a trusted turn or
  // the owner's own CLI can set it; see cli/task.ts#trustedAddRefusal.
  `ALTER TABLE tasks ADD COLUMN trusted INTEGER NOT NULL DEFAULT 0`,
  // v6 -> v7 (schema stamp 3): a task bound to a PhantomChat group posts its
  // fire's final text there (see lib/tasks.ts#Task.deliverTo, cli/tick.ts).
  // Holds the conversation key, `phantomchat:group:<groupId>`; NULL = the
  // classic silent fire.
  `ALTER TABLE tasks ADD COLUMN deliver_to TEXT`,
];

/**
 * True only for SQLite's "duplicate column name: X" — the benign signal that
 * an ADD COLUMN migration already ran. Matched on the message because
 * bun:sqlite doesn't expose a stable structured code for it. Any other error
 * (disk full, locked DB, etc.) returns false so the caller rethrows it.
 */
function isDuplicateColumnError(e: unknown): boolean {
  const msg = e instanceof Error ? e.message : String(e);
  return /duplicate column name/i.test(msg);
}

export function ensureTaskSchema(db: Database): void {
  db.exec(TASK_SCHEMA);
  // Run all migrations idempotently. The ONLY benign error is "the column
  // already exists" (an already-current DB); anything else is a real failure
  // and is rethrown, or the schema would be left silently half-migrated.
  for (const sql of TASK_MIGRATIONS) {
    try {
      db.exec(sql);
    } catch (e) {
      if (isDuplicateColumnError(e)) continue;
      throw e;
    }
  }
}

/** The `user_version` stamped on `db`; 0 for a file no build has stamped. */
export function memoryDbSchemaVersion(db: Database): number {
  const row = db.query("PRAGMA user_version").get() as
    | { user_version: number }
    | null;
  return row?.user_version ?? 0;
}

/**
 * Create and migrate every memory.sqlite table, then stamp the version.
 *
 * Every opener of the file calls this, whichever store it wants: the version
 * describes the WHOLE file, so it may only be stamped once the whole file is
 * current. A stamped file costs one PRAGMA read. Never lowers the stamp: a
 * file a newer build has stamped stays stamped, so the Rust engine of that
 * build still trusts it.
 */
export function ensureMemoryDbSchema(db: Database): void {
  // Stamped at (or past) this version means every statement below already
  // ran, in one transaction with the stamp, so a current file costs one read
  // and never takes the write lock. A newer stamp is a superset (changes are
  // additive), so it is current enough for this build.
  if (memoryDbSchemaVersion(db) >= MEMORY_DB_SCHEMA_VERSION) return;
  // ONE write transaction: a fresh file is dozens of DDL statements, and in
  // autocommit each one is its own commit (opening a fresh store took twice
  // as long). IMMEDIATE takes the write lock up front, so two processes
  // opening the same new file queue on busy_timeout instead of deadlocking
  // on a read-to-write upgrade; it also means no reader ever sees the stamp
  // without the tables it describes.
  db.transaction(() => {
    ensureStoreSchema(db);
    ensureJournalSchema(db);
    ensureDrawerSchema(db);
    ensureDrawerSyncSchema(db);
    ensureTaskSchema(db);
    if (memoryDbSchemaVersion(db) < MEMORY_DB_SCHEMA_VERSION) {
      db.exec(`PRAGMA user_version = ${MEMORY_DB_SCHEMA_VERSION}`);
    }
  }).immediate();
}
