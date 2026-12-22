//! VS Code `argv.json` writer — `src/connectors/acp/vscodeArgv.ts`.
//!
//! Opts our side-loaded extension into the chat proposed APIs it declares by
//! merging its id into the per-user `enable-proposed-api` array of
//! `<home>/<dataFolder>/argv.json`, the same file `installVscode.ts` installs
//! the bundled .vsix into.
//!
//! DATA-LOSS-PROOF PROCEDURE (identical to installZed.ts):
//!   1. Read the existing file.
//!   2. Parse as JSONC (comments + trailing commas tolerated).
//!   3. If the parse FAILS ⇒ ABORT. Write nothing, report `error`.
//!   4. Otherwise merge our id into `enable-proposed-api`, preserving every
//!      other key, comment and formatting choice.
//!   5. Back up the original, then write atomically (temp file + rename).
//!
//! Idempotent: an id already present returns `current` and writes nothing.
//! Never panics / throws: every entry point returns a status.

use std::path::Path;

/// The `enable-proposed-api` key VS Code reads out of argv.json.
pub const ENABLE_PROPOSED_API_KEY: &str = "enable-proposed-api";

/// `VSCODE_EXTENSION_ID` from `src/lib/vscodeExtensionAsset.generated.ts`.
pub const VSCODE_EXTENSION_ID: &str = "phantomyard.phantombot-vscode";

const NEW_FILE_HEADER: &str =
    "// This configuration file allows you to pass permanent command line\n\
// arguments to VS Code. Created by phantombot to enable the chat-session\n\
// proposed APIs for its side-loaded extension.\n\
//\n\
// NOTE: Changing this file requires a restart of VS Code.\n";

/// U+FEFF, the UTF-8 BOM as a character (mirrors jsoncBom.ts).
const BOM: &str = "\u{FEFF}";

