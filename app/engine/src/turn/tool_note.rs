//! Shared tool-call note formatter (src/harnesses/toolNote.ts, issue #218).
//! Every harness adapter emits a `progress` chunk when the model invokes a
//! tool; `build_tool_call` gives that note its length-capped title, ACP kind,
//! clickable locations, description, program and phrasebook line.

use serde_json::Value;

pub const MAX_TOOL_NOTE_LEN: usize = 160;

/// A file location the editor can render as a clickable jump-to-file link.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ToolLocation {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
}

/// Structured tool-call detail (issue #231, Part 2). `title` is byte-identical
/// to `build_tool_note`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ToolCallDetail {
    pub title: String,
    pub name: Option<String>,
    pub kind: String,
    pub locations: Vec<ToolLocation>,
    pub content: Option<String>,
    pub description: Option<String>,
    pub program: Option<String>,
    pub phrase: Option<String>,
}

fn is_record(v: &Value) -> Option<&serde_json::Map<String, Value>> {
    v.as_object()
}

/// Collapse all runs of whitespace (incl. newlines) to single spaces + trim.
fn collapse(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_space = false;
    for c in s.chars() {
        if is_js_space(c) {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(c);
        }
    }
    out
}

fn is_js_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{FEFF}'
}

fn utf16_len(s: &str) -> usize {
    s.chars().map(|c| c.len_utf16()).sum()
}

/// JS `s.slice(0, max)` in UTF-16 units; a split surrogate pair drops the
/// dangling half.
fn utf16_slice(s: &str, start: usize, max: usize) -> String {
    let mut out = String::new();
    let mut pos = 0usize;
    let mut units = 0usize;
    for c in s.chars() {
        let n = c.len_utf16();
        if pos >= start && units + n <= max {
            out.push(c);
        }
        pos += n;
        units += n;
        if units >= max {
            break;
        }
    }
    out
}

/// First usable string from `input` across a list of candidate keys.
fn first_field(input: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    for key in keys {
        let Some(v) = input.get(*key) else { continue };
        if let Some(s) = v.as_str() {
            let c = collapse(s);
            if !c.is_empty() {
                return Some(c);
            }
        } else if let Some(items) = v.as_array() {
            let joined: Vec<&str> = items.iter().filter_map(|x| x.as_str()).collect();
            let c = collapse(&joined.join(" "));
            if !c.is_empty() {
                return Some(c);
            }
        }
    }
    None
}

fn extract_tool_detail(input: Option<&Value>) -> Option<String> {
    let input = input?.as_object()?;
    if let Some(command) = first_field(input, &["command", "cmd"]) {
        return Some(command);
    }
    if let Some(path) = first_field(input, &["file_path", "filePath", "path", "absolute_path"]) {
        return Some(path);
    }
    if let Some(pattern) = first_field(input, &["pattern", "query"]) {
        return Some(pattern);
    }
    let subagent = first_field(input, &["subagent_type", "description"]);
    let prompt = first_field(input, &["prompt"]);
    if let (Some(sub), Some(p)) = (&subagent, &prompt) {
        return Some(format!("{sub} — {p}"));
    }
    if let Some(sub) = subagent {
        return Some(sub);
    }
    if let Some(p) = prompt {
        return Some(p);
    }
    first_field(input, &["url"])
}

fn truncate(s: &str, max: usize) -> String {
    if utf16_len(s) <= max {
        return s.to_string();
    }
    if max <= 1 {
        return "…".to_string();
    }
    format!("{}…", utf16_slice(s, 0, max - 1))
}

/// Build the progress note (ACP tool_call title) for a tool invocation.
pub fn build_tool_note(tool_name: Option<&str>, input: Option<&Value>) -> String {
    let name = tool_name.map(collapse).unwrap_or_default();
    if !name.is_empty() {
        if let Some(detail) = extract_tool_detail(input) {
            return truncate(&format!("{name}: {detail}"), MAX_TOOL_NOTE_LEN);
        }
        return format!("tool: {name}");
    }
    "tool".to_string()
}

fn kind_by_name(name: &str) -> Option<&'static str> {
    const TABLE: &[(&str, &str)] = &[
        ("read", "read"),
        ("read_file", "read"),
        ("readfile", "read"),
        ("view", "read"),
        ("cat", "read"),
        ("edit", "edit"),
        ("multiedit", "edit"),
        ("write", "edit"),
        ("write_file", "edit"),
        ("writefile", "edit"),
        ("create_file", "edit"),
        ("replace", "edit"),
        ("str_replace", "edit"),
        ("str_replace_editor", "edit"),
        ("apply_patch", "edit"),
        ("notebookedit", "edit"),
        ("bash", "execute"),
        ("shell", "execute"),
        ("run_shell_command", "execute"),
        ("run_command", "execute"),
        ("run_terminal_cmd", "execute"),
        ("exec", "execute"),
        ("execute", "execute"),
        ("run", "execute"),
        ("grep", "search"),
        ("glob", "search"),
        ("search", "search"),
        ("grep_search", "search"),
        ("file_search", "search"),
        ("codebase_search", "search"),
        ("find", "search"),
        ("webfetch", "fetch"),
        ("web_fetch", "fetch"),
        ("fetch", "fetch"),
        ("websearch", "fetch"),
        ("web_search", "fetch"),
    ];
    TABLE.iter().find(|(k, _)| *k == name).map(|(_, v)| *v)
}

