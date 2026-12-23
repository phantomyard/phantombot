/**
 * Contract cases for `phantombot vault list|get|set|unset|exec`, the second
 * area ported to Rust (S3). Expectations: vault.expected.json, recorded from
 * the TypeScript engine.
 *
 * What is observable is the output, the exit code, and what the vaults hold
 * afterwards: every persona directory is listed, and each vault.sqlite is
 * read back (names, decrypted values, nonce size, timestamp shape) with the
 * persona's own key. `--alt` makes the two engines take turns on the same
 * vault, so a row one writes is read, overwritten and removed by the other.
 *
 * The `exec` cases are `unixOnly`: they need bash and POSIX signals.
 *
 * The last cases are the start-up bootstrap: the legacy plaintext import, a
 * retired mirror it evicts, an undecryptable row, a config that will not parse.
 */

import { Database } from "bun:sqlite";
import { createDecipheriv, createHash } from "node:crypto";
import { existsSync, mkdirSync, readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { join } from "node:path";

import { deriveVaultKey, openVaultWithSecret } from "../../src/lib/vault.ts";
import { identityFromNsec, nsecEncode } from "../../src/lib/nostrIdentity.ts";
import type { Ctx, Suite } from "./runner.ts";

const personasDir = (c: Ctx) => join(c.home, "data", "phantombot", "personas");
const pdir = (c: Ctx, persona: string) => join(personasDir(c), persona);

/** A fixed secret per persona, so snapshots can tell seeded identities apart. */
function seedKey(persona: string): Uint8Array {
  return new Uint8Array(createHash("sha256").update(`contract-vault:${persona}`).digest());
}

/** identity.json as personaIdentity.ts writes it. */
function seedIdentity(c: Ctx, persona: string, file = "identity.json"): void {
  const dir = pdir(c, persona);
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, file), JSON.stringify({ nsec: nsecEncode(seedKey(persona)) }, null, 2) + "\n", {
    mode: 0o600,
  });
}

/** A persona with an identity and a vault holding `secrets`. */
function seedPersona(c: Ctx, persona: string, secrets: Record<string, string> = {}): void {
  seedIdentity(c, persona);
  const vault = openVaultWithSecret(pdir(c, persona), seedKey(persona));
  for (const [k, v] of Object.entries(secrets)) vault.set(k, v);
  vault.close();
}

/** A row no key opens: random bytes where the ciphertext belongs. */
function seedPoisonedRow(c: Ctx, persona: string, name: string): void {
  const db = new Database(join(pdir(c, persona), "vault.sqlite"));
  db.run("INSERT INTO secrets (name, nonce, ciphertext, updated_at) VALUES (?, ?, ?, ?)", [
    name,
    Buffer.alloc(12, 1),
    Buffer.alloc(32, 2),
    new Date().toISOString(),
  ]);
  db.close();
}

function writeConfig(c: Ctx, body: string): void {
  c.write(join(c.home, "config", "phantombot"), "config.toml", body);
}

function writeState(c: Ctx, state: Record<string, unknown>): void {
  c.write(join(c.home, "data", "phantombot"), "state.json", JSON.stringify(state));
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

function identityShown(dir: string, persona: string): string {
  try {
    const nsec = JSON.parse(readFileSync(join(dir, "identity.json"), "utf8")).nsec;
    return nsec === nsecEncode(seedKey(persona)) ? "seeded" : "<NEW NSEC>";
  } catch {
    return "<unreadable>";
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
      if (name === "identity.json") lines.push(`${persona}/identity.json ${identityShown(dir, persona)}`);
      else if (name === "vault.sqlite") lines.push(`${persona}/vault.sqlite`, ...readVault(dir));
      else lines.push(`${persona}/${name}${kind}`);
    }
  }
  return lines;
}

function legacySnapshot(c: Ctx): string[] {
  return [".env", ".env.migrated-to-vault", "config/phantombot/.env", "config/phantombot/.env.migrated-to-vault"].filter(
    (f) => existsSync(join(c.home, f)),
  );
}

const P = (persona: string) => ({ PHANTOMBOT_PERSONA: persona });

/** Plain output everywhere: consola colors on Windows by default. */
const PLAIN = { NO_COLOR: "1" };

