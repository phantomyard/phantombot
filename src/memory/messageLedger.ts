/**
 * Inbound message ledger — lets a sender's "delete for everyone" reach the
 * bot's memory.
 *
 * THE PROBLEM
 * -----------
 * A chat app can delete a message on every device. The PhantomChat app does
 * this with a gift-wrapped `delete-notification` that names the deleted
 * message ids. Until now phantombot dropped that notification: the message
 * text stayed in the `turns` table, in the turn search index and in the
 * durable-fact pool, and an attachment stayed in the inbox. A secret pasted by
 * mistake (a token, a password) stayed in memory for good.
 *
 * THE MECHANISM
 * -------------
 * The ledger maps a message id to WHERE the message landed, never to WHAT it
 * said. For each inbound message it keeps:
 *
 *   - the sender (only the sender can delete a message),
 *   - the conversation key the turn persists under,
 *   - the SHA-256 and the UTF-16 length of the exact text block that went into
 *     the turn (the message text, plus the `[attached: …]` line for a file),
 *   - the inbox path of an attachment, if any,
 *   - the newest turn id of the conversation when the row was written
 *     (`after_turn_id`): the message can only be in a LATER turn,
 *   - the arrival time (for retention only).
 *
 * A message can land in a turn in two RENDITIONS, each its own row (`kind`):
 *
 *   - `turn`: the message's own text block at the end of the turn it woke;
 *   - `context`: its one-line catch-up form (`Label: text`, sanitised) in the
 *     preamble of a later group turn, when the bot stayed quiet on it.
 *
 * Keeping a hash, not the text, means the ledger is not a second copy of every
 * message. On a delete, `redactInboundMessage` scans the user turns of that
 * conversation written after the message arrived and, for each rendition, replaces the
 * FIRST whole-line block whose hash matches in the FIRST turn that holds one.
 * A block must start at the start of a line and end at the end of a line: a
 * short message ("ok") never matches inside a longer line, and a later turn
 * that happens to repeat the same line is left alone. It also drops the
 * durable facts extracted from a redacted turn and writes a tombstone, so a
 * delete that lands while the turn is still queued or running can be applied
 * once the turn persists (see `isInboundMessageDeleted` and the server's
 * post-turn re-check).
 *
 * The work outside this database (the turn index row and its embedding, the
 * inbox file) is recorded in `redaction_cleanup` IN THE SAME TRANSACTION that
 * redacts the turn and drops the ledger rows. The caller removes a cleanup row
 * only once that work succeeded, so a transient index or file failure is
 * retried (`listRedactionCleanup`) rather than lost with the ledger rows.
 *
 * Retention: ledger rows older than LEDGER_RETENTION_DAYS and tombstones older
 * than TOMBSTONE_RETENTION_DAYS are pruned on write. A delete for an older
 * message finds no ledger row and is a no-op, which is logged.
 */

import type { Database } from "bun:sqlite";

/** Ledger rows live this long. A delete for an older message is a no-op. */
export const LEDGER_RETENTION_DAYS = 90;
/** Tombstones only need to outlive a queued or running turn. */
export const TOMBSTONE_RETENTION_DAYS = 7;
/** Upper bound on the user turns scanned per delete. */
const MAX_TURNS_SCANNED = 500;
/** A turn text longer than this is not scanned (a pathological row). */
const MAX_TURN_CHARS_SCANNED = 2_000_000;
/** What a deleted message block reads as afterwards. */
export const DELETED_PLACEHOLDER = "[message deleted by the sender]";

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

export interface RecordInboundMessageInput {
  persona: string;
  /** Lowercased channel sender id. Only this sender may delete the message. */
  sender: string;
  /** Every id the message is known by (app id, rumor id, absorbed ids). */
  messageIds: string[];
  /** The turn conversation key, e.g. `phantomchat:<hex>`. */
  conversation: string;
  /** The exact text block that goes into the user turn. */
  text: string;
  /**
   * Which rendition `text` is: the message's own block in the turn it woke
   * (`turn`, the default) or its catch-up line in a later turn (`context`).
   */
  kind?: LedgerKind;
  attachmentPath?: string;
  receivedAt?: Date;
}

