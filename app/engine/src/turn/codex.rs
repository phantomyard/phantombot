//! Codex harness (src/harnesses/codex.ts).
//!
//! Uses `codex exec --json` for non-interactive JSONL streaming. Runs in YOLO
//! mode (`--dangerously-bypass-approvals-and-sandbox`) with `--ephemeral
//! --ignore-rules` so phantombot-managed persona/memory stays authoritative;
//! user config (~/.codex/config.toml) still loads on normal turns so MCP
//! connectors stay available. The tool-less threat judge swaps in `--sandbox
//! read-only` and `--ignore-user-config`.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Map, Value};

use crate::mcp_harness_config::foreground_mcp_config_for;
use crate::persona::prompt::adapt_request_for_pbot_tools;
use crate::turn::env;
use crate::turn::fallback::describe_invoke_throw;
use crate::turn::harness::{
    refused, ChunkStream, Harness, HarnessChunk, HarnessError, HarnessModelInfo, HarnessRequest,
    ParseEventResult, ReasoningCapture, ToolsMode,
};
use crate::turn::killer::HarnessActivity;
use crate::turn::payload::render_conversation_payload;
use crate::turn::proc::spawn_in_new_session;
use crate::turn::runner::{
    run_harness_process, HarnessProcessSpec, ReasoningReplayOverrides, ToolBoundary,
};
use crate::turn::tool_note::build_tool_call;
use crate::vault::spawn_env::harness_spawn_env;

/// `CodexHarnessConfig`.
#[derive(Debug, Clone)]
pub struct CodexHarnessConfig {
    /// Path to the `codex` CLI binary. Default: "codex".
    pub bin: String,
    /// Model passed via `-m`. Empty = codex's default.
    pub model: String,
    /// Narration-decay replay config. None = defaults (off overrides → defaults).
    pub reasoning_replay: Option<ReasoningReplayOverrides>,
}

impl Default for CodexHarnessConfig {
    fn default() -> Self {
        Self {
            bin: "codex".into(),
            model: String::new(),
            reasoning_replay: None,
        }
    }
}

/// `PHANTOMBOT_INJECTED_CODEX_FLAGS`: normal-turn flags (YOLO, hook-trust
/// bypass, ephemeral, ignore-rules, subagent lockdown). Deliberately NOT
/// `--ignore-user-config` (connectors) and NOT `--ask-for-approval` (invalid
/// on `codex exec`).
pub const PHANTOMBOT_INJECTED_CODEX_FLAGS: [&str; 8] = [
    "--dangerously-bypass-approvals-and-sandbox",
    "--dangerously-bypass-hook-trust",
    "--ephemeral",
    "--ignore-rules",
    "-c",
    "features.multi_agent=false",
    "-c",
    "features.multi_agent_v2=false",
];

/// `PHANTOMBOT_JUDGE_CODEX_FLAGS`: tool-less threat judge (read-only sandbox,
/// user config ignored, same subagent lockdown).
pub const PHANTOMBOT_JUDGE_CODEX_FLAGS: [&str; 10] = [
    "--sandbox",
    "read-only",
    "--dangerously-bypass-hook-trust",
    "--ephemeral",
    "--ignore-user-config",
    "--ignore-rules",
    "-c",
    "features.multi_agent=false",
    "-c",
    "features.multi_agent_v2=false",
];

/// Codex's subagent tool names (verified against codex 0.145.0).
const CODEX_AGENT_TOOL_NAMES: [&str; 4] =
    ["spawn_agent", "resume_agent", "close_agent", "wait_agent"];

const CODEX_EXEC_ITEM_TYPES: [&str; 4] = [
    "command_execution",
    "mcp_tool_call",
    "web_search",
    "tool_call",
];

fn is_codex_tool_item(ty: Option<&Value>) -> bool {
    match ty.and_then(Value::as_str) {
        Some(s) => s.contains("tool") || CODEX_EXEC_ITEM_TYPES.contains(&s),
        None => false,
    }
}

/// Whether this codex spawn carries the pbot_* tools (see invoke).
pub fn codex_gets_pbot_tools(req: &HarnessRequest) -> bool {
    req.tools_mode != Some(ToolsMode::None) && !req.mcp_none && req.security_session.is_none()
}

