//! ACP (Agent Client Protocol) JSON-RPC 2.0 wire types + builders
//! (`src/connectors/acp/protocol.ts`).
//!
//! ACP is the protocol editors (Zed, JetBrains, VS Code, opencode) speak to
//! the agent they spawn: newline-delimited JSON-RPC 2.0 over stdio. The
//! editor is the CLIENT, phantombot is the AGENT. This module is pure data —
//! no I/O, no `runTurn` — so the server, session and turn-bridge layers share
//! one definition of the wire shapes.
//!
//! We implement only the slice of ACP phantombot needs as a chat agent:
//! initialize / authenticate / session.new / session.load / session.prompt /
//! session.cancel (notification) / session.update (notification).
//!
//! TypeScript imports `ToolKind`/`ToolLocation` from `harnesses/toolNote.ts`;
//! in Rust `ToolLocation` lives in [`crate::turn::tool_note`] (already ported)
//! and is re-exported here. `ToolKind` is a plain string on
//! [`crate::turn::tool_note::ToolCallDetail`], so the detail's `kind` here is
//! an optional string with the same truthiness rule (`""` omitted).

use serde::Serialize;
use serde_json::{json, Value};

pub use crate::turn::tool_note::ToolLocation;

// ── JSON-RPC 2.0 envelopes ─────────────────────────────────────────────

/// A JSON-RPC id is a string or number (we never use null ids).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum JsonRpcId {
    Str(String),
    Num(serde_json::Number),
}

impl From<String> for JsonRpcId {
    fn from(s: String) -> Self {
        JsonRpcId::Str(s)
    }
}

impl From<&str> for JsonRpcId {
    fn from(s: &str) -> Self {
        JsonRpcId::Str(s.to_string())
    }
}

impl From<i64> for JsonRpcId {
    fn from(n: i64) -> Self {
        JsonRpcId::Num(n.into())
    }
}

impl From<u64> for JsonRpcId {
    fn from(n: u64) -> Self {
        JsonRpcId::Num(n.into())
    }
}

impl From<i32> for JsonRpcId {
    fn from(n: i32) -> Self {
        JsonRpcId::Num(i64::from(n).into())
    }
}

/// Standard JSON-RPC 2.0 error codes (the ones we actually emit).
pub const JSON_RPC_PARSE_ERROR: i64 = -32700;
pub const JSON_RPC_INVALID_REQUEST: i64 = -32600;
pub const JSON_RPC_METHOD_NOT_FOUND: i64 = -32601;
pub const JSON_RPC_INVALID_PARAMS: i64 = -32602;
pub const JSON_RPC_INTERNAL_ERROR: i64 = -32603;

/// Protocol version phantombot speaks. ACP draft = 1.
pub const ACP_PROTOCOL_VERSION: u32 = 1;

// ── ACP content blocks (subset) ────────────────────────────────────────

/// Inline resource contents carried by a `resource` block.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpResourceContents {
    /// URI of the mentioned resource (e.g. file:///path).
    pub uri: String,
    /// Inline text contents, when the editor embeds them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

/// A prompt content block, or a block inside a tool-call preview.
///
/// The editor sends an array of these in `session/prompt`. We handle `text`
/// (the user's instruction) and `resource`/`resource_link` (@-mentioned files =
/// reference DATA). image/audio are accepted on the wire but ignored in v1.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type")]
pub enum AcpContentBlock {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "resource")]
    Resource { resource: AcpResourceContents },
    #[serde(rename = "resource_link")]
    ResourceLink {
        uri: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(rename = "mimeType", skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        /// Some clients inline a snippet on the link itself.
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    #[serde(rename = "image")]
    Image {
        #[serde(skip_serializing_if = "Option::is_none")]
        data: Option<String>,
        #[serde(rename = "mimeType", skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
    },
    #[serde(rename = "audio")]
    Audio {
        #[serde(skip_serializing_if = "Option::is_none")]
        data: Option<String>,
        #[serde(rename = "mimeType", skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
    },
}

// ── session/update notification payloads ───────────────────────────────

/// A tool-call `content` item — the panel renders it as a preview body.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ToolCallContentBlock {
    #[serde(rename = "type")]
    pub r#type: &'static str,
    pub content: AcpContentBlock,
}

