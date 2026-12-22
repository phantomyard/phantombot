//! `phantombot acp install zed|jetbrains` backends — JSONC-safe agent-server
//! registration in editor settings files
//! (src/connectors/acp/installZed.ts, installJetbrains.ts, R6 of #861).
//!
//! Registers phantombot as an ACP agent server by merging in:
//!
//! ```json
//! { "agent_servers": { "Phantombot": {
//!     "command": "<abs phantombot binary>", "args": ["acp"], "env": { … } } } }
//! ```
//!
//! DATA-LOSS-PROOF PROCEDURE (non-negotiable):
//!   1. Read existing file (missing ⇒ start from `{}`).
//!   2. Parse as JSONC (comments + trailing commas tolerated).
//!   3. If parse FAILS ⇒ ABORT. Write nothing. Return an error result with the
//!      manual snippet to paste. NEVER "start fresh", NEVER overwrite.
//!   4. On success, merge `agent_servers.Phantombot` surgically so every other
//!      key, comment and formatting choice survives.
//!   5. Back up the original to `<file>.phantombot-bak`, then write atomically
//!      (temp file + rename).
//!
//! A leading UTF-8 BOM is stripped for parse/edit and restored on write; the
//! backup keeps the original bytes.

use std::io::Write as _;
use std::path::{Path, PathBuf};

/// `WriteSink` from `src/lib/io.ts` — stdout/stderr by default, capture in
/// tests.
pub trait WriteSink {
    fn write(&mut self, text: &str);
}

pub struct StdoutSink;

impl WriteSink for StdoutSink {
    fn write(&mut self, text: &str) {
        let _ = std::io::stdout().write_all(text.as_bytes());
    }
}

pub struct StderrSink;

impl WriteSink for StderrSink {
    fn write(&mut self, text: &str) {
        let _ = std::io::stderr().write_all(text.as_bytes());
    }
}

#[derive(Default)]
pub struct BufferSink {
    pub text: String,
}

impl WriteSink for BufferSink {
    fn write(&mut self, text: &str) {
        self.text.push_str(text);
    }
}

/// U+FEFF, the UTF-8 BOM as a character (mirrors `jsoncBom.ts`).
const BOM: &str = "\u{FEFF}";

fn split_bom(text: &str) -> (&'static str, &str) {
    match text.strip_prefix(BOM) {
        Some(body) => (BOM, body),
        None => ("", text),
    }
}

/// The block phantombot owns under `agent_servers`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentServerBlock {
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// Absolute config override baked into the registered `env` block — pins
/// Zed/JetBrains' spawned `phantombot acp` to the real config.toml even if the
/// editor ever spawns it with a redirected `$HOME`/`$XDG_*`.
///
/// `PHANTOMBOT_PERSONAS_DIR` is deliberately NOT set: it wins over
/// `personas_dir` in config.toml and would break custom persona roots.
pub fn phantombot_env_overrides_for(xdg_config_home: &Path) -> Vec<(String, String)> {
    vec![(
        "PHANTOMBOT_CONFIG".to_string(),
        xdg_config_home
            .join("phantombot")
            .join("config.toml")
            .to_string_lossy()
            .into_owned(),
    )]
}

pub fn phantombot_env_overrides() -> Vec<(String, String)> {
    phantombot_env_overrides_for(&crate::paths::xdg_config_home())
}

pub fn phantombot_agent_server_block(binary_path: &str) -> AgentServerBlock {
    AgentServerBlock {
        command: binary_path.to_string(),
        args: vec!["acp".to_string()],
        env: phantombot_env_overrides(),
    }
}

/// Resolve the default Zed settings.json path.
///
/// POSIX: `$XDG_CONFIG_HOME/zed/settings.json` (else `~/.config/...`) — Zed
/// reads that even on macOS. Windows: `%APPDATA%\Zed\settings.json`.
pub fn default_zed_settings_path_for(
    home: &Path,
    xdg_config_home: Option<&str>,
    appdata: Option<&str>,
    windows: bool,
) -> String {
    if windows {
        let app_data = match appdata {
            Some(v) if !v.is_empty() => PathBuf::from(v),
            _ => home.join("AppData").join("Roaming"),
        };
        app_data
            .join("Zed")
            .join("settings.json")
            .to_string_lossy()
            .into_owned()
    } else {
        let xdg = match xdg_config_home {
            Some(v) if !v.is_empty() => PathBuf::from(v),
            _ => home.join(".config"),
        };
        xdg.join("zed")
            .join("settings.json")
            .to_string_lossy()
            .into_owned()
    }
}

