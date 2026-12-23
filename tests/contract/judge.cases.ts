/**
 * Contract cases for `phantombot judge rule allow|deny|clear <about>` (src/cli/
 * judge.ts + src/memory/rulings.ts, R7). Expectations: judge.expected.json,
 * recorded from the TypeScript engine.
 *
 * What is observable: the output and exit code, the rows the ruling leaves in
 * the `decisions` drawer (`drawer_entries`: one row per ruling, superseded on
 * re-ruling, retired on `clear` — content, status, supersedes, source, origin
 * and the persona it belongs to), and the drawer note the ruling's index sync
 * writes under `drawers/decisions/<id>.md`.
 *
 * The stamp in the content and the content-derived row id vary per run, so
 * the snapshot folds both out: the rule under test is the wording, the stable
 * `[ruling judge:<subject>]` marker, the supersession chain and the index
 * note, not the minute a case ran in.
 *
 * `judge` is ported behind `PHANTOMYARD_CONTRACT_ROUTE=judge` (the suite area
 * is the route): R7 code is not live until R9 (app/PLAN.md).
 */

import { Database } from "bun:sqlite";
import { existsSync, mkdirSync, readdirSync } from "node:fs";
import { join } from "node:path";

import type { Ctx, Suite } from "./runner.ts";

/** Plain output everywhere: consola colors on Windows by default. */
const PLAIN = { NO_COLOR: "1" };

const dataDir = (c: Ctx) => join(c.home, "data", "phantombot");
const memoryDb = (c: Ctx) => join(dataDir(c), "memory.sqlite");
const indexDb = (c: Ctx) => join(dataDir(c), "memory-index", "phantom.sqlite");

/** A real host has the data directory: `openDrawerStore` does not mkdir. */
const prime = (c: Ctx) => {
  mkdirSync(dataDir(c), { recursive: true });
};

/** Fold the run's minute, timestamps and content-derived ids out. */
function norm(v: unknown): string {
  return String(v)
    .replace(/\d{4}-\d{2}-\d{2} \d{2}:\d{2}Z/g, "<STAMP>")
    .replace(/\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z/g, "<TIME>")
    .replace(/\b[0-9a-f]{16}\b/g, "<ID>");
}

function snapshot(c: Ctx): string[] {
  if (!existsSync(memoryDb(c))) return ["(no memory.sqlite)"];
  const db = new Database(memoryDb(c), { readwrite: true, create: false });
  try {
    const v = (db.query("PRAGMA user_version").get() as { user_version: number }).user_version;
    const out = [`user_version=${v}`];
    const rows = db
      .query(
        "SELECT id, persona, kind, content, status, supersedes, source, origin, asserted_at, last_reaffirmed_at FROM drawer_entries ORDER BY persona, kind, content",
      )
      .all() as Array<Record<string, unknown>>;
    // Sort the normalised rows, not the raw SQL content: the content carries
    // the run's minute, so two rulings recorded a minute apart would sort
    // backwards relative to one recorded in the same minute.
    const drawers: string[] = [];
    for (const r of rows) {
      drawers.push(
        `drawer ${JSON.stringify({
          id: norm(r.id),
          persona: r.persona,
          kind: r.kind,
          content: norm(r.content),
          status: r.status,
          supersedes: r.supersedes === null ? null : "<ID>",
          source: r.source,
          origin: r.origin,
          asserted_at: norm(r.asserted_at),
          last_reaffirmed_at: norm(r.last_reaffirmed_at),
        })}`,
      );
    }
    drawers.sort();
    out.push(...drawers);
    const dir = join(dataDir(c), "memory-index");
    let names: string[] = [];
    try {
      names = readdirSync(dir)
        .filter((n) => n.endsWith(".sqlite"))
        .sort();
    } catch {}
    out.push(`index: ${names.join(", ") || "(none)"}`);
    if (existsSync(indexDb(c))) {
      const ix = new Database(indexDb(c), { readwrite: true, create: false });
      try {
        for (const r of ix.query("SELECT path, virtual FROM files ORDER BY path").all() as Array<{
          path: string;
          virtual: number;
        }>) {
          out.push(`  file ${norm(r.path)}${r.virtual ? " (virtual)" : ""}`);
        }
      } finally {
        ix.close();
      }
    }
    return out;
  } finally {
    db.close();
  }
}