/// Translate the `--mcp-config` JSON claude takes into codex `-c` overrides
/// (`mcp_servers.phantombot.command/args/env`). Empty config or a parse
/// failure = no overrides.
pub fn codex_proxy_overrides(mcp_config_json: &str) -> Vec<String> {
    let Ok(parsed) = serde_json::from_str::<Value>(mcp_config_json) else {
        return Vec::new();
    };
    let Some(server) = parsed
        .get("mcpServers")
        .and_then(Value::as_object)
        .and_then(|m| m.get("phantombot"))
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    let Some(command) = server.get("command").and_then(Value::as_str) else {
        return Vec::new();
    };
    let Some(args) = server.get("args").and_then(Value::as_array) else {
        return Vec::new();
    };
    let args_json = serde_json::to_string(
        &args
            .iter()
            .map(|a| match a {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .collect::<Vec<_>>(),
    )
    .expect("args serialize");
    let mut out = vec![
        "-c".into(),
        format!(
            "mcp_servers.phantombot.command={}",
            serde_json::to_string(command).expect("command serialize")
        ),
        "-c".into(),
        format!("mcp_servers.phantombot.args={args_json}"),
    ];
    if let Some(env_obj) = server.get("env").and_then(Value::as_object) {
        let pairs: Vec<String> = env_obj
            .iter()
            .filter(|(k, _)| is_env_name(k))
            .map(|(k, v)| {
                let s = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                format!(
                    "{k}={}",
                    serde_json::to_string(&s).expect("env value serialize")
                )
            })
            .collect();
        out.push("-c".into());
        out.push(format!(
            "mcp_servers.phantombot.env={{{}}}",
            pairs.join(", ")
        ));
    }
    out
}

fn is_env_name(k: &str) -> bool {
    let mut chars = k.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `renderStdinPayload` (Codex): system prompt then the conversation payload,
/// joined by a blank line; empty halves are dropped.
pub fn render_stdin_payload(req: &HarnessRequest) -> String {
    let payload = render_conversation_payload(
        &req.history,
        &req.epoch_turns,
        req.turn_context.as_deref(),
        &req.user_message,
    );
    let system_prompt = js_trim(&req.system_prompt);
    [system_prompt, payload.as_str()]
        .iter()
        .filter(|s| !s.is_empty())
        .cloned()
        .collect::<Vec<&str>>()
        .join("\n\n")
}

fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_space)
}

fn is_js_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{FEFF}'
}

/// Does this item represent subagent activity? Exported for testing.
pub fn is_codex_subagent_activity(item_type: Option<&Value>, item_name: Option<&Value>) -> bool {
    if let Some(name) = item_name.and_then(Value::as_str) {
        if CODEX_AGENT_TOOL_NAMES.contains(&name) {
            return true;
        }
    }
    let Some(ty) = item_type.and_then(Value::as_str) else {
        return false;
    };
    ty.starts_with("collab_") || ty == "sub_agent_activity"
}

fn str_field<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key).and_then(Value::as_str)
}

fn item_of(obj: &Map<String, Value>) -> Option<&Map<String, Value>> {
    obj.get("item").and_then(Value::as_object)
}

/// `parseCodexEvent`.
pub fn parse_codex_event(parsed: &Value) -> ParseEventResult {
    let Some(obj) = parsed.as_object() else {
        return ParseEventResult::None;
    };
    let ty = str_field(obj, "type");

    // Subagent tripwire: recoverable, terminal error.
    if ty == Some("item.started") || ty == Some("item.completed") {
        if let Some(it) = item_of(obj) {
            if is_codex_subagent_activity(it.get("type"), it.get("name")) {
                let what = it
                    .get("type")
                    .or_else(|| it.get("name"))
                    .map(js_string)
                    .unwrap_or_default();
                return ParseEventResult::Chunk(HarnessChunk::Error(HarnessError {
                    error: format!(
                        "codex emitted subagent activity (disabled by phantombot policy): {what}"
                    ),
                    recoverable: true,
                    terminal: true,
                    ..Default::default()
                }));
            }
        }
    }

    if ty == Some("item.started") {
        let Some(it) = item_of(obj) else {
            return ParseEventResult::None;
        };
        if is_codex_tool_item(it.get("type")) {
            let name = str_field(it, "name");
            let tool = build_tool_call(name, Some(&Value::Object(it.clone())));
            return ParseEventResult::Chunk(HarnessChunk::Progress {
                note: tool.title.clone(),
                tool: Some(tool),
            });
        }
        return ParseEventResult::Chunk(HarnessChunk::Heartbeat);
    }
    if ty == Some("item.completed") {
        let Some(it) = item_of(obj) else {
            return ParseEventResult::None;
        };
        if str_field(it, "type") == Some("agent_message") {
            if let Some(text) = str_field(it, "text") {
                return ParseEventResult::Chunk(HarnessChunk::Text(text.to_string()));
            }
        }
        if str_field(it, "type") == Some("reasoning") {
            if let Some(text) = str_field(it, "text") {
                if !js_trim(text).is_empty() {
                    return ParseEventResult::Capture(ReasoningCapture {
                        reasoning: Some(text.to_string()),
                        redacted: false,
                        chunk: Some(HarnessChunk::Heartbeat),
                    });
                }
                return ParseEventResult::Chunk(HarnessChunk::Heartbeat);
            }
        }
        if is_codex_tool_item(it.get("type")) {
            let name = str_field(it, "name");
            let tool = build_tool_call(name, Some(&Value::Object(it.clone())));
            return ParseEventResult::Chunk(HarnessChunk::Progress {
                note: tool.title.clone(),
                tool: Some(tool),
            });
        }
        return ParseEventResult::Chunk(HarnessChunk::Heartbeat);
    }
    if ty == Some("turn.started") {
        return ParseEventResult::Chunk(HarnessChunk::Heartbeat);
    }
    if ty == Some("turn.completed") {
        let mut meta = Map::new();
        if let Some(usage) = obj.get("usage").filter(|u| u.is_object()) {
            meta.insert("usage".into(), usage.clone());
        }
        return ParseEventResult::Chunk(HarnessChunk::Done {
            final_text: String::new(),
            final_segment: None,
            meta,
        });
    }
    ParseEventResult::None
}

fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        other => other.to_string(),
    }
}

/// `codexToolBoundary`.
pub fn codex_tool_boundary(parsed: &Value) -> Vec<ToolBoundary> {
    let Some(obj) = parsed.as_object() else {
        return Vec::new();
    };
    let ty = str_field(obj, "type");
    if ty != Some("item.started") && ty != Some("item.completed") {
        return Vec::new();
    }
    let Some(it) = item_of(obj) else {
        return Vec::new();
    };
    if !is_codex_tool_item(it.get("type")) {
        return Vec::new();
    }
    let Some(id) = str_field(it, "id") else {
        return Vec::new();
    };
    vec![ToolBoundary {
        start: ty == Some("item.started"),
        id: id.to_string(),
    }]
}

/// `codexActivity`.
pub fn codex_activity(parsed: &Value, chunk: &HarnessChunk) -> HarnessActivity {
    if matches!(chunk, HarnessChunk::Text(_) | HarnessChunk::Done { .. }) {
        return HarnessActivity::Productive;
    }
    let Some(obj) = parsed.as_object() else {
        return if matches!(chunk, HarnessChunk::Heartbeat) {
            HarnessActivity::Model
        } else {
            HarnessActivity::Productive
        };
    };
    let ty = str_field(obj, "type");
    if let Some(it) = item_of(obj) {
        // Reasoning is PROGRESS, not just liveness.
        if ty == Some("item.completed")
            && str_field(it, "type") == Some("reasoning")
            && str_field(it, "text").map(|t| !js_trim(t).is_empty()) == Some(true)
        {
            return HarnessActivity::Productive;
        }
        let item_type = it.get("type");
        if ty == Some("item.started") && is_codex_tool_item(item_type) {
            return HarnessActivity::Tool;
        }
        if ty == Some("item.completed") && is_codex_tool_item(item_type) {
            return HarnessActivity::Productive;
        }
    }
    if matches!(chunk, HarnessChunk::Heartbeat) {
        HarnessActivity::Model
    } else {
        HarnessActivity::Productive
    }
}

/// The `CodexHarness` (src/harnesses/codex.ts).
pub struct CodexHarness {
    pub config: CodexHarnessConfig,
}

impl CodexHarness {
    pub fn new(config: CodexHarnessConfig) -> Self {
        Self { config }
    }

    fn build_args(&self, tools_mode: Option<&ToolsMode>, mcp: &[String]) -> Vec<String> {
        let mut args: Vec<String> = vec![
            "exec".into(),
            "--json".into(),
            "--skip-git-repo-check".into(),
        ];
        let flags: &[&str] = if tools_mode == Some(&ToolsMode::None) {
            &PHANTOMBOT_JUDGE_CODEX_FLAGS[..]
        } else {
            &PHANTOMBOT_INJECTED_CODEX_FLAGS[..]
        };
        args.extend(flags.iter().map(|s| s.to_string()));
        if !self.config.model.is_empty() {
            args.push("-m".into());
            args.push(self.config.model.clone());
        }
        args.extend(mcp.iter().cloned());
        args.push("-".into());
        args
    }
}

impl Harness for CodexHarness {
    fn id(&self) -> &str {
        "codex"
    }

    fn model_info(&self) -> Option<HarnessModelInfo> {
        Some(HarnessModelInfo {
            model: if self.config.model.is_empty() {
                "(default)".into()
            } else {
                self.config.model.clone()
            },
            ..Default::default()
        })
    }

    fn available(&self) -> bool {
        if !self.config.bin.starts_with('/') {
            return true;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(&self.config.bin)
                .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        }
        #[cfg(not(unix))]
        {
            std::fs::metadata(&self.config.bin)
                .map(|m| m.is_file())
                .unwrap_or(false)
        }
    }