pub fn default_zed_settings_path() -> String {
    if cfg!(windows) {
        let appdata = std::env::var("APPDATA").ok();
        default_zed_settings_path_for(&crate::paths::home(), None, appdata.as_deref(), true)
    } else {
        let xdg = std::env::var("XDG_CONFIG_HOME").ok();
        default_zed_settings_path_for(&crate::paths::home(), xdg.as_deref(), None, false)
    }
}

/// JetBrains AI Assistant reads external ACP agents from
/// `~/.jetbrains/acp.json` (hardcoded, NOT under `$XDG_CONFIG_HOME`).
pub fn default_jetbrains_config_path_for(home: &Path) -> String {
    home.join(".jetbrains")
        .join("acp.json")
        .to_string_lossy()
        .into_owned()
}

pub fn default_jetbrains_config_path() -> String {
    default_jetbrains_config_path_for(&crate::paths::home())
}

fn json_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

/// `JSON.stringify(block, null, 2)` with the opening brace on the line of the
/// member key at `key_indent` (children at `key_indent` + 2 spaces).
fn format_block_at(block: &AgentServerBlock, key_indent: &str) -> String {
    let prop = format!("{key_indent}  ");
    let mut out = String::from("{\n");
    out.push_str(&prop);
    out.push_str("\"command\": ");
    out.push_str(&json_string(&block.command));
    out.push_str(",\n");
    out.push_str(&prop);
    out.push_str("\"args\": [\n");
    let item = format!("{prop}  ");
    for (i, a) in block.args.iter().enumerate() {
        out.push_str(&item);
        out.push_str(&json_string(a));
        if i + 1 < block.args.len() {
            out.push(',');
        }
        out.push('\n');
    }
    out.push_str(&prop);
    out.push_str("],\n");
    out.push_str(&prop);
    out.push_str("\"env\": {\n");
    for (i, (k, v)) in block.env.iter().enumerate() {
        out.push_str(&prop);
        out.push_str("  ");
        out.push_str(&json_string(k));
        out.push_str(": ");
        out.push_str(&json_string(v));
        if i + 1 < block.env.len() {
            out.push(',');
        }
        out.push('\n');
    }
    out.push_str(&prop);
    out.push_str("}\n");
    out.push_str(key_indent);
    out.push('}');
    out
}

/// Object carrying the remaining path down to the leaf key whose value is the
/// agent-server block. In practice `rest` is `["agent_servers", "Phantombot"]`
/// (manual snippet) or `["Phantombot"]` (inside an existing `agent_servers`).
fn format_container_at(rest: &[&str], block: &AgentServerBlock, key_indent: &str) -> String {
    let child_indent = format!("{key_indent}  ");
    let value = if rest.len() == 1 {
        format_block_at(block, &child_indent)
    } else {
        format_container_at(&rest[1..], block, &child_indent)
    };
    format!(
        "{{\n{child_indent}{}: {value}\n{key_indent}}}",
        json_string(rest[0])
    )
}

/// The snippet a user pastes manually if we abort.
pub fn manual_snippet(binary_path: &str) -> String {
    let block = phantombot_agent_server_block(binary_path);
    format_container_at(&["agent_servers", "Phantombot"], &block, "")
}

/// What installing would do to `existing` (`None` = file absent), computed
/// purely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallPlan {
    /// The file is not valid JSONC — nothing may be written.
    Unparseable,
    /// The whole new file contents (BOM restored).
    Write { updated: String },
}