/** The two forms one message can take inside a persisted user turn. */
export type LedgerKind = "turn" | "context";

export interface RedactInboundMessageInput {
  persona: string;
  sender: string;
  messageId: string;
  deletedAt?: Date;
}

export interface RedactInboundMessageResult {
  /** A ledger row existed for this sender + id. */
  known: boolean;
  /** Conversation the message landed in (when known). */
  conversation?: string;
  /** Turn ids whose text changed. Empty when the turn has not persisted yet. */
  turnIds: number[];
  /** Durable facts dropped because they came from a redacted turn. */
  factsDropped: number;
  /** Inbox file to remove (the caller deletes it; the store does no file I/O). */
  attachmentPath?: string;
}

/** Hex SHA-256 of a string's UTF-8 bytes. */
export function sha256Hex(text: string): string {
  return new Bun.CryptoHasher("sha256").update(text).digest("hex");
}

function cleanIds(ids: string[]): string[] {
  const out = new Set<string>();
  for (const id of ids) {
    if (typeof id !== "string") continue;
    const t = id.trim();
    if (t.length > 0 && t.length <= 256) out.add(t);
  }
  return [...out];
}

/**
 * One key per message, the same for every id it is known by and for each
 * rendition: a hash of its sorted ids. A redaction removes the rows of the
 * redacted message only, never another message with the same text.
 */
function messageKeyOf(ids: string[]): string {
  return sha256Hex([...ids].sort().join("\n"));
}

export function recordInboundMessage(
  db: Database,
  input: RecordInboundMessageInput,
): void {
  const ids = cleanIds(input.messageIds);
  if (ids.length === 0 || input.text.length === 0) return;
  const now = input.receivedAt ?? new Date();
  const sha = sha256Hex(input.text);
  const kind: LedgerKind = input.kind ?? "turn";
  const key = messageKeyOf(ids);
  const insert = db.prepare(
    `INSERT INTO inbound_messages
       (persona, sender, message_id, kind, message_key, conversation, text_sha256, text_len,
        attachment_path, after_turn_id, received_at)
     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
     ON CONFLICT (persona, sender, message_id, kind) DO UPDATE SET
       message_key     = excluded.message_key,
       conversation    = excluded.conversation,
       text_sha256     = excluded.text_sha256,
       text_len        = excluded.text_len,
       attachment_path = excluded.attachment_path,
       after_turn_id   = excluded.after_turn_id,
       received_at     = excluded.received_at`,
  );
  // The message is not in any turn that exists now: it can only land in a
  // later one. A turn id, not a clock: two equal messages sent a second
  // apart must each find their own turn.
  const newestTurn = db.prepare(
    "SELECT COALESCE(MAX(id), 0) AS id FROM turns WHERE persona = ? AND conversation = ?",
  );
  const prune = db.prepare(
    "DELETE FROM inbound_messages WHERE persona = ? AND received_at < ?",
  );
  db.transaction(() => {
    const after = (newestTurn.get(input.persona, input.conversation) as { id: number }).id;
    for (const id of ids) {
      insert.run(
        input.persona,
        input.sender.toLowerCase(),
        id,
        kind,
        key,
        input.conversation,
        sha,
        input.text.length,
        input.attachmentPath ?? null,
        after,
        now.toISOString(),
      );
    }
    prune.run(
      input.persona,
      new Date(now.getTime() - LEDGER_RETENTION_DAYS * 86_400_000).toISOString(),
    );
  }).immediate();
}

/**
 * Find every WHOLE-LINE [start, end) range in `text` whose content hashes to
 * `sha` and is `len` UTF-16 units long: the range starts at the start of the
 * text or right after a newline, and ends at the end of the text or right
 * before a newline. Ranges do not overlap. Only line starts are hashed, so the
 * cost is one hash per line; bounded by MAX_TURN_CHARS_SCANNED.
 */
