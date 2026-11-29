/**
 * Citty dispatcher. The phantombot command surface is intentionally small:
 *
 *   import-persona  - copy an OpenClaw agent dir + telegram config in
 *   create-persona  - TUI to make a new persona from scratch
 *   telegram        - TUI to configure the Telegram channel
 *   harness         - TUI to choose primary + fallback harnesses
 *   install         - install systemd --user unit so phantombot survives logout
 *   uninstall       - remove the systemd unit
 *   run             - run the bot in the foreground (Ctrl-C to stop)
 *   ask             - one-shot prompt through the persona + harness chain
 *
 * Dev/debug commands (chat, history, list-personas, etc.) were removed
 * as part of the v0.1 surface lock. `ask` was reintroduced for external
 * programs that want Robbie's brain as a non-interactive tool (e.g. the
 * Twilio voice-agent's `askRobbie` relay). `doctor` was reintroduced as
 * the memory-subsystem health check + nightly auto-repair.
 */

import { defineCommand } from "citty";
import { VERSION } from "../version.ts";
import askCmd from "./ask.ts";
import browserCmd from "./browser.ts";
import acpCmd from "./acp.ts";
import backfillIdentityCmd from "./backfill-identity.ts";
import personaCmd from "./persona.ts";
import telegramCmd from "./telegram.ts";
import phantomchatCmd from "./phantomchat.ts";
import harnessCmd from "./harness.ts";
import installCmd from "./install.ts";
import uninstallCmd from "./uninstall.ts";
import initCmd from "./init.ts";
import runCmd from "./run.ts";
import startCmd from "./start.ts";
import stopCmd from "./stop.ts";
import restartCmd from "./restart.ts";
import logsCmd from "./logs.ts";
import memoryCmd from "./memory.ts";
import embeddingCmd from "./embedding.ts";
import heartbeatCmd from "./heartbeat.ts";
import nightlyCmd from "./nightly.ts";
import doctorCmd from "./doctor.ts";
import envCmd from "./env.ts";
import vaultCmd from "./vault.ts";
import workspaceCmd from "./workspace.ts";
import mcpCmd from "./mcp.ts";
import notifyCmd from "./notify.ts";
import taskCmd from "./task.ts";
import tickCmd from "./tick.ts";
import updateCmd from "./update.ts";
import fixSigningCmd from "./fix-signing.ts";
import voiceCmd from "./voice.ts";
import jevCmd from "./jev.ts";
import decisionModelCmd from "./decision-model.ts";
import replyModeCmd from "./replyMode.ts";
import p2pCmd from "./p2p.ts";
import deviceCmd from "./device.ts";
import groupCmd from "./group.ts";
import judgeCmd from "./judge.ts";

export const mainCommand = defineCommand({
  meta: {
    name: "phantombot",
    version: VERSION,
    description:
      "Giving the harness a Soul. The harness can do its own tools — let it. Personality-first chat agent CLI.",
  },
  subCommands: {
    persona: personaCmd,
    "backfill-identity": backfillIdentityCmd,
    telegram: telegramCmd,
    phantomchat: phantomchatCmd,
    harness: harnessCmd,
    embedding: embeddingCmd,
    env: envCmd,
    vault: vaultCmd,
    mcp: mcpCmd,
    init: initCmd,
    install: installCmd,
    uninstall: uninstallCmd,
    run: runCmd,
    start: startCmd,
    stop: stopCmd,
    restart: restartCmd,
    logs: logsCmd,
    ask: askCmd,
    browser: browserCmd,
    acp: acpCmd,
    memory: memoryCmd,
    notify: notifyCmd,
    heartbeat: heartbeatCmd,
    nightly: nightlyCmd,
    doctor: doctorCmd,
    task: taskCmd,
    tick: tickCmd,
    update: updateCmd,
    "fix-signing": fixSigningCmd,
    voice: voiceCmd,
    "decision-model": decisionModelCmd,
    jev: jevCmd, // deprecated alias for `decision-model`
    "reply-mode": replyModeCmd,
    p2p: p2pCmd,
    device: deviceCmd,
    group: groupCmd,
    judge: judgeCmd,
    workspace: workspaceCmd,
  },
});