/// Plan the `agent_servers.Phantombot` merge into an existing settings file.
pub fn plan_agent_server(existing: Option<&str>, binary_path: &str) -> InstallPlan {
    let block = phantombot_agent_server_block(binary_path);
    let text = existing.unwrap_or("{}");
    let (bom, body) = split_bom(text);
    let root = match parse_document(body) {
        Ok(node) => node,
        Err(_) => return InstallPlan::Unparseable,
    };
    let updated_body = match &root.kind {
        NodeKind::Object(members) => set_in_object(
            body,
            root.start,
            root.end - 1,
            members,
            &["agent_servers", "Phantombot"],
            &block,
        ),
        // A non-object document cannot hold `agent_servers`: replace it with
        // the object carrying our block (never merge garbage).
        _ => format_container_at(&["agent_servers", "Phantombot"], &block, ""),
    };
    InstallPlan::Write {
        updated: format!("{bom}{updated_body}"),
    }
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

fn splice(body: &str, start: usize, end: usize, replacement: &str) -> String {
    let mut out = String::with_capacity(body.len() + replacement.len());
    out.push_str(&body[..start]);
    out.push_str(replacement);
    out.push_str(&body[end..]);
    out
}

fn member_indent(body: &str, open: usize, members: &[MemberNode]) -> String {
    match members.first() {
        Some(first) => line_indent(body, first.key_start),
        None => format!("{}  ", line_indent(body, open)),
    }
}

fn insert_member(
    body: &str,
    open: usize,
    close: usize,
    members: &[MemberNode],
    key: &str,
    rendered_value: &str,
    indent: &str,
) -> String {
    let rendered = format!("{}: {rendered_value}", json_string(key));
    if members.is_empty() {
        // jsonc-parser keeps anything between the braces (comments, line
        // breaks) and inserts the new member right after `{`. A truly empty
        // `{}` / `{ }` gets the standard one-member layout.
        let inner = &body[open + 1..close];
        let mut out = String::with_capacity(body.len() + rendered.len() + inner.len() + 16);
        out.push_str(&body[..open + 1]);
        out.push('\n');
        out.push_str(indent);
        out.push_str(&rendered);
        if inner.trim().is_empty() {
            let close_indent = line_indent(body, close);
            out.push('\n');
            out.push_str(&close_indent);
        } else {
            out.push_str(inner);
        }
        out.push_str(&body[close..]);
        return out;
    }
    let last = members.last().unwrap();
    match next_significant(body.as_bytes(), last.value.end) {
        Some(pos) if body.as_bytes()[pos] == b',' => {
            // Trailing comma after the last member: insert after it.
            let mut out = String::with_capacity(body.len() + rendered.len() + 16);
            out.push_str(&body[..pos + 1]);
            out.push('\n');
            out.push_str(indent);
            out.push_str(&rendered);
            out.push_str(&body[pos + 1..]);
            out
        }
        _ => {
            // No trailing comma: add one after the last member value.
            let mut out = String::with_capacity(body.len() + rendered.len() + 16);
            out.push_str(&body[..last.value.end]);
            out.push(',');
            out.push('\n');
            out.push_str(indent);
            out.push_str(&rendered);
            out.push_str(&body[last.value.end..]);
            out
        }
    }
}

/// Set `path` (relative to this object) to the agent-server block, editing the
/// text surgically so every other member, comment and indentation survives.
fn set_in_object(
    body: &str,
    open: usize,
    close: usize,
    members: &[MemberNode],
    path: &[&str],
    block: &AgentServerBlock,
) -> String {
    let key = path[0];
    let leaf = path.len() == 1;
    if let Some(m) = members.iter().find(|m| m.key == key) {
        let key_indent = line_indent(body, m.key_start);
        if leaf {
            let rendered = format_block_at(block, &key_indent);
            splice(body, m.value.start, m.value.end, &rendered)
        } else if let NodeKind::Object(inner) = &m.value.kind {
            set_in_object(
                body,
                m.value.start,
                m.value.end - 1,
                inner,
                &path[1..],
                block,
            )
        } else {
            // Existing non-object value: replace with the object carrying
            // the rest of the path.
            let rendered = format_container_at(&path[1..], block, &key_indent);
            splice(body, m.value.start, m.value.end, &rendered)
        }
    } else {
        let indent = member_indent(body, open, members);
        let rendered_value = if leaf {
            format_block_at(block, &indent)
        } else {
            format_container_at(&path[1..], block, &indent)
        };
        insert_member(body, open, close, members, key, &rendered_value, &indent)
    }
}

// ---------------------------------------------------------------------------
// JSONC tolerant parse (jsonc-parser's `parse` with allowTrailingComma +
// comments) into member spans.

#[derive(Debug, Clone)]
struct MemberNode {
    key: String,
    key_start: usize,
    value: Node,
}

#[derive(Debug, Clone)]
struct Node {
    start: usize,
    end: usize,
    kind: NodeKind,
}

#[derive(Debug, Clone)]
enum NodeKind {
    Object(Vec<MemberNode>),
    Array,
    Scalar,
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Parser<'a> {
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

    fn parse_value(&mut self) -> Result<Node, String> {
        self.skip_ws()?;
        let start = self.i;
        match self.peek() {
            Some(b'{') => self.parse_object(),
            Some(b'[') => {
                self.parse_array()?;
                Ok(Node {
                    start,
                    end: self.i,
                    kind: NodeKind::Array,
                })
            }
            Some(b'"') => {
                self.scan_string()?;
                Ok(Node {
                    start,
                    end: self.i,
                    kind: NodeKind::Scalar,
                })
            }
            Some(b't') => {
                self.literal("true")?;
                Ok(Node {
                    start,
                    end: self.i,
                    kind: NodeKind::Scalar,
                })
            }
            Some(b'f') => {
                self.literal("false")?;
                Ok(Node {
                    start,
                    end: self.i,
                    kind: NodeKind::Scalar,
                })
            }
            Some(b'n') => {
                self.literal("null")?;
                Ok(Node {
                    start,
                    end: self.i,
                    kind: NodeKind::Scalar,
                })
            }
            Some(c) if c == b'-' || c.is_ascii_digit() => {
                self.scan_number()?;
                Ok(Node {
                    start,
                    end: self.i,
                    kind: NodeKind::Scalar,
                })
            }
            _ => Err("expected value".into()),
        }
    }

    fn parse_array(&mut self) -> Result<(), String> {
        self.i += 1; // [
        self.skip_ws()?;
        if self.peek() == Some(b']') {
            self.i += 1;
            return Ok(());
        }
        loop {
            self.parse_value()?;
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

    fn parse_object(&mut self) -> Result<Node, String> {
        let start = self.i;
        self.i += 1; // {
        let mut members = Vec::new();
        self.skip_ws()?;
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(Node {
                start,
                end: self.i,
                kind: NodeKind::Object(members),
            });
        }
        loop {
            self.skip_ws()?;
            let key_start = self.i;
            self.scan_string()?;
            let raw_key = std::str::from_utf8(&self.b[key_start..self.i])
                .map_err(|_| "invalid utf8".to_string())?;
            let key: String = serde_json::from_str(raw_key).map_err(|e| e.to_string())?;
            self.skip_ws()?;
            if self.peek() != Some(b':') {
                return Err("expected :".into());
            }
            self.i += 1;
            let value = self.parse_value()?;
            members.push(MemberNode {
                key,
                key_start,
                value,
            });
            self.skip_ws()?;
            match self.peek() {
                Some(b',') => {
                    self.i += 1;
                    self.skip_ws()?;
                    if self.peek() == Some(b'}') {
                        self.i += 1;
                        break;
                    }
                }
                Some(b'}') => {
                    self.i += 1;
                    break;
                }
                _ => return Err("expected , or }".into()),
            }
        }
        Ok(Node {
            start,
            end: self.i,
            kind: NodeKind::Object(members),
        })
    }
}

fn parse_document(text: &str) -> Result<Node, String> {
    let mut p = Parser {
        b: text.as_bytes(),
        i: 0,
    };
    let node = p.parse_value()?;
    p.skip_ws()?;
    if p.i != p.b.len() {
        return Err("trailing content".into());
    }
    Ok(node)
}

// ---------------------------------------------------------------------------
// Install drivers

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallZedResult {
    /// 0 success, 1 abort (unparseable file — nothing written).
    pub code: i32,
    pub settings_path: String,
    pub backup_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallJetbrainsResult {
    /// 0 success, 1 abort (unparseable file — nothing written).
    pub code: i32,
    pub config_path: String,
    pub backup_path: Option<String>,
}

pub struct InstallZedOptions<'a> {
    /// Override the settings path (tests). Default: platform Zed settings.
    pub settings_path: Option<String>,
    /// Absolute path to the phantombot binary Zed should spawn.
    pub binary_path: String,
    pub out: Option<&'a mut dyn WriteSink>,
    pub err: Option<&'a mut dyn WriteSink>,
}

pub struct InstallJetbrainsOptions<'a> {
    /// Override the config path (tests). Default: `~/.jetbrains/acp.json`.
    pub config_path: Option<String>,
    /// Absolute path to the phantombot binary JetBrains should spawn.
    pub binary_path: String,
    pub out: Option<&'a mut dyn WriteSink>,
    pub err: Option<&'a mut dyn WriteSink>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Editor {
    Zed,
    Jetbrains,
}

impl Editor {
    fn label(self) -> &'static str {
        match self {
            Editor::Zed => "zed",
            Editor::Jetbrains => "jetbrains",
        }
    }

    fn format_name(self) -> &'static str {
        match self {
            Editor::Zed => "JSONC",
            Editor::Jetbrains => "JSON",
        }
    }
}

