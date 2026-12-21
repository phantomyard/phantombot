// R1b drift guard (deleted with TypeScript at R9): the Rust prompt builder
// include_str!s app/engine/src/persona/prompt/*.txt. Each must equal the live
// TS constant, so a prompt edit in TS before R9 fails here instead of
// silently forking the two engines. Fix: copy the new text into the .txt and
// re-run tests/contract/record-prompt-goldens.ts.
import { expect, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
import * as b from "../src/persona/builder.ts";
import * as p from "../src/persona/pbotPrompt.ts";
import * as t from "../src/persona/turnContext.ts";

const dir = "app/engine/src/persona/prompt";
const live: Record<string, unknown> = { ...b, ...p, ...t };

test("every Rust prompt asset equals its TypeScript constant", () => {
  const files = readdirSync(dir).filter((f) => f.endsWith(".txt"));
  expect(files.length).toBe(24);
  for (const f of files) {
    expect([f, readFileSync(`${dir}/${f}`, "utf8")]).toEqual([f, live[f.slice(0, -4)] as string]);
  }
});