fn normalise_ws(name: &str) -> String {
    let mut out = String::new();
    let mut prev_ws = false;
    for c in name.chars() {
        if is_js_space(c) || c == '-' {
            if !prev_ws {
                out.push('_');
                prev_ws = true;
            }
        } else {
            prev_ws = false;
            out.push(c);
        }
    }
    out
}

fn normalise_name(name: &str) -> String {
    normalise_ws(name).to_lowercase()
}

const PATH_KEYS: &[&str] = &[
    "file_path",
    "filePath",
    "path",
    "absolute_path",
    "notebook_path",
];

const SEND_VERBS: &[&str] = &[
    "send",
    "notify",
    "reply",
    "tweet",
    "dm",
    "publish",
    "broadcast",
    "compose",
    "forward",
];

const QUALIFIED_SEND_VERBS: &[&str] = &[
    "post", "share", "create", "add", "write", "append", "update",
];

const TRANSMIT_OBJECTS: &[&str] = &[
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
    "issue",
    "issues",
    "discussion",
    "discussions",
    "review",
    "reviews",
    "thread",
    "threads",
];

const READ_VERBS: &[&str] = &[
    "read", "list", "get", "search", "fetch", "query", "view", "browse", "download", "find",
    "select", "show", "count",
];

/// Split a tool name into lowercase word tokens, splitting camelCase too.
fn name_tokens(name: &str) -> Vec<String> {
    let chars: Vec<char> = name.chars().collect();
    let mut split = String::with_capacity(name.len() + 8);
    for (i, c) in chars.iter().enumerate() {
        split.push(*c);
        if i + 1 < chars.len()
            && (c.is_ascii_lowercase() || c.is_ascii_digit())
            && chars[i + 1].is_ascii_uppercase()
        {
            split.push('_');
        }
    }
    split
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

fn is_glued_send(token: &str, verbs: &[&str]) -> bool {
    verbs.iter().any(|verb| {
        if token.len() <= verb.len() || !token.starts_with(verb) {
            return false;
        }
        let rest = &token[verb.len()..];
        !rest.is_empty() && TRANSMIT_OBJECTS.contains(&rest)
    })
}

/// Does this tool transmit user-visible content to a third party?
pub fn tool_transmits_content(name: Option<&str>) -> bool {
    let Some(name) = name else { return false };
    if name.is_empty() {
        return false;
    }
    let tokens = name_tokens(name);
    if tokens.is_empty() {
        return false;
    }
    if tokens.iter().any(|t| READ_VERBS.contains(&t.as_str())) {
        return false;
    }
    for (index, token) in tokens.iter().enumerate() {
        if SEND_VERBS.contains(&token.as_str()) {
            return true;
        }
        if is_glued_send(token, SEND_VERBS) {
            return true;
        }
        let qualified = QUALIFIED_SEND_VERBS.contains(&token.as_str())
            && tokens
                .iter()
                .enumerate()
                .any(|(i, rest)| i != index && TRANSMIT_OBJECTS.contains(&rest.as_str()));
        if qualified {
            return true;
        }
        if is_glued_send(token, QUALIFIED_SEND_VERBS) {
            return true;
        }
    }
    false
}

fn classify_kind(name: &str, input: Option<&Value>) -> String {
    if !name.is_empty() {
        if let Some(k) = kind_by_name(&normalise_name(name)) {
            return k.to_string();
        }
    }
    if let Some(record) = input.and_then(is_record) {
        if first_field(record, &["command", "cmd"]).is_some() {
            return "execute".to_string();
        }
        if first_field(record, &["pattern", "query"]).is_some() {
            return "search".to_string();
        }
        if first_field(record, &["url"]).is_some() {
            return "fetch".to_string();
        }
        if first_field(record, PATH_KEYS).is_some() {
            return "read".to_string();
        }
    }
    "other".to_string()
}

fn extract_locations(input: Option<&Value>) -> Vec<ToolLocation> {
    let Some(record) = input.and_then(is_record) else {
        return vec![];
    };
    let mut out: Vec<ToolLocation> = vec![];
    let mut seen: Vec<String> = vec![];
    for key in PATH_KEYS {
        let Some(v) = record.get(*key) else { continue };
        let Some(s) = v.as_str() else { continue };
        let path = collapse(s);
        if path.is_empty() || seen.iter().any(|x| x == &path) {
            continue;
        }
        seen.push(path.clone());
        out.push(ToolLocation { path, line: None });
    }
    out
}

fn extract_description(input: Option<&Value>) -> Option<String> {
    let record = input?.as_object()?;
    let v = record.get("description")?.as_str()?;
    let c = collapse(v);
    if c.is_empty() {
        None
    } else {
        Some(utf16_slice(&c, 0, 200))
    }
}

/// Build the structured tool-call detail (issue #231, Part 2).
pub fn build_tool_call(tool_name: Option<&str>, input: Option<&Value>) -> ToolCallDetail {
    let name = tool_name.map(collapse).unwrap_or_default();
    let description = extract_description(input);
    let command = extract_command(input);
    ToolCallDetail {
        title: build_tool_note(tool_name, input),
        name: if name.is_empty() {
            None
        } else {
            Some(name.clone())
        },
        kind: classify_kind(&name, input),
        locations: extract_locations(input),
        content: None,
        description,
        program: command.program,
        phrase: command.phrase,
    }
}

/// Plain-English lines for well-known programs (`PHRASEBOOK`).
pub const PHRASEBOOK: &[(&str, &str)] = &[
    // GitHub
    ("gh pr view", "Checking a PR"),
    ("gh pr list", "Listing PRs"),
    ("gh pr create", "Opening a PR"),
    ("gh pr merge", "Merging a PR"),
    ("gh pr checks", "Checking PR CI"),
    ("gh pr diff", "Reading a PR diff"),
    ("gh pr review", "Reviewing a PR"),
    ("gh pr edit", "Editing a PR"),
    ("gh pr comment", "Commenting on a PR"),
    ("gh pr checkout", "Checking out a PR"),
    ("gh pr", "Working on a PR"),
    ("gh run list", "Listing CI runs"),
    ("gh run view", "Checking a CI run"),
    ("gh run watch", "Watching a CI run"),
    ("gh run rerun", "Re-running CI"),
    ("gh run", "Checking CI"),
    ("gh workflow run", "Starting a workflow"),
    ("gh workflow", "Checking workflows"),
    ("gh issue view", "Reading an issue"),
    ("gh issue list", "Listing issues"),
    ("gh issue create", "Opening an issue"),
    ("gh issue comment", "Commenting on an issue"),
    ("gh issue", "Working on an issue"),
    ("gh release", "Checking releases"),
    ("gh repo", "Checking a repo"),
    ("gh api", "Calling the GitHub API"),
    ("gh auth", "Checking GitHub login"),
    ("gh", "Using GitHub"),
    // git
    ("git status", "Checking git status"),
    ("git log", "Reading git history"),
    ("git diff", "Comparing changes"),
    ("git show", "Reading a commit"),
    ("git fetch", "Fetching from git"),
    ("git pull", "Pulling changes"),
    ("git push", "Pushing a branch"),
    ("git commit", "Committing changes"),
    ("git add", "Staging changes"),
    ("git checkout", "Switching branches"),
    ("git switch", "Switching branches"),
    ("git branch", "Checking branches"),
    ("git clone", "Cloning a repo"),
    ("git merge", "Merging changes"),
    ("git rebase", "Rebasing a branch"),
    ("git stash", "Stashing changes"),
    ("git reset", "Resetting changes"),
    ("git tag", "Checking tags"),
    ("git rev-parse", "Checking git state"),
    ("git remote", "Checking remotes"),
    ("git", "Using git"),
    // containers and clusters
    ("kubectl get", "Checking the cluster"),
    ("kubectl describe", "Inspecting the cluster"),
    ("kubectl logs", "Reading pod logs"),
    ("kubectl apply", "Applying cluster changes"),
    ("kubectl delete", "Deleting cluster resources"),
    ("kubectl rollout", "Checking a rollout"),
    ("kubectl exec", "Running inside a pod"),
    ("kubectl top", "Checking cluster load"),
    ("kubectl", "Using the cluster"),
    ("helm", "Using Helm"),
    ("terraform plan", "Planning infra changes"),
    ("terraform apply", "Applying infra changes"),
    ("terraform", "Using Terraform"),
    ("docker ps", "Checking containers"),
    ("docker logs", "Reading container logs"),
    ("docker build", "Building an image"),
    ("docker run", "Running a container"),
    ("docker pull", "Pulling an image"),
    ("docker push", "Pushing an image"),
    ("docker compose", "Managing containers"),
    ("docker", "Using Docker"),
    // services and the box
    ("systemctl status", "Checking a service"),
    ("systemctl restart", "Restarting a service"),
    ("systemctl start", "Starting a service"),
    ("systemctl stop", "Stopping a service"),
    ("systemctl", "Managing services"),
    ("journalctl", "Reading service logs"),
    ("ps", "Checking processes"),
    ("top", "Checking processes"),
    ("df", "Checking disk space"),
    ("du", "Checking disk usage"),
    ("free", "Checking memory use"),
    ("uptime", "Checking the system"),
    ("ssh", "Connecting to a server"),
    ("scp", "Copying files"),
    ("rsync", "Syncing files"),
    ("ping", "Checking the network"),
    ("dig", "Looking up DNS"),
    ("nslookup", "Looking up DNS"),
    ("openssl", "Checking certificates"),
    // web and data
    ("curl", "Fetching from the web"),
    ("wget", "Downloading a file"),
    ("jq", "Reading JSON"),
    ("yq", "Reading YAML"),
    ("sqlite3", "Querying a database"),
    ("psql", "Querying a database"),
    ("mysql", "Querying a database"),
    // files
    ("cat", "Reading a file"),
    ("head", "Reading a file"),
    ("tail", "Reading a file"),
    ("less", "Reading a file"),
    ("wc", "Counting lines"),
    ("ls", "Listing files"),
    ("tree", "Listing files"),
    ("find", "Finding files"),
    ("fd", "Finding files"),
    ("grep", "Searching files"),
    ("rg", "Searching files"),
    ("diff", "Comparing files"),
    ("cp", "Copying files"),
    ("mv", "Moving files"),
    ("rm", "Deleting files"),
    ("trash", "Deleting files"),
    ("mkdir", "Creating a folder"),
    ("chmod", "Changing permissions"),
    ("chown", "Changing ownership"),
    ("tar", "Packing files"),
    ("unzip", "Unpacking files"),
    // builds and tests
    ("bun test", "Running tests"),
    ("bun install", "Installing dependencies"),
    ("bun run", "Running a script"),
    ("npm test", "Running tests"),
    ("npm install", "Installing dependencies"),
    ("npm ci", "Installing dependencies"),
    ("npm run", "Running a script"),
    ("pnpm test", "Running tests"),
    ("pnpm install", "Installing dependencies"),
    ("pnpm run", "Running a script"),
    ("yarn test", "Running tests"),
    ("yarn install", "Installing dependencies"),
    ("pytest", "Running tests"),
    ("tsc", "Type-checking"),
    ("make", "Building"),
    ("cargo build", "Building"),
    ("cargo test", "Running tests"),
    ("go test", "Running tests"),
    ("go build", "Building"),
    ("python", "Running a script"),
    ("python3", "Running a script"),
    ("node", "Running a script"),
    // phantombot and friends
    ("phantombot memory", "Checking memory"),
    ("phantombot task", "Managing tasks"),
    ("phantombot notify", "Sending a notification"),
    ("phantombot vault", "Using the vault"),
    ("phantombot", "Using phantombot"),
    ("gog gmail", "Checking email"),
    ("gog calendar", "Checking the calendar"),
    ("gog drive", "Using Google Drive"),
    ("gog", "Using Google Workspace"),
    // waiting
    ("sleep", "Waiting"),
    ("date", "Checking the time"),
];

fn phrase_lookup(key: &str) -> Option<&'static str> {
    PHRASEBOOK.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

fn phrase_for(program: &str, rest: &[&str]) -> Option<String> {
    let subs: Vec<&str> = rest
        .iter()
        .copied()
        .filter(|w| !w.starts_with('-'))
        .take(3)
        .collect();
    let limit = subs.len().min(2);
    for k in 0..limit {
        let tail = subs.get(k + 1).copied().unwrap_or("");
        let two = format!("{program} {} {tail}", subs[k]);
        let one = format!("{program} {}", subs[k]);
        if let Some(p) = phrase_lookup(two.trim_end()) {
            return Some(p.to_string());
        }
        if let Some(p) = phrase_lookup(&one) {
            return Some(p.to_string());
        }
    }
    phrase_lookup(program).map(|s| s.to_string())
}

/// What a shell command runs: its program and, when known, a fixed phrase.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommandInfo {
    pub program: Option<String>,
    pub phrase: Option<String>,
}