/// `splitBom(text)`: the leading BOM (or empty) and the rest of the text.
fn split_bom(text: &str) -> (&'static str, &str) {
    match text.strip_prefix(BOM) {
        Some(body) => (BOM, body),
        None => ("", text),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProposedApiStatus {
    /// Extension id already allow-listed — nothing written.
    Current,
    /// We added the id (repair mode). VS Code must restart to pick it up.
    Enabled,
    /// Missing, and repair was off — reported, not written.
    Stale,
    /// Unparseable argv.json, or a filesystem failure. Nothing written.
    Error,
}

impl ProposedApiStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ProposedApiStatus::Current => "current",
            ProposedApiStatus::Enabled => "enabled",
            ProposedApiStatus::Stale => "stale",
            ProposedApiStatus::Error => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposedApiResult {
    pub status: ProposedApiStatus,
    pub argv_path: String,
    pub backup_path: Option<String>,
    pub error: Option<String>,
}

impl ProposedApiResult {
    fn without_error(status: ProposedApiStatus, argv_path: String) -> Self {
        Self {
            status,
            argv_path,
            backup_path: None,
            error: None,
        }
    }

    fn with_error(argv_path: String, error: String) -> Self {
        Self {
            status: ProposedApiStatus::Error,
            argv_path,
            backup_path: None,
            error: Some(error),
        }
    }
}

/// Impure seams, injected so the whole merge runs against an in-memory file
/// with no real VS Code and no real `$HOME`.
pub trait ArgvDeps {
    fn argv_path(&self) -> String;
    /// File contents, or `Ok(None)` when the file does not exist.
    fn read(&self, path: &str) -> Result<Option<String>, String>;
    /// Write `contents` to `path` atomically, creating parent dirs.
    fn write(&self, path: &str, contents: &str) -> Result<(), String>;
}

/// Production deps: real fs, real home, the resolved distribution's argv.json.
pub struct FsArgvDeps {
    pub argv_path: String,
}

impl ArgvDeps for FsArgvDeps {
    fn argv_path(&self) -> String {
        self.argv_path.clone()
    }

    fn read(&self, path: &str) -> Result<Option<String>, String> {
        match std::fs::read_to_string(path) {
            Ok(contents) => Ok(Some(contents)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    fn write(&self, path: &str, contents: &str) -> Result<(), String> {
        if let Some(parent) = Path::new(path).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
        }
        // Atomic: temp file + rename, so a crash mid-write can never leave VS
        // Code with a truncated argv.json.
        let tmp = format!("{path}.phantombot-tmp");
        std::fs::write(&tmp, contents.as_bytes()).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
        Ok(())
    }
}

/// Basename of a CLI path, split on BOTH separators and stripped of a Windows
/// launcher extension (`node:path.basename` is platform-bound; this is not).
pub fn cli_basename(cli_path: &str) -> String {
    let tail = cli_path.rsplit(['/', '\\']).next().unwrap_or(cli_path);
    let lower = tail.to_lowercase();
    for suffix in [".cmd", ".exe", ".bat"] {
        if let Some(stripped) = lower.strip_suffix(suffix) {
            return stripped.to_string();
        }
    }
    lower
}

/// VS Code's per-user data folder, derived from the resolved CLI.
pub fn vscode_data_folder_name(code_command: Option<&str>) -> &'static str {
    let Some(cmd) = code_command else {
        return ".vscode";
    };
    match cli_basename(cmd).as_str() {
        "code-insiders" => ".vscode-insiders",
        // VSCodium and OSS builds ship dataFolderName `.vscode-oss`.
        "codium" | "vscodium" => ".vscode-oss",
        _ => ".vscode",
    }
}

/// The per-user `argv.json` path for `home` + the distribution behind
/// `code_command` (omit for stable).
pub fn default_vscode_argv_path_for(home: &Path, code_command: Option<&str>) -> String {
    home.join(vscode_data_folder_name(code_command))
        .join("argv.json")
        .to_string_lossy()
        .into_owned()
}

/// `defaultVscodeArgvPath(codeCommand)` against the real `os.homedir()`.
pub fn default_vscode_argv_path(code_command: Option<&str>) -> String {
    default_vscode_argv_path_for(&crate::paths::home(), code_command)
}

/// What a reconcile WOULD do to `existing`, computed purely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgvPlan {
    Current,
    Unparseable,
    Write { updated: String },
}

/// Decide how to bring `existing` (`None` = file absent) in line with
/// `extension_id` being allow-listed. Pure — no I/O.
pub fn plan_proposed_api(existing: Option<&str>, extension_id: &str) -> ArgvPlan {
    let Some(existing) = existing else {
        // Absent file: create one carrying only our key. The header explains
        // to a human why phantombot touched it.
        let body = format_absent_object(ENABLE_PROPOSED_API_KEY, extension_id);
        return ArgvPlan::Write {
            updated: format!("{NEW_FILE_HEADER}{body}\n"),
        };
    };

    // A leading UTF-8 BOM is stripped for parse/edit and restored on write.
    let (bom, body) = split_bom(existing);
    let info = match scan_root(body) {
        Ok(info) => info,
        Err(_) => return ArgvPlan::Unparseable,
    };
    let parsed: serde_json::Value = match parse_cleaned(body) {
        Ok(v) => v,
        Err(_) => return ArgvPlan::Unparseable,
    };

    let current = parsed.get(ENABLE_PROPOSED_API_KEY);
    let ids: Vec<String> = match current {
        Some(serde_json::Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    };
    if ids.iter().any(|id| id == extension_id) {
        return ArgvPlan::Current;
    }

    let mut new_ids = ids;
    new_ids.push(extension_id.to_string());

    let updated_body = if let Some(m) = info.member(ENABLE_PROPOSED_API_KEY) {
        let indent = line_indent(body, m.key_start);
        let replacement = format_string_array(&new_ids, &indent);
        let mut out = String::with_capacity(body.len() + replacement.len());
        out.push_str(&body[..m.value_start]);
        out.push_str(&replacement);
        out.push_str(&body[m.value_end..]);
        out
    } else {
        insert_member(body, &info, ENABLE_PROPOSED_API_KEY, &new_ids)
    };

    ArgvPlan::Write {
        updated: format!("{bom}{updated_body}"),
    }
}

#[derive(Default)]
pub struct ProposedApiOptions<'a> {
    pub deps: Option<&'a dyn ArgvDeps>,
    pub extension_id: Option<&'a str>,
    /// The `code` CLI the extension was installed with; selects the matching
    /// data folder. Omit for stable.
    pub code_command: Option<&'a str>,
}

fn resolve<'a>(options: &'a ProposedApiOptions<'a>) -> (FsArgvDeps, Option<&'a dyn ArgvDeps>) {
    let fallback = FsArgvDeps {
        argv_path: default_vscode_argv_path(options.code_command),
    };
    let deps = options.deps;
    (fallback, deps)
}

fn with_deps<'a, T>(
    options: &'a ProposedApiOptions<'a>,
    f: impl FnOnce(&dyn ArgvDeps, &str, &str) -> T,
) -> T {
    let (fallback, provided) = resolve(options);
    let deps: &dyn ArgvDeps = match provided {
        Some(d) => d,
        None => &fallback,
    };
    let argv_path = deps.argv_path();
    let extension_id = options.extension_id.unwrap_or(VSCODE_EXTENSION_ID);
    f(deps, &argv_path, extension_id)
}