fn run_install(
    editor: Editor,
    path: &str,
    binary_path: &str,
    out: Option<&mut dyn WriteSink>,
    err: Option<&mut dyn WriteSink>,
) -> Result<(i32, Option<String>), String> {
    let mut stdout = StdoutSink;
    let mut stderr = StderrSink;
    let out: &mut dyn WriteSink = match out {
        Some(s) => s,
        None => &mut stdout,
    };
    let err: &mut dyn WriteSink = match err {
        Some(s) => s,
        None => &mut stderr,
    };

    // Read existing content (missing file ⇒ start from an empty object).
    let existing = match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.to_string()),
    };

    let updated = match plan_agent_server(existing.as_deref(), binary_path) {
        InstallPlan::Write { updated } => updated,
        InstallPlan::Unparseable => {
            err.write(&format!(
                "phantombot acp install {}: {path} is not parseable as {} — refusing to touch it to avoid data loss. Nothing was written.\nAdd this block manually:\n\n{}\n",
                editor.label(),
                editor.format_name(),
                manual_snippet(binary_path)
            ));
            return Ok((1, None));
        }
    };

    if let Some(parent) = Path::new(path).parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }

    let mut backup_path: Option<String> = None;
    if let Some(existing) = &existing {
        let bp = format!("{path}.phantombot-bak");
        std::fs::write(&bp, existing.as_bytes()).map_err(|e| e.to_string())?;
        backup_path = Some(bp);
    }

    let tmp = format!("{path}.phantombot-tmp");
    std::fs::write(&tmp, updated.as_bytes()).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;

    let suffix = match &backup_path {
        Some(bp) => format!(" (backup: {bp})"),
        None => " (new file)".to_string(),
    };
    out.write(&format!(
        "phantombot acp install {}: registered \"Phantombot\" in {path}{suffix}\n",
        editor.label()
    ));

    Ok((0, backup_path))
}