/// The program a shell command runs, as a bare identifier.
pub fn program_of_command(command: &str) -> Option<String> {
    command_info(command).program
}

const COMMAND_WRAPPERS: &[&str] = &[
    "sudo", "env", "nohup", "time", "exec", "command", "nice", "timeout", "xargs",
];
const SHELLS: &[&str] = &["bash", "sh", "zsh", "dash"];
const LEADING_KEYWORDS: &[&str] = &["if", "elif", "while", "until", "then", "do", "else", "!"];
const SKIPPED_SEGMENT_HEADS: &[&str] = &[
    "cd", "pushd", "popd", "export", "set", "unset", "source", ".", "local", "declare", "shopt",
    "for", "select", "done", "fi", "esac", "}", ")", "[", "[[", "test", "true", "false", ":",
];

fn is_program(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 30 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_alphanumeric()) {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
}

fn is_assignment(word: &str) -> bool {
    let bytes = word.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    if !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
        return false;
    }
    let mut i = 1;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    i < bytes.len() && bytes[i] == b'='
}

fn duration_word(word: &str) -> bool {
    let bytes = word.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let mut i = 0;
    let mut digits = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
        digits += 1;
    }
    if digits == 0 {
        return false;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let mut frac = 0;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
            frac += 1;
        }
        if frac == 0 {
            return false;
        }
    }
    if i == bytes.len() {
        return true;
    }
    i + 1 == bytes.len() && matches!(bytes[i], b's' | b'm' | b'h' | b'd')
}

