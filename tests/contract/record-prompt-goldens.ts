// R1b: records the TypeScript prompt builder's output for fixed inputs so the
// Rust port (app/engine/src/persona/prompt.rs) is tested byte for byte.
// TS test tooling: deleted with TypeScript at R9; the goldens stay.
// Run: bun tests/contract/record-prompt-goldens.ts
import { writeFileSync } from "node:fs";
import { recoverySystemPrompt } from "../../src/orchestrator/recovery.ts";
import { buildRuntimeSection, buildStableSystemPrompt, buildSystemPrompt } from "../../src/persona/builder.ts";
import { adaptPromptForPbotTools, adaptRequestForPbotTools } from "../../src/persona/pbotPrompt.ts";
import { buildTurnContext } from "../../src/persona/turnContext.ts";
import { VERSION } from "../../src/version.ts";

const out = "app/engine/tests/fixtures/prompt";
const ts = new Date(Date.UTC(2026, 11, 21, 8, 45, 42, 973));
const cases = {
  full: {
    persona: { boot: "\n  # Robbie\nBoot text.  \n", memory: "Mem: run phantombot memory search \"x\"", tools: " tools.md body ", mcpServers: ["github", "odoo"], phantomchatPrincipal: true },
    ctx: { channel: "phantomchat", conversationId: "phantomchat:group:abc", senderName: "Andrew", detail: "- Group: \"Review\"\n- Members: robbie, Kai", timestamp: ts, trusted: true },
    mem: { retrievedMemory: " r ", durableFacts: "- fact", dailyRecall: "journal: phantombot memory get x", scratch: "scratch dir", standingMemory: "standing" },
  },
  minimal: {
    persona: { boot: "﻿Boot\u0085", memory: "", phantomchatPrincipal: false },
    ctx: { channel: "telegram", conversationId: "7995", senderName: "", detail: "", timestamp: ts },
    mem: { retrievedMemory: "  \n", durableFacts: undefined, dailyRecall: "", scratch: undefined, standingMemory: "\t" },
  },
} as const;
for (const [name, c] of Object.entries(cases)) {
  const p = c.persona as any, x = c.ctx as any, m = c.mem as any;
  const sys = buildSystemPrompt(p, x, m.retrievedMemory, m.durableFacts, m.dailyRecall, m.scratch, m.standingMemory);
  const stable = buildStableSystemPrompt(p, x);
  const turn = buildTurnContext({ ...m, channel: x });
  const adapted = adaptRequestForPbotTools({ systemPrompt: stable, turnContext: turn }, true);
  writeFileSync(`${out}/${name}.system.txt`, sys);
  writeFileSync(`${out}/${name}.stable.txt`, stable);
  writeFileSync(`${out}/${name}.turn.txt`, turn);
  writeFileSync(`${out}/${name}.system.pbot.txt`, adaptPromptForPbotTools(sys, true));
  writeFileSync(`${out}/${name}.stable.pbot.txt`, adapted.systemPrompt);
  writeFileSync(`${out}/${name}.turn.pbot.txt`, adapted.turnContext!);
}
writeFileSync(`${out}/runtime.release.darwin.txt`, buildRuntimeSection("1.1.999", "darwin"));
writeFileSync(`${out}/runtime.release.win32.txt`, buildRuntimeSection("1.1.999", "win32"));
writeFileSync(`${out}/runtime.dev.freebsd.txt`, buildRuntimeSection("0.1.0-dev", "freebsd"));
// R4 recovery reply (turn/recovery.rs): the failed-turn snag prompt, with and
// without a persona display name.
writeFileSync(`${out}/recovery.named.txt`, recoverySystemPrompt("Robbie"));
writeFileSync(`${out}/recovery.unnamed.txt`, recoverySystemPrompt());
writeFileSync(`${out}/VERSION`, `${VERSION} ${process.platform}`);
