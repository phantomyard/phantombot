/**
 * What a phantom remembers about its PhantomChat groups across a restart: each
 * group's name, the member list it was last shown, whether it is a session,
 * and how many turns this phantom has taken there (for the retitle nudge). One small file per
 * persona, `<personaDir>/phantomchat-groups.json`. Losing it costs a missing
 * name and one missed "changed since" line, so every failure is logged and
 * survived.
 */

import { readFileSync, renameSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { log } from "../../lib/logger.ts";
import { GROUP_NAME_MAX, groupLabel } from "../core/groupContext.ts";

export const GROUP_STATE_FILE = "phantomchat-groups.json";
/** Groups remembered; past this the longest-untouched one is forgotten. */
const GROUPS_MAX = 500;

interface GroupState {
  name?: string;
  /** Source-event time (unix seconds) of `name`: an older event never wins. */
  nameAt?: number;
  /** Member hexes as of the last turn this phantom took here. */
  seen?: string[];
  /** The conversation's class, from the principal's `group_create`. */
  kind?: GroupKind;
  /** Turns this phantom has taken here (counted from this feature on). */
  turns?: number;
  /** The title when the retitle nudge was first given: once the title moves
   *  off it (the phantom's rename, or a person's), the nudge stops. */
  nudgedName?: string;
}

export type GroupKind = "session" | "group";

export class GroupStateStore {
  private readonly groups = new Map<string, GroupState>();
  private readonly path: string;

  constructor(personaDir: string) {
    this.path = join(personaDir, GROUP_STATE_FILE);
    try {
      const parsed = JSON.parse(readFileSync(this.path, "utf8")) as Record<string, unknown>;
      for (const [id, raw] of Object.entries(parsed ?? {})) {
        if (!raw || typeof raw !== "object") continue;
        const r = raw as Record<string, unknown>;
        this.groups.set(id, {
          ...(typeof r.name === "string" && Number.isFinite(r.nameAt)
            ? { name: groupLabel(r.name, GROUP_NAME_MAX), nameAt: r.nameAt as number }
            : {}),
          ...(Array.isArray(r.seen)
            ? { seen: r.seen.filter((h): h is string => typeof h === "string") }
            : {}),
          ...(r.kind === "session" || r.kind === "group" ? { kind: r.kind } : {}),
          ...(Number.isInteger(r.turns) && (r.turns as number) > 0 ? { turns: r.turns as number } : {}),
          ...(typeof r.nudgedName === "string" ? { nudgedName: r.nudgedName } : {}),
        });
      }
    } catch (e) {
      if ((e as NodeJS.ErrnoException).code !== "ENOENT") {
        log.warn("phantomchat: group state unreadable, starting empty", {
          error: (e as Error).message,
        });
      }
    }
  }

  name(conversationId: string): string | undefined {
    return this.groups.get(conversationId)?.name;
  }

  seen(conversationId: string): string[] | undefined {
    return this.groups.get(conversationId)?.seen;
  }

  kind(conversationId: string): GroupKind | undefined {
    return this.groups.get(conversationId)?.kind;
  }

  setKind(conversationId: string, kind: GroupKind): void {
    const prev = this.groups.get(conversationId);
    if (prev?.kind === kind) return;
    this.put(conversationId, { ...prev, kind });
  }

  /** Count one turn here; returns the new count (1 on the first). */
  countTurn(conversationId: string): number {
    const prev = this.groups.get(conversationId);
    const turns = (prev?.turns ?? 0) + 1;
    this.put(conversationId, { ...prev, turns });
    return turns;
  }

  nudgedName(conversationId: string): string | undefined {
    return this.groups.get(conversationId)?.nudgedName;
  }

  setNudgedName(conversationId: string, name: string): void {
    const prev = this.groups.get(conversationId);
    if (prev?.nudgedName === name) return;
    this.put(conversationId, { ...prev, nudgedName: name });
  }

  setName(conversationId: string, name: string, at: number): void {
    const label = groupLabel(name, GROUP_NAME_MAX);
    if (!label) return;
    const prev = this.groups.get(conversationId);
    if (prev?.nameAt !== undefined && at < prev.nameAt) return;
    if (prev?.name === label && prev.nameAt === at) return;
    this.put(conversationId, { ...prev, name: label, nameAt: at });
  }

  setSeen(conversationId: string, members: string[]): void {
    const prev = this.groups.get(conversationId);
    if (prev?.seen && sameSet(prev.seen, members)) return;
    this.put(conversationId, { ...prev, seen: [...members] });
  }

  private put(conversationId: string, state: GroupState): void {
    this.groups.delete(conversationId);
    this.groups.set(conversationId, state);
    while (this.groups.size > GROUPS_MAX) {
      this.groups.delete(this.groups.keys().next().value!);
    }
    try {
      const tmp = `${this.path}.${process.pid}.tmp`;
      writeFileSync(tmp, JSON.stringify(Object.fromEntries(this.groups)) + "\n", { mode: 0o600 });
      renameSync(tmp, this.path);
    } catch (e) {
      log.warn("phantomchat: group state not saved", { error: (e as Error).message });
    }
  }
}

function sameSet(a: string[], b: string[]): boolean {
  if (a.length !== b.length) return false;
  const s = new Set(a);
  return b.every((h) => s.has(h));
}