impl ToolCallContentBlock {
    pub fn new(content: AcpContentBlock) -> Self {
        ToolCallContentBlock {
            r#type: "content",
            content,
        }
    }
}

/// Tool-call status the editor renders on the panel entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpToolCallStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

/// One slash command the editor should offer in its `/`-menu.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AcpAvailableCommand {
    pub name: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<AvailableCommandInput>,
}

/// `input` describes the free-text argument, if the command takes one — the
/// editor renders `hint` as the placeholder after the command name.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AvailableCommandInput {
    pub hint: String,
}

/// Why a `session/prompt` stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpStopReason {
    EndTurn,
    Cancelled,
    Refusal,
    MaxTokens,
}

/// The streaming surface back to the editor. Each is wrapped in a
/// `session/update` notification carrying `{ sessionId, update }`.
///
/// We emit:
///   - `agent_message_chunk`  — a delta of assistant text (streamed live).
///   - `agent_thought_chunk`  — model-written reasoning surfaced as liveness
///     (issue #551); the editor renders it as thought text, NOT as a tool call.
///   - `tool_call`            — a minimal presentational tool indicator for
///     `progress` chunks (so the editor shows "working").
///   - `available_commands_update` — the session's `/`-menu.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "sessionUpdate")]
pub enum AcpSessionUpdate {
    #[serde(rename = "agent_message_chunk")]
    AgentMessageChunk { content: AcpContentBlock },
    #[serde(rename = "agent_thought_chunk")]
    AgentThoughtChunk { content: AcpContentBlock },
    #[serde(rename = "tool_call")]
    ToolCall {
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        title: String,
        status: AcpToolCallStatus,
        #[serde(skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        locations: Option<Vec<ToolLocation>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<Vec<ToolCallContentBlock>>,
    },
    #[serde(rename = "available_commands_update")]
    AvailableCommands {
        #[serde(rename = "availableCommands")]
        available_commands: Vec<AcpAvailableCommand>,
    },
}

/// `Pick<ToolCallDetail, "kind" | "locations" | "content">` — the structured
/// detail a `tool_call` update may carry.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolCallUpdateDetail<'a> {
    pub kind: Option<&'a str>,
    pub locations: Option<&'a [ToolLocation]>,
    pub content: Option<&'a str>,
}

// ── Builders ───────────────────────────────────────────────────────────

/// A JSON-RPC success envelope.
pub fn json_rpc_result(id: JsonRpcId, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

/// A JSON-RPC error envelope. `id` is `null` when the request's id could not
/// be read (parse error / invalid request).
pub fn json_rpc_error(
    id: Option<JsonRpcId>,
    code: i64,
    message: &str,
    data: Option<Value>,
) -> Value {
    let mut error = serde_json::Map::new();
    error.insert("code".into(), json!(code));
    error.insert("message".into(), json!(message));
    if let Some(data) = data {
        error.insert("data".into(), data);
    }
    let id = match id {
        Some(id) => serde_json::to_value(id).expect("JsonRpcId serialises"),
        None => Value::Null,
    };
    json!({ "jsonrpc": "2.0", "id": id, "error": Value::Object(error) })
}

/// Build a `session/update` notification for a single update payload.
pub fn session_update_notification(session_id: &str, update: AcpSessionUpdate) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": { "sessionId": session_id, "update": update },
    })
}

/// Build an `agent_message_chunk` `session/update` for a text delta.
pub fn agent_message_chunk(session_id: &str, text: &str) -> Value {
    session_update_notification(
        session_id,
        AcpSessionUpdate::AgentMessageChunk {
            content: AcpContentBlock::Text {
                text: text.to_string(),
            },
        },
    )
}

/// Build an `agent_thought_chunk` `session/update` for a reasoning replay
/// (issue #551).
pub fn agent_thought_chunk(session_id: &str, text: &str) -> Value {
    session_update_notification(
        session_id,
        AcpSessionUpdate::AgentThoughtChunk {
            content: AcpContentBlock::Text {
                text: text.to_string(),
            },
        },
    )
}