/// Report-only probe (doctor --no-repair): is our extension allow-listed?
/// NEVER writes, NEVER throws, NEVER creates the file.
pub fn check_proposed_api(options: &ProposedApiOptions<'_>) -> ProposedApiResult {
    with_deps(options, |deps, argv_path, extension_id| {
        let argv_path = argv_path.to_string();
        let existing = match deps.read(&argv_path) {
            Ok(v) => v,
            Err(e) => return ProposedApiResult::with_error(argv_path, e),
        };
        match plan_proposed_api(existing.as_deref(), extension_id) {
            ArgvPlan::Current => {
                ProposedApiResult::without_error(ProposedApiStatus::Current, argv_path)
            }
            ArgvPlan::Unparseable => ProposedApiResult::with_error(
                argv_path.clone(),
                format!("{argv_path} is not parseable as JSONC — left untouched"),
            ),
            ArgvPlan::Write { .. } => {
                ProposedApiResult::without_error(ProposedApiStatus::Stale, argv_path)
            }
        }
    })
}

/// Idempotently allow-list our extension for its declared proposed APIs.
/// NEVER throws — a failure here must never break daemon startup.
pub fn ensure_proposed_api(options: &ProposedApiOptions<'_>) -> ProposedApiResult {
    with_deps(options, |deps, argv_path, extension_id| {
        let argv_path = argv_path.to_string();
        let existing = match deps.read(&argv_path) {
            Ok(v) => v,
            Err(e) => return ProposedApiResult::with_error(argv_path, e),
        };
        match plan_proposed_api(existing.as_deref(), extension_id) {
            ArgvPlan::Current => {
                ProposedApiResult::without_error(ProposedApiStatus::Current, argv_path)
            }
            ArgvPlan::Unparseable => ProposedApiResult::with_error(
                argv_path.clone(),
                format!(
                    "{argv_path} is not parseable as JSONC — refusing to touch it to avoid \
                     data loss. Add \"{extension_id}\" to its \"{ENABLE_PROPOSED_API_KEY}\" \
                     array by hand."
                ),
            ),
            ArgvPlan::Write { updated } => {
                let mut backup_path: Option<String> = None;
                if let Some(existing) = &existing {
                    let bp = format!("{argv_path}.phantombot-bak");
                    if let Err(e) = deps.write(&bp, existing) {
                        return ProposedApiResult::with_error(argv_path, e);
                    }
                    backup_path = Some(bp);
                }
                if let Err(e) = deps.write(&argv_path, &updated) {
                    return ProposedApiResult::with_error(argv_path, e);
                }
                ProposedApiResult {
                    status: ProposedApiStatus::Enabled,
                    argv_path,
                    backup_path,
                    error: None,
                }
            }
        }
    })
}

// ---------------------------------------------------------------------------
// JSONC parse + targeted edit (jsonc-parser's parse/modify/applyEdits, limited
// to the one root key this writer ever touches).

#[derive(Debug, Clone)]
struct Member {
    key: String,
    key_start: usize,
    value_start: usize,
    value_end: usize,
}

#[derive(Debug, Clone)]
struct RootInfo {
    open_brace: usize,
    close_brace: usize,
    members: Vec<Member>,
}

impl RootInfo {
    fn member(&self, key: &str) -> Option<&Member> {
        self.members.iter().find(|m| m.key == key)
    }
}

