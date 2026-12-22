#!/usr/bin/env bun
/**
 * Run the contract suites against a binary (tests/contract/runner.ts).
 *
 *   bun tests/contract/run.ts --impl ts --record          re-record from TypeScript
 *   bun tests/contract/run.ts --impl ts                   check the TypeScript engine
 *   bun tests/contract/run.ts --impl app/target/debug/phantomyard-native
 *   bun tests/contract/run.ts --impl <phantomyard-ai> --alt ts   mixed engines
 *   ... --env PHANTOMYARD_NATIVE=0                         extra env for --impl
 *   ... --suite vault                                      one area only
 *
 * `ts` is this tree's engine (`bun src/index.ts`). Exits 1 on any mismatch.
 */

import { readFileSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";

import { type CaseResult, type Impl, runCase, skipped, type Suite } from "./runner.ts";
import { acpSuite } from "./acp.cases.ts";
import { decisionModelSuite } from "./decision-model.cases.ts";
import { deviceSuite } from "./device.cases.ts";
import { envSuite } from "./env.cases.ts";
import { groupSuite } from "./group.cases.ts";
import { installSuite } from "./install.cases.ts";
import { judgeSuite } from "./judge.cases.ts";
import { lifecycleSuite } from "./lifecycle.cases.ts";
import { maintainSuite } from "./maintain.cases.ts";
import { miscSuite } from "./misc.cases.ts";
import { mcpSuite } from "./mcp.cases.ts";
import { notifySuite } from "./notify.cases.ts";
import { memorySuite } from "./memory.cases.ts";
import { memoryWritesSuite } from "./memory-writes.cases.ts";
import { p2pSuite } from "./p2p.cases.ts";
import { replyModeSuite } from "./reply-mode.cases.ts";
import { rootHelpSuite } from "./root-help.cases.ts";
import { serviceSuite } from "./service.cases.ts";
import { setupSuite } from "./setup.cases.ts";
import { tasksSuite } from "./tasks.cases.ts";
import { tickSuite } from "./tick.cases.ts";
import { vaultSuite } from "./vault.cases.ts";
import { workspaceSuite } from "./workspace.cases.ts";

export const SUITES: Suite[] = [
  workspaceSuite,
  vaultSuite,
  envSuite,
  memorySuite,
  memoryWritesSuite,
  tasksSuite,
  tickSuite,
  rootHelpSuite,
  replyModeSuite,
  judgeSuite,
  serviceSuite,
  maintainSuite,
  installSuite,
  mcpSuite,
  p2pSuite,
  decisionModelSuite,
  groupSuite,
  acpSuite,
  deviceSuite,
  notifySuite,
  miscSuite,
  setupSuite,
  lifecycleSuite,
];
const ROOT = resolve(import.meta.dir, "..", "..");

export function expectedPath(suite: Suite): string {
  return join(import.meta.dir, `${suite.area}.expected.json`);
}

export function implOf(spec: string, env: Record<string, string> = {}): Impl {
  if (spec === "ts") return { argv: [process.execPath, join(ROOT, "src", "index.ts")], env };
  return { argv: [resolve(spec)], env };
}

export interface Mismatch {
  suite: string;
  case: string;
  expected: CaseResult;
  actual: CaseResult;
}

export function check(suite: Suite, impl: Impl, alt?: Impl): Mismatch[] {
  const expected = JSON.parse(readFileSync(expectedPath(suite), "utf8")) as Record<string, CaseResult>;
  const out: Mismatch[] = [];
  for (const c of suite.cases) {
    if (skipped(c, impl, alt)) continue;
    const want = expected[c.name];
    const got = runCase(suite, c, impl, alt);
    if (!want || JSON.stringify(want) !== JSON.stringify(got)) {
      out.push({ suite: suite.area, case: c.name, expected: want!, actual: got });
    }
  }
  return out;
}

if (import.meta.main) {
  const argv = process.argv.slice(2);
  const opt = (name: string) => {
    const i = argv.indexOf(name);
    return i >= 0 ? argv[i + 1] : undefined;
  };
  const env: Record<string, string> = {};
  argv.forEach((a, i) => {
    if (a === "--env") {
      const [k, ...v] = argv[i + 1]!.split("=");
      env[k!] = v.join("=");
    }
  });
  const impl = implOf(opt("--impl") ?? "ts", env);
  const altSpec = opt("--alt");
  const alt = altSpec ? implOf(altSpec) : undefined;
  let failed = 0;
  const only = opt("--suite");
  for (const suite of SUITES.filter((s) => !only || s.area === only)) {
    if (argv.includes("--record")) {
      const recorded: Record<string, CaseResult> = {};
      for (const c of suite.cases) {
        if (skipped(c)) throw new Error(`cannot record "${c.name}" here (needs a non-root POSIX user)`);
        recorded[c.name] = runCase(suite, c, impl);
      }
      writeFileSync(expectedPath(suite), JSON.stringify(recorded, null, 2) + "\n");
      console.log(`${suite.area}: recorded ${suite.cases.length} cases`);
      continue;
    }
    const mismatches = check(suite, impl, alt);
    for (const m of mismatches) {
      console.log(`✗ ${m.suite}: ${m.case}`);
      console.log(`  expected: ${JSON.stringify(m.expected, null, 2).replaceAll("\n", "\n  ")}`);
      console.log(`  actual:   ${JSON.stringify(m.actual, null, 2).replaceAll("\n", "\n  ")}`);
    }
    const ran = suite.cases.filter((c) => !skipped(c, impl, alt)).length;
    console.log(`${suite.area}: ${ran - mismatches.length}/${ran} cases match (${impl.argv.join(" ")}${alt ? ` alternating with ${alt.argv.join(" ")}` : ""})`);
    failed += mismatches.length;
  }
  process.exit(failed ? 1 : 0);
}
