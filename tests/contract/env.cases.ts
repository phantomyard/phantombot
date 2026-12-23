/**
 * Contract cases for `phantombot env ...` (src/cli/env.ts, R7): the deprecated
 * alias of `phantombot vault`.
 *
 * `env` prints a one-line deprecation notice on STDERR (never stdout, which
 * may carry a secret) and then forwards to the vault runner, so what is
 * observable is the output, the exit code, the notice, and the vaults left
 * behind: every persona directory is listed and each vault.sqlite is read
 * back (names, decrypted values, nonce size, timestamp shape) with the
 * persona's own key.
 *
 * The notice is written before any validation, so even a rejected name prints
 * it. Its wording and the `set`/`get`/`list`/`unset` help and usage text are
 * the `env` tree's own (they differ from `vault`: no --persona, no --allow-empty,
 * and `set` requires both positionals).
 */

import { Database } from "bun:sqlite";
import { createDecipheriv, createHash } from "node:crypto";
import { mkdirSync, readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { join } from "node:path";

import { deriveVaultKey, openVaultWithSecret } from "../../src/lib/vault.ts";
import { identityFromNsec, nsecEncode } from "../../src/lib/nostrIdentity.ts";
import type { Ctx, Suite } from "./runner.ts";

/** Plain output everywhere: consola colors on Windows by default. */
const PLAIN = { NO_COLOR: "1" };

const personasDir = (c: Ctx) => join(c.home, "data", "phantombot", "personas");
const pdir = (c: Ctx, persona: string) => join(personasDir(c), persona);

/** A fixed secret per persona, so snapshots can tell seeded identities apart. */
function seedKey(persona: string): Uint8Array {
  return new Uint8Array(createHash("sha256").update(`contract-env:${persona}`).digest());
}

/** A persona with an identity and a vault holding `secrets`. */
function seedPersona(c: Ctx, persona: string, secrets: Record<string, string> = {}): void {
  const dir = pdir(c, persona);
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, "identity.json"), JSON.stringify({ nsec: nsecEncode(seedKey(persona)) }, null, 2) + "\n", {
    mode: 0o600,
  });
  const vault = openVaultWithSecret(dir, seedKey(persona));
  for (const [k, v] of Object.entries(secrets)) vault.set(k, v);
  vault.close();
}

const ISO = /\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z/;

/** A vault's rows, decrypted with the persona's identity (read only). */
function readVault(dir: string): string[] {
  let key: Uint8Array | undefined;
  try {
    const nsec = JSON.parse(readFileSync(join(dir, "identity.json"), "utf8")).nsec as string;
    key = deriveVaultKey(identityFromNsec(nsec).secretKey);
  } catch {}
  const db = new Database(join(dir, "vault.sqlite"), { readonly: true });
  try {
    const rows = db
      .query("SELECT name, nonce, ciphertext, updated_at FROM secrets ORDER BY name")
      .all() as { name: string; nonce: Uint8Array; ciphertext: Uint8Array; updated_at: string }[];
    return rows.map((r) => {
      let value = "<undecryptable>";
      if (key) {
        try {
          const ct = Buffer.from(r.ciphertext);
          const d = createDecipheriv("aes-256-gcm", key, Buffer.from(r.nonce));
          d.setAuthTag(ct.subarray(ct.length - 16));
          value = JSON.stringify(
            Buffer.concat([d.update(ct.subarray(0, ct.length - 16)), d.final()]).toString("utf8"),
          );
        } catch {}
      }
      const at = ISO.test(r.updated_at) && r.updated_at.length === 24 ? "<TIME>" : JSON.stringify(r.updated_at);
      return `  ${r.name} = ${value} (nonce ${r.nonce.length}, ${at})`;
    });
  } catch (e) {
    return [`  <no table: ${(e as Error).message}>`];
  } finally {
    db.close();
  }
}