struct Scanner<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Scanner<'a> {
    fn skip_ws(&mut self) -> Result<(), String> {
        loop {
            while self.i < self.b.len() && self.b[self.i].is_ascii_whitespace() {
                self.i += 1;
            }
            if self.i + 1 < self.b.len() && self.b[self.i] == b'/' && self.b[self.i + 1] == b'/' {
                self.i += 2;
                while self.i < self.b.len() && self.b[self.i] != b'\n' {
                    self.i += 1;
                }
                continue;
            }
            if self.i + 1 < self.b.len() && self.b[self.i] == b'/' && self.b[self.i + 1] == b'*' {
                self.i += 2;
                let mut closed = false;
                while self.i + 1 < self.b.len() {
                    if self.b[self.i] == b'*' && self.b[self.i + 1] == b'/' {
                        self.i += 2;
                        closed = true;
                        break;
                    }
                    self.i += 1;
                }
                if !closed {
                    return Err("unterminated block comment".into());
                }
                continue;
            }
            break;
        }
        Ok(())
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn scan_string(&mut self) -> Result<(), String> {
        if self.peek() != Some(b'"') {
            return Err("expected string".into());
        }
        self.i += 1;
        while self.i < self.b.len() {
            match self.b[self.i] {
                b'\\' => self.i += 2,
                b'"' => {
                    self.i += 1;
                    return Ok(());
                }
                c if c < 0x20 => return Err("control char in string".into()),
                _ => self.i += 1,
            }
        }
        Err("unterminated string".into())
    }

    fn scan_value(&mut self) -> Result<(), String> {
        self.skip_ws()?;
        match self.peek() {
            Some(b'"') => self.scan_string(),
            Some(b'{') => self.scan_object_plain(),
            Some(b'[') => self.scan_array_plain(),
            Some(b't') => self.literal("true"),
            Some(b'f') => self.literal("false"),
            Some(b'n') => self.literal("null"),
            Some(c) if c == b'-' || c.is_ascii_digit() => self.scan_number(),
            _ => Err("expected value".into()),
        }
    }

    fn literal(&mut self, lit: &str) -> Result<(), String> {
        if self.b[self.i..].starts_with(lit.as_bytes()) {
            self.i += lit.len();
            Ok(())
        } else {
            Err("invalid literal".into())
        }
    }

    fn scan_number(&mut self) -> Result<(), String> {
        if self.peek() == Some(b'-') {
            self.i += 1;
        }
        let dstart = self.i;
        while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
            self.i += 1;
        }
        if self.i == dstart {
            return Err("invalid number".into());
        }
        if self.peek() == Some(b'.') {
            self.i += 1;
            let fstart = self.i;
            while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                self.i += 1;
            }
            if self.i == fstart {
                return Err("invalid number".into());
            }
        }
        if matches!(self.peek(), Some(b'e') | Some(b'E')) {
            self.i += 1;
            if matches!(self.peek(), Some(b'+') | Some(b'-')) {
                self.i += 1;
            }
            let estart = self.i;
            while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                self.i += 1;
            }
            if self.i == estart {
                return Err("invalid number".into());
            }
        }
        Ok(())
    }

    fn scan_array_plain(&mut self) -> Result<(), String> {
        self.i += 1; // [
        self.skip_ws()?;
        if self.peek() == Some(b']') {
            self.i += 1;
            return Ok(());
        }
        loop {
            self.scan_value()?;
            self.skip_ws()?;
            match self.peek() {
                Some(b',') => {
                    self.i += 1;
                    self.skip_ws()?;
                    if self.peek() == Some(b']') {
                        self.i += 1;
                        return Ok(());
                    }
                }
                Some(b']') => {
                    self.i += 1;
                    return Ok(());
                }
                _ => return Err("expected , or ]".into()),
            }
        }
    }

    fn scan_object_plain(&mut self) -> Result<(), String> {
        self.i += 1; // {
        self.skip_ws()?;
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(());
        }
        loop {
            self.skip_ws()?;
            self.scan_string()?;
            self.skip_ws()?;
            if self.peek() != Some(b':') {
                return Err("expected :".into());
            }
            self.i += 1;
            self.scan_value()?;
            self.skip_ws()?;
            match self.peek() {
                Some(b',') => {
                    self.i += 1;
                    self.skip_ws()?;
                    if self.peek() == Some(b'}') {
                        self.i += 1;
                        return Ok(());
                    }
                }
                Some(b'}') => {
                    self.i += 1;
                    return Ok(());
                }
                _ => return Err("expected , or }".into()),
            }
        }
    }
}

fn scan_root(text: &str) -> Result<RootInfo, String> {
    let mut s = Scanner {
        b: text.as_bytes(),
        i: 0,
    };
    s.skip_ws()?;
    if s.peek() != Some(b'{') {
        return Err("root must be an object".into());
    }
    let open_brace = s.i;
    s.i += 1;
    let mut members = Vec::new();
    let close_brace;
    loop {
        s.skip_ws()?;
        if s.peek() == Some(b'}') {
            close_brace = s.i;
            s.i += 1;
            break;
        }
        let key_start = s.i;
        s.scan_string()?;
        let key_end = s.i;
        let key: String =
            serde_json::from_str(&text[key_start..key_end]).map_err(|e| e.to_string())?;
        s.skip_ws()?;
        if s.peek() != Some(b':') {
            return Err("expected :".into());
        }
        s.i += 1;
        s.skip_ws()?;
        let value_start = s.i;
        s.scan_value()?;
        let value_end = s.i;
        members.push(Member {
            key,
            key_start,
            value_start,
            value_end,
        });
        s.skip_ws()?;
        match s.peek() {
            Some(b',') => {
                s.i += 1;
                s.skip_ws()?;
                if s.peek() == Some(b'}') {
                    close_brace = s.i;
                    s.i += 1;
                    break;
                }
            }
            Some(b'}') => {
                close_brace = s.i;
                s.i += 1;
                break;
            }
            _ => return Err("expected , or }".into()),
        }
    }
    s.skip_ws()?;
    if s.i != s.b.len() {
        return Err("trailing content".into());
    }
    Ok(RootInfo {
        open_brace,
        close_brace,
        members,
    })
}