pub fn install_zed(options: InstallZedOptions<'_>) -> Result<InstallZedResult, String> {
    let InstallZedOptions {
        settings_path,
        binary_path,
        out,
        err,
    } = options;
    let path = settings_path.unwrap_or_else(default_zed_settings_path);
    let (code, backup_path) = run_install(Editor::Zed, &path, &binary_path, out, err)?;
    Ok(InstallZedResult {
        code,
        settings_path: path,
        backup_path,
    })
}

pub fn install_jetbrains(
    options: InstallJetbrainsOptions<'_>,
) -> Result<InstallJetbrainsResult, String> {
    let InstallJetbrainsOptions {
        config_path,
        binary_path,
        out,
        err,
    } = options;
    let path = config_path.unwrap_or_else(default_jetbrains_config_path);
    let (code, backup_path) = run_install(Editor::Jetbrains, &path, &binary_path, out, err)?;
    Ok(InstallJetbrainsResult {
        code,
        config_path: path,
        backup_path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const BIN: &str = "/usr/local/bin/phantombot";

    fn planned(existing: Option<&str>) -> String {
        match plan_agent_server(existing, BIN) {
            InstallPlan::Write { updated } => updated,
            InstallPlan::Unparseable => panic!("expected a plan, got Unparseable"),
        }
    }

    fn parsed(text: &str) -> serde_json::Value {
        serde_json::from_str(text).expect("valid JSON")
    }

    #[test]
    fn agent_server_block_is_command_acp_and_config_override() {
        let block = phantombot_agent_server_block(BIN);
        assert_eq!(block.command, BIN);
        assert_eq!(block.args, vec!["acp".to_string()]);
        assert_eq!(block.env.len(), 1);
        assert_eq!(block.env[0].0, "PHANTOMBOT_CONFIG");
        assert!(block.env[0].1.ends_with("phantombot/config.toml"));
        assert!(!block
            .env
            .iter()
            .any(|(k, _)| k == "PHANTOMBOT_PERSONAS_DIR"));
    }

    #[test]
    fn env_override_honours_xdg_config_home() {
        let env = phantombot_env_overrides_for(Path::new("/x/cfg"));
        assert_eq!(env[0].0, "PHANTOMBOT_CONFIG");
        assert_eq!(
            Path::new(&env[0].1),
            Path::new("/x/cfg").join("phantombot").join("config.toml")
        );
    }

    #[test]
    fn manual_snippet_is_the_nested_agent_servers_object() {
        let snippet = manual_snippet(BIN);
        let v = parsed(&snippet);
        assert_eq!(v["agent_servers"]["Phantombot"]["command"], BIN);
        assert_eq!(v["agent_servers"]["Phantombot"]["args"][0], "acp");
        assert_eq!(
            v["agent_servers"]["Phantombot"]["env"]["PHANTOMBOT_CONFIG"],
            phantombot_env_overrides()[0].1
        );
    }

    #[test]
    fn missing_file_plans_a_fresh_document() {
        let updated = planned(None);
        let v = parsed(&updated);
        assert_eq!(v["agent_servers"]["Phantombot"]["command"], BIN);
        assert!(updated
            .starts_with("{\n  \"agent_servers\": {\n    \"Phantombot\": {\n      \"command\": "));
        assert!(updated.ends_with("    }\n  }\n}"));
    }

    #[test]
    fn existing_siblings_and_comments_survive() {
        let existing = "// my zed settings\n{\n  \"theme\": \"One Dark\", // inline\n  \"vim_mode\": true\n}\n";
        let updated = planned(Some(existing));
        assert!(updated.contains("// my zed settings"));
        assert!(updated.contains("// inline"));
        assert!(updated.contains("\"theme\": \"One Dark\""));
        assert!(updated.contains("\"vim_mode\": true"));
        // JSONC tolerated for the semantic check via the comment-stripped copy.
        let stripped: String = updated
            .lines()
            .map(|l| match l.find("//") {
                Some(p) => &l[..p],
                None => l,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let v = parsed(&stripped);
        assert_eq!(v["theme"], "One Dark");
        assert_eq!(v["agent_servers"]["Phantombot"]["command"], BIN);
    }

    #[test]
    fn existing_agent_servers_keeps_other_agents() {
        let existing = "{\n  \"agent_servers\": {\n    \"Other\": {\n      \"command\": \"/bin/other\",\n      \"args\": []\n    }\n  }\n}\n";
        let updated = planned(Some(existing));
        let v = parsed(&updated);
        assert_eq!(v["agent_servers"]["Other"]["command"], "/bin/other");
        assert_eq!(v["agent_servers"]["Phantombot"]["command"], BIN);
        assert!(updated.contains("    \"Other\": {\n      \"command\": \"/bin/other\""));
    }

    #[test]
    fn existing_phantombot_entry_is_replaced_in_place() {
        let existing = "{\n  \"agent_servers\": {\n    \"Phantombot\": {\n      \"command\": \"/old\",\n      \"args\": [\"acp\"],\n      \"env\": {}\n    },\n    \"Other\": {\"command\": \"/bin/other\"}\n  }\n}\n";
        let updated = planned(Some(existing));
        let v = parsed(&updated);
        assert_eq!(v["agent_servers"]["Phantombot"]["command"], BIN);
        assert_eq!(v["agent_servers"]["Other"]["command"], "/bin/other");
        // No duplicate keys: only one Phantombot member.
        assert_eq!(updated.matches("\"Phantombot\"").count(), 1);
    }

    #[test]
    fn trailing_comma_in_existing_object_is_respected() {
        let existing = "{\n  \"theme\": \"X\",\n}\n";
        let updated = planned(Some(existing));
        let v = parsed(&updated);
        assert_eq!(v["theme"], "X");
        assert_eq!(v["agent_servers"]["Phantombot"]["command"], BIN);
    }

    #[test]
    fn non_object_agent_servers_is_replaced_with_an_object() {
        let existing = "{\n  \"agent_servers\": \"oops\"\n}\n";
        let updated = planned(Some(existing));
        let v = parsed(&updated);
        assert_eq!(v["agent_servers"]["Phantombot"]["command"], BIN);
    }

    #[test]
    fn non_object_root_is_replaced_whole() {
        let existing = "[\"not\", \"an\", \"object\"]";
        let updated = planned(Some(existing));
        let v = parsed(&updated);
        assert_eq!(v["agent_servers"]["Phantombot"]["command"], BIN);
    }

    #[test]
    fn empty_object_file_gets_the_block() {
        let updated = planned(Some("{}"));
        assert_eq!(updated, planned(None));
    }

    #[test]
    fn root_empty_object_comment_survives() {
        let existing = "{\n  // keep me\n}";
        let updated = planned(Some(existing));
        assert!(updated.contains("// keep me"), "comment lost: {updated:?}");
        assert!(
            updated.starts_with("{\n  \"agent_servers\": {\n"),
            "unexpected layout: {updated:?}"
        );
        assert!(
            updated.ends_with("\n  }\n  // keep me\n}"),
            "unexpected layout: {updated:?}"
        );
        let stripped: String = updated
            .lines()
            .map(|l| match l.find("//") {
                Some(p) => &l[..p],
                None => l,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            parsed(&stripped)["agent_servers"]["Phantombot"]["command"],
            BIN
        );
    }

    #[test]
    fn nested_empty_object_comment_survives() {
        let existing = "{\n  \"agent_servers\": {\n    // keep me\n  }\n}\n";
        let updated = planned(Some(existing));
        assert!(updated.contains("// keep me"), "comment lost: {updated:?}");
        assert!(
            updated.contains("    }\n    // keep me\n  }"),
            "unexpected layout: {updated:?}"
        );
        let stripped: String = updated
            .lines()
            .map(|l| match l.find("//") {
                Some(p) => &l[..p],
                None => l,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            parsed(&stripped)["agent_servers"]["Phantombot"]["command"],
            BIN
        );
    }

    #[test]
    fn bom_is_preserved_around_the_edit() {
        let existing = "\u{FEFF}{\n  \"theme\": \"X\"\n}\n";
        let updated = planned(Some(existing));
        assert!(updated.starts_with('\u{FEFF}'));
        let v = parsed(updated.strip_prefix('\u{FEFF}').unwrap());
        assert_eq!(v["theme"], "X");
        assert_eq!(v["agent_servers"]["Phantombot"]["command"], BIN);
    }

    #[test]
    fn unparseable_file_is_never_modified() {
        for bad in [
            "{ \"theme\": ",
            "{ \"a\": 1 \"b\": 2 }",
            "",
            "not json at all",
            "{\n  \"agent_servers\": { // unterminated\n}\n",
        ] {
            assert_eq!(
                plan_agent_server(Some(bad), BIN),
                InstallPlan::Unparseable,
                "expected abort for {bad:?}"
            );
        }
    }

    #[test]
    fn plan_is_stable_when_applied_twice() {
        let once = planned(None);
        let twice = planned(Some(&once));
        assert_eq!(once, twice);
    }

    #[test]
    fn install_zed_on_missing_file_writes_and_reports_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("zed").join("settings.json");
        let mut out = BufferSink::default();
        let mut err = BufferSink::default();
        let res = install_zed(InstallZedOptions {
            settings_path: Some(path.to_string_lossy().into_owned()),
            binary_path: BIN.to_string(),
            out: Some(&mut out),
            err: Some(&mut err),
        })
        .unwrap();
        assert_eq!(res.code, 0);
        assert_eq!(res.backup_path, None);
        assert!(err.text.is_empty());
        assert_eq!(
            out.text,
            format!(
                "phantombot acp install zed: registered \"Phantombot\" in {} (new file)\n",
                path.to_string_lossy()
            )
        );
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            parsed(&on_disk)["agent_servers"]["Phantombot"]["command"],
            BIN
        );
        assert!(!dir
            .path()
            .join("zed")
            .join("settings.json.phantombot-tmp")
            .exists());
    }

    #[test]
    fn install_zed_backs_up_the_original_bytes_and_reports_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let original = "\u{FEFF}{\n  \"theme\": \"X\"\n}\n";
        std::fs::write(&path, original).unwrap();
        let mut out = BufferSink::default();
        let mut err = BufferSink::default();
        let res = install_zed(InstallZedOptions {
            settings_path: Some(path.to_string_lossy().into_owned()),
            binary_path: BIN.to_string(),
            out: Some(&mut out),
            err: Some(&mut err),
        })
        .unwrap();
        assert_eq!(res.code, 0);
        let backup = res.backup_path.clone().unwrap();
        assert!(backup.ends_with(".phantombot-bak"));
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), original);
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(on_disk.starts_with('\u{FEFF}'));
        assert_eq!(
            parsed(on_disk.strip_prefix('\u{FEFF}').unwrap())["theme"],
            "X"
        );
        assert!(out.text.contains(&format!("(backup: {backup})")));
    }

    #[test]
    fn install_zed_aborts_on_unparseable_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "{ broken").unwrap();
        let mut out = BufferSink::default();
        let mut err = BufferSink::default();
        let res = install_zed(InstallZedOptions {
            settings_path: Some(path.to_string_lossy().into_owned()),
            binary_path: BIN.to_string(),
            out: Some(&mut out),
            err: Some(&mut err),
        })
        .unwrap();
        assert_eq!(res.code, 1);
        assert_eq!(res.backup_path, None);
        assert!(out.text.is_empty());
        assert!(err.text.contains("is not parseable as JSONC"));
        assert!(err.text.contains("Nothing was written."));
        assert!(err.text.contains("Add this block manually:"));
        assert!(err.text.contains(&manual_snippet(BIN)));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ broken");
        assert!(!dir.path().join("settings.json.phantombot-bak").exists());
    }

    #[test]
    fn install_jetbrains_uses_the_json_label_and_creates_parent_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".jetbrains").join("acp.json");
        let mut out = BufferSink::default();
        let res = install_jetbrains(InstallJetbrainsOptions {
            config_path: Some(path.to_string_lossy().into_owned()),
            binary_path: BIN.to_string(),
            out: Some(&mut out),
            err: None,
        })
        .unwrap();
        assert_eq!(res.code, 0);
        assert!(out
            .text
            .starts_with("phantombot acp install jetbrains: registered \"Phantombot\" in "));
        assert!(out.text.ends_with(" (new file)\n"));
        let v = parsed(&std::fs::read_to_string(&path).unwrap());
        assert_eq!(v["agent_servers"]["Phantombot"]["args"][0], "acp");

        // Unparseable file reports JSON (not JSONC).
        std::fs::write(&path, "{ nope").unwrap();
        let mut err = BufferSink::default();
        let res = install_jetbrains(InstallJetbrainsOptions {
            config_path: Some(path.to_string_lossy().into_owned()),
            binary_path: BIN.to_string(),
            out: None,
            err: Some(&mut err),
        })
        .unwrap();
        assert_eq!(res.code, 1);
        assert!(err.text.contains("is not parseable as JSON — refusing"));
    }

    #[test]
    fn zed_default_path_platform_rules() {
        let home = Path::new("/home/u");
        assert_eq!(
            Path::new(&default_zed_settings_path_for(home, None, None, false)),
            home.join(".config").join("zed").join("settings.json")
        );
        assert_eq!(
            Path::new(&default_zed_settings_path_for(
                home,
                Some("/xdg"),
                None,
                false
            )),
            Path::new("/xdg").join("zed").join("settings.json")
        );
        // Empty XDG falls back to ~/.config.
        assert_eq!(
            Path::new(&default_zed_settings_path_for(home, Some(""), None, false)),
            home.join(".config").join("zed").join("settings.json")
        );
        // Windows uses %APPDATA%, else AppData\Roaming.
        assert_eq!(
            Path::new(&default_zed_settings_path_for(
                home,
                None,
                Some("C:\\Users\\u\\AppData\\Roaming"),
                true
            )),
            Path::new("C:\\Users\\u\\AppData\\Roaming")
                .join("Zed")
                .join("settings.json")
        );
        assert_eq!(
            Path::new(&default_zed_settings_path_for(home, None, None, true)),
            home.join("AppData")
                .join("Roaming")
                .join("Zed")
                .join("settings.json")
        );
    }

    #[test]
    fn jetbrains_default_path_is_home_jetbrains_acp_json() {
        let home = Path::new("/home/u");
        assert_eq!(
            Path::new(&default_jetbrains_config_path_for(home)),
            home.join(".jetbrains").join("acp.json")
        );
    }

    #[test]
    fn non_enoent_read_error_is_returned() {
        // A directory where a file is expected: read_to_string fails with
        // EISDIR, which must surface as Err rather than being swallowed.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_string_lossy().into_owned();
        let res = install_zed(InstallZedOptions {
            settings_path: Some(path),
            binary_path: BIN.to_string(),
            out: None,
            err: None,
        });
        assert!(res.is_err());
    }
}