/// Build an `available_commands_update` `session/update`.
pub fn available_commands_update(
    session_id: &str,
    available_commands: Vec<AcpAvailableCommand>,
) -> Value {
    session_update_notification(
        session_id,
        AcpSessionUpdate::AvailableCommands { available_commands },
    )
}

/// Resolve tool-call `locations` to ABSOLUTE paths against the ACP session cwd.
///
/// The ACP spec requires `ToolCallLocation.path` to be an absolute file path so
/// the editor can open/follow it. Harness tool args are usually relative to the
/// session working dir (`src/foo.ts`), and a few are already absolute. Relative
/// ones are resolved against `cwd` (lexically, like `node:path`'s `resolve`,
/// so `..` segments are normalised without touching the filesystem) and
/// absolute ones pass through untouched.
pub fn to_absolute_locations(locations: &[ToolLocation], cwd: &str) -> Vec<ToolLocation> {
    locations
        .iter()
        .map(|loc| {
            if node_is_absolute(&loc.path) {
                loc.clone()
            } else {
                ToolLocation {
                    path: resolve_against_cwd(cwd, &loc.path),
                    line: loc.line,
                }
            }
        })
        .collect()
}

/// `node:path`'s `isAbsolute` for the host platform. On Windows that is broader
/// than `std::path::Path::is_absolute`: a root-relative path (`/foo`, `\foo`)
/// is absolute even without a drive prefix, while a drive-relative one (`C:foo`)
/// is not.
fn node_is_absolute(path: &str) -> bool {
    if cfg!(windows) {
        win_is_absolute(path)
    } else {
        std::path::Path::new(path).is_absolute()
    }
}

/// `node:path`'s `resolve(cwd, path)` for the host platform. Lexical only —
/// the filesystem is never touched.
fn resolve_against_cwd(cwd: &str, path: &str) -> String {
    if cfg!(windows) {
        let process_cwd = std::env::current_dir()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default();
        win_resolve(cwd, path, &process_cwd)
    } else {
        normalize_path(&std::path::Path::new(cwd).join(path))
            .to_string_lossy()
            .into_owned()
    }
}

/// Windows `path.win32.isAbsolute`: leading separator, or drive + separator.
fn win_is_absolute(path: &str) -> bool {
    let b = path.as_bytes();
    if b.first().is_some_and(|c| is_win_sep(*c)) {
        return true;
    }
    match win_split_drive(path) {
        Some((_, rest)) => rest.as_bytes().first().is_some_and(|c| is_win_sep(*c)),
        None => false,
    }
}

fn is_win_sep(c: u8) -> bool {
    c == b'/' || c == b'\\'
}

/// Split `C:rest` into `("C:", "rest")` or a UNC `\\server\share\rest`
/// into `("\\server\share", "\rest")`; `None` when there is no device
/// prefix.
fn win_split_drive(path: &str) -> Option<(&str, &str)> {
    let b = path.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return Some((&path[..2], &path[2..]));
    }
    if b.len() >= 2 && is_win_sep(b[0]) && is_win_sep(b[1]) {
        let mut i = 2;
        while i < b.len() && !is_win_sep(b[i]) {
            i += 1;
        }
        if i == 2 || i >= b.len() {
            return None;
        }
        i += 1;
        let share_start = i;
        while i < b.len() && !is_win_sep(b[i]) {
            i += 1;
        }
        if i == share_start {
            return None;
        }
        return Some((&path[..i], &path[i..]));
    }
    None
}

/// Compare two Windows device prefixes (`C:` or UNC) case-insensitively with
/// separator-normalised halves, like `path.win32`.
fn win_device_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .all(|(x, y)| x.eq_ignore_ascii_case(&y) || (is_win_sep(x) && is_win_sep(y)))
}

/// The device a rooted path keeps: the cwd's device, else the process cwd's.
fn win_device_for<'a>(cwd: &'a str, process_cwd: &'a str) -> Option<&'a str> {
    win_split_drive(cwd)
        .map(|(d, _)| d)
        .or_else(|| win_split_drive(process_cwd).map(|(d, _)| d))
}