export function findHashedBlocks(
  text: string,
  sha: string,
  len: number,
): Array<[number, number]> {
  const out: Array<[number, number]> = [];
  if (len <= 0 || len > text.length || text.length > MAX_TURN_CHARS_SCANNED) {
    return out;
  }
  let i = 0;
  while (i + len <= text.length) {
    const e = i + len;
    if (
      (e === text.length || text[e] === "\n") &&
      sha256Hex(text.slice(i, e)) === sha
    ) {
      out.push([i, e]);
      i = e;
    }
    const nl = text.indexOf("\n", i);
    if (nl === -1) break;
    i = nl + 1;
  }
  return out;
}

export function redactInboundMessage(
  db: Database,
  input: RedactInboundMessageInput,
): RedactInboundMessageResult {
  const sender = input.sender.toLowerCase();
  const now = input.deletedAt ?? new Date();
  return db.transaction((): RedactInboundMessageResult => {
    // Tombstone first, whatever happens: a delete that arrives before the turn
    // persists must still be honoured once it does.
    db.prepare(
      `INSERT INTO deleted_messages (persona, sender, message_id, deleted_at)
       VALUES (?, ?, ?, ?)
       ON CONFLICT (persona, sender, message_id) DO UPDATE SET deleted_at = excluded.deleted_at`,
    ).run(input.persona, sender, input.messageId, now.toISOString());
    db.prepare("DELETE FROM deleted_messages WHERE persona = ? AND deleted_at < ?").run(
      input.persona,
      new Date(now.getTime() - TOMBSTONE_RETENTION_DAYS * 86_400_000).toISOString(),
    );

    const rows = db
      .query(
        `SELECT kind, message_key AS key, conversation, text_sha256 AS sha, text_len AS len,
                attachment_path AS att, after_turn_id AS after
           FROM inbound_messages WHERE persona = ? AND sender = ? AND message_id = ?
          ORDER BY kind ASC`,
      )
      .all(input.persona, sender, input.messageId) as Array<{
      kind: LedgerKind;
      key: string;
      conversation: string;
      sha: string;
      len: number;
      att: string | null;
      after: number;
    }>;
    if (rows.length === 0) return { known: false, turnIds: [], factsDropped: 0 };

    const scan = db.prepare(
      `SELECT id, text FROM turns
        WHERE persona = ? AND conversation = ? AND role = 'user' AND id > ?
        ORDER BY id ASC LIMIT ?`,
    );
    const update = db.prepare("UPDATE turns SET text = ? WHERE id = ?");
    const dropRows = db.prepare(
      `DELETE FROM inbound_messages
        WHERE persona = ? AND sender = ? AND message_key = ? AND kind = ?`,
    );
    const turnIds: number[] = [];
    for (const row of rows) {
      // One message lands once per rendition: redact the first whole-line
      // block in the first turn after its arrival that holds one.
      const turns = scan.all(
        input.persona,
        row.conversation,
        row.after,
        MAX_TURNS_SCANNED,
      ) as Array<{ id: number; text: string }>;
      for (const t of turns) {
        const [block] = findHashedBlocks(t.text, row.sha, row.len);
        if (!block) continue;
        update.run(
          t.text.slice(0, block[0]) + DELETED_PLACEHOLDER + t.text.slice(block[1]),
          t.id,
        );
        if (!turnIds.includes(t.id)) turnIds.push(t.id);
        // This rendition is gone, so its rows (every id of this message) go
        // too. An unmatched rendition keeps its rows: the turn may still be
        // queued or running, and the post-turn re-check needs the hash.
        dropRows.run(input.persona, sender, row.key, row.kind);
        break;
      }
    }

    let factsDropped = 0;
    if (turnIds.length > 0) {
      const marks = turnIds.map(() => "?").join(",");
      factsDropped = db
        .prepare(
          `DELETE FROM durable_facts WHERE persona = ? AND source_turn_id IN (${marks})`,
        )
        .run(input.persona, ...turnIds).changes;
    }

    const att = rows.find((r) => r.att)?.att;
    // The index row and the inbox file are cleaned outside this transaction:
    // record that work here, atomically with the redaction, so it survives a
    // failure after the ledger rows are gone. A row already owed is bumped to a
    // new generation: a drain that read the older one must not clear it.
    const pending = db.prepare(
      `INSERT INTO redaction_cleanup (persona, kind, ref, created_at, gen)
       VALUES (?, ?, ?, ?, 1)
       ON CONFLICT (persona, kind, ref) DO UPDATE SET gen = gen + 1`,
    );
    for (const id of turnIds) pending.run(input.persona, "index", String(id), now.toISOString());
    if (att) pending.run(input.persona, "file", att, now.toISOString());
    return {
      known: true,
      conversation: rows[0]!.conversation,
      turnIds,
      factsDropped,
      ...(att ? { attachmentPath: att } : {}),
    };
  }).immediate();
}