export const vaultSuite: Suite = {
  area: "vault",
  logPrefix: "vault",
  files: (c) => ({ personas: personasSnapshot(c), legacy: legacySnapshot(c) }),
  // A thrown error's stack names source files, which differ per build.
  // Compiled Bun binaries (the Windows bundles) colour their error banner and
  // print stack frames as `\x1b[90mat \x1b[39m…`. Strip SGR codes FIRST so the
  // frame filter sees a plain `at` line; neither is part of the contract.
  normText: (t) =>
    t
      .replace(/\x1b\[[0-9;]*m/g, "")
      .split("\n")
      .filter((l) => !/^\s+at /.test(l))
      .join("\n")
      // The reason is the TOML parser's own wording; the line and caret are not.
      .replace(/(Invalid TOML document: ).*/g, "$1<REASON>")
      .replace(/\n{3,}/g, "\n\n"),
  cases: [
    {
      name: "set, get, list and unset on the default persona's vault",
      setup: (c) => seedPersona(c, "phantom"),
      steps: [
        { args: () => ["vault", "list"] },
        { args: () => ["vault", "set", "GITHUB_TOKEN", "ghp_example value"] },
        { args: () => ["vault", "set", "API_KEY"], stdin: "from-stdin\n" },
        { args: () => ["vault", "get", "GITHUB_TOKEN"] },
        { args: () => ["vault", "list"] },
        { args: () => ["vault", "get", "API_KEY"] },
        { args: () => ["vault", "set", "GITHUB_TOKEN", "rotated"] },
        { args: () => ["vault", "unset", "API_KEY"] },
        { args: () => ["vault", "unset", "API_KEY"] },
        { args: () => ["vault", "get", "API_KEY"] },
        { args: () => ["vault", "get", "GITHUB_TOKEN"] },
        { args: () => ["vault", "list"] },
        // A stored value with a leading BOM: TextDecoder drops it on read.
        { args: () => ["vault", "set", "BOMMED"], stdin: "\uFEFFbom-value\n" },
        { args: () => ["vault", "get", "BOMMED"] },
      ],
    },
    {
      name: "values round-trip exactly: unicode, spaces, newlines, an empty value",
      setup: (c) => seedPersona(c, "phantom", { SEEDED: "written by the seeder" }),
      steps: [
        { args: () => ["vault", "set", "UNICODE", "pässwörd ✓ 🔑"] },
        { args: () => ["vault", "get", "UNICODE"] },
        { args: () => ["vault", "set", "SPACES"], stdin: "  padded  \n" },
        { args: () => ["vault", "get", "SPACES"] },
        { args: () => ["vault", "set", "CRLF"], stdin: "line\r\n" },
        { args: () => ["vault", "set", "TWO_LINES"], stdin: "one\ntwo\n\n" },
        { args: () => ["vault", "get", "TWO_LINES"] },
        { args: () => ["vault", "set", "EMPTY", "--allow-empty"], stdin: "\n" },
        { args: () => ["vault", "get", "EMPTY"] },
        { args: () => ["vault", "get", "SEEDED"] },
      ],
    },
    {
      name: "an empty or missing stdin never overwrites a secret",
      setup: (c) => seedPersona(c, "phantom", { KEEP: "original" }),
      steps: [
        { args: () => ["vault", "set", "KEEP"], stdin: "" },
        { args: () => ["vault", "set", "KEEP"], stdin: "\n" },
        { args: () => ["vault", "set", "KEEP"] },
        { args: () => ["vault", "get", "KEEP"] },
      ],
    },
    {
      name: "names are checked before anything is written",
      setup: (c) => seedPersona(c, "phantom"),
      steps: [
        { args: () => ["vault", "set", "1BAD", "v"] },
        { args: () => ["vault", "set", "A-B", "v"] },
        { args: () => ["vault", "unset", "A.B"] },
        { args: () => ["vault", "get", "not-an-env-name"] },
        { args: () => ["vault", "set", "PHANTOMBOT_PRIMARY_MODEL", "x"] },
        { args: () => ["vault", "set", "PHANTOMBOT_CLAUDE_MODEL_KAI", "x"] },
        { args: () => ["vault", "set", "PHANTOMBOT_PERSONA", "kai"] },
        { args: () => ["vault", "set", "PHANTOMBOT_DEFAULT_PERSONA"], stdin: "kai\n" },
        { args: () => ["vault", "set", "_ok_lower_1", "fine"] },
        { args: () => ["vault", "list"] },
      ],
    },
    {
      name: "--persona, then PHANTOMBOT_PERSONA, then the default picks the vault",
      setup: (c) => {
        seedPersona(c, "phantom", { WHO: "phantom" });
        seedPersona(c, "kai", { WHO: "kai" });
        seedPersona(c, "lena", { WHO: "lena" });
      },
      steps: [
        { args: () => ["vault", "get", "WHO"] },
        { env: P("kai"), args: () => ["vault", "get", "WHO"] },
        { env: P("kai"), args: () => ["vault", "get", "WHO", "--persona", "lena"] },
        { args: () => ["vault", "set", "ONLY_LENA", "x", "--persona=lena"] },
        { env: P("lena"), args: () => ["vault", "list"] },
        { args: () => ["vault", "list", "--persona", "kai"] },
        { env: P("kai"), args: () => ["vault", "unset", "WHO", "--persona", "phantom"] },
        { args: () => ["vault", "list"] },
      ],
    },
    {
      name: "state.json, then config.toml, choose the default persona and personas dir",
      setup: (c) => {
        seedPersona(c, "kai", { WHO: "kai" });
        seedPersona(c, "lena", { WHO: "lena" });
        writeConfig(c, 'default_persona = "lena"\n');
      },
      steps: [
        { args: () => ["vault", "get", "WHO"] },
        { env: { PHANTOMBOT_DEFAULT_PERSONA: "kai" }, args: () => ["vault", "get", "WHO"] },
        { args: (c) => (writeState(c, { default_persona: "kai" }), ["vault", "get", "WHO"]) },
        { args: (c) => (writeState(c, { default_persona: null }), ["vault", "get", "WHO"]) },
        { env: { PHANTOMBOT_PERSONAS_DIR: "<HOME>/data/phantombot/personas" }, args: () => ["vault", "get", "WHO"] },
      ],
    },
    {
      name: "exec exposes only the named secrets and redacts their values",
      unixOnly: true,
      setup: (c) => seedPersona(c, "phantom", { ALPHA: "alpha-secret", BETA: "beta-secret", GAMMA: "g" }),
      steps: [
        {
          env: { BETA: "ambient-beta", OTHER: "kept" },
          args: () => [
            "vault",
            "exec",
            'echo "A=$ALPHA B=${BETA-unset} G=${GAMMA-unset} O=$OTHER"; echo "raw alpha-secret" >&2',
            "--secrets",
            "ALPHA",
          ],
        },
        {
          args: () => ["vault", "exec", 'printf "%s|%s" "$ALPHA" "$GAMMA"; echo; echo g-alpha-secret', "--secrets= ALPHA, GAMMA,ALPHA,"],
        },
        { args: () => ["vault", "exec", "echo no secrets; exit 7"] },
        { args: () => ["vault", "exec", "pwd"], cwd: "ws" },
      ],
    },
    {
      name: "exec refuses bad input and reports the command's exit",
      unixOnly: true,
      setup: (c) => seedPersona(c, "phantom", { ALPHA: "a1" }),
      steps: [
        { args: () => ["vault", "exec", "echo hi", "--secrets", "BAD-NAME"] },
        { args: () => ["vault", "exec", "echo hi", "--secrets", "MISSING"] },
        { args: () => ["vault", "exec", "   "] },
        { args: () => ["vault", "exec", "kill -TERM $$"] },
        { args: () => ["vault", "exec", "echo out; echo err >&2; exit 3"] },
      ],
    },
    {
      name: "exec kills the whole command tree at the timeout",
      unixOnly: true,
      setup: (c) => seedPersona(c, "phantom"),
      steps: [
        { args: () => ["vault", "exec", "echo started; (sleep 30; echo child) & sleep 30; echo late", "--timeout", "1"] },
        // bash exits at once; the background sleep holds the pipes open. The
        // deadline must still fire (TypeScript: 124 at 1s, not 0 at 3s).
        { args: () => ["vault", "exec", "echo started; sleep 3 &", "--timeout", "1"] },
        { args: () => ["vault", "exec", "echo quick", "--timeout=0"] },
        // mri's `--no-timeout` sets timeout = false, Number(false) = 0 → the
        // 1s floor, the same as --timeout=0.
        { args: () => ["vault", "exec", "sleep 2", "--no-timeout"] },
      ],
    },
    {
      name: "the launch persona's vault does not leak into another persona's command",
      unixOnly: true,
      setup: (c) => {
        seedPersona(c, "phantom", { SHARED: "from-phantom", ONLY_PHANTOM: "p" });
        seedPersona(c, "kai", { SHARED: "from-kai" });
      },
      steps: [
        {
          args: () => ["vault", "exec", 'echo "${SHARED-unset} ${ONLY_PHANTOM-unset}"', "--persona", "kai", "--secrets", "SHARED"],
        },
        { args: () => ["vault", "exec", 'echo "${SHARED-unset} ${ONLY_PHANTOM-unset}"', "--persona", "kai"] },
      ],
    },
    {
      name: "help: the command tree, every subcommand, and the usage errors",
      steps: [
        { env: PLAIN, args: () => ["vault", "--help"] },
        { env: PLAIN, args: () => ["vault", "-h"] },
        { env: PLAIN, args: () => ["vault", "list", "--help"] },
        { env: PLAIN, args: () => ["vault", "get", "--help"] },
        { env: PLAIN, args: () => ["vault", "set", "-h"] },
        { env: PLAIN, args: () => ["vault", "unset", "--help"] },
        { env: PLAIN, args: () => ["vault", "exec", "--help"] },
        { env: PLAIN, args: () => ["vault"] },
        { env: PLAIN, args: () => ["vault", "bogus"] },
        { env: PLAIN, args: () => ["vault", "get"] },
        { env: PLAIN, args: () => ["vault", "unset"] },
        { env: { FORCE_COLOR: "1" }, args: () => ["vault", "get", "--help"] },
      ],
    },
    {
      name: "a fresh home: the identity and the vault are created on first use",
      steps: [{ args: () => ["vault", "list"] }, { args: () => ["vault", "set", "FIRST", "1"] }, { args: () => ["vault", "list"] }],
    },
    {
      name: "a persona whose nsec is only in phantomchat.json has it copied to identity.json",
      setup: (c) => seedIdentity(c, "phantom", "phantomchat.json"),
      steps: [{ args: () => ["vault", "list"] }, { args: () => ["vault", "list"] }],
    },
    // ── the start-up bootstrap ───────────────────────────────────────────
    {
      name: "a legacy plaintext ~/.env is imported first",
      setup: (c) => {
        seedPersona(c, "phantom");
        c.write(c.home, ".env", "LEGACY_KEY=legacy-value\n");
      },
      steps: [{ args: () => ["vault", "get", "LEGACY_KEY"] }, { args: () => ["vault", "list"] }],
    },
    {
      name: "a retired mirror in the launch vault is evicted",
      setup: (c) => {
        seedPersona(c, "phantom", { PHANTOMBOT_PRIMARY_MODEL: "old", KEEP: "k" });
        writeConfig(c, '[harnesses.pi.routing]\nprimary_model = "new"\n');
      },
      steps: [{ args: () => ["vault", "list"] }, { args: () => ["vault", "list"] }],
    },
    {
      name: "an undecryptable row is reported",
      setup: (c) => {
        seedPersona(c, "phantom", { GOOD: "fine" });
        seedPoisonedRow(c, "phantom", "BROKEN");
      },
      steps: [{ args: () => ["vault", "get", "BROKEN"] }, { args: () => ["vault", "get", "GOOD", "--persona", "phantom"] }],
    },
    {
      name: "a config.toml that will not parse is reported",
      setup: (c) => {
        seedPersona(c, "phantom", { GOOD: "fine" });
        writeConfig(c, "default_persona = \n");
      },
      steps: [{ args: () => ["vault", "get", "GOOD"] }],
    },
    {
      name: "both legacy files reach every persona, ~/.env wins, a later rotation survives",
      setup: (c) => {
        seedPersona(c, "phantom");
        seedPersona(c, "kai", { OWN: "k" });
        // Settings only in the central file: Bun run from source loads the
        // working directory's .env into its own environment.
        c.write(c.home, ".env", "SHARED=user\n");
        c.write(join(c.home, "config", "phantombot"), ".env", "SHARED=central\nCENTRAL='two words'\nPHANTOMBOT_PERSONA=ghost\nPHANTOMBOT_PRIMARY_MODEL=old\n");
      },
      steps: [
        { args: () => ["vault", "get", "SHARED", "--persona", "kai"] },
        { args: () => ["vault", "set", "SHARED", "rotated"] },
        { args: () => ["vault", "get", "SHARED"] },
        { args: () => ["vault", "get", "CENTRAL"] },
      ],
    },
    {
      name: "a vaulted personas dir moves the target, and exec does not see it",
      unixOnly: true,
      setup: (c) => {
        seedPersona(c, "phantom", { PHANTOMBOT_PERSONAS_DIR: "elsewhere", HERE: "1" });
      },
      steps: [
        { args: () => ["vault", "list"] },
        { args: () => ["vault", "exec", 'echo "[$PHANTOMBOT_PERSONAS_DIR][$HERE]"'] },
      ],
    },
    {
      name: "an identity that will not parse is reported and kept",
      setup: (c) => {
        seedPersona(c, "phantom", { GOOD: "fine" });
        c.write(pdir(c, "phantom"), "identity.json", "{ cut off");
      },
      steps: [{ args: () => ["vault", "get", "GOOD"] }],
    },
  ],
};