/// Strip comments and trailing commas outside strings, so serde_json can read
/// the JSONC payload.
fn strip_jsonc(text: &str) -> Result<String, String> {
    let b = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0usize;
    while i < b.len() {
        let c = b[i];
        if c == b'"' {
            let start = i;
            i += 1;
            let mut closed = false;
            while i < b.len() {
                if b[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if b[i] == b'"' {
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err("unterminated string".into());
            }
            out.extend_from_slice(&b[start..i]);
        } else if c == b'/' && i + 1 < b.len() && b[i + 1] == b'/' {
            i += 2;
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if c == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
            i += 2;
            let mut closed = false;
            while i + 1 < b.len() {
                if b[i] == b'*' && b[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err("unterminated block comment".into());
            }
        } else if c == b',' {
            let mut j = i + 1;
            loop {
                while j < b.len() && b[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j + 1 < b.len() && b[j] == b'/' && b[j + 1] == b'/' {
                    j += 2;
                    while j < b.len() && b[j] != b'\n' {
                        j += 1;
                    }
                    continue;
                }
                if j + 1 < b.len() && b[j] == b'/' && b[j + 1] == b'*' {
                    j += 2;
                    while j + 1 < b.len() && !(b[j] == b'*' && b[j + 1] == b'/') {
                        j += 1;
                    }
                    j = (j + 2).min(b.len());
                    continue;
                }
                break;
            }
            if j < b.len() && (b[j] == b'}' || b[j] == b']') {
                // Trailing comma: dropped.
            } else {
                out.push(b',');
            }
            i += 1;
        } else {
            out.push(c);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "invalid utf8".to_string())
}

fn parse_cleaned(body: &str) -> Result<serde_json::Value, String> {
    let cleaned = strip_jsonc(body)?;
    serde_json::from_str(&cleaned).map_err(|e| e.to_string())
}

/// Indentation (spaces/tabs) before the line containing `offset`.
fn line_indent(text: &str, offset: usize) -> String {
    let upto = &text[..offset];
    let line_start = upto.rfind('\n').map(|p| p + 1).unwrap_or(0);
    let line = &text[line_start..];
    line.chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

/// Format a JSON string array the way jsonc-parser does with
/// `{tabSize: 4, insertSpaces: false}` at the given key indentation.
fn format_string_array(ids: &[String], indent: &str) -> String {
    if ids.is_empty() {
        return "[]".to_string();
    }
    let item_indent = format!("{indent}\t");
    let mut out = String::from("[\n");
    for (i, id) in ids.iter().enumerate() {
        out.push_str(&item_indent);
        out.push_str(&serde_json::to_string(id).unwrap_or_else(|_| "\"\"".into()));
        if i + 1 < ids.len() {
            out.push(',');
        }
        out.push('\n');
    }
    out.push_str(indent);
    out.push(']');
    out
}

/// The body of a brand-new `{}` with only our key, matching jsonc-parser's
/// `modify` output on `{}`.
fn format_absent_object(key: &str, extension_id: &str) -> String {
    let ids = vec![extension_id.to_string()];
    let key_json = serde_json::to_string(key).unwrap_or_else(|_| "\"\"".into());
    format!("{{\n\t{key_json}: {}\n}}", format_string_array(&ids, "\t"))
}

/// Next significant byte (skipping whitespace and comments) from `from`.
fn next_significant(b: &[u8], mut j: usize) -> Option<usize> {
    loop {
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
        if j + 1 < b.len() && b[j] == b'/' && b[j + 1] == b'/' {
            j += 2;
            while j < b.len() && b[j] != b'\n' {
                j += 1;
            }
            continue;
        }
        if j + 1 < b.len() && b[j] == b'/' && b[j + 1] == b'*' {
            j += 2;
            while j + 1 < b.len() && !(b[j] == b'*' && b[j + 1] == b'/') {
                j += 1;
            }
            j = (j + 2).min(b.len());
            continue;
        }
        break;
    }
    if j < b.len() {
        Some(j)
    } else {
        None
    }
}

/// Insert `"key": [...]` as a new root member, preserving existing content.
fn insert_member(body: &str, info: &RootInfo, key: &str, ids: &[String]) -> String {
    let brace_line_indent = line_indent(body, info.close_brace);
    let member_indent = match info.members.first() {
        Some(first) => line_indent(body, first.key_start),
        None => format!("{brace_line_indent}\t"),
    };
    let key_json = serde_json::to_string(key).unwrap_or_else(|_| "\"\"".into());
    let rendered = format!("{key_json}: {}", format_string_array(ids, &member_indent));

    let mut out = String::with_capacity(body.len() + rendered.len() + 8);
    if info.members.is_empty() {
        // Insert immediately after the opening brace.
        let pos = info.open_brace + 1;
        out.push_str(&body[..pos]);
        out.push('\n');
        out.push_str(&member_indent);
        out.push_str(&rendered);
        out.push('\n');
        out.push_str(&brace_line_indent);
        out.push_str(&body[pos..]);
        return out;
    }

    let last = info.members.last().unwrap();
    match next_significant(body.as_bytes(), last.value_end) {
        Some(pos) if body.as_bytes()[pos] == b',' => {
            // Trailing comma after the last member: insert after it.
            out.push_str(&body[..pos + 1]);
            out.push('\n');
            out.push_str(&member_indent);
            out.push_str(&rendered);
            out.push_str(&body[pos + 1..]);
        }
        _ => {
            // No trailing comma: add one after the last member value.
            out.push_str(&body[..last.value_end]);
            out.push(',');
            out.push('\n');
            out.push_str(&member_indent);
            out.push_str(&rendered);
            out.push_str(&body[last.value_end..]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    const EXT: &str = "phantomyard.phantombot-vscode";
    const ARGV: &str = "/fake/home/.vscode/argv.json";

    struct FakeDeps {
        argv_path: String,
        files: RefCell<HashMap<String, String>>,
        writes: RefCell<Vec<String>>,
        read_error: Option<String>,
        write_error: Option<String>,
    }

    impl FakeDeps {
        fn new(initial: Option<&str>) -> Self {
            let mut files = HashMap::new();
            if let Some(contents) = initial {
                files.insert(ARGV.to_string(), contents.to_string());
            }
            Self {
                argv_path: ARGV.to_string(),
                files: RefCell::new(files),
                writes: RefCell::new(Vec::new()),
                read_error: None,
                write_error: None,
            }
        }

        fn read_error(msg: &str) -> Self {
            let mut d = Self::new(None);
            d.read_error = Some(msg.to_string());
            d
        }

        fn write_error_on(initial: &str, msg: &str) -> Self {
            let mut d = Self::new(Some(initial));
            d.write_error = Some(msg.to_string());
            d
        }

        fn file(&self, path: &str) -> Option<String> {
            self.files.borrow().get(path).cloned()
        }

        fn writes(&self) -> Vec<String> {
            self.writes.borrow().clone()
        }
    }

    impl ArgvDeps for FakeDeps {
        fn argv_path(&self) -> String {
            self.argv_path.clone()
        }

        fn read(&self, path: &str) -> Result<Option<String>, String> {
            if let Some(e) = &self.read_error {
                return Err(e.clone());
            }
            Ok(self.files.borrow().get(path).cloned())
        }

        fn write(&self, path: &str, contents: &str) -> Result<(), String> {
            if let Some(e) = &self.write_error {
                return Err(e.clone());
            }
            self.writes.borrow_mut().push(path.to_string());
            self.files
                .borrow_mut()
                .insert(path.to_string(), contents.to_string());
            Ok(())
        }
    }

    fn options<'a>(deps: &'a FakeDeps, extension_id: Option<&'a str>) -> ProposedApiOptions<'a> {
        ProposedApiOptions {
            deps: Some(deps),
            extension_id,
            code_command: None,
        }
    }

    /// VS Code's stock argv.json, comments and all.
    const STOCK: &str = r#"// This configuration file allows you to pass permanent command line arguments to VS Code.
//
// PLEASE DO NOT CHANGE WITHOUT UNDERSTANDING THE IMPACT
{
	// Allows to disable crash reporting.
	"enable-crash-reporter": true,

	// Unique id used for correlating crash reports sent from this instance.
	// Do not edit this value.
	"crash-reporter-id": "71e7281d-a073-4285-8a37-7581b7168042"
}"#;

    fn segments(p: &str) -> Vec<&str> {
        p.split(['/', '\\']).collect()
    }

    fn parsed_updated(plan: &ArgvPlan) -> serde_json::Value {
        match plan {
            ArgvPlan::Write { updated } => {
                let body = updated.strip_prefix('\u{FEFF}').unwrap_or(updated);
                parse_cleaned(body).expect("updated file must parse")
            }
            _ => panic!("expected write plan"),
        }
    }

    #[test]
    fn default_path_is_home_vscode_argv_json() {
        let p = default_vscode_argv_path_for(Path::new("/fake/home"), None);
        assert!(p.ends_with("argv.json"));
        assert!(segments(&p).contains(&".vscode"));
    }

    #[test]
    fn stable_resolves_to_vscode_on_every_platform_and_path_shape() {
        for cli in [
            None,
            Some("code"),
            Some("code.cmd"),
            Some("/usr/bin/code"),
            Some("/snap/bin/code"),
            Some("C:\\Program Files\\Microsoft VS Code\\bin\\code.cmd"),
            Some("C:\\Program Files (x86)\\Microsoft VS Code\\bin\\CODE.CMD"),
            Some("/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code"),
        ] {
            assert_eq!(vscode_data_folder_name(cli), ".vscode");
        }
    }

    #[test]
    fn windows_cli_path_is_split_on_backslashes() {
        assert_eq!(
            vscode_data_folder_name(Some(
                "C:\\Program Files\\Microsoft VS Code Insiders\\bin\\code-insiders.cmd"
            )),
            ".vscode-insiders"
        );
    }

    #[test]
    fn distributions_get_their_own_data_folder() {
        assert_eq!(
            vscode_data_folder_name(Some("code-insiders")),
            ".vscode-insiders"
        );
        assert_eq!(
            vscode_data_folder_name(Some("/usr/bin/code-insiders")),
            ".vscode-insiders"
        );
        assert_eq!(vscode_data_folder_name(Some("codium")), ".vscode-oss");
        assert_eq!(
            vscode_data_folder_name(Some("/usr/bin/vscodium")),
            ".vscode-oss"
        );
    }

    #[test]
    fn unknown_cli_falls_back_to_stable() {
        assert_eq!(vscode_data_folder_name(Some("cursor")), ".vscode");
        assert_eq!(
            vscode_data_folder_name(Some("/opt/weird/editor.exe")),
            ".vscode"
        );
    }

    #[test]
    fn default_path_follows_the_derived_folder() {
        let home = Path::new("/fake/home");
        let insiders = default_vscode_argv_path_for(home, Some("code-insiders"));
        assert!(segments(&insiders).contains(&".vscode-insiders"));
        assert!(!segments(&insiders).contains(&".vscode"));
        assert!(
            segments(&default_vscode_argv_path_for(home, Some("codium"))).contains(&".vscode-oss")
        );
    }

    #[test]
    fn absent_file_creates_one_carrying_only_our_key() {
        let plan = plan_proposed_api(None, EXT);
        let parsed = parsed_updated(&plan);
        assert_eq!(parsed[ENABLE_PROPOSED_API_KEY], serde_json::json!([EXT]));
        if let ArgvPlan::Write { updated } = plan {
            assert!(updated.contains("phantombot"));
        }
    }

    #[test]
    fn id_already_present_is_current() {
        let existing = format!("{{\"{ENABLE_PROPOSED_API_KEY}\": [\"{EXT}\"]}}");
        assert_eq!(plan_proposed_api(Some(&existing), EXT), ArgvPlan::Current);
    }

    #[test]
    fn unparseable_aborts_never_overwrites() {
        assert_eq!(
            plan_proposed_api(Some("{ this is not json"), EXT),
            ArgvPlan::Unparseable
        );
    }

    #[test]
    fn stock_argv_json_merges_preserving_comments_and_every_other_key() {
        let plan = plan_proposed_api(Some(STOCK), EXT);
        let parsed = parsed_updated(&plan);
        assert_eq!(parsed[ENABLE_PROPOSED_API_KEY], serde_json::json!([EXT]));
        assert_eq!(
            parsed["crash-reporter-id"],
            serde_json::json!("71e7281d-a073-4285-8a37-7581b7168042")
        );
        assert_eq!(parsed["enable-crash-reporter"], serde_json::json!(true));
        let ArgvPlan::Write { updated } = plan else {
            unreachable!()
        };
        assert!(updated.contains("PLEASE DO NOT CHANGE WITHOUT UNDERSTANDING"));
        assert!(updated.contains("Do not edit this value."));
    }

    #[test]
    fn appends_to_an_existing_array() {
        let existing = format!("{{\"{ENABLE_PROPOSED_API_KEY}\": [\"someone.else\"]}}");
        let plan = plan_proposed_api(Some(&existing), EXT);
        let parsed = parsed_updated(&plan);
        assert_eq!(
            parsed[ENABLE_PROPOSED_API_KEY],
            serde_json::json!(["someone.else", EXT])
        );
    }

    #[test]
    fn trailing_commas_are_tolerated() {
        let existing = "{\n  \"enable-crash-reporter\": true,\n}";
        let plan = plan_proposed_api(Some(existing), EXT);
        let parsed = parsed_updated(&plan);
        assert_eq!(parsed[ENABLE_PROPOSED_API_KEY], serde_json::json!([EXT]));
    }

    #[test]
    fn non_array_value_is_replaced() {
        let existing = format!("{{\"{ENABLE_PROPOSED_API_KEY}\": \"oops\"}}");
        let plan = plan_proposed_api(Some(&existing), EXT);
        let parsed = parsed_updated(&plan);
        assert_eq!(parsed[ENABLE_PROPOSED_API_KEY], serde_json::json!([EXT]));
    }

    #[test]
    fn ensure_writes_entry_and_backs_up_first() {
        let deps = FakeDeps::new(Some(STOCK));
        let r = ensure_proposed_api(&options(&deps, Some(EXT)));
        assert_eq!(r.status, ProposedApiStatus::Enabled);
        assert_eq!(
            r.backup_path.as_deref(),
            Some("/fake/home/.vscode/argv.json.phantombot-bak")
        );
        assert_eq!(
            deps.writes(),
            vec![
                "/fake/home/.vscode/argv.json.phantombot-bak".to_string(),
                ARGV.to_string()
            ]
        );
        assert_eq!(
            deps.file("/fake/home/.vscode/argv.json.phantombot-bak")
                .as_deref(),
            Some(STOCK)
        );
        let parsed = parse_cleaned(&deps.file(ARGV).unwrap()).unwrap();
        assert_eq!(parsed[ENABLE_PROPOSED_API_KEY], serde_json::json!([EXT]));
    }

    #[test]
    fn ensure_is_idempotent_second_run_writes_nothing() {
        let existing = format!("{{\"{ENABLE_PROPOSED_API_KEY}\": [\"{EXT}\"]}}");
        let deps = FakeDeps::new(Some(&existing));
        let r = ensure_proposed_api(&options(&deps, Some(EXT)));
        assert_eq!(r.status, ProposedApiStatus::Current);
        assert!(r.backup_path.is_none());
        assert!(deps.writes().is_empty());
    }

    #[test]
    fn absent_file_is_created_with_no_backup() {
        let deps = FakeDeps::new(None);
        let r = ensure_proposed_api(&options(&deps, Some(EXT)));
        assert_eq!(r.status, ProposedApiStatus::Enabled);
        assert!(r.backup_path.is_none());
        assert_eq!(deps.writes(), vec![ARGV.to_string()]);
        let parsed = parse_cleaned(&deps.file(ARGV).unwrap()).unwrap();
        assert_eq!(parsed[ENABLE_PROPOSED_API_KEY], serde_json::json!([EXT]));
    }

    #[test]
    fn ensure_unparseable_leaves_file_byte_identical() {
        let garbage = "{ not json at all";
        let deps = FakeDeps::new(Some(garbage));
        let r = ensure_proposed_api(&options(&deps, Some(EXT)));
        assert_eq!(r.status, ProposedApiStatus::Error);
        assert!(r.error.unwrap().contains("refusing to touch it"));
        assert!(deps.writes().is_empty());
        assert_eq!(deps.file(ARGV).as_deref(), Some(garbage));
    }

    #[test]
    fn ensure_throwing_read_never_escapes() {
        let deps = FakeDeps::read_error("EACCES");
        let r = ensure_proposed_api(&options(&deps, Some(EXT)));
        assert_eq!(r.status, ProposedApiStatus::Error);
        assert_eq!(r.error.as_deref(), Some("EACCES"));
    }

    #[test]
    fn ensure_throwing_write_never_escapes() {
        let deps = FakeDeps::write_error_on(STOCK, "ENOSPC");
        let r = ensure_proposed_api(&options(&deps, Some(EXT)));
        assert_eq!(r.status, ProposedApiStatus::Error);
        assert_eq!(r.error.as_deref(), Some("ENOSPC"));
    }

    #[test]
    fn check_never_writes_even_when_entry_missing() {
        let deps = FakeDeps::new(Some(STOCK));
        let r = check_proposed_api(&options(&deps, Some(EXT)));
        assert_eq!(r.status, ProposedApiStatus::Stale);
        assert!(deps.writes().is_empty());
        assert_eq!(deps.file(ARGV).as_deref(), Some(STOCK));
    }

    #[test]
    fn check_never_creates_absent_file() {
        let deps = FakeDeps::new(None);
        assert_eq!(
            check_proposed_api(&options(&deps, Some(EXT))).status,
            ProposedApiStatus::Stale
        );
        assert!(deps.writes().is_empty());
        assert!(deps.file(ARGV).is_none());
    }

    #[test]
    fn check_reports_current_when_already_allow_listed() {
        let existing = format!("{{\"{ENABLE_PROPOSED_API_KEY}\": [\"{EXT}\"]}}");
        let deps = FakeDeps::new(Some(&existing));
        assert_eq!(
            check_proposed_api(&options(&deps, Some(EXT))).status,
            ProposedApiStatus::Current
        );
    }

    #[test]
    fn check_reports_error_on_unparseable_file() {
        let deps = FakeDeps::new(Some("{ nope"));
        let r = check_proposed_api(&options(&deps, Some(EXT)));
        assert_eq!(r.status, ProposedApiStatus::Error);
        assert!(r.error.unwrap().contains("not parseable"));
    }

    #[test]
    fn bom_prefixed_argv_json_merges_and_keeps_the_bom() {
        let plan = plan_proposed_api(Some("\u{FEFF}{ \"locale\": \"en\" }"), EXT);
        let ArgvPlan::Write { updated } = plan else {
            panic!("expected write")
        };
        assert!(updated.starts_with('\u{FEFF}'));
        let parsed = parse_cleaned(updated.strip_prefix('\u{FEFF}').unwrap()).unwrap();
        assert_eq!(parsed["locale"], serde_json::json!("en"));
        assert_eq!(parsed[ENABLE_PROPOSED_API_KEY], serde_json::json!([EXT]));
    }

    #[test]
    fn bom_prefixed_argv_json_already_listing_us_is_current() {
        let existing = format!("\u{FEFF}{{\"{ENABLE_PROPOSED_API_KEY}\": [\"{EXT}\"]}}");
        assert_eq!(plan_proposed_api(Some(&existing), EXT), ArgvPlan::Current);
    }
}