export function isInboundMessageDeleted(
  db: Database,
  persona: string,
  sender: string,
  messageIds: string[],
): string | undefined {
  const stmt = db.prepare(
    "SELECT 1 FROM deleted_messages WHERE persona = ? AND sender = ? AND message_id = ?",
  );
  for (const id of cleanIds(messageIds)) {
    if (stmt.get(persona, sender.toLowerCase(), id)) return id;
  }
  return undefined;
}

/** Cleanup still owed after a redaction: index rows to rewrite, files to remove. */
export interface RedactionCleanup {
  turnIds: number[];
  files: string[];
}

/**
 * The generation each owed row was read at. A redaction of an already-owed
 * turn bumps it, so clearing with the generation a drain processed leaves
 * newer work in place.
 */
export interface RedactionCleanupGen {
  turns: Record<number, number>;
  files: Record<string, number>;
}

export function listRedactionCleanup(
  db: Database,
  persona: string,
): RedactionCleanup & { gen: RedactionCleanupGen } {
  const rows = db
    .query(
      "SELECT kind, ref, gen FROM redaction_cleanup WHERE persona = ? ORDER BY created_at, ref",
    )
    .all(persona) as Array<{ kind: string; ref: string; gen: number }>;
  const out: RedactionCleanup & { gen: RedactionCleanupGen } = {
    turnIds: [],
    files: [],
    gen: { turns: {}, files: {} },
  };
  for (const r of rows) {
    if (r.kind === "index") {
      const id = Number(r.ref);
      if (Number.isInteger(id)) {
        out.turnIds.push(id);
        out.gen.turns[id] = r.gen;
      }
    } else if (r.kind === "file") {
      out.files.push(r.ref);
      out.gen.files[r.ref] = r.gen;
    }
  }
  return out;
}

/**
 * Remove done cleanup rows. With `gen`, a row is removed only if it is still
 * at the generation that was processed; a row a later redaction bumped stays.
 */
export function clearRedactionCleanup(
  db: Database,
  persona: string,
  done: Partial<RedactionCleanup>,
  gen?: Partial<RedactionCleanupGen>,
): void {
  const del = db.prepare("DELETE FROM redaction_cleanup WHERE persona = ? AND kind = ? AND ref = ?");
  const delAt = db.prepare(
    "DELETE FROM redaction_cleanup WHERE persona = ? AND kind = ? AND ref = ? AND gen = ?",
  );
  db.transaction(() => {
    for (const id of done.turnIds ?? []) {
      const g = gen?.turns?.[id];
      if (g === undefined) del.run(persona, "index", String(id));
      else delAt.run(persona, "index", String(id), g);
    }
    for (const f of done.files ?? []) {
      const g = gen?.files?.[f];
      if (g === undefined) del.run(persona, "file", f);
      else delAt.run(persona, "file", f, g);
    }
  }).immediate();
}
