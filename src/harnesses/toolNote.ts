/**
 * Shared tool-call note formatter (issue #218).
 *
 * Every harness adapter (claude, codex, gemini, pi) emits a `progress` chunk
 * when the model invokes a tool. That note becomes the `title` of the ACP
 * `tool_call` update Zed renders in its agent panel. Historically each adapter
 * built a bare `"tool: <name>"` string inline (codex didn't even capture the
 * name), so the panel showed undifferentiated labels — you couldn't tell
 * `Bash: git status` from `Bash: rm -rf /`.
 *
 * This module centralises the formatting so the per-tool rules live in ONE
 * place and every harness benefits. Adapters are responsible only for the
 * (per-harness, differently-shaped) extraction of the tool name + raw input;
 * they hand both here and get back a single-line, length-capped title.
 *
 * Design notes:
 *   - Backward compatible: when no useful detail can be extracted we return the
 *     exact legacy `"tool: <name>"` (or bare `"tool"`) string, so existing
 *     /status wording and tests are unchanged. The richer `"<Name>: <detail>"`
 *     shape is purely additive — it only appears when args are present.
 *   - Extraction keys on well-known INPUT FIELD NAMES (command, file_path,
 *     query…) rather than per-harness tool names, so one rule set works across
 *     all adapters even though their event shapes differ.
 *   - Minimal redaction by design (Andrew's call on #218): we truncate and
 *     collapse whitespace; we do NOT attempt secret masking. Keep this in mind
 *     before surfacing inputs to any noisier sink than the Zed panel.
 *   - Never throws. Bad/partial input degrades to the legacy label.
 */

/**
 * Max length of a rendered tool-call title, including the name prefix.
 *
 * Raised 80 → 160 (Andrew, 2026-07-12): 80 clipped mid-argument on ordinary
 * calls (a `curl` with a header, a long file path), so the panel showed the
 * tool name and little else. Note the redaction caveat above — a longer cap
 * surfaces MORE of the raw args, so keep this sink (the editor panel) in mind
 * before raising it further.
 */
export const MAX_TOOL_NOTE_LEN = 160;

/**
 * ACP `ToolKind` — drives the per-tool icon Zed renders in its agent panel.
 * Matches the ACP `ToolKind` enum exactly; `other` is the safe catch-all.
 */
export type ToolKind =
  | "read"
  | "edit"
  | "delete"
  | "move"
  | "search"
  | "execute"
  | "fetch"
  | "other";

/** A file location the editor can render as a clickable jump-to-file link. */
export interface ToolLocation {
  /**
   * The path the editor should open. As extracted here it is whatever the
   * harness tool arg contained — usually relative to the session cwd
   * (`src/foo.ts`), occasionally already absolute. The ACP boundary
   * (`toAbsoluteLocations` in connectors/acp/protocol.ts) resolves relative
   * paths against the session cwd so the wire always carries an ABSOLUTE path,
   * as the ACP `ToolCallLocation.path` spec requires.
   */
  path: string;
  /** 1-based line to jump to, when known. Optional — file open still works. */
  line?: number;
}

/**
 * Structured tool-call detail (issue #231, Part 2). A superset of the
 * legacy `buildToolNote` string: `title` is byte-identical to what
 * `buildToolNote` returns, and the extra fields drive the ACP panel's
 * icon (`kind`) and clickable paths (`locations`).
 */
