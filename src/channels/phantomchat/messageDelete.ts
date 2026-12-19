/**
 * Apply a sender's "delete for everyone" to the bot's memory.
 *
 * The PhantomChat app's "Also delete for <peer>" sends a gift-wrapped
 * `delete-notification` naming the sender's own message ids. The channel turns
 * it into a text-less ChannelMessage with `deletion` set (channel.ts), and the
 * server calls `purgeDeletedMessages` for it. For each id this:
 *
 *   1. redacts the message block in its user turn(s) and drops durable facts
 *      taken from them (MemoryStore.redactInboundMessage, which also writes a
 *      tombstone so a still-queued turn is caught later, and records the
 *      cleanup below in the same transaction);
 *   2. rewrites the turn search index row and drops its embedding
 *      (MemoryIndex.redactTurn);
 *   3. removes the inbox file of an attachment, but only inside the inbox root.
 *
 * Steps 2 and 3 are cleared from the cleanup record only once they succeed,
 * so a transient failure is retried (`drainRedactionCleanup`). Drains for one
 * persona run one at a time, each reading the turns fresh, and clear a record
 * only at the generation they read, so an overlapping delete of another line
 * in the same turn can neither be overwritten by stale text nor lose its
 * retry record.
 *
 * It never logs message text, and it never throws back into the listener.
 */

import { rm } from "node:fs/promises";
import { join, resolve, sep } from "node:path";

import { memoryIndexPath, xdgDataHome } from "../../config.ts";
import { log } from "../../lib/logger.ts";
import { MemoryIndex } from "../../lib/memoryIndex.ts";
import type { MemoryStore, Turn } from "../../memory/store.ts";

export interface PurgeDeletedMessagesInput {
  memory: Pick<
    MemoryStore,
    "redactInboundMessage" | "listRedactionCleanup" | "clearRedactionCleanup"
  >;
  persona: string;
  /** Proven sender id (lowercase hex). Only their own messages match. */
  sender: string;
  messageIds: string[];
  /** Test seam: rewrite the index rows of redacted turns. */
  redactIndex?: (persona: string, turns: Turn[]) => Promise<void>;
  /** Test seam: remove one inbox file. */
  removeFile?: (path: string) => Promise<void>;
  /** Test seam: the inbox root that attachment removal is confined to. */
  inboxRoot?: string;
}

export interface PurgeDeletedMessagesResult {
  /** Ids with a ledger row for this sender. */
  known: number;
  /** Turns whose text changed. */
  turnsRedacted: number;
  factsDropped: number;
  filesRemoved: number;
  /** Index rows / files whose cleanup failed and is kept for a retry. */
  cleanupPending: number;
}

/** The inbox root every channel saves attachments under. */
export function inboxRoot(): string {
  return join(xdgDataHome(), "phantombot", "inbox");
}

async function defaultRedactIndex(persona: string, turns: Turn[]): Promise<void> {
  const ix = await MemoryIndex.open(memoryIndexPath(persona));
  try {
    for (const t of turns) ix.redactTurn(t);
  } finally {
    ix.close();
  }
}

/** True when `path` is strictly inside `root` (no traversal, not the root). */
export function isInside(root: string, path: string): boolean {
  const r = resolve(root);
  const p = resolve(path);
  return p.startsWith(r + sep);
}

export type DrainRedactionCleanupInput = Pick<
  PurgeDeletedMessagesInput,
  "memory" | "persona" | "redactIndex" | "removeFile" | "inboxRoot"
>;

/** Tail of each persona's drain chain: drains run strictly one after another. */
const drainChains = new Map<string, Promise<unknown>>();

/**
 * Do the cleanup redactions still owe: rewrite the index rows of redacted
 * turns (dropping their embeddings) and remove inbox files. Each item is
 * cleared only after it succeeded, so a transient failure (a locked index, a
 * busy file) is retried by the next call — every delete, and server start.
 * A file outside the inbox root is never touched; its record is cleared.
 */
export function drainRedactionCleanup(
  input: DrainRedactionCleanupInput,
): Promise<{ filesRemoved: number; pending: number }> {
  const prev = drainChains.get(input.persona) ?? Promise.resolve();
  const run = prev.catch(() => {}).then(() => drainOnce(input));
  const tail = run.catch(() => {});
  drainChains.set(input.persona, tail);
  void tail.then(() => {
    if (drainChains.get(input.persona) === tail) drainChains.delete(input.persona);
  });
  return run;
}

async function drainOnce(
  input: DrainRedactionCleanupInput,
): Promise<{ filesRemoved: number; pending: number }> {
  const redactIndex = input.redactIndex ?? defaultRedactIndex;
  const removeFile = input.removeFile ?? ((p: string) => rm(p, { force: true }));
  const root = input.inboxRoot ?? inboxRoot();
  let filesRemoved = 0;
  let pending = 0;
  const owed = await input.memory.listRedactionCleanup(input.persona);
  if (owed.turns.length > 0) {
    try {
      await redactIndex(input.persona, owed.turns);
      await input.memory.clearRedactionCleanup(
        input.persona,
        { turnIds: owed.turns.map((t) => t.id) },
        { turns: owed.gen.turns },
      );
    } catch (e) {
      pending += owed.turns.length;
      log.warn("phantomchat: delete — index rewrite failed, kept for retry", {
        persona: input.persona,
        error: (e as Error).message,
      });
    }
  }
  for (const file of owed.files) {
    try {
      if (isInside(root, file)) {
        await removeFile(file);
        filesRemoved += 1;
      }
      await input.memory.clearRedactionCleanup(
        input.persona,
        { files: [file] },
        { files: owed.gen.files },
      );
    } catch (e) {
      pending += 1;
      log.warn("phantomchat: delete — attachment removal failed, kept for retry", {
        persona: input.persona,
        error: (e as Error).message,
      });
    }
  }
  return { filesRemoved, pending };
}

export async function purgeDeletedMessages(
  input: PurgeDeletedMessagesInput,
): Promise<PurgeDeletedMessagesResult> {
  const out: PurgeDeletedMessagesResult = {
    known: 0,
    turnsRedacted: 0,
    factsDropped: 0,
    filesRemoved: 0,
    cleanupPending: 0,
  };
  for (const messageId of input.messageIds) {
    try {
      const r = await input.memory.redactInboundMessage({
        persona: input.persona,
        sender: input.sender,
        messageId,
      });
      if (r.known) out.known += 1;
      out.turnsRedacted += r.turns.length;
      out.factsDropped += r.factsDropped;
    } catch (e) {
      log.warn("phantomchat: delete — redaction failed", {
        persona: input.persona,
        error: (e as Error).message,
      });
    }
  }
  // The index and file work is recorded with each redaction above; this also
  // retries whatever an earlier delete could not finish.
  try {
    const d = await drainRedactionCleanup(input);
    out.filesRemoved = d.filesRemoved;
    out.cleanupPending = d.pending;
  } catch (e) {
    log.warn("phantomchat: delete — cleanup failed", {
      persona: input.persona,
      error: (e as Error).message,
    });
  }
  log.info("phantomchat: sender deleted messages", {
    persona: input.persona,
    sender: input.sender.slice(0, 12) + "…",
    ids: input.messageIds.length,
    ...out,
  });
  return out;
}
