#!/usr/bin/env bun
/**
 * R8a: record the current Ink TUI's screens, frame by frame.
 *
 * The Rust TUI (R8) must reproduce today's screens exactly, so the reference
 * has to come from the real Ink app before any TypeScript is deleted. This
 * script boots the real <App> against a seeded fixture root (never a live
 * persona), drives it with keystrokes, and writes one normalised screen per
 * frame to app/tui-frames/<name>.txt plus a manifest.
 *
 * Determinism rules (all recorded in the manifest):
 *   - fixed terminal size 100x40, `debug: true` (every render rewrites the
 *     whole screen), replayed through the same VT the tests use
 *   - ANSI stripped: the golden is the TEXT screen, not chalk codes
 *   - TZ=UTC; PATH pinned to <fixture>/bin:/usr/bin:/bin (no harness binaries)
 *   - short fixed-length fixture root (under /tmp on POSIX); paths
 *     normalised to <ROOT>, version to
 *     <VERSION>
 *   - dates in fixture data are fixed epochs
 *
 * Run:  bun tests/tui-frames/record.ts [--out app/tui-frames]
 */

import { execFileSync } from "node:child_process";
import { EventEmitter } from "node:events";
import { PassThrough } from "node:stream";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const repoRoot = resolve(join(import.meta.dir, "..", ".."));

// Git helpers run before the environment is scrubbed (git needs HOME/TMPDIR).
function git(args: string[]): string {
  try {
    return execFileSync("git", args, {
      cwd: repoRoot,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "ignore"],
    }).trim();
  } catch {
    return "";
  }
}

/**
 * The source ref these frames were recorded from, derived from git at record
 * time: the closest ancestor of HEAD that is the tip of a remote branch (e.g.
 * the integration branch this checkout forked from), or HEAD itself when no
 * such ancestor exists.
 */
function sourceRef(): string {
  const headSha = git(["rev-parse", "HEAD"]);
  if (!headSha) return "unknown";
  const currentBranch = git(["rev-parse", "--abbrev-ref", "HEAD"]);
  const ancestors = new Map(
    git(["rev-list", "-n", "200", "HEAD"])
      .split("\n")
      .filter(Boolean)
      .map((sha, i) => [sha, i] as const),
  );
  let pick: { sha: string; ref: string; dist: number } | undefined;
  for (const line of git(["for-each-ref", "--format=%(objectname) %(refname:short)", "refs/remotes/origin"]).split("\n")) {
    const [sha, ref] = line.split(" ");
    if (!sha || !ref || ref.endsWith("/HEAD")) continue;
    if (ref === `origin/${currentBranch}`) continue;
    const dist = ancestors.get(sha);
    if (dist === undefined || dist === 0) continue;
    if (!pick || dist < pick.dist) pick = { sha, ref: ref.replace(/^origin\//, ""), dist };
  }
  const branch = pick ? pick.ref : currentBranch;
  const sha = pick ? pick.sha.slice(0, 7) : headSha.slice(0, 7);
  const dirty = git(["status", "--porcelain", "--", "src"]).length > 0 ? "+dirty" : "";
  return `${branch} @ ${sha}${dirty}`;
}

const SOURCE_REF = sourceRef();

// ── fixture root + env (must be set before any phantobot module loads) ──────
const OUT_ARG = process.argv.indexOf("--out");
const outDir =
  OUT_ARG > 0 ? resolve(process.argv[OUT_ARG + 1]!) : join(repoRoot, "app", "tui-frames");

// A short, fixed-length fixture root: the dashboard prints `personas dir` as
// a path on a 100-col row, and a long tmpdir (macOS /var/folders/..., or a
// custom TMPDIR) clips the row before the root ends, leaving a machine-
// specific path fragment instead of <ROOT>. Prefer /tmp on POSIX, then a
// relative dir under the repo root, then the platform tmpdir.
function makeFixtureRoot(): string {
  const bases = process.platform === "win32" ? [tmpdir()] : ["/tmp", ".", tmpdir()];
  for (const base of bases) {
    try {
      return mkdtempSync(join(base, "pb-tui-"));
    } catch {
      // not writable here; try the next base
    }
  }
  throw new Error("no writable temp directory for the fixture root");
}
const root = makeFixtureRoot();
const paths = {
  config: join(root, "config"),
  data: join(root, "data"),
  state: join(root, "state"),
  bin: join(root, "bin"),
  personas: join(root, "data", "phantombot", "personas"),
};
for (const d of [paths.config, paths.data, paths.state, paths.bin, paths.personas]) {
  mkdirSync(d, { recursive: true });
}

// A `systemctl` that always reports "inactive" so the dashboard's service
// badge is the same on every machine (exit 3 = systemd's "inactive").
writeFileSync(
  join(paths.bin, "systemctl"),
  "#!/bin/sh\necho inactive\nexit 3\n",
  { mode: 0o755 },
);

// Scrub the environment down to an allowlist BEFORE any phantombot module
// loads. This runs on a live bot host: PHANTOMBOT_* keys make a harness look
// available, and TELEGRAM_BOT_TOKEN (config reads it, not just PHANTOMBOT_*)
// would put a real channel in the snapshot. Only the fixture may shape a frame.
const KEEP_ENV = new Set([
  "PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "TERM",
  "TMPDIR", "TMP", "TEMP", "PWD", "BUN_INSTALL",
]);
for (const k of Object.keys(process.env)) {
  if (!KEEP_ENV.has(k)) delete process.env[k];
}
process.env.XDG_CONFIG_HOME = paths.config;
process.env.XDG_DATA_HOME = paths.data;
process.env.XDG_STATE_HOME = paths.state;
process.env.PHANTOMBOT_CONFIG = join(paths.config, "phantombot", "config.toml");
process.env.PHANTOMBOT_PERSONAS_DIR = paths.personas;
process.env.TZ = "UTC";
process.env.PATH = `${paths.bin}:/usr/bin:/bin`;
delete process.env.PHANTOMBOT_PERSONA;
delete process.env.PHANTOMBOT_SANDBOX;

mkdirSync(join(paths.config, "phantombot"), { recursive: true });
mkdirSync(join(paths.data, "phantombot"), { recursive: true });
mkdirSync(join(paths.state, "phantombot"), { recursive: true });

writeFileSync(
  join(paths.config, "phantombot", "config.toml"),
  [
    'default_persona = "alice"',
    'update_channel = "stable"',
    'autostart_personas = ["alice"]',
    "",
  ].join("\n"),
  "utf8",
);

// Two personas: alice is the default and complete; bob is a bare persona.
function seedPersona(name: string, opts: { brain: boolean }) {
  const dir = join(paths.personas, name);
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, "identity.json"), "{}", "utf8");
  if (opts.brain) {
    writeFileSync(
      join(dir, "config.toml"),
      ['[harnesses]', 'chain = ["claude"]', ""].join("\n"),
      "utf8",
    );
  }
  writeFileSync(join(dir, "IDENTITY.md"), `# ${name}\n\nA seeded test phantom.\n`, "utf8");
  writeFileSync(join(dir, "SOUL.md"), `# Soul\n\nSteady.\n`, "utf8");
  writeFileSync(join(dir, "AGENTS.md"), `# Agents\n\nWorkspace.\n`, "utf8");
}
seedPersona("alice", { brain: true });
seedPersona("bob", { brain: false });