/// Windows `path.win32.resolve(cwd, path)` parity for the branches
/// `toAbsoluteLocations` reaches (the absolute ones pass through untouched).
/// Drive-relative `C:foo` resolves against `cwd` when `cwd` is on the same
/// drive, otherwise against the process cwd of that drive (like
/// `path.win32.resolve`), or that drive's root when the process cwd is
/// elsewhere.
fn win_resolve(cwd: &str, path: &str, process_cwd: &str) -> String {
    let same_drive = |candidate: &str, device: &str| {
        win_split_drive(candidate).is_some_and(|(d, _)| win_device_eq(d, device))
    };
    match win_split_drive(path) {
        Some((device, rest)) => {
            // Absolute (drive-rooted or UNC-rooted) bypasses the cwd entirely.
            if rest.as_bytes().first().is_some_and(|c| is_win_sep(*c)) {
                return win_normalize(&format!("{device}\\{rest}"));
            }
            let base = if same_drive(cwd, device) {
                cwd.to_string()
            } else if same_drive(process_cwd, device) {
                process_cwd.to_string()
            } else {
                format!("{device}\\")
            };
            let base_rest = win_split_drive(&base).map(|(_, r)| r).unwrap_or(&base);
            let joined = format!(
                "{device}\\{}\\{rest}",
                base_rest.trim_start_matches(['/', '\\'])
            );
            win_normalize(&joined)
        }
        None => {
            // Root-relative paths reset to the device root, keeping the cwd's
            // device or the process cwd's device.
            if path.as_bytes().first().is_some_and(|c| is_win_sep(*c)) {
                return match win_device_for(cwd, process_cwd) {
                    Some(device) => win_normalize(&format!("{device}\\{path}")),
                    None => win_normalize(path),
                };
            }
            if win_split_drive(cwd).is_none()
                && cwd.as_bytes().first().is_some_and(|c| is_win_sep(*c))
            {
                if let Some(device) = win_device_for(cwd, process_cwd) {
                    return win_normalize(&format!("{device}\\{cwd}\\{path}"));
                }
            }
            win_normalize(&format!("{cwd}\\{path}"))
        }
    }
}

/// Windows `path.win32.resolve` output shape: backslash separators, drive
/// prefix preserved from the input, `.`/empty segments dropped, `..` pops.
fn win_normalize(path: &str) -> String {
    let (device, rest) = match win_split_drive(path) {
        Some((d, r)) => (d, r),
        None => ("", path),
    };
    let rooted = rest.as_bytes().first().is_some_and(|c| is_win_sep(*c));
    let mut out: Vec<&str> = Vec::new();
    for seg in rest.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    let mut result = String::new();
    if !device.is_empty() {
        for ch in device.chars() {
            result.push(if ch == '/' { '\\' } else { ch });
        }
        result.push('\\');
    } else if rooted {
        result.push('\\');
    }
    result.push_str(&out.join("\\"));
    result
}

/// Lexical path normalisation matching `path.resolve` (`..` pops the previous
/// normal segment; `.` and empty segments are dropped).
fn normalize_path(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut out: Vec<Component> = Vec::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.last(), Some(Component::Normal(_))) {
                    out.pop();
                }
            }
            other => out.push(other),
        }
    }
    out.iter().collect()
}

