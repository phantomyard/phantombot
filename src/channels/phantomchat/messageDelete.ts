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
 *      tombstone so a still-queued turn is caught later);
 *   2. rewrites the turn search index row and drops its embedding
 *      (MemoryIndex.redactTurn);
 *   3. removes the inbox file of an attachment, but only inside the inbox root.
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
  memory: Pick<MemoryStore, "redactInboundMessage">;
  persona: string;
  /** Proven sender id (lowercase hex). Only their own messages match. */
  sender: string;
  messageIds: string[];
  /** Test seam: rewrite the index rows of redacted turns. */
  redactIndex?: (persona: string, turns: Turn[]) => Promise<void>;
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

export async function purgeDeletedMessages(
  input: PurgeDeletedMessagesInput,
): Promise<PurgeDeletedMessagesResult> {
  const out: PurgeDeletedMessagesResult = {
    known: 0,
    turnsRedacted: 0,
    factsDropped: 0,
    filesRemoved: 0,
  };
  const redactIndex = input.redactIndex ?? defaultRedactIndex;
  const root = input.inboxRoot ?? inboxRoot();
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
      if (r.turns.length > 0) {
        await redactIndex(input.persona, r.turns).catch((e: unknown) =>
          log.warn("phantomchat: delete — index rewrite failed", {
            persona: input.persona,
            error: (e as Error).message,
          }),
        );
      }
      if (r.attachmentPath && isInside(root, r.attachmentPath)) {
        await rm(r.attachmentPath, { force: true });
        out.filesRemoved += 1;
      }
    } catch (e) {
      log.warn("phantomchat: delete — redaction failed", {
        persona: input.persona,
        error: (e as Error).message,
      });
    }
  }
  log.info("phantomchat: sender deleted messages", {
    persona: input.persona,
    sender: input.sender.slice(0, 12) + "…",
    ids: input.messageIds.length,
    ...out,
  });
  return out;
}