// A fixed two-turn transcript in alice's TUI conversation, so the chat
// screen's transcript rendering is part of the recording. Written straight
// into the schema the store creates - appendTurn() stamps `new Date()`.
{
  const { openMemoryStore } = await import("../../src/memory/store.ts");
  const { Database } = await import("bun:sqlite");
  const dbPath = join(paths.data, "phantombot", "memory.sqlite");
  const store = await openMemoryStore(dbPath);
  await store.close();
  const db = new Database(dbPath);
  const ins = db.query(
    "INSERT INTO turns (persona, conversation, role, text, created_at, embeddable, source, origin) " +
      "VALUES (?, ?, ?, ?, ?, 1, 'principal', 'channel')",
  );
  ins.run("alice", "cli:tui:alice", "user", "what is on the plan today?", "2026-12-01T09:30:00.000Z");
  ins.run("alice", "cli:tui:alice", "assistant", "Three reviews waiting: #858, #859 and the plan PR.", "2026-12-01T09:30:04.000Z");
  db.close();
}

// ── ink + app (imported after env) ─────────────────────────────────────────
const React = (await import("react")).default;
const { render } = await import("ink");
const { App } = await import("../../src/tui/App.tsx");
const { hostSnapshot } = await import("../../src/tui/snapshot.ts");
const { VT } = await import("../helpers/vt.ts");

const COLS = 100;
const ROWS = 40;
const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));
const tick = () => sleep(40);

function fakeStdin() {
  const s = new PassThrough() as PassThrough & {
    isTTY: boolean;
    setRawMode: () => void;
    ref: () => void;
    unref: () => void;
  };
  s.isTTY = true;
  s.setRawMode = () => {};
  s.ref = () => {};
  s.unref = () => {};
  return s;
}

function fakeStdout() {
  const writes: string[] = [];
  const s = new EventEmitter() as EventEmitter & {
    columns: number;
    rows: number;
    write: (c: string) => void;
    writes: string[];
  };
  s.columns = COLS;
  s.rows = ROWS;
  s.writes = writes;
  s.write = (c: string) => void writes.push(c);
  return s;
}