fn is_dash_c(word: &str) -> bool {
    let bytes = word.as_bytes();
    bytes.len() >= 2
        && bytes[0] == b'-'
        && bytes[bytes.len() - 1] == b'c'
        && bytes[1..bytes.len() - 1]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

/// `commandInfo` plus the phrasebook line for it.
pub fn command_info(command: &str) -> CommandInfo {
    let Some(segments) = split_segments(command) else {
        return CommandInfo::default();
    };
    for segment in segments {
        let words: Vec<&str> = segment.split_whitespace().collect();
        if words.is_empty() {
            continue;
        }
        let mut i = 0usize;
        while i < words.len() {
            let w = words[i];
            if is_assignment(w) {
                if w.chars()
                    .any(|c| matches!(c, '\'' | '"' | '\\' | '$' | '`' | '(' | ')' | '{' | '}'))
                {
                    return CommandInfo::default();
                }
                i += 1;
                continue;
            }
            if w == "(" || w == "{" {
                i += 1;
                continue;
            }
            if LEADING_KEYWORDS.contains(&w) {
                i += 1;
                continue;
            }
            if COMMAND_WRAPPERS.contains(&w) {
                i += 1;
                let next = words.get(i).copied().unwrap_or("");
                if next.starts_with('-') {
                    return CommandInfo::default();
                }
                if w == "timeout" && duration_word(next) {
                    i += 1;
                }
                continue;
            }
            break;
        }
        let first = words.get(i).copied();
        if words[..words.len().min(i + 1)]
            .iter()
            .any(|w| w.contains('<') || w.contains('>'))
        {
            return CommandInfo::default();
        }
        let Some(first) = first else { continue };
        if SKIPPED_SEGMENT_HEADS.contains(&first) {
            continue;
        }
        if first == "case" {
            return CommandInfo::default();
        }
        if SHELLS.contains(&first) && is_dash_c(words.get(i + 1).copied().unwrap_or("")) {
            let inner_joined = words[i + 2..].join(" ");
            let inner = inner_joined
                .strip_prefix('\'')
                .or_else(|| inner_joined.strip_prefix('"'))
                .unwrap_or(&inner_joined);
            let inner = inner
                .strip_suffix('\'')
                .or_else(|| inner.strip_suffix('"'))
                .unwrap_or(inner);
            return command_info(inner);
        }
        if first.contains('\'') || first.contains('"') {
            let bytes = first.as_bytes();
            let balanced = bytes.len() >= 2
                && (bytes[0] == b'\'' || bytes[0] == b'"')
                && bytes[bytes.len() - 1] == bytes[0]
                && !first[1..first.len() - 1].contains('\'')
                && !first[1..first.len() - 1].contains('"');
            if !balanced {
                return CommandInfo::default();
            }
        }
        if first
            .chars()
            .any(|c| matches!(c, ':' | '@' | '=' | '$' | '`' | '\\'))
        {
            return CommandInfo::default();
        }
        let trimmed = first
            .trim_start_matches(['\'', '"', '('])
            .trim_end_matches(['\'', '"', ')']);
        let base = trimmed.rsplit('/').find(|s| !s.is_empty()).unwrap_or("");
        if !is_program(base) {
            return CommandInfo::default();
        }
        let phrase = phrase_for(base, &words[i + 1..]);
        return CommandInfo {
            program: Some(base.to_string()),
            phrase,
        };
    }
    CommandInfo::default()
}

/// Split a command on `&&`, `||`, `;` and `|` outside quotes, stopping at an
/// unquoted `<<`. None when a quote never closes or a shell comment appears.
fn split_segments(command: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = command.chars().collect();
    let mut out: Vec<String> = vec![];
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut k = 0usize;
    while k < chars.len() {
        let c = chars[k];
        if let Some(q) = quote {
            cur.push(c);
            if c == q {
                quote = None;
            } else if c == '\\' && q == '"' && k + 1 < chars.len() {
                k += 1;
                cur.push(chars[k]);
            }
            k += 1;
            continue;
        }
        if c == '\\' && k + 1 < chars.len() {
            cur.push(c);
            k += 1;
            cur.push(chars[k]);
            k += 1;
            continue;
        }
        if c == '\'' || c == '"' {
            quote = Some(c);
            cur.push(c);
            k += 1;
            continue;
        }
        if c == '#' && (k == 0 || is_comment_prev(chars[k - 1])) {
            return None;
        }
        let two: String = chars[k..(k + 2).min(chars.len())].iter().collect();
        if two == "<<" {
            break;
        }
        if two == "&&" || two == "||" {
            out.push(std::mem::take(&mut cur));
            k += 2;
            continue;
        }
        if c == '|' && k > 0 && chars[k - 1] == '>' {
            return None;
        }
        if c == ';' || c == '|' {
            out.push(std::mem::take(&mut cur));
            k += 1;
            continue;
        }
        cur.push(c);
        k += 1;
    }
    if quote.is_some() {
        return None;
    }
    out.push(cur);
    Some(out)
}

fn is_comment_prev(c: char) -> bool {
    is_js_space(c) || matches!(c, ';' | '|' | '&' | '(' | ')' | '<' | '>')
}

fn extract_command(input: Option<&Value>) -> CommandInfo {
    let Some(record) = input.and_then(is_record) else {
        return CommandInfo::default();
    };
    let Some(command) = first_field(record, &["command", "cmd"]) else {
        return CommandInfo::default();
    };
    command_info(&command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn build_tool_note_shapes() {
        assert_eq!(
            build_tool_note(Some("Bash"), Some(&json!({"command": "git status"}))),
            "Bash: git status"
        );
        assert_eq!(
            build_tool_note(Some("Read"), Some(&json!({"file_path": "src/foo.ts"}))),
            "Read: src/foo.ts"
        );
        assert_eq!(
            build_tool_note(Some("Write"), Some(&json!({"path": "/tmp/out.txt"}))),
            "Write: /tmp/out.txt"
        );
        assert_eq!(
            build_tool_note(
                Some("read_file"),
                Some(&json!({"absolute_path": "/etc/hosts"}))
            ),
            "read_file: /etc/hosts"
        );
        assert_eq!(
            build_tool_note(Some("Grep"), Some(&json!({"pattern": "TODO"}))),
            "Grep: TODO"
        );
        assert_eq!(
            build_tool_note(Some("search"), Some(&json!({"query": "vector index"}))),
            "search: vector index"
        );
        assert_eq!(
            build_tool_note(
                Some("Agent"),
                Some(&json!({"subagent_type": "Explore", "prompt": "find the retrieval code"}))
            ),
            "Agent: Explore — find the retrieval code"
        );
        assert_eq!(
            build_tool_note(Some("Task"), Some(&json!({"description": "audit deps"}))),
            "Task: audit deps"
        );
        assert_eq!(
            build_tool_note(
                Some("shell"),
                Some(
                    &json!({"type": "tool_call", "name": "shell", "command": ["git", "log", "--oneline"]})
                )
            ),
            "shell: git log --oneline"
        );
        assert_eq!(
            build_tool_note(
                Some("WebFetch"),
                Some(&json!({"url": "https://example.com/x"}))
            ),
            "WebFetch: https://example.com/x"
        );
        assert_eq!(
            build_tool_note(
                Some("Bash"),
                Some(&json!({"command": "for f in *; do\n  echo $f\ndone"}))
            ),
            "Bash: for f in *; do echo $f done"
        );
    }

    #[test]
    fn over_long_titles_are_truncated_at_cap() {
        let long = "x".repeat(200);
        let note = build_tool_note(Some("Bash"), Some(&json!({"command": long})));
        assert_eq!(utf16_len(&note), MAX_TOOL_NOTE_LEN);
        assert!(note.starts_with("Bash: "));
        assert!(note.ends_with('…'));
    }

    #[test]
    fn build_tool_note_legacy_fallbacks_and_hostile_input() {
        assert_eq!(
            build_tool_note(Some("Bash"), Some(&json!({}))),
            "tool: Bash"
        );
        assert_eq!(build_tool_note(Some("Read"), None), "tool: Read");
        assert_eq!(
            build_tool_note(Some("run_shell_command"), Some(&json!({"foo": 1}))),
            "tool: run_shell_command"
        );
        assert_eq!(build_tool_note(None, None), "tool");
        assert_eq!(build_tool_note(Some(""), None), "tool");
        assert_eq!(
            build_tool_note(None, Some(&json!({"command": "git status"}))),
            "tool"
        );
        for bad in [Value::Null, json!(42), json!("a string"), json!([1, 2, 3])] {
            let _ = build_tool_note(Some("X"), Some(&bad));
        }
        assert_eq!(
            build_tool_note(Some("X"), Some(&json!("a string"))),
            "tool: X"
        );
    }

    #[test]
    fn build_tool_call_title_matches_note_and_kinds() {
        let cases: Vec<(Option<&str>, Value)> = vec![
            (Some("Bash"), json!({"command": "git status"})),
            (Some("Read"), json!({"file_path": "src/foo.ts"})),
            (Some("run_shell_command"), json!({"foo": 1})),
            (None, json!({"command": "x"})),
        ];
        for (name, input) in &cases {
            let call = build_tool_call(*name, Some(input));
            assert_eq!(call.title, build_tool_note(*name, Some(input)));
        }
        assert_eq!(build_tool_call(Some("Read"), None).kind, "read");
        assert_eq!(build_tool_call(Some("read_file"), None).kind, "read");
        assert_eq!(build_tool_call(Some("Edit"), None).kind, "edit");
        assert_eq!(build_tool_call(Some("write_file"), None).kind, "edit");
        assert_eq!(build_tool_call(Some("apply_patch"), None).kind, "edit");
        assert_eq!(build_tool_call(Some("Bash"), None).kind, "execute");
        assert_eq!(
            build_tool_call(Some("run_shell_command"), None).kind,
            "execute"
        );
        assert_eq!(build_tool_call(Some("Grep"), None).kind, "search");
        assert_eq!(build_tool_call(Some("glob"), None).kind, "search");
        assert_eq!(build_tool_call(Some("WebFetch"), None).kind, "fetch");
        assert_eq!(build_tool_call(Some("Task"), None).kind, "other");
        assert_eq!(
            build_tool_call(Some("Run-Shell-Command"), None).kind,
            "execute"
        );
        assert_eq!(build_tool_call(Some("READ FILE"), None).kind, "read");
    }

    #[test]
    fn kind_falls_back_to_input_fields() {
        assert_eq!(
            build_tool_call(Some("mystery"), Some(&json!({"command": "ls"}))).kind,
            "execute"
        );
        assert_eq!(
            build_tool_call(Some("mystery"), Some(&json!({"pattern": "foo"}))).kind,
            "search"
        );
        assert_eq!(
            build_tool_call(Some("mystery"), Some(&json!({"url": "https://x"}))).kind,
            "fetch"
        );
        assert_eq!(
            build_tool_call(Some("mystery"), Some(&json!({"file_path": "a.ts"}))).kind,
            "read"
        );
        assert_eq!(
            build_tool_call(Some("mystery"), Some(&json!({}))).kind,
            "other"
        );
        assert_eq!(build_tool_call(None, None).kind, "other");
    }

    #[test]
    fn locations_are_extracted_deduped_and_empty_skipped() {
        assert_eq!(
            build_tool_call(Some("Read"), Some(&json!({"file_path": "src/foo.ts"}))).locations,
            vec![ToolLocation {
                path: "src/foo.ts".into(),
                line: None
            }]
        );
        assert_eq!(
            build_tool_call(Some("Edit"), Some(&json!({"path": "a.ts"}))).locations,
            vec![ToolLocation {
                path: "a.ts".into(),
                line: None
            }]
        );
        assert!(
            build_tool_call(Some("Bash"), Some(&json!({"command": "git status"})))
                .locations
                .is_empty()
        );
        assert!(
            build_tool_call(Some("Grep"), Some(&json!({"pattern": "foo"})))
                .locations
                .is_empty()
        );
        assert_eq!(
            build_tool_call(
                Some("Edit"),
                Some(&json!({"file_path": "dup.ts", "path": "dup.ts"}))
            )
            .locations,
            vec![ToolLocation {
                path: "dup.ts".into(),
                line: None
            }]
        );
        assert!(
            build_tool_call(Some("Read"), Some(&json!({"file_path": "   "})))
                .locations
                .is_empty()
        );
        assert!(
            build_tool_call(Some("Bash"), Some(&json!({"command": "git status"})))
                .content
                .is_none()
        );
        for bad in [Value::Null, json!(42), json!("str"), json!([1, 2, 3])] {
            let call = build_tool_call(Some("X"), Some(&bad));
            assert!(call.locations.is_empty());
            assert!(!call.kind.is_empty());
        }
    }

    #[test]
    fn description_and_command_fields() {
        let call = build_tool_call(
            Some("Bash"),
            Some(
                &json!({"command": "gh pr checks 539 --repo x/y", "description": "Show CI status for PR 539."}),
            ),
        );
        assert_eq!(
            call.description.as_deref(),
            Some("Show CI status for PR 539.")
        );
        assert_eq!(call.program.as_deref(), Some("gh"));
        assert_eq!(call.phrase.as_deref(), Some("Checking PR CI"));
        let long = build_tool_call(
            Some("Bash"),
            Some(&json!({"command": "ls", "description": "x".repeat(200)})),
        );
        assert_eq!(long.description.unwrap().chars().count(), 200);
    }

    #[test]
    fn tool_transmits_content_reads_are_not_sends() {
        for name in [
            "gmail_read_email",
            "mcp__gmail__search_emails",
            "slack_list_messages",
            "postgres_query",
            "list_posts",
            "get_post",
            "mcp__slack__conversations_history",
            "read_messages",
            "search_mail",
            "fetch_notifications",
            "Read",
            "Bash",
            "web_fetch",
            "get_send_status",
            "list_send_jobs",
            "create_file",
            "post_process",
            "write_file",
            "add_label",
            "update_config",
            "append_to_file",
            "add_column",
            "get_issue_comment",
            "list_discussion_comments",
        ] {
            assert!(!tool_transmits_content(Some(name)), "{name}");
        }
        for name in [
            "send_message",
            "sendEmail",
            "SendMessage",
            "mcp__gmail__send_email",
            "Slack-Post-Message",
            "post_status",
            "notify",
            "phantombot_notify",
            "reply_to_thread",
            "tweet",
            "publish_post",
            "broadcast",
            "sms_send",
            "forward_email",
            "replyToThread",
            "sendmail",
            "add_issue_comment",
            "add_pull_request_review_comment",
            "mcp__github__add_issue_comment",
            "create_issue",
            "addComment",
            "discussion_comment_write",
            "issue_comment_update",
            "comment_append",
        ] {
            assert!(tool_transmits_content(Some(name)), "{name}");
        }
        for name in ["email", "message", "mailbox", "postgres", "texture", ""] {
            assert!(!tool_transmits_content(Some(name)), "{name}");
        }
        assert!(!tool_transmits_content(None));
    }

    #[test]
    fn program_extraction_keeps_identifiers_only() {
        assert_eq!(
            program_of_command("FOO=1 BAR=2 sudo npm test").as_deref(),
            Some("npm")
        );
        assert_eq!(
            program_of_command("cd a; cd b && pnpm exec tsc").as_deref(),
            Some("pnpm")
        );
        assert_eq!(
            program_of_command("echo hi | tee f").as_deref(),
            Some("echo")
        );
        assert_eq!(program_of_command("'/opt/my tool/run'"), None);
        assert_eq!(program_of_command("https://evil/x?token=abc"), None);
        assert_eq!(
            program_of_command("timeout 20 gh pr view 539").as_deref(),
            Some("gh")
        );
        assert_eq!(
            program_of_command("env FOO=1 gh pr view 539").as_deref(),
            Some("gh")
        );
    }

    #[test]
    fn wrapper_options_and_urls_never_become_program() {
        for command in [
            "env -u PRIVATE_SENTINEL gh pr view 539",
            "sudo -u account_sentinel gh pr view 539",
            "timeout -s TERM 20 gh pr view 539",
            "nice -n 10 SENTINEL_PROG",
            "xargs -I SENTINEL_X echo",
            "https://example.test/PRIVATE_SENTINEL",
            "user@sentinel-host:PRIVATE_SENTINEL",
            "bash -lc 'env -u PRIVATE_SENTINEL gh'",
        ] {
            assert_eq!(program_of_command(command), None, "{command}");
        }
    }

    #[test]
    fn quoted_and_substituted_assignments_never_become_program() {
        for command in [
            "env FOO=\"hello PRIVATE_SENTINEL world\" gh pr view",
            "FOO=\"hello PRIVATE_SENTINEL world\" gh pr view",
            "FOO='hello PRIVATE_SENTINEL world' gh pr view",
            "FOO=hello\\ PRIVATE_SENTINEL gh pr view",
            "FOO=$(cat PRIVATE_SENTINEL) gh pr view",
            "FOO=\"a; PRIVATE_SENTINEL b\" gh pr view",
            "cd \"x && PRIVATE_SENTINEL y\" && gh pr view",
            "cd \"unterminated && PRIVATE_SENTINEL",
        ] {
            let program = program_of_command(command);
            assert!(
                program.is_none() || program.as_deref() == Some("gh"),
                "{command} -> {program:?}"
            );
        }
        assert_eq!(program_of_command("FOO=\"a b\" gh pr view"), None);
        assert_eq!(
            program_of_command("cd \"x && y\" && gh pr view").as_deref(),
            Some("gh")
        );
        assert_eq!(
            program_of_command("FOO=plain gh pr view").as_deref(),
            Some("gh")
        );
    }

    #[test]
    fn comments_and_heredocs_never_become_program() {
        for command in [
            "cd /work # ; PRIVATE_SENTINEL",
            "cd /work #; PRIVATE_SENTINEL",
            "cd /work && # && PRIVATE_SENTINEL",
            "cd /work;# | PRIVATE_SENTINEL",
            "# PRIVATE_SENTINEL",
            "cd /work # x\nPRIVATE_SENTINEL",
            "bash -lc 'cd /work # ; PRIVATE_SENTINEL'",
            ": <<'EOF'\nPRIVATE_SENTINEL; PRIVATE_SENTINEL\nEOF",
            "true <<'EOF'\nPRIVATE_SENTINEL; PRIVATE_SENTINEL\nEOF",
            ": <<EOF\nx && PRIVATE_SENTINEL\nEOF",
            "cd /work && : <<-'EOF'\n\tPRIVATE_SENTINEL | PRIVATE_SENTINEL\nEOF",
            ": <<< 'x; PRIVATE_SENTINEL'",
            "<<EOF PRIVATE_SENTINEL\nx\nEOF",
            "bash -lc ': <<EOF\nPRIVATE_SENTINEL; PRIVATE_SENTINEL\nEOF'",
            "cd /work <<'EOF'\nPRIVATE_SENTINEL; PRIVATE_SENTINEL\nEOF",
            "test -f x <<'EOF'\nPRIVATE_SENTINEL | PRIVATE_SENTINEL\nEOF",
            "local x <<'EOF'\nPRIVATE_SENTINEL; PRIVATE_SENTINEL\nEOF",
            "set -e <<'EOF'\nPRIVATE_SENTINEL && PRIVATE_SENTINEL\nEOF",
        ] {
            assert_eq!(program_of_command(command), None, "{command}");
        }
        assert_eq!(
            program_of_command("gh pr view 838 --json a#b").as_deref(),
            Some("gh")
        );
        assert_eq!(
            program_of_command("echo \"${#x}\" && gh pr view").as_deref(),
            Some("echo")
        );
        assert_eq!(
            program_of_command("cd /work && gh pr view").as_deref(),
            Some("gh")
        );
        assert_eq!(
            program_of_command("cat > /tmp/f <<'EOF'\nPRIVATE_SENTINEL; x\nEOF").as_deref(),
            Some("cat")
        );
        assert_eq!(
            program_of_command(
                "cd /work && gh pr create --body-file - <<EOF\nPRIVATE_SENTINEL; x\nEOF"
            )
            .as_deref(),
            Some("gh")
        );
    }

    #[test]
    fn leading_redirections_never_become_program() {
        for command in [
            "2>/tmp/PRIVATE_SENTINEL gh pr view",
            ">/tmp/PRIVATE_SENTINEL gh pr view",
            "&>/tmp/PRIVATE_SENTINEL gh pr view",
            "2>>/tmp/PRIVATE_SENTINEL gh pr view",
            "</etc/PRIVATE_SENTINEL gh pr view",
            "> /tmp/PRIVATE_SENTINEL gh pr view",
            "env 2>/tmp/PRIVATE_SENTINEL gh pr view",
            "cd /work && 2>/tmp/PRIVATE_SENTINEL gh",
            "cd /work >| /tmp/PRIVATE_SENTINEL gh",
            "bash -lc '2>/tmp/PRIVATE_SENTINEL gh'",
        ] {
            assert_eq!(program_of_command(command), None, "{command}");
        }
        assert_eq!(
            program_of_command("gh pr view 838 > /tmp/out 2>&1").as_deref(),
            Some("gh")
        );
        assert_eq!(
            program_of_command("cd /work 2>/dev/null && gh pr view").as_deref(),
            Some("gh")
        );
    }

    #[test]
    fn phrases_are_phrasebook_strings() {
        let info = command_info("cd /tmp/pc && GH_TOKEN=ghp_abc gh pr view 1");
        assert_eq!(info.phrase.as_deref(), Some("Checking a PR"));
        let info = command_info("timeout 25 /usr/local/bin/kubectl get pods");
        assert_eq!(info.program.as_deref(), Some("kubectl"));
        assert_eq!(info.phrase.as_deref(), Some("Checking the cluster"));
        let info = command_info("shell");
        assert_eq!(info.program.as_deref(), Some("shell"));
        assert_eq!(info.phrase, None);
        let call = build_tool_call(
            Some("shell"),
            Some(&json!({"command": ["bash", "-lc", "git status"]})),
        );
        assert_eq!(call.program.as_deref(), Some("git"));
        assert_eq!(call.phrase.as_deref(), Some("Checking git status"));
        assert_eq!(
            command_info("cd /x && mytool --go").program.as_deref(),
            Some("mytool")
        );
    }
}