export interface ToolCallDetail {
  /** Single-line, length-capped title — identical to `buildToolNote(...)`. */
  title: string;
  /**
   * The tool's own name as the harness reported it (collapsed, not
   * normalised), when it reported one at all. `title` is presentational and
   * ambiguous — `"tool: bash"` and `"Bash: git status"` put the name on
   * opposite sides of the colon — so any consumer that needs to REASON about
   * which tool ran reads this instead of parsing the title.
   */
  name?: string;
  /** ACP ToolKind, used for the panel icon. */
  kind: ToolKind;
  /** File paths to surface as clickable links. Empty for non-file tools. */
  locations: ToolLocation[];
  /**
   * Optional richer preview body. Intentionally left unpopulated for now:
   * the only readily-available preview is the raw command/args, and
   * surfacing more of a Bash command than the (already-truncated, un-masked)
   * title does would reopen the secret-masking question flagged as a
   * carry-over in #218 Part 1 / #231. The field is plumbed so the wire type
   * is complete; populate it once redaction lands.
   */
  content?: string;
  /**
   * The short description the MODEL wrote for this call (claude's Bash
   * `description`, a sub-agent's `description`), collapsed, at most 200
   * chars. Free text, so it is NOT safe as-is: a display sink must redact and
   * clip it (the PhantomChat activity bubble does). Absent when the call had
   * none.
   */
  description?: string;
  /**
   * For a shell command: the program it runs (`gh`, `kubectl`), the basename
   * of its first real word after `cd … &&`, env assignments and wrappers like
   * `sudo`/`timeout`. Only a plain identifier is kept, never an argument.
   */
  program?: string;
  /**
   * For a shell command whose program (and subcommand) is in the built-in
   * phrasebook: a fixed plain-English line ("Checking a PR"). Always one of
   * the phrasebook's own strings, never text taken from the command, so it
   * is safe to show as-is. Absent for commands the phrasebook does not know.
   */
  phrase?: string;
}