/**
 * Replay one write through a VT and return the screen.
 *
 * In `debug: true` mode Ink writes the COMPLETE frame on every render (never
 * a diff, and never a clear), so consecutive writes stack on the same rows
 * instead of replacing them. The last write is therefore the current frame.
 */
function screenOf(one: string): string {
  const vt = new VT(COLS, ROWS);
  vt.write(one);
  return vt.rows.map((r) => r.join("").replace(/\s+$/, "")).join("\n");
}

async function mount(props: Record<string, unknown> = {}) {
  const host = await hostSnapshot();
  const stdin = fakeStdin();
  const stdout = fakeStdout();
  const instance = render(
    React.createElement(App, {
      host,
      startPersona: undefined,
      onCreatePersona: async () => undefined,
      onWizardBrain: async () => ({ landing: "configure" as const, notice: "" }),
      ...props,
    }) as never,
    {
      stdin: stdin as never,
      stdout: stdout as never,
      exitOnCtrlC: false,
      patchConsole: false,
      debug: true,
    },
  );
  const api = {
    stdin,
    stdout,
    instance,
    frame: () => screenOf(stdout.writes.at(-1) ?? ""),
    press: async (bytes: string) => {
      stdin.write(bytes);
      await tick();
    },
    /** Type into a focused field, retrying until the frame shows the text. */
    type: async (text: string) => {
      for (let i = 0; i < 8; i++) {
        stdin.write(text);
        await sleep(80);
        if (api.frame().includes(text)) return;
      }
      throw new Error(`type(${JSON.stringify(text)}) never landed; frame:\n${api.frame()}`);
    },
    /** Press a key and wait for a marker frame; retries while input is not yet wired. */
    pressUntil: async (bytes: string, needle: string) => {
      for (let i = 0; i < 8; i++) {
        stdin.write(bytes);
        await sleep(120);
        if (api.frame().includes(needle)) return api.frame();
      }
      throw new Error(`pressUntil(${JSON.stringify(needle)}) timed out; frame:\n${api.frame()}`);
    },
    waitFor: async (needle: string, ms = 4000) => {
      const deadline = Date.now() + ms;
      while (Date.now() < deadline) {
        if (api.frame().includes(needle)) return api.frame();
        await sleep(30);
      }
      throw new Error(`waitFor(${JSON.stringify(needle)}) timed out; frame:\n${api.frame()}`);
    },
  };
  return api;
}

// ── scenes ─────────────────────────────────────────────────────────────────
const frames: Array<{ name: string; text: string; note: string }> = [];

/**
 * Placeholders that keep a frame reproducible on any machine:
 *   <ROOT>    the fixture root (temp dir) and everything under it
 *   <VERSION> the dev version string (VERSION is baked at release time)
 *   <TIME>    a clock reading (the system screen samples "now")
 */
function normalise(text: string): string {
  let out = text.split(root).join("<ROOT>");
  // Safety net for a clipped root (long tmpdir at the 100-col edge): if the
  // row was cut inside the root, replace the surviving prefix as well.
  for (let n = Math.min(root.length - 1, COLS); n >= 8; n--) {
    out = out.split(root.slice(0, n)).join("<ROOT>");
  }
  return out
    .replace(/0\.1\.0-dev/g, "<VERSION>")
    .replace(/sampled \d{1,2}:\d{2}(?: [AP]M)?/g, "sampled <TIME>")
    .replace(/\b\d{2}:\d{2}:\d{2}\b/g, "<TIME>");
}

function record(name: string, text: string, note: string) {
  const out = normalise(text);
  frames.push({ name, text: out, note });
  console.log(`── ${name} (${out.split("\n").length} rows)`);
  if (process.argv.includes("--verbose")) console.log(out);
}

const DOWN = "\x1b[B";
const ENTER = "\r";
const CTRL_S = "\x13";
const CTRL_K = "\x0b";

// 1. First run: choose a new persona, then the wizard's first questions.
{
  const a = await mount({ startPersona: undefined });
  await a.waitFor("Create a new persona");
  record("first-run-choose", a.frame(), "First run, no persona: the new-persona picker (Create / Import from OpenClaw).");
  await a.pressUntil(ENTER, "Persona Name");
  record("wizard-name", a.frame(), "Wizard step: persona name, with the examples card and the validity hint.");
  await a.type("carol");
  await a.pressUntil(ENTER, "Identity");
  record("wizard-identity", a.frame(), "Wizard step after the name: the one-line identity question.");
  a.instance.unmount();
}

// 2. Chat with no history (bob), slash menu, key inspector.
{
  const c = await mount({ startPersona: "bob" });
  await c.waitFor("Say something to bob");
  record("chat-empty", c.frame(), "Chat screen for a persona with no history (empty-state hint, prompt box, footer).");
  await c.pressUntil("/", "/stop");
  await sleep(150);
  record("chat-slash", c.frame(), `Chat screen with the slash-command menu open (typed "/").`);
  await c.press("\x15"); // Ctrl-U: clear the box
  await c.press(CTRL_K);
  await sleep(200);
  record("chat-key-inspector", c.frame(), "Chat screen with the key inspector open (Ctrl-K), no keys pressed yet.");
  await c.press(CTRL_K);
  await sleep(200);
  c.instance.unmount();
}

