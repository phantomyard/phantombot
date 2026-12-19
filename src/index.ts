#!/usr/bin/env bun
/**
 * Phantombot CLI entry point.
 *
 * Imports the Citty dispatcher and runs it. The dispatcher itself lives in
 * src/cli/index.ts so it can be imported by tests without auto-running.
 *
 * Before dispatch we bootstrap credentials, in order:
 *
 *   1. `migratePlaintextToVault` — a ONE-WAY, idempotent, best-effort import of
 *      any plaintext `~/.env` / `~/.config/phantombot/.env` into the per-persona
 *      ENCRYPTED vaults. The plaintext file is KEPT (rollback), marked done with
 *      a sibling `.migrated-to-vault` stamp, and never read again at runtime —
 *      each startup it only earns a loud deprecation warning.
 *   2. `loadVaultIntoEnv` — decrypt the ACTIVE persona's vault and inject its
 *      secrets into process.env, with the same "existing value wins" policy the
 *      old plaintext loader used (a shell export is never overwritten). This is
 *      the vault replacement for the old plaintext self-source, and the ONLY
 *      runtime path by which a secret reaches `process.env`.
 *
 * Wrapped so a bootstrap hiccup never blocks the CLI from running.
 *
 * `__pi <args>` is dispatched FIRST and never reaches any of the above: it
 * turns this binary into the pi engine the `native` harness spawns (see
 * lib/embeddedPi.ts). The CLI keeps its static import graph on purpose — a
 * dynamic-import entry changes bun's module init order in a compiled binary
 * and breaks @peculiar/x509's tsyringe reflect polyfill at startup.
 */

import { runPhantombotMain } from "./cliMain.ts";

await runPhantombotMain();