/// Build a presentational `tool_call` `session/update`.
///
/// `detail` optionally carries the structured tool-call info: `kind` (panel
/// icon), `locations` (clickable jump-to-file paths, resolved against `cwd`
/// to absolute paths before hitting the wire) and `content` (a preview body,
/// wrapped as `{type: "content", content: {type: "text", text}}`). Each field
/// is emitted only when present/non-empty, so pre-#231 title-only behaviour
/// and clients that ignore the new fields are unaffected.
pub fn tool_call_update(
    session_id: &str,
    tool_call_id: &str,
    title: &str,
    cwd: &str,
    status: AcpToolCallStatus,
    detail: Option<&ToolCallUpdateDetail>,
) -> Value {
    let (kind, locations, content) = match detail {
        Some(d) => {
            let kind = d.kind.filter(|k| !k.is_empty()).map(str::to_string);
            let locations = d
                .locations
                .filter(|l| !l.is_empty())
                .map(|l| to_absolute_locations(l, cwd));
            let content = d.content.filter(|c| !c.is_empty()).map(|c| {
                vec![ToolCallContentBlock::new(AcpContentBlock::Text {
                    text: c.to_string(),
                })]
            });
            (kind, locations, content)
        }
        None => (None, None, None),
    };
    session_update_notification(
        session_id,
        AcpSessionUpdate::ToolCall {
            tool_call_id: tool_call_id.to_string(),
            title: title.to_string(),
            status,
            kind,
            locations,
            content,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const CWD: &str = "/home/dev/workspace";

    fn update(req: Value) -> Value {
        req["params"]["update"].clone()
    }

    fn loc(path: &str, line: Option<u32>) -> ToolLocation {
        ToolLocation {
            path: path.to_string(),
            line,
        }
    }

    #[test]
    fn json_rpc_envelopes_carry_the_2_0_marker() {
        assert_eq!(
            json_rpc_result(JsonRpcId::from(7), json!({"ok": true})),
            json!({"jsonrpc": "2.0", "id": 7, "result": {"ok": true}})
        );
        assert_eq!(
            json_rpc_result(JsonRpcId::from("a"), Value::Null),
            json!({"jsonrpc": "2.0", "id": "a", "result": null})
        );
        assert_eq!(
            json_rpc_error(
                Some(JsonRpcId::from(1)),
                JSON_RPC_METHOD_NOT_FOUND,
                "Method not found",
                None
            ),
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "error": {"code": -32601, "message": "Method not found"}
            })
        );
    }

    #[test]
    fn json_rpc_error_omits_data_unless_given_and_nulls_a_missing_id() {
        let err = json_rpc_error(
            None,
            JSON_RPC_PARSE_ERROR,
            "Parse error",
            Some(json!({"at": 3})),
        );
        assert_eq!(err["id"], Value::Null);
        assert_eq!(err["error"]["data"], json!({"at": 3}));
        assert_eq!(ACP_PROTOCOL_VERSION, 1);
    }

    #[test]
    fn title_only_call_omits_the_new_fields_entirely() {
        let u = update(tool_call_update(
            "s1",
            "tool_1",
            "Bash: git status",
            CWD,
            AcpToolCallStatus::InProgress,
            None,
        ));
        assert_eq!(
            u,
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tool_1",
                "title": "Bash: git status",
                "status": "in_progress"
            })
        );
        assert!(!u.as_object().unwrap().contains_key("kind"));
        assert!(!u.as_object().unwrap().contains_key("locations"));
        assert!(!u.as_object().unwrap().contains_key("content"));
    }

    #[cfg(unix)]
    #[test]
    fn emits_kind_and_resolves_relative_locations_to_absolute_paths() {
        let locations = [loc("src/foo.ts", None)];
        let detail = ToolCallUpdateDetail {
            kind: Some("read"),
            locations: Some(&locations),
            content: None,
        };
        let u = update(tool_call_update(
            "s1",
            "tool_2",
            "Read: src/foo.ts",
            CWD,
            AcpToolCallStatus::InProgress,
            Some(&detail),
        ));
        assert_eq!(u["kind"], json!("read"));
        assert_eq!(
            u["locations"],
            json!([{"path": "/home/dev/workspace/src/foo.ts"}])
        );
        assert!(!u.as_object().unwrap().contains_key("content"));
    }

    #[test]
    fn win_is_absolute_mirrors_node() {
        // Node `path.win32.isAbsolute`: root-relative and drive+separator are
        // absolute; drive-relative is not.
        assert!(win_is_absolute("/foo"));
        assert!(win_is_absolute("\\foo"));
        assert!(win_is_absolute("C:\\abs"));
        assert!(win_is_absolute("C:/abs"));
        assert!(!win_is_absolute("C:rel"));
        assert!(!win_is_absolute("rel/path"));
        assert!(!win_is_absolute(""));
    }

    #[test]
    fn win_resolve_mirrors_path_win32_resolve() {
        assert_eq!(
            win_resolve("C:\\work", "foo\\bar", "C:\\proc"),
            "C:\\work\\foo\\bar"
        );
        assert_eq!(win_resolve("C:\\work", "..\\x", "C:\\proc"), "C:\\x");
        // Drive-relative `C:foo` resolves against the cwd of that drive, and
        // falls back to the process cwd of that drive otherwise.
        assert_eq!(
            win_resolve("C:\\work", "C:foo", "D:\\proc"),
            "C:\\work\\foo"
        );
        assert_eq!(
            win_resolve("C:\\work", "c:bar", "D:\\proc"),
            "c:\\work\\bar"
        );
        assert_eq!(win_resolve("D:\\work", "E:z", "C:\\proc"), "E:\\z");
        assert_eq!(
            win_resolve("D:\\work", "C:foo", "C:\\proc"),
            "C:\\proc\\foo"
        );
        // UNC paths keep their `\\server\share` device.
        assert_eq!(
            win_resolve("\\\\server\\share\\w", "x\\..\\y", "C:\\proc"),
            "\\\\server\\share\\w\\y"
        );
        assert_eq!(
            win_resolve(
                "\\\\server\\share\\w",
                "\\\\server\\share\\a\\..\\b",
                "C:\\proc"
            ),
            "\\\\server\\share\\b"
        );
        // Root-relative cwd/path gain the process cwd device.
        assert_eq!(win_resolve("/work", "x", "C:\\proc"), "C:\\work\\x");
        assert_eq!(
            win_resolve("C:\\users\\a", "\\work\\x", "C:\\proc"),
            "C:\\work\\x"
        );
    }

    #[cfg(windows)]
    #[test]
    fn passes_a_root_relative_windows_location_through_untouched() {
        // Node `path.isAbsolute("/foo")` is true on Windows, so the location
        // must not be joined onto the session cwd.
        let locations = [loc("/foo/bar.ts", Some(1)), loc("C:\\abs.ts", None)];
        assert_eq!(
            to_absolute_locations(&locations, "C:\\work"),
            locations.to_vec()
        );
    }

    #[test]
    fn passes_an_already_absolute_location_through_untouched() {
        let locations = [loc("/etc/hosts", Some(3))];
        let detail = ToolCallUpdateDetail {
            kind: Some("read"),
            locations: Some(&locations),
            content: None,
        };
        let u = update(tool_call_update(
            "s1",
            "tool_2b",
            "Read: /etc/hosts",
            CWD,
            AcpToolCallStatus::InProgress,
            Some(&detail),
        ));
        assert_eq!(u["locations"], json!([{"path": "/etc/hosts", "line": 3}]));
    }

    #[test]
    fn omits_an_empty_locations_array_and_empty_kind_and_content() {
        let locations: [ToolLocation; 0] = [];
        let detail = ToolCallUpdateDetail {
            kind: Some(""),
            locations: Some(&locations),
            content: Some(""),
        };
        let u = update(tool_call_update(
            "s1",
            "tool_3",
            "Bash: ls",
            CWD,
            AcpToolCallStatus::InProgress,
            Some(&detail),
        ));
        assert!(!u.as_object().unwrap().contains_key("kind"));
        assert!(!u.as_object().unwrap().contains_key("locations"));
        assert!(!u.as_object().unwrap().contains_key("content"));

        let detail = ToolCallUpdateDetail {
            kind: Some("execute"),
            locations: Some(&locations),
            content: None,
        };
        let u = update(tool_call_update(
            "s1",
            "tool_3b",
            "Bash: ls",
            CWD,
            AcpToolCallStatus::InProgress,
            Some(&detail),
        ));
        assert_eq!(u["kind"], json!("execute"));
        assert!(!u.as_object().unwrap().contains_key("locations"));
    }

    #[test]
    fn wraps_a_content_preview_as_an_acp_content_block() {
        let detail = ToolCallUpdateDetail {
            kind: Some("read"),
            locations: None,
            content: Some("preview body"),
        };
        let u = update(tool_call_update(
            "s1",
            "tool_4",
            "Read: a.ts",
            CWD,
            AcpToolCallStatus::InProgress,
            Some(&detail),
        ));
        assert_eq!(
            u["content"],
            json!([
                {"type": "content", "content": {"type": "text", "text": "preview body"}}
            ])
        );
    }

    #[test]
    fn preserves_an_explicit_non_default_status() {
        let u = update(tool_call_update(
            "s1",
            "tool_5",
            "Bash: ls",
            CWD,
            AcpToolCallStatus::Completed,
            None,
        ));
        assert_eq!(u["status"], json!("completed"));
    }

    #[cfg(unix)]
    #[test]
    fn to_absolute_locations_resolves_relative_and_normalises_dotdot() {
        assert_eq!(
            to_absolute_locations(&[loc("src/a.ts", None)], CWD),
            vec![loc("/home/dev/workspace/src/a.ts", None)]
        );
        assert_eq!(
            to_absolute_locations(&[loc("../sibling/b.ts", None)], CWD),
            vec![loc("/home/dev/sibling/b.ts", None)]
        );
        assert_eq!(
            to_absolute_locations(&[loc("d.ts", Some(5))], CWD),
            vec![loc("/home/dev/workspace/d.ts", Some(5))]
        );
        assert_eq!(
            to_absolute_locations(&[loc("/abs/c.ts", Some(12))], CWD),
            vec![loc("/abs/c.ts", Some(12))]
        );
        assert_eq!(to_absolute_locations(&[], CWD), Vec::new());
    }

    #[cfg(unix)]
    #[test]
    fn to_absolute_locations_handles_a_mixed_batch_in_order() {
        assert_eq!(
            to_absolute_locations(&[loc("rel/e.ts", None), loc("/abs/f.ts", None)], CWD),
            vec![
                loc("/home/dev/workspace/rel/e.ts", None),
                loc("/abs/f.ts", None)
            ]
        );
    }

    #[test]
    fn chunk_notifications_match_the_acp_envelopes() {
        assert_eq!(
            agent_message_chunk("s1", "hello"),
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "s1",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "hello"}
                    }
                }
            })
        );
        assert_eq!(
            agent_thought_chunk("s1", "thinking"),
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "s1",
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": {"type": "text", "text": "thinking"}
                    }
                }
            })
        );
    }

    #[test]
    fn available_commands_update_serialises_commands_and_optional_hint() {
        let req = available_commands_update(
            "s1",
            vec![
                AcpAvailableCommand {
                    name: "stop".into(),
                    description: "Stop the current turn".into(),
                    input: None,
                },
                AcpAvailableCommand {
                    name: "model".into(),
                    description: "Switch model".into(),
                    input: Some(AvailableCommandInput {
                        hint: "model name".into(),
                    }),
                },
            ],
        );
        let u = update(req);
        assert_eq!(
            u,
            json!({
                "sessionUpdate": "available_commands_update",
                "availableCommands": [
                    {"name": "stop", "description": "Stop the current turn"},
                    {"name": "model", "description": "Switch model", "input": {"hint": "model name"}}
                ]
            })
        );
    }

    #[test]
    fn content_blocks_serialise_their_type_discriminants() {
        assert_eq!(
            serde_json::to_value(AcpContentBlock::Resource {
                resource: AcpResourceContents {
                    uri: "file:///a.ts".into(),
                    text: Some("x".into()),
                    mime_type: None,
                },
            })
            .unwrap(),
            json!({
                "type": "resource",
                "resource": {"uri": "file:///a.ts", "text": "x"}
            })
        );
        assert_eq!(
            serde_json::to_value(AcpContentBlock::ResourceLink {
                uri: "file:///b.ts".into(),
                name: Some("b.ts".into()),
                mime_type: Some("text/typescript".into()),
                text: None,
            })
            .unwrap(),
            json!({
                "type": "resource_link",
                "uri": "file:///b.ts",
                "name": "b.ts",
                "mimeType": "text/typescript"
            })
        );
        assert_eq!(
            serde_json::to_value(AcpContentBlock::Image {
                data: Some("AAAA".into()),
                mime_type: Some("image/png".into()),
            })
            .unwrap(),
            json!({"type": "image", "data": "AAAA", "mimeType": "image/png"})
        );
        assert_eq!(
            serde_json::to_value(AcpContentBlock::Audio {
                data: None,
                mime_type: None,
            })
            .unwrap(),
            json!({"type": "audio"})
        );
    }

    #[test]
    fn stop_reasons_use_the_wire_names() {
        assert_eq!(
            serde_json::to_value(AcpStopReason::EndTurn).unwrap(),
            json!("end_turn")
        );
        assert_eq!(
            serde_json::to_value(AcpStopReason::MaxTokens).unwrap(),
            json!("max_tokens")
        );
    }
}