function isRecord(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

/** Collapse all runs of whitespace (incl. newlines) to single spaces + trim. */
function collapse(s: string): string {
  return s.replace(/\s+/g, " ").trim();
}

/**
 * Pull the first usable string from `input` across a list of candidate keys.
 * Handles plain strings and string arrays (codex shell `command` is an array
 * of argv tokens). Returns undefined if nothing usable is present.
 */
function firstField(
  input: Record<string, unknown>,
  keys: readonly string[],
): string | undefined {
  for (const key of keys) {
    const v = input[key];
    if (typeof v === "string") {
      const c = collapse(v);
      if (c) return c;
    } else if (Array.isArray(v)) {
      const joined = collapse(
        v.filter((x): x is string => typeof x === "string").join(" "),
      );
      if (joined) return joined;
    }
  }
  return undefined;
}

/**
 * Extract a human-meaningful detail string from a tool's raw input, keyed on
 * common field names so it works regardless of which harness produced it.
 */
function extractToolDetail(input: unknown): string | undefined {
  if (!isRecord(input)) return undefined;

  // Shell/command tools (Bash, shell, run_shell_command, bash…)
  const command = firstField(input, ["command", "cmd"]);
  if (command) return command;

  // File tools (Read/Edit/Write, read_file/write_file/replace…)
  const path = firstField(input, [
    "file_path",
    "filePath",
    "path",
    "absolute_path",
  ]);
  if (path) return path;

  // Search tools (Grep/Glob, search…)
  const pattern = firstField(input, ["pattern", "query"]);
  if (pattern) return pattern;

  // Sub-agent / task delegation (Agent/Task): subagent + a prompt snippet.
  const subagent = firstField(input, ["subagent_type", "description"]);
  const prompt = firstField(input, ["prompt"]);
  if (subagent && prompt) return `${subagent} — ${prompt}`;
  if (subagent) return subagent;
  if (prompt) return prompt;

  // Web tools
  const url = firstField(input, ["url"]);
  if (url) return url;

  return undefined;
}

function truncate(s: string, max: number): string {
  if (s.length <= max) return s;
  if (max <= 1) return "…";
  return `${s.slice(0, max - 1)}…`;
}

/**
 * Build the progress note (ACP tool_call title) for a tool invocation.
 *
 * @param toolName the tool's name, if the harness captured it
 * @param input    the tool's raw arguments object (any shape; may be missing)
 */
export function buildToolNote(
  toolName: string | undefined,
  input?: unknown,
): string {
  const name = typeof toolName === "string" ? collapse(toolName) : "";

  if (name) {
    const detail = extractToolDetail(input);
    if (detail) return truncate(`${name}: ${detail}`, MAX_TOOL_NOTE_LEN);
    // No detail → preserve the exact legacy label for back-compat.
    return `tool: ${name}`;
  }

  // No name at all (some codex/pi events) → legacy bare fallback.
  return "tool";
}

/**
 * Tool NAME → ToolKind. Keyed on the normalised name (lowercased, spaces and
 * hyphens folded to `_`) so the many per-harness spellings of the same tool
 * collapse to one entry (Read/read_file/readFile → `read`).
 */
const KIND_BY_NAME: Readonly<Record<string, ToolKind>> = {
  read: "read",
  read_file: "read",
  readfile: "read",
  view: "read",
  cat: "read",
  edit: "edit",
  multiedit: "edit",
  write: "edit",
  write_file: "edit",
  writefile: "edit",
  create_file: "edit",
  replace: "edit",
  str_replace: "edit",
  str_replace_editor: "edit",
  apply_patch: "edit",
  notebookedit: "edit",
  bash: "execute",
  shell: "execute",
  run_shell_command: "execute",
  run_command: "execute",
  run_terminal_cmd: "execute",
  exec: "execute",
  execute: "execute",
  run: "execute",
  grep: "search",
  glob: "search",
  search: "search",
  grep_search: "search",
  file_search: "search",
  codebase_search: "search",
  find: "search",
  webfetch: "fetch",
  web_fetch: "fetch",
  fetch: "fetch",
  websearch: "fetch",
  web_search: "fetch"
};

/** Field names whose value is a file path the editor can open. */
const PATH_KEYS = [
  "file_path",
  "filePath",
  "path",
  "absolute_path",
  "notebook_path"
] as const;

/** Normalise a tool name for KIND_BY_NAME lookup. */
function normaliseName(name: string): string {
  return name.toLowerCase().replace(/[\s-]+/g, "_");
}

/**
 * Verbs that, on their own, mean this tool SENDS something.
 *
 * Matched as whole TOKENS of the tool name (`mcp__gmail__send_email` →
 * `mcp`,`gmail`,`send`,`email`), never as substrings: substring matching made
 * `gmail_read_email`, `slack_list_messages` and `postgres_query` all look like
 * sends, which silently disabled the gate on the most common boundaries there
 * are (Kai + Lena, #587 review).
 */
const SEND_VERBS = [
  "send",
  "notify",
  "reply",
  "tweet",
  "dm",
  "publish",
  "broadcast",
  "compose",
  "forward"
] as const;

/**
 * Verbs that only mean "send" when they carry an object: `post_message` sends,
 * `get_post` and `postgres_query` do not. Never sufficient alone.
 *
 * `add`/`write`/`append`/`update` are here because the most common transmit
 * tools in practice do not say "send" at all: the official GitHub MCP surface
 * publishes with `add_issue_comment`, `add_pull_request_review_comment` and
 * `discussion_comment_write` (Kai, #587 review). Missing those recreates the
 * exact blind-send this carve-out exists to prevent — the draft is dropped
 * from the stream AND from `finalText` while the tool publishes it anyway,
 * leaving the principal with no copy of what went out. Alone they are far too
 * broad (`write_file`, `add_label`, `update_config`), so like `post` they are
 * only a send when a transmit OBJECT appears with them.
 */
const QUALIFIED_SEND_VERBS = ["post", "share", "create", "add", "write", "append", "update"] as const;

/** Objects that turn a qualified verb into a send, and glue onto any verb. */
const TRANSMIT_OBJECTS = [
  "message",
  "messages",
  "mail",
  "mails",
  "email",
  "emails",
  "sms",
  "text",
  "texts",
  "notification",
  "notifications",
  "dm",
  "dms",
  "comment",
  "comments",
  "reply",
  "replies",
  "status",
  "tweet",
  "post",
  "chat",
  // Publishing prose to a tracker is a transmit too: `create_issue` and
  // `add_pull_request_review_comment` put composed text in front of third
  // parties exactly like `send_email` does.
  "issue",
  "issues",
  "discussion",
  "discussions",
  "review",
  "reviews",
  "thread",
  "threads"
] as const;

/**
 * Verbs that READ. Their presence vetoes the carve-out outright: a name like
 * `list_sent_messages` inspects a mailbox, it does not write to one, and the
 * safe side of this decision is always "keep gating".
 */
const READ_VERBS = [
  "read",
  "list",
  "get",
  "search",
  "fetch",
  "query",
  "view",
  "browse",
  "download",
  "find",
  "select",
  "show",
  "count"
] as const;

/** Split a tool name into lowercase word tokens, splitting camelCase too. */
function nameTokens(name: string): string[] {
  return name
    .replace(/([a-z0-9])([A-Z])/g, "$1_$2")
    .toLowerCase()
    .split(/[^a-z0-9]+/)
    .filter(Boolean);
}

/** `sendmessage`, `sendEmail` → a verb glued directly onto its object. */
function isGluedSend(token: string, verbs: readonly string[]): boolean {
  return verbs.some(
    (verb) =>
      token.length > verb.length &&
      token.startsWith(verb) &&
      TRANSMIT_OBJECTS.includes(token.slice(verb.length) as never)
  );
}

/**
 * Does this tool transmit user-visible content to a third party?
 *
 * These matter to the narration gate (#580). Text written immediately before
 * such a call is far more likely to be the PAYLOAD — a draft the principal
 * asked for in the recipient's language — than narration about the call, and
 * the reply-language rule explicitly protects that draft ("text you compose
 * FOR a third party is still written in that party's language").
 *
 * Deliberately narrow in BOTH directions: each match costs the gate a real
 * boundary, so the classifier keys on send-class VERBS (`send`, `notify`,
 * `post_message`) and never on the bare nouns `mail`/`message`/`post` that a
 * read or search tool carries just as often. Returns false when the name is
 * missing: an unnamed tool is not evidence of a send, and defaulting to true
 * would silently disable the gate for any harness that omits names.
 */
export function toolTransmitsContent(name: string | undefined): boolean {
  if (!name) return false;
  const tokens = nameTokens(name);
  if (tokens.length === 0) return false;
  if (tokens.some((t) => READ_VERBS.includes(t as never))) return false;

  for (const [index, token] of tokens.entries()) {
    if (SEND_VERBS.includes(token as never)) return true;
    if (isGluedSend(token, SEND_VERBS)) return true;
    // The object may sit on EITHER side of the verb: `add_issue_comment` puts
    // it after, `discussion_comment_write` puts it before. Requiring it after
    // silently missed every trailing-verb name.
    const qualified =
      QUALIFIED_SEND_VERBS.includes(token as never) &&
      tokens.some((rest, i) => i !== index && TRANSMIT_OBJECTS.includes(rest as never));
    if (qualified) return true;
    if (isGluedSend(token, QUALIFIED_SEND_VERBS)) return true;
  }
  return false;
}

/**
 * Map a tool to its ACP `kind`. Prefers the tool NAME (Read→read, Bash→execute)
 * and falls back to input FIELD names when the name is unknown/absent, mirroring
 * how {@link buildToolNote} extracts detail. Defaults to `other`.
 */
function classifyKind(name: string, input: unknown): ToolKind {
  if (name) {
    const direct = KIND_BY_NAME[normaliseName(name)];
    if (direct) return direct;
  }
  if (isRecord(input)) {
    if (firstField(input, ["command", "cmd"])) return "execute";
    if (firstField(input, ["pattern", "query"])) return "search";
    if (firstField(input, ["url"])) return "fetch";
    if (firstField(input, PATH_KEYS)) return "read";
  }
  return "other";
}

/**
 * Extract clickable file locations from a tool's raw input. De-duplicates and
 * ignores anything that isn't a non-empty string path. Returns [] when the
 * tool touches no files (shell/search/web tools).
 */
function extractLocations(input: unknown): ToolLocation[] {
  if (!isRecord(input)) return [];
  const locations: ToolLocation[] = [];
  const seen = new Set<string>();
  for (const key of PATH_KEYS) {
    const v = input[key];
    if (typeof v !== "string") continue;
    const path = collapse(v);
    if (!path || seen.has(path)) continue;
    seen.add(path);
    locations.push({ path });
  }
  return locations;
}

/**
 * Build the structured tool-call detail (issue #231, Part 2).
 *
 * `title` is byte-identical to {@link buildToolNote} — existing string-only
 * consumers (and #218's tests) are unaffected. The extra fields are additive:
 *   - `kind`      → the ACP panel icon
 *   - `locations` → clickable jump-to-file paths
 * Never throws; bad/partial input degrades to `{ kind: 'other', locations: [] }`.
 *
 * @param toolName the tool's name, if the harness captured it
 * @param input    the tool's raw arguments object (any shape; may be missing)
 */
export function buildToolCall(
  toolName: string | undefined,
  input?: unknown
): ToolCallDetail {
  const name = typeof toolName === "string" ? collapse(toolName) : "";
  const description = extractDescription(input);
  const { program, phrase } = extractCommand(input);
  return {
    title: buildToolNote(toolName, input),
    ...(name ? { name } : {}),
    kind: classifyKind(name, input),
    locations: extractLocations(input),
    ...(description ? { description } : {}),
    ...(program ? { program } : {}),
    ...(phrase ? { phrase } : {})
  };
}

/** The model's own one-line description of the call, if it wrote one. */
function extractDescription(input: unknown): string | undefined {
  if (!isRecord(input)) return undefined;
  const v = input.description;
  if (typeof v !== "string") return undefined;
  const c = collapse(v);
  return c ? c.slice(0, 200) : undefined;
}

/** Words that wrap the real program: skip them (and `timeout`'s duration). */
const COMMAND_WRAPPERS = new Set(["sudo", "env", "nohup", "time", "exec", "command", "nice", "timeout", "xargs"]);
const SHELLS = new Set(["bash", "sh", "zsh", "dash"]);
const PROGRAM_RE = /^[A-Za-z0-9][A-Za-z0-9._+-]{0,29}$/;
/**
 * Shell keywords that open a command position: the real command follows
 * (`if gh …`, `do curl …`, `! grep …`). Skipped like a wrapper.
 */
const LEADING_KEYWORDS = new Set(["if", "elif", "while", "until", "then", "do", "else", "!"]);
/**
 * Segments that run nothing worth showing: directory moves, shell state,
 * loop headers (`for f in …` — its words are a list, not a command), block
 * closers and bare tests. Skipped so the next segment names the program.
 */
const SKIPPED_SEGMENT_HEADS = new Set([
  "cd", "pushd", "popd", "export", "set", "unset", "source", ".", "local", "declare", "shopt",
  "for", "select", "done", "fi", "esac", "}", ")", "[", "[[", "test", "true", "false", ":",
]);

/**
 * Plain-English lines for well-known programs. A key is `program`,
 * `program sub` or `program sub sub2`; the value is the line shown. Lookups
 * are EXACT matches on the words after the program, and the line shown is
 * always the table's own string — never text from the command — so nothing
 * the command carries (a token, a path, a URL) can reach the bubble.
 */
export const PHRASEBOOK: Readonly<Record<string, string>> = {
  // GitHub
  "gh pr view": "Checking a PR", "gh pr list": "Listing PRs", "gh pr create": "Opening a PR",
  "gh pr merge": "Merging a PR", "gh pr checks": "Checking PR CI", "gh pr diff": "Reading a PR diff",
  "gh pr review": "Reviewing a PR", "gh pr edit": "Editing a PR", "gh pr comment": "Commenting on a PR",
  "gh pr checkout": "Checking out a PR", "gh pr": "Working on a PR",
  "gh run list": "Listing CI runs", "gh run view": "Checking a CI run", "gh run watch": "Watching a CI run",
  "gh run rerun": "Re-running CI", "gh run": "Checking CI",
  "gh workflow run": "Starting a workflow", "gh workflow": "Checking workflows",
  "gh issue view": "Reading an issue", "gh issue list": "Listing issues", "gh issue create": "Opening an issue",
  "gh issue comment": "Commenting on an issue", "gh issue": "Working on an issue",
  "gh release": "Checking releases", "gh repo": "Checking a repo", "gh api": "Calling the GitHub API",
  "gh auth": "Checking GitHub login", "gh": "Using GitHub",
  // git
  "git status": "Checking git status", "git log": "Reading git history", "git diff": "Comparing changes",
  "git show": "Reading a commit", "git fetch": "Fetching from git", "git pull": "Pulling changes",
  "git push": "Pushing a branch", "git commit": "Committing changes", "git add": "Staging changes",
  "git checkout": "Switching branches", "git switch": "Switching branches", "git branch": "Checking branches",
  "git clone": "Cloning a repo", "git merge": "Merging changes", "git rebase": "Rebasing a branch",
  "git stash": "Stashing changes", "git reset": "Resetting changes", "git tag": "Checking tags",
  "git rev-parse": "Checking git state", "git remote": "Checking remotes", "git": "Using git",
  // containers and clusters
  "kubectl get": "Checking the cluster", "kubectl describe": "Inspecting the cluster",
  "kubectl logs": "Reading pod logs", "kubectl apply": "Applying cluster changes",
  "kubectl delete": "Deleting cluster resources", "kubectl rollout": "Checking a rollout",
  "kubectl exec": "Running inside a pod", "kubectl top": "Checking cluster load", "kubectl": "Using the cluster",
  "helm": "Using Helm", "terraform plan": "Planning infra changes", "terraform apply": "Applying infra changes",
  "terraform": "Using Terraform",
  "docker ps": "Checking containers", "docker logs": "Reading container logs", "docker build": "Building an image",
  "docker run": "Running a container", "docker pull": "Pulling an image", "docker push": "Pushing an image",
  "docker compose": "Managing containers", "docker": "Using Docker",
  // services and the box
  "systemctl status": "Checking a service", "systemctl restart": "Restarting a service",
  "systemctl start": "Starting a service", "systemctl stop": "Stopping a service", "systemctl": "Managing services",
  "journalctl": "Reading service logs", "ps": "Checking processes", "top": "Checking processes",
  "df": "Checking disk space", "du": "Checking disk usage", "free": "Checking memory use", "uptime": "Checking the system",
  "ssh": "Connecting to a server", "scp": "Copying files", "rsync": "Syncing files",
  "ping": "Checking the network", "dig": "Looking up DNS", "nslookup": "Looking up DNS", "openssl": "Checking certificates",
  // web and data
  "curl": "Fetching from the web", "wget": "Downloading a file", "jq": "Reading JSON", "yq": "Reading YAML",
  "sqlite3": "Querying a database", "psql": "Querying a database", "mysql": "Querying a database",
  // files
  "cat": "Reading a file", "head": "Reading a file", "tail": "Reading a file", "less": "Reading a file",
  "wc": "Counting lines", "ls": "Listing files", "tree": "Listing files", "find": "Finding files", "fd": "Finding files",
  "grep": "Searching files", "rg": "Searching files", "diff": "Comparing files",
  "cp": "Copying files", "mv": "Moving files", "rm": "Deleting files", "trash": "Deleting files", "mkdir": "Creating a folder",
  "chmod": "Changing permissions", "chown": "Changing ownership", "tar": "Packing files", "unzip": "Unpacking files",
  // builds and tests
  "bun test": "Running tests", "bun install": "Installing dependencies", "bun run": "Running a script",
  "npm test": "Running tests", "npm install": "Installing dependencies", "npm ci": "Installing dependencies",
  "npm run": "Running a script", "pnpm test": "Running tests", "pnpm install": "Installing dependencies",
  "pnpm run": "Running a script", "yarn test": "Running tests", "yarn install": "Installing dependencies",
  "pytest": "Running tests", "tsc": "Type-checking", "make": "Building", "cargo build": "Building",
  "cargo test": "Running tests", "go test": "Running tests", "go build": "Building",
  "python": "Running a script", "python3": "Running a script", "node": "Running a script",
  // phantombot and friends
  "phantombot memory": "Checking memory", "phantombot task": "Managing tasks",
  "phantombot notify": "Sending a notification", "phantombot vault": "Using the vault", "phantombot": "Using phantombot",
  "gog gmail": "Checking email", "gog calendar": "Checking the calendar", "gog drive": "Using Google Drive",
  "gog": "Using Google Workspace",
  // waiting
  "sleep": "Waiting", "date": "Checking the time",
};

/** The phrase for a program and the words after it, or undefined. */
function phraseFor(program: string, rest: readonly string[]): string | undefined {
  // Subcommand candidates: the first few non-option words. Options are
  // skipped (`gh -R x pr view`); an option's value may then be tried as a
  // subcommand, which is harmless: only an EXACT phrasebook key matches,
  // and the shown text is the key's value, never the word.
  const subs = rest.filter((w) => !w.startsWith("-")).slice(0, 3);
  for (let k = 0; k < Math.min(subs.length, 2); k++) {
    const two = `${program} ${subs[k]} ${subs[k + 1] ?? ""}`.trimEnd();
    const one = `${program} ${subs[k]}`;
    if (Object.hasOwn(PHRASEBOOK, two)) return PHRASEBOOK[two];
    if (Object.hasOwn(PHRASEBOOK, one)) return PHRASEBOOK[one];
  }
  return Object.hasOwn(PHRASEBOOK, program) ? PHRASEBOOK[program] : undefined;
}

/** What a shell command runs: its program and, when known, a fixed phrase. */
export interface CommandInfo {
  program?: string;
  phrase?: string;
}

/**
 * The program a shell command runs, as a bare identifier, or undefined.
 * Deliberately conservative: anything that does not look like a plain
 * program name is dropped rather than guessed at, so no argument, path
 * segment or token can come back out of here.
 */
export function programOfCommand(command: string): string | undefined {
  return commandInfo(command).program;
}

/**
 * `programOfCommand` plus the phrasebook line for it. The phrase is only
 * ever a phrasebook string; empty object when nothing safe can be said.
 */
export function commandInfo(command: string): CommandInfo {
  const segments = splitSegments(command);
  if (!segments) return {};
  // Each `&&`, `||`, `;` or `|` segment; the first that runs a real program.
  for (const segment of segments) {
    const words = segment.trim().split(/\s+/).filter(Boolean);
    let i = 0;
    while (i < words.length) {
      const w = words[i]!;
      if (/^[A-Za-z_][A-Za-z0-9_]*=/.test(w)) {
        // `FOO="a b c" gh`: whitespace splitting would cut a quoted, escaped
        // or substituted value into words and promote one of them to the
        // program slot. Only a plain unquoted value is skippable.
        if (/['"\\$`(){}]/.test(w)) return {};
        i++;
        continue;
      }
      if (w === "(" || w === "{") { i++; continue; }
      if (LEADING_KEYWORDS.has(w)) { i++; continue; }
      if (COMMAND_WRAPPERS.has(w)) {
        i++;
        // Wrapper options carry operands we cannot tell apart from the
        // program (`env -u VAR`, `sudo -u user`, `timeout -s TERM`): any
        // option at all means the shape is ambiguous, so say nothing.
        if (/^-/.test(words[i] ?? "")) return {};
        // `timeout 20 gh ...`: skip exactly one plain duration.
        if (w === "timeout" && /^\d+(\.\d+)?[smhd]?$/.test(words[i] ?? "")) i++;
        continue;
      }
      break;
    }
    const first = words[i];
    // `2>/tmp/x gh`, `> out gh`, `</etc/x gh`: a redirection before (or as)
    // the program slot carries a file path, not the program. Say nothing.
    if (words.slice(0, i + 1).some((w) => /[<>]/.test(w))) return {};
    if (!first || SKIPPED_SEGMENT_HEADS.has(first)) continue;
    // `case $x in a) … ;;`: arms look like commands but the shape is too
    // loose to read safely. Say nothing.
    if (first === "case") return {};
    // `bash -lc "gh pr view"` (codex's argv shape): look inside the script.
    if (SHELLS.has(first) && /^-\w*c$/.test(words[i + 1] ?? "")) {
      const inner = words.slice(i + 2).join(" ").replace(/^['"]|['"]$/g, "");
      return commandInfo(inner);
    }
    // A quote that does not close inside this word means a quoted path with
    // spaces: we cannot tell the program from its argument, so say nothing.
    if (/['"]/.test(first) && !/^(['"])[^'"]*\1$/.test(first)) return {};
    // URLs, user@host, host:path and the like are arguments, not programs.
    if (/[:@=$`\\]/.test(first)) return {};
    const base = first.replace(/^['"(]+|['")]+$/g, "").split("/").filter(Boolean).at(-1) ?? "";
    if (!PROGRAM_RE.test(base)) return {};
    const phrase = phraseFor(base, words.slice(i + 1));
    return phrase ? { program: base, phrase } : { program: base };
  }
  return {};
}

/**
 * Split a command on `&&`, `||`, `;` and `|` OUTSIDE quotes, stopping at an
 * unquoted `<<` (heredoc / here-string data follows). Undefined when a quote
 * never closes or a shell comment appears: then no segment boundary can be
 * trusted.
 */
function splitSegments(command: string): string[] | undefined {
  const out: string[] = [];
  let cur = "";
  let quote: string | undefined;
  for (let k = 0; k < command.length; k++) {
    const c = command[k]!;
    if (quote) {
      cur += c;
      if (c === quote) quote = undefined;
      else if (c === "\\" && quote === '"' && k + 1 < command.length) cur += command[++k]!;
      continue;
    }
    if (c === "\\" && k + 1 < command.length) { cur += c + command[++k]!; continue; }
    if (c === "'" || c === '"') { quote = c; cur += c; continue; }
    // An unquoted `#` starting a word opens a shell comment: its text is not
    // a command, and separators inside it are not boundaries. Say nothing.
    if (c === "#" && (k === 0 || /[\s;|&()<>]/.test(command[k - 1]!))) return undefined;
    const two = command.slice(k, k + 2);
    // `<<EOF` / `<<<word`: everything after is heredoc or here-string DATA,
    // never a command; its separators and quotes must not be read. Stop
    // here: the words before `<<` still name the program (`cat > f <<EOF`).
    if (two === "<<") break;
    if (two === "&&" || two === "||") { out.push(cur); cur = ""; k++; continue; }
    // `>|` is a clobbering redirect, not a pipe: its target must not start
    // a segment of its own.
    if (c === "|" && command[k - 1] === ">") return undefined;
    if (c === ";" || c === "|") { out.push(cur); cur = ""; continue; }
    cur += c;
  }
  if (quote) return undefined;
  out.push(cur);
  return out;
}

function extractCommand(input: unknown): CommandInfo {
  if (!isRecord(input)) return {};
  const command = firstField(input, ["command", "cmd"]);
  return command ? commandInfo(command) : {};
}
