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
 *   - the arrival time.
 *
 * Keeping a hash, not the text, means the ledger is not a second copy of every
 * message. On a delete, `redactInboundMessage` scans the user turns of that
 * conversation from the arrival time on, finds the block whose hash matches
 * (one turn can hold several messages), and replaces it with a placeholder.
 * It also drops the durable facts extracted from a redacted turn and writes a
 * tombstone, so a delete that lands while the turn is still queued or running
 * can be applied once the turn persists (see `isInboundMessageDeleted` and the
 * server's post-turn re-check).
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
/** How far before the arrival time a matching turn may be stamped. */
const MATCH_SLACK_MS = 5 * 60_000;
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
  conversation     TEXT NOT NULL,
  text_sha256      TEXT NOT NULL,
  text_len         INTEGER NOT NULL,
  attachment_path  TEXT,
  received_at      TEXT NOT NULL,
  PRIMARY KEY (persona, sender, message_id)
);
CREATE INDEX IF NOT EXISTS idx_inbound_messages_time
  ON inbound_messages (persona, received_at);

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
  attachmentPath?: string;
  receivedAt?: Date;
}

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

export function recordInboundMessage(
  db: Database,
  input: RecordInboundMessageInput,
): void {
  const ids = cleanIds(input.messageIds);
  if (ids.length === 0 || input.text.length === 0) return;
  const now = input.receivedAt ?? new Date();
  const sha = sha256Hex(input.text);
  const insert = db.prepare(
    `INSERT INTO inbound_messages
       (persona, sender, message_id, conversation, text_sha256, text_len, attachment_path, received_at)
     VALUES (?, ?, ?, ?, ?, ?, ?, ?)
     ON CONFLICT (persona, sender, message_id) DO UPDATE SET
       conversation    = excluded.conversation,
       text_sha256     = excluded.text_sha256,
       text_len        = excluded.text_len,
       attachment_path = excluded.attachment_path,
       received_at     = excluded.received_at`,
  );
  const prune = db.prepare(
    "DELETE FROM inbound_messages WHERE persona = ? AND received_at < ?",
  );
  db.transaction(() => {
    for (const id of ids) {
      insert.run(
        input.persona,
        input.sender.toLowerCase(),
        id,
        input.conversation,
        sha,
        input.text.length,
        input.attachmentPath ?? null,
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
 * Find every [start, end) range in `text` whose content hashes to `sha` and is
 * `len` UTF-16 units long. Ranges do not overlap. O(n) hashes of `len` units;
 * fine for chat-sized turns, bounded by MAX_TURN_CHARS_SCANNED.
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
  for (let i = 0; i + len <= text.length; ) {
    if (sha256Hex(text.slice(i, i + len)) === sha) {
      out.push([i, i + len]);
      i += len;
    } else {
      i += 1;
    }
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

    const row = db
      .query(
        `SELECT conversation, text_sha256 AS sha, text_len AS len, attachment_path AS att, received_at AS at
           FROM inbound_messages WHERE persona = ? AND sender = ? AND message_id = ?`,
      )
      .get(input.persona, sender, input.messageId) as
      | { conversation: string; sha: string; len: number; att: string | null; at: string }
      | null;
    if (!row) return { known: false, turnIds: [], factsDropped: 0 };

    const since = new Date(Date.parse(row.at) - MATCH_SLACK_MS).toISOString();
    const turns = db
      .query(
        `SELECT id, text FROM turns
          WHERE persona = ? AND conversation = ? AND role = 'user' AND created_at >= ?
          ORDER BY id ASC LIMIT ?`,
      )
      .all(input.persona, row.conversation, since, MAX_TURNS_SCANNED) as Array<{
      id: number;
      text: string;
    }>;

    const update = db.prepare("UPDATE turns SET text = ? WHERE id = ?");
    const turnIds: number[] = [];
    for (const t of turns) {
      const blocks = findHashedBlocks(t.text, row.sha, row.len);
      if (blocks.length === 0) continue;
      let next = "";
      let cursor = 0;
      for (const [s, e] of blocks) {
        next += t.text.slice(cursor, s) + DELETED_PLACEHOLDER;
        cursor = e;
      }
      next += t.text.slice(cursor);
      update.run(next, t.id);
      turnIds.push(t.id);
    }

    let factsDropped = 0;
    if (turnIds.length > 0) {
      const marks = turnIds.map(() => "?").join(",");
      factsDropped = db
        .prepare(
          `DELETE FROM durable_facts WHERE persona = ? AND source_turn_id IN (${marks})`,
        )
        .run(input.persona, ...turnIds).changes;
      // Every id that pointed at this message (app id, rumor id) goes, so
      // the ledger row is gone once the text is. Unmatched rows stay: the
      // turn may still be queued, and the post-turn re-check needs the hash.
      db.prepare(
        `DELETE FROM inbound_messages
          WHERE persona = ? AND sender = ? AND text_sha256 = ? AND conversation = ?`,
      ).run(input.persona, sender, row.sha, row.conversation);
    }

    return {
      known: true,
      conversation: row.conversation,
      turnIds,
      factsDropped,
      ...(row.att ? { attachmentPath: row.att } : {}),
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