// 2b. Chat with a transcript (the seeded turns).
{
  const t = await mount({ startPersona: "alice" });
  await t.waitFor("what is on the plan today?");
  await sleep(300);
  record("chat-transcript", t.frame(), "Chat screen with two seeded turns (user + assistant, fixed timestamps 09:30 UTC).");
  t.instance.unmount();
}

// 3. Settings walk: dashboard → configure → identity choose → editor.
{
  const d = await mount({ startPersona: "alice" });
  await d.waitFor("autostart: login");
  await d.pressUntil(CTRL_S, "PHANTOMS");
  record("dashboard", d.frame(), "Settings dashboard: persona table (2 phantoms), HOST block, footer badges.");
  await d.pressUntil("c", "Autostart");
  await sleep(400);
  record("configure", d.frame(), "Configure screen for alice: settings rows with badges + live STATUS block.");
  await d.press(DOWN); await d.press(DOWN); await d.press(DOWN);
  await sleep(100);
  record("configure-identity-row", d.frame(), "Configure screen with the Identity row selected.");
  await d.press(ENTER);
  await sleep(500);
  record("identity-choose", d.frame(), "Identity file picker dialog (SOUL.md / IDENTITY.md / AGENTS.md).");
  d.instance.unmount();
}

// 4. Doctor, system, new-persona, remove confirm.
{
  const e = await mount({ startPersona: "alice" });
  await e.waitFor("autostart: login");
  await e.pressUntil(CTRL_S, "PHANTOMS");
  await e.pressUntil("d", "▸ doctor");
  await e.waitFor("CORE");
  await sleep(300);
  record("doctor", e.frame(), "Doctor screen for alice: CORE / CHANNELS / INTEGRATIONS checks and STATUS block.");
  e.instance.unmount();
}
{
  const e = await mount({ startPersona: "alice" });
  await e.waitFor("autostart: login");
  await e.pressUntil(CTRL_S, "PHANTOMS");
  await e.pressUntil("S", "▸ system");
  await e.waitFor("SERVICES");
  await sleep(300);
  record("system", e.frame(), "System screen, overview tab: SERVICES table (clock reading normalised to <TIME>).");
  e.instance.unmount();
}
{
  const e = await mount({ startPersona: "alice" });
  await e.waitFor("autostart: login");
  await e.pressUntil(CTRL_S, "PHANTOMS");
  await e.pressUntil("n", "What do you want to do?");
  record("new-persona", e.frame(), "New-persona picker reached from the dashboard (n): Create / Import / Restore.");
  e.instance.unmount();
}
{
  const e = await mount({ startPersona: "alice" });
  await e.waitFor("autostart: login");
  await e.pressUntil(CTRL_S, "PHANTOMS");
  await e.pressUntil(DOWN, "bob");
  await e.press("x");
  await sleep(400);
  record("remove-confirm", e.frame(), "Remove confirmation dialog for bob (typed-name confirm, danger screen).");
  e.instance.unmount();
}
{
  const e = await mount({ startPersona: "alice" });
  await e.waitFor("autostart: login");
  await e.pressUntil(CTRL_S, "PHANTOMS");
  await e.pressUntil("c", "Autostart");
  for (let i = 0; i < 9; i++) await e.press(DOWN);
  await e.pressUntil(ENTER, "▸ mcp");
  await sleep(300);
  record("mcp-servers", e.frame(), "MCP servers screen for alice with no servers registered.");
  e.instance.unmount();
}

// ── write the golden frames ────────────────────────────────────────────────
mkdirSync(outDir, { recursive: true });
for (const f of frames) {
  writeFileSync(join(outDir, `${f.name}.txt`), f.text + "\n", "utf8");
}
writeFileSync(
  join(outDir, "manifest.json"),
  JSON.stringify(
    {
      recordedFrom: `${SOURCE_REF} (Ink TUI, before any TypeScript is deleted)`,
      size: { cols: COLS, rows: ROWS },
      placeholders: ["<ROOT>", "<VERSION>", "<TIME>"],
      fixture: "two persona dirs (alice default+brain record, bob bare), no channels, TZ=UTC, PATH without harness binaries, systemctl stub reports inactive",
      frames: frames.map((f) => ({
        name: f.name,
        file: `${f.name}.txt`,
        note: f.note,
      })),
    },
    null,
    2,
  ) + "\n",
  "utf8",
);
console.log(`wrote ${frames.length} frames to ${outDir}`);
rmSync(root, { recursive: true, force: true });
process.exit(0);