    fn invoke(&self, mut req: HarnessRequest) -> ChunkStream {
        // #820: a foreground turn gets phantombot's proxy (the pbot_* tools and
        // the persona's servers) as codex's `phantombot` MCP server.
        let mcp = if codex_gets_pbot_tools(&req) {
            codex_proxy_overrides(&foreground_mcp_config_for(&req))
        } else {
            Vec::new()
        };
        (req.system_prompt, req.turn_context) = adapt_request_for_pbot_tools(
            &req.system_prompt,
            req.turn_context.as_deref(),
            !mcp.is_empty(),
        );
        let args = self.build_args(req.tools_mode.as_ref(), &mcp);

        let spawn = harness_spawn_env(req.persona.as_deref());
        let base = match spawn.and_then(|s| s.for_agent(req.persona.as_deref())) {
            Ok(base) => base,
            Err(e) => return refused(describe_invoke_throw(self.id(), &e)),
        };
        let child_env = env::turn_env(&base, &req);

        let cwd: Option<PathBuf> = req.working_dir.clone();
        let mut argv: Vec<String> = Vec::with_capacity(args.len() + 1);
        argv.push(self.config.bin.clone());
        argv.extend(args);
        let proc: Arc<dyn crate::turn::runner::HarnessProcess> =
            match spawn_in_new_session(&argv, cwd.as_deref(), &child_env) {
                Ok(p) => Arc::new(p),
                Err(e) => {
                    let chunks = vec![HarnessChunk::Error(HarnessError {
                        error: format!("codex.invoke spawn failed: {e}"),
                        recoverable: true,
                        ..Default::default()
                    })];
                    return Box::new(chunks.into_iter());
                }
            };

        let stdin_payload = Some(render_stdin_payload(&req));
        let model = if self.config.model.is_empty() {
            "(default)".to_string()
        } else {
            self.config.model.clone()
        };
        let spec = HarnessProcessSpec {
            proc,
            req,
            harness_id: "codex".into(),
            stdin_payload,
            parse_event: Box::new(parse_codex_event),
            tool_boundary: Some(Box::new(codex_tool_boundary)),
            reasoning_replay: Some(self.config.reasoning_replay.unwrap_or_default()),
            activity: Box::new(codex_activity),
            build_done_meta: Box::new(move |_, captured| {
                let mut meta = Map::new();
                meta.insert("harnessId".into(), Value::String("codex".into()));
                meta.insert("model".into(), Value::String(model.clone()));
                if let Some(captured) = captured {
                    for (k, v) in captured {
                        meta.insert(k.clone(), v.clone());
                    }
                }
                meta
            }),
            progress_note_limit: Some(200),
            on_non_json_line: None,
            on_stderr_line: None,
            flush_tail: false,
            require_completion: true,
            tool_timeout_ms: None,
            early_error: None,
        };
        run_harness_process(spec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::harness::{HistoryRole, HistoryTurn};
    use serde_json::json;

    fn req(overrides: HarnessRequest) -> HarnessRequest {
        HarnessRequest {
            system_prompt: "you are codex".into(),
            user_message: "hi".into(),
            ..overrides
        }
    }

    fn chunk_of(r: ParseEventResult) -> Option<HarnessChunk> {
        match r {
            ParseEventResult::Chunk(c) => Some(c),
            ParseEventResult::Capture(_) => panic!("unexpected reasoning capture"),
            ParseEventResult::None => None,
        }
    }

    #[test]
    fn tool_boundaries_pair_parallel_item_ids_and_ignore_unmatched() {
        assert_eq!(
            codex_tool_boundary(
                &json!({"type":"item.started","item":{"id":"a","type":"tool_call"}})
            ),
            vec![ToolBoundary {
                start: true,
                id: "a".into()
            }]
        );
        assert_eq!(
            codex_tool_boundary(
                &json!({"type":"item.completed","item":{"id":"b","type":"tool_call"}})
            ),
            vec![ToolBoundary {
                start: false,
                id: "b".into()
            }]
        );
        assert!(
            codex_tool_boundary(&json!({"type":"item.completed","item":{"type":"tool_call"}}))
                .is_empty()
        );
        assert_eq!(
            codex_tool_boundary(
                &json!({"type":"item.started","item":{"id":"exec","type":"command_execution"}})
            ),
            vec![ToolBoundary {
                start: true,
                id: "exec".into()
            }]
        );
    }

    #[test]
    fn render_stdin_payload_includes_system_prompt_and_wraps_assistant_history() {
        let out = render_stdin_payload(&HarnessRequest {
            system_prompt: "you are codex".into(),
            history: vec![
                HistoryTurn {
                    role: HistoryRole::User,
                    text: "q1".into(),
                },
                HistoryTurn {
                    role: HistoryRole::Assistant,
                    text: "a1".into(),
                },
            ],
            user_message: "q2".into(),
            ..Default::default()
        });
        assert!(out.contains("you are codex"));
        assert!(out.contains("q1"));
        assert!(out.contains("<previous_response>\na1\n</previous_response>"));
        assert!(out.contains("q2"));
    }

    #[test]
    fn parse_agent_message_text_and_turn_started_heartbeat() {
        assert_eq!(
            chunk_of(parse_codex_event(
                &json!({"type":"item.completed","item":{"type":"agent_message","text":"hello"}})
            )),
            Some(HarnessChunk::Text("hello".into()))
        );
        assert_eq!(
            chunk_of(parse_codex_event(&json!({"type":"turn.started"}))),
            Some(HarnessChunk::Heartbeat)
        );
    }

    #[test]
    fn parse_item_started_tool_becomes_progress_with_tool_name() {
        let c = chunk_of(parse_codex_event(&json!({
            "type":"item.started",
            "item":{"type":"tool_call","name":"shell"}
        })))
        .unwrap();
        match c {
            HarnessChunk::Progress { note, tool } => {
                assert_eq!(note, "tool: shell");
                let t = tool.unwrap();
                assert_eq!(t.title, "tool: shell");
                assert_eq!(t.name.as_deref(), Some("shell"));
                assert_eq!(t.kind, "execute");
                assert!(t.locations.is_empty());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parse_tool_with_command_surfaces_it_in_title() {
        let c = chunk_of(parse_codex_event(&json!({
            "type":"item.started",
            "item":{"type":"tool_call","name":"shell","command":["git","status"]}
        })))
        .unwrap();
        match c {
            HarnessChunk::Progress { note, tool } => {
                assert_eq!(note, "shell: git status");
                let t = tool.unwrap();
                assert_eq!(t.title, "shell: git status");
                assert_eq!(t.name.as_deref(), Some("shell"));
                assert_eq!(t.kind, "execute");
                assert!(t.locations.is_empty());
                assert_eq!(t.program.as_deref(), Some("git"));
                assert_eq!(t.phrase.as_deref(), Some("Checking git status"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parse_turn_completed_is_a_done_stats_carrier() {
        let c = chunk_of(parse_codex_event(
            &json!({"type":"turn.completed","usage":{"output_tokens":2}}),
        ))
        .unwrap();
        match c {
            HarnessChunk::Done {
                final_text, meta, ..
            } => {
                assert_eq!(final_text, "");
                assert_eq!(
                    meta.get("usage")
                        .and_then(|u| u.get("output_tokens"))
                        .and_then(Value::as_u64),
                    Some(2)
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn reasoning_completed_captures_reasoning_with_heartbeat_chunk() {
        let r = parse_codex_event(&json!({
            "type":"item.completed",
            "item":{"type":"reasoning","text":"thinking hard"}
        }));
        match r {
            ParseEventResult::Capture(cap) => {
                assert_eq!(cap.reasoning.as_deref(), Some("thinking hard"));
                assert!(!cap.redacted);
                assert_eq!(cap.chunk, Some(HarnessChunk::Heartbeat));
            }
            other => panic!("{other:?}"),
        }
        // Blank reasoning stays a plain heartbeat, no capture.
        assert_eq!(
            chunk_of(parse_codex_event(&json!({
                "type":"item.completed",
                "item":{"type":"reasoning","text":"   "}
            }))),
            Some(HarnessChunk::Heartbeat)
        );
    }

    #[test]
    fn subagent_activity_flags_collab_types_and_agent_tool_names() {
        let t = json!("collab_agent_spawn_begin");
        let n = json!(null);
        assert!(is_codex_subagent_activity(Some(&t), None));
        assert!(is_codex_subagent_activity(
            Some(&json!("sub_agent_activity")),
            None
        ));
        assert!(is_codex_subagent_activity(
            None,
            Some(&json!("spawn_agent"))
        ));
        assert!(is_codex_subagent_activity(
            Some(&json!("tool_call")),
            Some(&json!("resume_agent"))
        ));
        assert!(is_codex_subagent_activity(
            None,
            Some(&json!("close_agent"))
        ));
        assert!(is_codex_subagent_activity(None, Some(&json!("wait_agent"))));
        assert!(!is_codex_subagent_activity(
            Some(&json!("tool_call")),
            Some(&json!("shell"))
        ));
        assert!(!is_codex_subagent_activity(
            Some(&json!("agent_message")),
            None
        ));
        let _ = n;
    }

    fn assert_tripwire_error(v: Value) {
        match chunk_of(parse_codex_event(&v)) {
            Some(HarnessChunk::Error(e)) => {
                assert!(e.recoverable);
                assert!(e.terminal);
                assert!(e.error.contains("subagent activity"), "{}", e.error);
            }
            other => panic!("expected tripwire error, got {other:?}"),
        }
    }

    #[test]
    fn tripwire_catches_collab_items_spawn_agent_and_sub_agent_activity() {
        assert_tripwire_error(json!({
            "type":"item.started",
            "item":{"id":"1","type":"collab_agent_spawn_begin"}
        }));
        assert_tripwire_error(json!({
            "type":"item.started",
            "item":{"id":"1","type":"tool_call","name":"spawn_agent"}
        }));
        assert_tripwire_error(json!({
            "type":"item.completed",
            "item":{"id":"1","type":"sub_agent_activity","text":"x"}
        }));
    }

    #[test]
    fn ordinary_items_are_unaffected_by_the_tripwire() {
        assert_eq!(
            chunk_of(parse_codex_event(
                &json!({"type":"item.started","item":{"type":"todo","name":"x"}})
            )),
            Some(HarnessChunk::Heartbeat)
        );
        assert_eq!(
            chunk_of(parse_codex_event(
                &json!({"type":"item.completed","item":{"type":"agent_message","text":"hi"}})
            )),
            Some(HarnessChunk::Text("hi".into()))
        );
    }

    #[test]
    fn injected_flags_disable_multi_agent_and_v2() {
        let joined = PHANTOMBOT_INJECTED_CODEX_FLAGS.join(" ");
        assert!(joined.contains("features.multi_agent=false"));
        assert!(joined.contains("features.multi_agent_v2=false"));
        let judge = PHANTOMBOT_JUDGE_CODEX_FLAGS.join(" ");
        assert!(judge.contains("features.multi_agent=false"));
        assert!(judge.contains("features.multi_agent_v2=false"));
    }

    #[test]
    fn hook_trust_and_sandbox_flag_shapes() {
        let normal = PHANTOMBOT_INJECTED_CODEX_FLAGS.join(" ");
        assert!(normal.contains("--dangerously-bypass-hook-trust"));
        assert!(normal.contains("--dangerously-bypass-approvals-and-sandbox"));
        assert!(!normal.contains("--ignore-user-config"));
        assert!(normal.contains("--ignore-rules"));
        let judge = PHANTOMBOT_JUDGE_CODEX_FLAGS.join(" ");
        assert!(judge.contains("--dangerously-bypass-hook-trust"));
        assert!(judge.contains("--sandbox read-only"));
        assert!(judge.contains("--ignore-user-config"));
        assert!(!normal.contains("--ask-for-approval"));
        assert!(!judge.contains("--ask-for-approval"));
    }

    #[test]
    fn codex_proxy_overrides_translates_claude_mcp_config() {
        let cfg = r#"{"mcpServers":{"phantombot":{"type":"stdio","command":"/bin/pb","args":["serve"],"env":{"B":"2","BAD-NAME":"x","A":"1"}}}}"#;
        let out = codex_proxy_overrides(cfg);
        assert_eq!(out[0], "-c");
        assert_eq!(out[1], "mcp_servers.phantombot.command=\"/bin/pb\"");
        assert_eq!(out[3], "mcp_servers.phantombot.args=[\"serve\"]");
        assert_eq!(out[5], "mcp_servers.phantombot.env={A=\"1\", B=\"2\"}");
        assert!(codex_proxy_overrides("not json").is_empty());
        assert!(codex_proxy_overrides("{\"mcpServers\":{}}").is_empty());
    }

    #[test]
    fn codex_gets_pbot_tools_gates_on_mode_sandbox() {
        let mut r = HarnessRequest::default();
        assert!(codex_gets_pbot_tools(&r));
        r.tools_mode = Some(ToolsMode::None);
        assert!(!codex_gets_pbot_tools(&r));
        let r = HarnessRequest {
            mcp_none: true,
            ..Default::default()
        };
        assert!(!codex_gets_pbot_tools(&r));
        let r = HarnessRequest {
            security_session: Some(json!({})),
            ..Default::default()
        };
        assert!(!codex_gets_pbot_tools(&r));
    }

    #[test]
    fn build_args_shapes_normal_and_judge() {
        let h = CodexHarness::new(CodexHarnessConfig {
            bin: "codex".into(),
            model: "".into(),
            reasoning_replay: None,
        });
        let normal = h.build_args(None, &[]);
        assert_eq!(&normal[..3], &["exec", "--json", "--skip-git-repo-check"]);
        assert!(normal.contains(&"--dangerously-bypass-approvals-and-sandbox".to_string()));
        assert!(!normal.contains(&"-m".to_string()));
        assert_eq!(normal.last().map(String::as_str), Some("-"));
        let judge = h.build_args(Some(&ToolsMode::None), &[]);
        assert!(judge.contains(&"--sandbox".to_string()));
        assert!(judge.contains(&"read-only".to_string()));
        assert!(!judge.contains(&"--dangerously-bypass-approvals-and-sandbox".to_string()));
        let h = CodexHarness::new(CodexHarnessConfig {
            bin: "codex".into(),
            model: "gpt-5.3-codex".into(),
            reasoning_replay: None,
        });
        let args = h.build_args(None, &[]);
        let pos = args.iter().position(|a| a == "-m").unwrap();
        assert_eq!(args[pos + 1], "gpt-5.3-codex");
        assert_eq!(args.last().map(String::as_str), Some("-"));
    }

    fn fake_codex(name: &str, body: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "pb-codex-test-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("codex");
        std::fs::write(&bin, format!("#!/bin/sh\n{body}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        (dir, bin)
    }

    #[test]
    fn a_foreground_turn_carries_the_proxy_and_the_personas_secrets() {
        use crate::engine_scope::{run_in_engine_scope, EngineScope};
        let (dir, bin) = fake_codex(
            "tools",
            "cat >/dev/null; d=${0%/*}; printf '%s\\n' \"$@\" > $d/args; env > $d/env",
        );
        let persona = dir.join("data/phantombot/personas/kai");
        std::fs::create_dir_all(&persona).unwrap();
        let vault = crate::vault::resolve::open_or_create(&persona).unwrap();
        vault.set("GITHUB_PAT", "ghp").unwrap();
        let at = |d: &str| dir.join(d).display().to_string();
        let harness = CodexHarness::new(CodexHarnessConfig {
            bin: bin.to_string_lossy().into_owned(),
            model: String::new(),
            reasoning_replay: None,
        });
        let turn = |mcp_none| {
            let scope = EngineScope {
                config_home: at("config"),
                data_home: at("data"),
                state_home: at("state"),
                ..Default::default()
            };
            let req = HarnessRequest {
                user_message: "hi".into(),
                persona: Some("kai".into()),
                idle_timeout_ms: 5_000,
                working_dir: Some(dir.clone()),
                mcp_none,
                ..Default::default()
            };
            run_in_engine_scope(scope, || harness.invoke(req).for_each(drop));
            let read = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap();
            assert!(read("env").contains("GITHUB_PAT=ghp"));
            read("args")
        };
        let args = turn(false);
        assert!(
            args.contains(r#"["mcp","proxy","--persona","kai"]"#),
            "{args}"
        );
        assert!(!turn(true).contains("proxy"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invoke_normal_emits_text_then_done_with_meta() {
        let (dir, bin) = fake_codex(
            "normal",
            r#"cat >/dev/null
printf '%s\n' '{"type":"turn.started"}'
printf '%s\n' '{"type":"item.completed","item":{"id":"i1","type":"agent_message","text":"hello codex"}}'
printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":2}}'"#,
        );
        let h = CodexHarness::new(CodexHarnessConfig {
            bin: bin.to_string_lossy().into_owned(),
            model: "gpt-5.3-codex".into(),
            reasoning_replay: None,
        });
        let chunks: Vec<HarnessChunk> = h
            .invoke(req(HarnessRequest {
                idle_timeout_ms: 5_000,
                hard_timeout_ms: Some(5_000),
                working_dir: Some(dir.clone()),
                ..Default::default()
            }))
            .collect();
        assert!(
            chunks
                .iter()
                .any(|c| matches!(c, HarnessChunk::Text(t) if t == "hello codex")),
            "{chunks:?}"
        );
        let done = chunks
            .iter()
            .find_map(|c| match c {
                HarnessChunk::Done { meta, .. } => Some(meta.clone()),
                _ => None,
            })
            .expect("done chunk");
        assert_eq!(done.get("harnessId").and_then(Value::as_str), Some("codex"));
        assert_eq!(
            done.get("model").and_then(Value::as_str),
            Some("gpt-5.3-codex")
        );
        assert!(done.get("usage").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invoke_narration_only_exit_0_is_a_recoverable_error() {
        let (dir, bin) = fake_codex(
            "narr",
            r#"cat >/dev/null
printf '%s\n' '{"type":"thread.started","thread_id":"t1"}'
printf '%s\n' '{"type":"turn.started"}'
printf '%s\n' '{"type":"item.completed","item":{"id":"i1","type":"agent_message","text":"let me check that"}}'
printf '%s\n' '{"type":"item.completed","item":{"id":"i2","type":"command_execution","name":"shell","status":"in_progress"}}'"#,
        );
        let h = CodexHarness::new(CodexHarnessConfig {
            bin: bin.to_string_lossy().into_owned(),
            model: "".into(),
            reasoning_replay: None,
        });
        let chunks: Vec<HarnessChunk> = h
            .invoke(req(HarnessRequest {
                idle_timeout_ms: 2_000,
                hard_timeout_ms: Some(5_000),
                working_dir: Some(dir.clone()),
                ..Default::default()
            }))
            .collect();
        assert_eq!(
            chunks
                .iter()
                .filter(|c| matches!(c, HarnessChunk::Done { .. }))
                .count(),
            0
        );
        let errors: Vec<&HarnessError> = chunks
            .iter()
            .filter_map(|c| match c {
                HarnessChunk::Error(e) => Some(e),
                _ => None,
            })
            .collect();
        assert_eq!(errors.len(), 1, "{chunks:?}");
        assert!(errors[0].recoverable);
        assert!(
            errors[0].error.contains("without a completion signal"),
            "{}",
            errors[0].error
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invoke_nonzero_exit_is_recoverable_and_127_terminal() {
        let (dir, bin) = fake_codex(
            "err",
            r#"cat >/dev/null; echo "simulated codex error" >&2; exit 1"#,
        );
        let h = CodexHarness::new(CodexHarnessConfig {
            bin: bin.to_string_lossy().into_owned(),
            model: "".into(),
            reasoning_replay: None,
        });
        let chunks: Vec<HarnessChunk> = h
            .invoke(req(HarnessRequest {
                idle_timeout_ms: 5_000,
                working_dir: Some(dir.clone()),
                ..Default::default()
            }))
            .collect();
        let err = chunks
            .iter()
            .find_map(|c| match c {
                HarnessChunk::Error(e) => Some(e.clone()),
                _ => None,
            })
            .expect("error chunk");
        assert!(err.recoverable);
        let _ = std::fs::remove_dir_all(&dir);

        let (dir, bin) = fake_codex("nf", "cat >/dev/null; exit 127");
        let h = CodexHarness::new(CodexHarnessConfig {
            bin: bin.to_string_lossy().into_owned(),
            model: "".into(),
            reasoning_replay: None,
        });
        let chunks: Vec<HarnessChunk> = h
            .invoke(req(HarnessRequest {
                idle_timeout_ms: 5_000,
                working_dir: Some(dir.clone()),
                ..Default::default()
            }))
            .collect();
        let err = chunks
            .iter()
            .find_map(|c| match c {
                HarnessChunk::Error(e) => Some(e.clone()),
                _ => None,
            })
            .expect("error chunk");
        assert!(!err.recoverable);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invoke_timeout_emits_error_and_no_done() {
        let (dir, bin) = fake_codex("hang", "exec sleep 3600");
        let h = CodexHarness::new(CodexHarnessConfig {
            bin: bin.to_string_lossy().into_owned(),
            model: "".into(),
            reasoning_replay: None,
        });
        let chunks: Vec<HarnessChunk> = h
            .invoke(req(HarnessRequest {
                idle_timeout_ms: 150,
                hard_timeout_ms: Some(150),
                working_dir: Some(dir.clone()),
                ..Default::default()
            }))
            .collect();
        assert!(!chunks
            .iter()
            .any(|c| matches!(c, HarnessChunk::Done { .. })));
        let err = chunks
            .iter()
            .find_map(|c| match c {
                HarnessChunk::Error(e) => Some(e.clone()),
                _ => None,
            })
            .expect("error chunk");
        assert!(err.error.contains("timed out"), "{}", err.error);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invoke_passes_persona_env_and_argv() {
        let (dir, bin) = fake_codex(
            "env",
            r#"cat >/dev/null
printf '%s\n' "{\"type\":\"item.completed\",\"item\":{\"id\":\"i1\",\"type\":\"agent_message\",\"text\":\"trusted=$PHANTOMBOT_TRUSTED persona=$PHANTOMBOT_PERSONA\"}}"
printf '%s\n' '{"type":"turn.completed","usage":{"output_tokens":1}}'"#,
        );
        let h = CodexHarness::new(CodexHarnessConfig {
            bin: bin.to_string_lossy().into_owned(),
            model: "".into(),
            reasoning_replay: None,
        });
        let chunks: Vec<HarnessChunk> = h
            .invoke(req(HarnessRequest {
                persona: Some("omar".into()),
                trusted: true,
                idle_timeout_ms: 5_000,
                working_dir: Some(dir.clone()),
                ..Default::default()
            }))
            .collect();
        assert!(
            chunks
                .iter()
                .any(|c| matches!(c, HarnessChunk::Text(t) if t == "trusted=1 persona=omar")),
            "{chunks:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invoke_missing_bin_is_a_recoverable_error_chunk() {
        let h = CodexHarness::new(CodexHarnessConfig {
            bin: "/definitely/missing/codex".into(),
            model: "".into(),
            reasoning_replay: None,
        });
        let chunks: Vec<HarnessChunk> = h
            .invoke(req(HarnessRequest {
                idle_timeout_ms: 5_000,
                ..Default::default()
            }))
            .collect();
        assert!(
            matches!(&chunks[0], HarnessChunk::Error(e) if e.recoverable),
            "{chunks:?}"
        );
    }

    #[test]
    fn model_info_defaults_when_model_empty() {
        let h = CodexHarness::new(CodexHarnessConfig::default());
        assert_eq!(h.model_info().unwrap().model, "(default)");
    }
}