function personasSnapshot(c: Ctx): string[] {
  const lines: string[] = [];
  let personas: string[] = [];
  try {
    personas = readdirSync(personasDir(c)).sort();
  } catch {}
  for (const persona of personas) {
    const dir = pdir(c, persona);
    for (const name of readdirSync(dir).sort()) {
      const kind = statSync(join(dir, name)).isDirectory() ? "/" : "";
      if (name === "vault.sqlite") lines.push(`${persona}/vault.sqlite`, ...readVault(dir));
      else lines.push(`${persona}/${name}${kind}`);
    }
  }
  return lines;
}

export const envSuite: Suite = {
  area: "env",
  logPrefix: "env",
  files: (c) => ({ personas: personasSnapshot(c) }),
  // A thrown error's stack names source files, which differ per build.
  // Compiled Bun binaries colour their error banner, so strip SGR codes first.
  normText: (t) =>
    t
      .replace(/\x1b\[[0-9;]*m/g, "")
      .split("\n")
      .filter((l) => !/^\s+at /.test(l))
      .join("\n")
      .replace(/\n{3,}/g, "\n\n"),
  cases: [
    {
      name: "env --help and -h print the deprecated command tree",
      steps: [
        { env: PLAIN, args: () => ["env", "--help"], color: false },
        { env: PLAIN, args: () => ["env", "-h"], color: false },
      ],
    },
    {
      name: "each env subcommand's --help prints its own usage",
      steps: [
        { env: PLAIN, args: () => ["env", "set", "--help"], color: false },
        { env: PLAIN, args: () => ["env", "get", "--help"], color: false },
        { env: PLAIN, args: () => ["env", "list", "--help"], color: false },
        { env: PLAIN, args: () => ["env", "unset", "--help"], color: false },
      ],
    },
    {
      name: "a missing or unknown subcommand prints the env usage and errors",
      steps: [
        { env: PLAIN, args: () => ["env"], color: false },
        { env: PLAIN, args: () => ["env", "bogus"], color: false },
        { env: PLAIN, args: () => ["env", "--bogus", "bogus"], color: false },
      ],
    },
    {
      name: "the subcommands forward to the vault after the deprecation notice",
      setup: (c) => seedPersona(c, "phantom", { SEEDED: "written by the seeder" }),
      steps: [
        { args: () => ["env", "list"] },
        { args: () => ["env", "set", "GITHUB_TOKEN", "ghp_example value"] },
        { args: () => ["env", "get", "GITHUB_TOKEN"] },
        { args: () => ["env", "list"] },
        { args: () => ["env", "set", "GITHUB_TOKEN", "rotated"] },
        { args: () => ["env", "unset", "SEEDED"] },
        { args: () => ["env", "unset", "SEEDED"] },
        { args: () => ["env", "get", "SEEDED"] },
        { args: () => ["env", "get", "GITHUB_TOKEN"] },
        { args: () => ["env", "list"] },
      ],
    },
    {
      name: "env set rejects a bad name but still prints the notice",
      setup: (c) => seedPersona(c, "phantom", { KEEP: "original" }),
      steps: [
        { args: () => ["env", "set", "1BAD", "v"] },
        { args: () => ["env", "get", "KEEP"] },
      ],
    },
    {
      name: "a missing positional prints the usage, after the notice",
      setup: (c) => seedPersona(c, "phantom"),
      steps: [
        { env: PLAIN, args: () => ["env", "set", "ONLY_NAME"], color: false },
        { env: PLAIN, args: () => ["env", "get"], color: false },
        { env: PLAIN, args: () => ["env", "unset"], color: false },
      ],
    },
    // ── handed to TypeScript on purpose ──────────────────────────────────
    {
      // A fresh persona is a hand-over: the native alias runner writes no
      // notice before declining, so TypeScript creates the identity and vault
      // and prints the notice exactly once.
      name: "a fresh home: TypeScript creates the identity and prints the notice once",
      fallback: false,
      steps: [
        { args: () => ["env", "list"] },
        { args: () => ["env", "set", "FIRST", "1"] },
        { args: () => ["env", "list"] },
      ],
    },
  ],
};