export const judgeSuite: Suite = {
  area: "judge",
  logPrefix: "ruling:",
  files: (c) => ({ memory: snapshot(c) }),
  // The decision id printed is content-derived (the run's minute is in the
  // content), so fold it out here as the snapshot does.
  normText: (t) => t.replace(/filed decision [0-9a-f]{16}/g, "filed decision <ID>"),
  cases: [
    {
      name: "judge --help and judge rule --help print the usage",
      steps: [
        { env: PLAIN, args: () => ["judge", "--help"], color: false },
        { env: PLAIN, args: () => ["judge", "rule", "--help"], color: false },
        { env: PLAIN, args: () => ["judge", "rule", "-h"], color: false },
      ],
    },
    {
      name: "judge with no subcommand and an unknown subcommand show the usage and error",
      steps: [
        { env: PLAIN, args: () => ["judge"], color: false },
        { env: PLAIN, args: () => ["judge", "bogus"], color: false },
      ],
    },
    {
      name: "judge rule with a missing positional shows the usage and the citty error",
      steps: [
        { env: PLAIN, args: () => ["judge", "rule"], color: false },
        { env: PLAIN, args: () => ["judge", "rule", "allow"], color: false },
      ],
    },
    {
      name: "allow files a ruling into the decisions drawer and syncs its index note",
      setup: prime,
      steps: [{ args: () => ["judge", "rule", "allow", "billing@vendor.com", "--note", "invoice PDFs only"] }],
    },
    {
      name: "a second ruling on the same subject supersedes the first, and clear withdraws it",
      setup: prime,
      steps: [
        { args: () => ["judge", "rule", "allow", "billing@vendor.com"] },
        { args: () => ["judge", "rule", "deny", "Billing@Vendor.com", "--note", "any bank-detail change comes back to me"] },
        { args: () => ["judge", "rule", "clear", "billing@vendor.com"] },
      ],
    },
    {
      name: "rulings on different subjects coexist and clear only touches its own key",
      setup: prime,
      steps: [
        { args: () => ["judge", "rule", "allow", "hook-a"] },
        { args: () => ["judge", "rule", "deny", "hook-b"] },
        { args: () => ["judge", "rule", "clear", "hook-a"] },
      ],
    },
    {
      name: "an unknown ruling or an empty subject is refused with exit 2",
      steps: [
        { args: () => ["judge", "rule", "maybe", "hook-a"] },
        { args: () => ["judge", "rule", "ALLOW", "  "] },
        { args: () => ["judge", "rule", "", "hook-a"] },
      ],
    },
    {
      name: "the ruling word is trimmed and lowercased; the subject is normalised into the key",
      setup: prime,
      steps: [
        { args: () => ["judge", "rule", "  Allow  ", "  [Webhook]  Stripe\n\nevents "] },
        { args: () => ["judge", "rule", "DENY", "[webhook] stripe events"] },
      ],
    },
    {
      name: "persona picks the drawer the ruling files into",
      setup: prime,
      steps: [
        { args: () => ["judge", "rule", "allow", "hook-a", "--persona", "lena"] },
        { args: () => ["judge", "rule", "allow", "hook-a", "--persona", "lena", "--note", "second"] },
        { env: { PHANTOMBOT_PERSONA: "kai" }, args: () => ["judge", "rule", "deny", "hook-a"] },
      ],
    },
    {
      name: "a persona with its own config.toml files its ruling like any other",
      setup: (c) => {
        prime(c);
        c.write(
          join(dataDir(c), "personas", "lena"),
          "config.toml",
          'memory_db = "/nowhere/else.sqlite"\n[embeddings]\nprovider = "none"\n',
        );
      },
      steps: [
        { args: () => ["judge", "rule", "allow", "hook-a", "--persona", "lena"] },
        { env: { PHANTOMBOT_PERSONA: "lena" }, args: () => ["judge", "rule", "deny", "hook-a"] },
      ],
    },
    {
      name: "unknown flags are accepted and --flag=value forms parse",
      setup: prime,
      steps: [{ args: () => ["judge", "rule", "allow", "hook-a", "--note=one line", "--bogus"] }],
    },
    {
      name: "without a primed data directory the store cannot open: allow fails, clear reports zero",
      steps: [
        { args: () => ["judge", "rule", "allow", "hook-a"] },
        { args: () => ["judge", "rule", "clear", "hook-a"] },
      ],
    },
    {
      name: "the rule gate applies with flags before the subcommand",
      setup: prime,
      steps: [{ args: () => ["judge", "--bogus", "rule", "allow", "hook-a"] }],
    },
  ],
};
