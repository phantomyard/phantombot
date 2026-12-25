//! Claude Code harness — the pure half (src/harnesses/claude.ts): stream-json
//! parsing, the API-error gate, the completion marker, reasoning capture,
//! env filters, `--settings` / `--mcp-config` payloads and argv building.
//!
//! Process spawning (`invoke`) lands with the harness runner wiring; every
//! function here is the exact TS behaviour and is unit-tested against it.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Map, Value};

use crate::mcp_harness_config::foreground_mcp_config_for;
use crate::persona::prompt::adapt_request_for_pbot_tools;
use crate::turn::argv_files::{argv_needs_temp_files, create_harness_temp_dir, HarnessTempDir};
use crate::turn::body_guard::claude_body_guard_hook_entry_json;
use crate::turn::env::{self, ENV_SECURITY_SESSION};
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

/// `ClaudeHarnessConfig` (src/harnesses/claude.ts).
#[derive(Debug, Clone)]
pub struct ClaudeHarnessConfig {
    /// Path to the `claude` CLI binary. Default: "claude" (looked up in PATH).
    pub bin: String,
    /// Model alias passed to --model.
    pub model: String,
    /// Model alias passed to --fallback-model. Empty string disables.
    pub fallback_model: String,
    /// Narration-decay replay overrides (issue #551). None = defaults.
    pub reasoning_replay: Option<ReasoningReplayOverrides>,
}

impl Default for ClaudeHarnessConfig {
    fn default() -> Self {
        Self {
            bin: "claude".into(),
            model: "opus".into(),
            fallback_model: "sonnet".into(),
            reasoning_replay: None,
        }
    }
}

/// Line prepended when the payload would otherwise start with "/" (#801).
pub const LEADING_SLASH_GUARD: &str =
    "(Conversation text follows. A leading \"/\" in it is message text, not a command.)";

/// API-error statuses the claude CLI can stamp on an assistant message that
/// are NOT errors: `max_output_tokens` is a genuine (truncated) reply.
const NON_ERROR_API_STATUSES: [&str; 1] = ["max_output_tokens"];

/// Prefixes whose entire namespace is treated as auth/routing config for the
/// claude subprocess and stripped from the inherited env.
const AUTH_ENV_PREFIXES: [&str; 2] = ["ANTHROPIC_", "CLAUDE_CODE_"];

/// Known-safe vars inside the auth namespace that may pass through (none).
const AUTH_ENV_ALLOW: [&str; 0] = [];

/// Claude's built-in tools, denied by name in a bounded turn.
pub const CLAUDE_BUILTIN_TOOLS: [&str; 14] = [
    "Bash",
    "Read",
    "Edit",
    "Write",
    "MultiEdit",
    "NotebookEdit",
    "Glob",
    "Grep",
    "LS",
    "WebFetch",
    "WebSearch",
    "Task",
    "Workflow",
    "TodoWrite",
];

/// Empty (zero-server) strict MCP config (src/mcp/harnessConfig.ts; R6 owns
/// the module, the constant is needed here).
pub const EMPTY_MCP_CONFIG: &str = "{\"mcpServers\":{}}";

/// The three scheduler tools denied by name in every turn's `--settings`.
pub const INJECTED_SETTINGS_DENY: [&str; 3] = ["CronCreate", "CronDelete", "CronList"];

/// `--settings` for a bounded turn: only the two session MCP tools may run.
pub fn claude_bounded_settings() -> Value {
    let mut deny: Vec<String> = INJECTED_SETTINGS_DENY
        .iter()
        .map(|s| s.to_string())
        .collect();
    deny.extend(CLAUDE_BUILTIN_TOOLS.iter().map(|s| s.to_string()));
    serde_json::json!({
        "permissions": {
            "deny": deny,
            "allow": [
                "mcp__phantombot__sandbox",
                "mcp__phantombot__broker",
            ],
        },
        "enableAllProjectMcpServers": false,
    })
}

/// The `--mcp-config` of a bounded turn: ONE stdio server, this phantombot's
/// `__security_mcp`. Key order matches TS.
pub fn security_mcp_config(self_cmd: &[String]) -> String {
    let command = self_cmd.first().map(String::as_str).unwrap_or("");
    let mut args: Vec<String> = self_cmd.iter().skip(1).cloned().collect();
    args.push("__security_mcp".into());
    let args_json = serde_json::to_string(&args).expect("args serialize");
    format!(
        "{{\"mcpServers\":{{\"phantombot\":{{\"type\":\"stdio\",\"command\":{},\"args\":{}}}}}}}",
        serde_json::to_string(command).expect("command serializes"),
        args_json
    )
}

/// Non-secret env a bounded claude turn may inherit: enough to find the
/// binary, its own OAuth login under HOME, locale and an HTTP proxy.
pub fn bounded_claude_env(source: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    const ALLOW: [&str; 27] = [
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "LANG",
        "TERM",
        "TMPDIR",
        "TZ",
        "XDG_CONFIG_HOME",
        "XDG_RUNTIME_DIR",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "no_proxy",
        "SystemRoot",
        "SYSTEMROOT",
        "windir",
        "ComSpec",
        "PATHEXT",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "TEMP",
        "TMP",
    ];
    // HOMEDRIVE / HOMEPATH are in the TS allowlist too; keep the full set.
    const ALLOW_REST: [&str; 2] = ["HOMEDRIVE", "HOMEPATH"];
    source
        .iter()
        .filter(|(k, _)| {
            ALLOW.contains(&k.as_str()) || ALLOW_REST.contains(&k.as_str()) || k.starts_with("LC_")
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Strip the entire ANTHROPIC_* / CLAUDE_CODE_* auth+routing namespace from
/// the inherited env so the subprocess uses OAuth credentials at
/// `~/.claude/.credentials.json`.
pub fn filter_auth_env(source: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    source
        .iter()
        .filter(|(k, _)| {
            let in_auth = AUTH_ENV_PREFIXES.iter().any(|p| k.starts_with(p));
            !in_auth || AUTH_ENV_ALLOW.contains(&k.as_str())
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// The per-invocation `--settings` object: the injected policy + body guard.
/// Key order matches TS (`permissions` then `hooks`).
pub fn claude_turn_settings(self_cmd: &[String]) -> String {
    format!(
        "{{\"permissions\":{{\"deny\":{}}},\"hooks\":{{\"PreToolUse\":[{}]}}}}",
        serde_json::to_string(&INJECTED_SETTINGS_DENY).expect("deny serializes"),
        claude_body_guard_hook_entry_json(self_cmd)
    )
}

/// Build the stdin payload: history rendered as alternating blocks, then the
/// new user message, with the leading-slash guard applied.
pub fn render_stdin_payload(req: &HarnessRequest) -> String {
    guard_leading_slash(&render_conversation_payload_parts(req))
}

fn render_conversation_payload_parts(req: &HarnessRequest) -> String {
    render_conversation_payload(
        &req.history,
        &req.epoch_turns,
        req.turn_context.as_deref(),
        &req.user_message,
    )
}

/// Claude Code reads stdin that STARTS with "/word" as a slash command, so a
/// payload leading with "/" gets a plain-prose guard line (#801).
pub fn guard_leading_slash(payload: &str) -> String {
    if !js_trim_start(payload).starts_with('/') {
        return payload.to_string();
    }
    format!("{LEADING_SLASH_GUARD}\n\n{payload}")
}

fn is_js_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{FEFF}'
}

fn js_trim_start(s: &str) -> &str {
    s.trim_start_matches(is_js_space)
}

fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_space)
}

fn str_field<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key).and_then(Value::as_str)
}

/// Does this stream-json envelope carry subagent lineage?
pub fn is_subagent_activity(obj: &Map<String, Value>) -> bool {
    if matches!(str_field(obj, "subagent_type"), Some(s) if !s.is_empty()) {
        return true;
    }
    if obj.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if let Some(content) = obj
        .get("message")
        .and_then(Value::as_object)
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
    {
        for part in content {
            if let Some(p) = part.as_object() {
                if str_field(p, "type") == Some("tool_use") && str_field(p, "name") == Some("Task")
                {
                    return true;
                }
            }
        }
    }
    false
}

/// The API-error status stamped on a stream-json envelope, if any.
pub fn api_error_status(obj: &Map<String, Value>) -> Option<String> {
    let err = str_field(obj, "error")?;
    let status = err.trim();
    if status.is_empty() || NON_ERROR_API_STATUSES.contains(&status) {
        return None;
    }
    Some(status.to_string())
}

fn error_chunk(error: String, recoverable: bool, terminal: bool) -> ParseEventResult {
    ParseEventResult::Chunk(HarnessChunk::Error(HarnessError {
        error,
        recoverable,
        terminal,
        ..HarnessError::default()
    }))
}

fn done_chunk() -> ParseEventResult {
    ParseEventResult::Chunk(HarnessChunk::Done {
        final_text: String::new(),
        final_segment: None,
        meta: Map::new(),
    })
}

/// Translate one stream-json line into a `ParseEventResult`.
pub fn parse_stream_json(parsed: &Value) -> ParseEventResult {
    let Some(obj) = parsed.as_object() else {
        return ParseEventResult::None;
    };

    // Subagent tripwire: recoverable + TERMINAL.
    if is_subagent_activity(obj) {
        return error_chunk(
            "claude emitted subagent activity (disabled by phantombot policy)".into(),
            true,
            true,
        );
    }

    // Completion marker (`result` envelope).
    if str_field(obj, "type") == Some("result") {
        if let Some(status) = api_error_status(obj) {
            return error_chunk(format!("claude api error: {status}"), true, false);
        }
        if obj.get("is_error").and_then(Value::as_bool) == Some(true) {
            let subtype = str_field(obj, "subtype").unwrap_or("unknown subtype");
            return error_chunk(
                format!("claude result envelope reported an error ({subtype})"),
                true,
                false,
            );
        }
        return done_chunk();
    }

    // API-error gate on assistant envelopes: before content, so no CLI error
    // prose can stream to the user.
    if str_field(obj, "type") == Some("assistant") {
        if let Some(status) = api_error_status(obj) {
            return error_chunk(
                format!("claude api error: {status}"),
                true,
                status == "rate_limit",
            );
        }
    }

    let Some(message) = obj.get("message").and_then(Value::as_object) else {
        // stream_event envelopes (reasoning capture, redacted_thinking).
        if str_field(obj, "type") == Some("stream_event") {
            let Some(event) = obj.get("event").and_then(Value::as_object) else {
                return ParseEventResult::None;
            };
            let event_type = str_field(event, "type");
            let delta = event.get("delta").and_then(Value::as_object);
            if event_type == Some("content_block_delta") {
                if let Some(delta) = delta {
                    if str_field(delta, "type") == Some("thinking_delta") {
                        if let Some(thinking) = str_field(delta, "thinking") {
                            if !js_trim(thinking).is_empty() {
                                return ParseEventResult::Capture(ReasoningCapture {
                                    reasoning: Some(thinking.to_string()),
                                    redacted: false,
                                    chunk: Some(HarnessChunk::Heartbeat),
                                });
                            }
                            return ParseEventResult::Chunk(HarnessChunk::Heartbeat);
                        }
                    }
                }
            }
            if event_type == Some("content_block_start") {
                if let Some(cb) = event.get("content_block").and_then(Value::as_object) {
                    if str_field(cb, "type") == Some("redacted_thinking") {
                        return ParseEventResult::Capture(ReasoningCapture {
                            reasoning: None,
                            redacted: true,
                            chunk: Some(HarnessChunk::Heartbeat),
                        });
                    }
                }
            }
        }
        return ParseEventResult::None;
    };

    let Some(content) = message.get("content").and_then(Value::as_array) else {
        return ParseEventResult::None;
    };

    if str_field(obj, "type") != Some("assistant") {
        let has_tool_result = content
            .iter()
            .filter_map(Value::as_object)
            .any(|p| str_field(p, "type") == Some("tool_result"));
        return if has_tool_result {
            ParseEventResult::Chunk(HarnessChunk::Heartbeat)
        } else {
            ParseEventResult::None
        };
    }

    let mut text = String::new();
    let mut tool_name: Option<String> = None;
    let mut tool_input: Option<Value> = None;
    let mut saw_other_non_text = false;
    let mut saw_redacted_thinking = false;
    for part in content {
        let Some(p) = part.as_object() else {
            continue;
        };
        match str_field(p, "type") {
            Some("text") => {
                if let Some(t) = str_field(p, "text") {
                    text.push_str(t);
                }
            }
            Some("tool_use") => {
                tool_name = match str_field(p, "name") {
                    Some(n) => Some(n.to_string()),
                    None => Some(tool_name.unwrap_or_else(|| "tool".into())),
                };
                tool_input = p.get("input").cloned();
            }
            Some("redacted_thinking") => saw_redacted_thinking = true,
            Some(_) => saw_other_non_text = true,
            None => {}
        }
    }
    if !text.is_empty() {
        return ParseEventResult::Chunk(HarnessChunk::Text(text));
    }
    if let Some(name) = tool_name.filter(|n| !n.is_empty()) {
        let tool = build_tool_call(Some(&name), tool_input.as_ref());
        let note = tool.title.clone();
        return ParseEventResult::Chunk(HarnessChunk::Progress {
            note,
            tool: Some(tool),
        });
    }
    if saw_redacted_thinking {
        return ParseEventResult::Capture(ReasoningCapture {
            reasoning: None,
            redacted: true,
            chunk: Some(HarnessChunk::Heartbeat),
        });
    }
    if saw_other_non_text {
        return ParseEventResult::Chunk(HarnessChunk::Heartbeat);
    }
    ParseEventResult::None
}

/// Parser-native tool lifecycle events (start on `tool_use`, end on
/// `tool_result`). Empty = none.
pub fn claude_tool_boundaries(parsed: &Value) -> Vec<ToolBoundary> {
    let Some(obj) = parsed.as_object() else {
        return Vec::new();
    };
    let Some(content) = obj
        .get("message")
        .and_then(Value::as_object)
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for part in content {
        let Some(p) = part.as_object() else {
            continue;
        };
        match str_field(p, "type") {
            Some("tool_use") => {
                if let Some(id) = str_field(p, "id") {
                    out.push(ToolBoundary {
                        start: true,
                        id: id.to_string(),
                    });
                }
            }
            Some("tool_result") => {
                if let Some(id) = str_field(p, "tool_use_id") {
                    out.push(ToolBoundary {
                        start: false,
                        id: id.to_string(),
                    });
                }
            }
            _ => {}
        }
    }
    out
}

/// Classify a chunk for the idle timer.
pub fn claude_activity(parsed: &Value, chunk: &HarnessChunk) -> HarnessActivity {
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
    if str_field(obj, "type") == Some("stream_event") {
        if let Some(delta) = obj
            .get("event")
            .and_then(Value::as_object)
            .and_then(|e| e.get("delta"))
            .and_then(Value::as_object)
        {
            if str_field(delta, "type") == Some("thinking_delta") {
                if let Some(thinking) = str_field(delta, "thinking") {
                    if !js_trim(thinking).is_empty() {
                        return HarnessActivity::Productive;
                    }
                }
            }
        }
    }
    if let Some(content) = obj
        .get("message")
        .and_then(Value::as_object)
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
    {
        let mut has_tool_use = false;
        let mut has_tool_result = false;
        for part in content {
            if let Some(p) = part.as_object() {
                match str_field(p, "type") {
                    Some("tool_use") => has_tool_use = true,
                    Some("tool_result") => has_tool_result = true,
                    _ => {}
                }
            }
        }
        if has_tool_use {
            return HarnessActivity::Tool;
        }
        if has_tool_result {
            return HarnessActivity::Productive;
        }
    }
    if matches!(chunk, HarnessChunk::Heartbeat) {
        HarnessActivity::Model
    } else {
        HarnessActivity::Productive
    }
}

/// The per-invocation inputs to [`build_args`].
pub struct BuildArgsInput<'a> {
    pub system_prompt: &'a str,
    pub tools_mode: Option<&'a ToolsMode>,
    /// When set, the persona system prompt is passed by FILE.
    pub system_prompt_file: Option<&'a str>,
    /// `mcpMode: "none"` — zero MCP servers.
    pub mcp_none: bool,
    /// Foreground turns only: the `--mcp-config` payload.
    pub foreground_mcp_config: Option<&'a str>,
    /// argv that re-invokes this phantombot (for the settings hook).
    pub self_cmd: &'a [String],
    /// Bounded turn (GHSA-w7w8): built-ins off + session MCP deny list.
    pub bounded: bool,
}

/// Build the claude argv (`ClaudeHarness.buildArgs`).
pub fn build_args(config: &ClaudeHarnessConfig, input: BuildArgsInput<'_>) -> Vec<String> {
    let BuildArgsInput {
        system_prompt,
        tools_mode,
        system_prompt_file,
        mcp_none,
        foreground_mcp_config,
        self_cmd,
        bounded,
    } = input;
    let mut args: Vec<String> = vec![
        "--print".into(),
        "--output-format".into(),
        "stream-json".into(),
        "--verbose".into(),
        "--include-partial-messages".into(),
        "--no-session-persistence".into(),
        "--permission-mode".into(),
        "bypassPermissions".into(),
        "--model".into(),
        config.model.clone(),
        "--disallowedTools".into(),
        "Workflow,Task".into(),
        "--disable-slash-commands".into(),
        "--exclude-dynamic-system-prompt-sections".into(),
    ];
    if !config.fallback_model.is_empty() {
        args.push("--fallback-model".into());
        args.push(config.fallback_model.clone());
    }
    match tools_mode {
        Some(ToolsMode::None) => {
            args.push("--tools".into());
            args.push(String::new());
        }
        Some(ToolsMode::Allow(allow)) if !allow.is_empty() => {
            args.push("--tools".into());
            args.push(allow.join(","));
        }
        _ => {}
    }
    if mcp_none {
        args.push("--strict-mcp-config".into());
        args.push("--mcp-config".into());
        args.push(EMPTY_MCP_CONFIG.into());
    } else {
        args.push("--strict-mcp-config".into());
        args.push("--mcp-config".into());
        args.push(
            foreground_mcp_config
                .unwrap_or(EMPTY_MCP_CONFIG)
                .to_string(),
        );
    }
    args.push("--settings".into());
    args.push(if bounded {
        serde_json::to_string(&claude_bounded_settings()).expect("settings serialize")
    } else {
        claude_turn_settings(self_cmd)
    });
    if let Some(file) = system_prompt_file {
        args.push("--system-prompt-file".into());
        args.push(file.to_string());
    } else {
        args.push("--system-prompt".into());
        args.push(system_prompt.to_string());
    }
    args
}

/// The `ClaudeHarness` (src/harnesses/claude.ts): spawns `claude` in its own
/// session and feeds its stream back through the shared harness runner.
pub struct ClaudeHarness {
    pub config: ClaudeHarnessConfig,
    /// `process.platform`-shaped platform name ("windows" | "linux" | ...).
    pub platform: String,
}

impl ClaudeHarness {
    pub fn new(config: ClaudeHarnessConfig) -> Self {
        Self {
            config,
            platform: if cfg!(windows) { "windows" } else { "linux" }.into(),
        }
    }

    pub fn with_platform(config: ClaudeHarnessConfig, platform: &str) -> Self {
        Self {
            config,
            platform: platform.to_string(),
        }
    }
}

/// `phantombotSelfCommand()`: this binary's path, plus any args (empty for
/// the native binary; the settings hook and bounded MCP server point at it).
fn self_command() -> Vec<String> {
    match std::env::current_exe() {
        Ok(p) => vec![p.to_string_lossy().into_owned()],
        Err(_) => vec!["phantombot".into()],
    }
}

impl Harness for ClaudeHarness {
    fn id(&self) -> &str {
        "claude"
    }

    fn model_info(&self) -> Option<HarnessModelInfo> {
        Some(HarnessModelInfo {
            model: self.config.model.clone(),
            fallback_model: if self.config.fallback_model.is_empty() {
                None
            } else {
                Some(self.config.fallback_model.clone())
            },
            ..Default::default()
        })
    }

    fn supports_security_session(&self) -> bool {
        true
    }

    fn available(&self) -> bool {
        // Best-effort check: an absolute bin must exist and be executable;
        // a bare name is left for PATH resolution at spawn.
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
        let bounded = req.security_session.is_some();
        let self_cmd = self_command();
        // A foreground turn points at phantombot's own proxy (the pbot_* tools
        // and the persona's servers), a background one at no server. A bounded
        // turn points at the `__security_mcp` server.
        let foreground_mcp_config: Option<String> = if bounded {
            Some(security_mcp_config(&self_cmd))
        } else {
            (!req.mcp_none).then(|| foreground_mcp_config_for(&req))
        };
        let pbot_tools = !bounded
            && foreground_mcp_config
                .as_deref()
                .is_some_and(|c| c != EMPTY_MCP_CONFIG);
        (req.system_prompt, req.turn_context) = adapt_request_for_pbot_tools(
            &req.system_prompt,
            req.turn_context.as_deref(),
            pbot_tools,
        );

        let system_prompt_bytes = req.system_prompt.len() as u64;
        let use_temp_files = argv_needs_temp_files(&self.platform, Some(system_prompt_bytes));
        let mut temp: Option<HarnessTempDir> = None;
        let mut system_prompt_file: Option<String> = None;
        if use_temp_files {
            match create_harness_temp_dir(req.tmp_base_dir.as_deref()) {
                Ok(t) => match t.file("system-prompt.md", &req.system_prompt) {
                    Ok(path) => {
                        system_prompt_file = Some(path.to_string_lossy().into_owned());
                        temp = Some(t);
                    }
                    Err(e) => {
                        crate::log::warn(
                            "claude.invoke could not spill the system prompt to a file; passing it inline",
                            &[
                                ("error", serde_json::json!(e.to_string())),
                                ("systemPromptBytes", serde_json::json!(system_prompt_bytes)),
                            ],
                        );
                    }
                },
                Err(e) => {
                    crate::log::warn(
                        "claude.invoke could not spill the system prompt to a file; passing it inline",
                        &[
                            ("error", serde_json::json!(e.to_string())),
                            ("systemPromptBytes", serde_json::json!(system_prompt_bytes)),
                        ],
                    );
                }
            }
        }

        let effective_tools: Option<ToolsMode> = if bounded {
            Some(ToolsMode::None)
        } else {
            req.tools_mode.clone()
        };
        // Bounded turns always carry the security MCP config; background
        // turns (mcpMode "none") carry none; foreground turns use the
        // proxy.
        let mcp_none = !bounded && req.mcp_none;
        let args = build_args(
            &self.config,
            BuildArgsInput {
                system_prompt: &req.system_prompt,
                tools_mode: effective_tools.as_ref(),
                system_prompt_file: system_prompt_file.as_deref(),
                mcp_none,
                foreground_mcp_config: foreground_mcp_config.as_deref(),
                self_cmd: &self_cmd,
                bounded,
            },
        );

        // A bounded turn never loads the vault: it gets the non-secret
        // allow-list (GHSA-w7w8). Never leak ANTHROPIC_*/CLAUDE_CODE_* auth
        // vars: claude reads its own OAuth credentials file.
        let spawn_env = if bounded {
            bounded_claude_env(&env::process_env())
        } else {
            let spawn = harness_spawn_env(req.persona.as_deref());
            match spawn.and_then(|s| s.for_agent(req.persona.as_deref())) {
                Ok(base) => base,
                Err(e) => return refused(describe_invoke_throw(self.id(), &e)),
            }
        };
        let mut filtered = filter_auth_env(&spawn_env);
        filtered.insert("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS".into(), "1".into());
        let mut child_env = env::turn_env(&filtered, &req);
        child_env.remove(ENV_SECURITY_SESSION);
        if let Some(session) = &req.security_session {
            child_env.insert(ENV_SECURITY_SESSION.into(), session.to_string());
        }

        // A sandboxed turn starts claude from a runtime-owned directory, never
        // the workspace: a planted bunfig.toml or .mcp.json must not run on
        // the host before confinement.
        let cwd: Option<PathBuf> = if bounded {
            Some(if cfg!(windows) {
                PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into()))
                    .join("System32")
            } else {
                PathBuf::from("/")
            })
        } else {
            req.working_dir.clone()
        };

        let mut argv: Vec<String> = Vec::with_capacity(args.len() + 1);
        argv.push(self.config.bin.clone());
        argv.extend(args);
        let proc: Arc<dyn crate::turn::runner::HarnessProcess> =
            match spawn_in_new_session(&argv, cwd.as_deref(), &child_env) {
                Ok(p) => Arc::new(p),
                Err(e) => {
                    drop(temp);
                    let chunks = vec![HarnessChunk::Error(HarnessError {
                        error: format!("claude.invoke spawn failed: {e}"),
                        recoverable: true,
                        ..Default::default()
                    })];
                    return Box::new(chunks.into_iter());
                }
            };

        let stdin_payload = Some(render_stdin_payload(&req));
        let harness_id = self.id().to_string();
        let model = self.config.model.clone();
        let spec = HarnessProcessSpec {
            proc,
            req,
            harness_id,
            stdin_payload,
            parse_event: Box::new(parse_stream_json),
            tool_boundary: Some(Box::new(claude_tool_boundaries)),
            reasoning_replay: Some(self.config.reasoning_replay.unwrap_or_default()),
            activity: Box::new(claude_activity),
            build_done_meta: Box::new(move |_, _| {
                let mut meta = Map::new();
                meta.insert("harnessId".into(), Value::String("claude".into()));
                meta.insert("model".into(), Value::String(model.clone()));
                meta
            }),
            progress_note_limit: None,
            on_non_json_line: None,
            on_stderr_line: None,
            flush_tail: false,
            require_completion: true,
            tool_timeout_ms: None,
            early_error: None,
        };
        let inner = run_harness_process(spec);
        Box::new(CleanupStream { inner, _temp: temp })
    }
}

/// Drops the spilled-prompt temp dir once the chunk stream ends or is dropped.
struct CleanupStream {
    inner: ChunkStream,
    _temp: Option<HarnessTempDir>,
}

impl Iterator for CleanupStream {
    type Item = HarnessChunk;
    fn next(&mut self) -> Option<HarnessChunk> {
        self.inner.next()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::tool_note::ToolCallDetail;
    use serde_json::json;

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    fn req(history: Vec<(&str, &str)>, user_message: &str) -> HarnessRequest {
        use crate::turn::harness::{HistoryRole, HistoryTurn};
        HarnessRequest {
            system_prompt: "you are a test".into(),
            user_message: user_message.into(),
            history: history
                .into_iter()
                .map(|(r, t)| HistoryTurn {
                    role: if r == "user" {
                        HistoryRole::User
                    } else {
                        HistoryRole::Assistant
                    },
                    text: t.into(),
                })
                .collect(),
            ..HarnessRequest::default()
        }
    }

    #[test]
    fn render_stdin_just_the_message() {
        assert_eq!(render_stdin_payload(&req(vec![], "hello")), "hello");
    }

    #[test]
    fn render_stdin_wraps_assistant_turns() {
        let out = render_stdin_payload(&req(
            vec![("user", "what's 2+2?"), ("assistant", "4")],
            "and 3+3?",
        ));
        assert_eq!(
            out,
            "what's 2+2?\n\n<previous_response>\n4\n</previous_response>\n\nand 3+3?"
        );
    }

    #[test]
    fn stored_slash_reset_as_oldest_history_is_guarded() {
        let out = render_stdin_payload(&req(vec![("user", "/reset"), ("assistant", "ok")], "hi"));
        assert!(!out.starts_with('/'));
        assert_eq!(
            out,
            format!("{LEADING_SLASH_GUARD}\n\n/reset\n\n<previous_response>\nok\n</previous_response>\n\nhi")
        );
    }

    #[test]
    fn current_message_starting_with_slash_is_guarded() {
        let out = render_stdin_payload(&req(vec![], "/Users/me/x.txt is broken"));
        assert_eq!(
            out,
            format!("{LEADING_SLASH_GUARD}\n\n/Users/me/x.txt is broken")
        );
    }

    #[test]
    fn slash_later_in_the_payload_is_left_alone() {
        let out = render_stdin_payload(&req(vec![("user", "hi")], "/reset"));
        assert_eq!(out, "hi\n\n/reset");
    }

    #[test]
    fn guard_leading_slash_cases() {
        assert_eq!(
            guard_leading_slash("/x"),
            format!("{LEADING_SLASH_GUARD}\n\n/x")
        );
        assert_eq!(
            guard_leading_slash("  \n/x"),
            format!("{LEADING_SLASH_GUARD}\n\n  \n/x")
        );
        for p in ["", "hi", "a /b", "\\/x"] {
            assert_eq!(guard_leading_slash(p), p);
        }
        assert!(!js_trim_start(LEADING_SLASH_GUARD).starts_with('/'));
    }

    #[test]
    fn filter_auth_env_strips_the_whole_family() {
        let mut src = BTreeMap::new();
        for (k, v) in [
            ("ANTHROPIC_API_KEY", "sk-redacted"),
            ("ANTHROPIC_AUTH_TOKEN", "tok-redacted"),
            ("ANTHROPIC_BASE_URL", "https://proxy.example"),
            ("ANTHROPIC_CUSTOM_HEADERS", "X-Foo: bar"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "oauth-redacted"),
            ("CLAUDE_CODE_USE_BEDROCK", "1"),
            ("PATH", "/usr/bin"),
            ("HOME", "/home/test"),
        ] {
            src.insert(k.into(), v.into());
        }
        let out = filter_auth_env(&src);
        for k in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_CUSTOM_HEADERS",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_USE_BEDROCK",
        ] {
            assert!(!out.contains_key(k), "{k} should be stripped");
        }
        assert_eq!(out.get("PATH").unwrap(), "/usr/bin");
        assert_eq!(out.get("HOME").unwrap(), "/home/test");
    }

    #[test]
    fn bounded_env_keeps_only_the_allowlist_and_locale() {
        let src: BTreeMap<String, String> = [
            ("PATH", "/usr/bin"),
            ("HOME", "/home/test"),
            ("LC_ALL", "C.UTF-8"),
            ("ANTHROPIC_API_KEY", "sk"),
            ("PHANTOMBOT_TEST_SECRET", "x"),
            ("RANDOM", "y"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let out = bounded_claude_env(&src);
        assert!(out.contains_key("PATH"));
        assert!(out.contains_key("HOME"));
        assert!(out.contains_key("LC_ALL"));
        assert!(!out.contains_key("ANTHROPIC_API_KEY"));
        assert!(!out.contains_key("PHANTOMBOT_TEST_SECRET"));
        assert!(!out.contains_key("RANDOM"));
    }

    #[test]
    fn api_error_status_cases() {
        assert_eq!(
            api_error_status(&obj(json!({"type": "assistant", "error": "rate_limit"}))),
            Some("rate_limit".into())
        );
        assert_eq!(
            api_error_status(&obj(json!({"type": "assistant", "error": "overloaded"}))),
            Some("overloaded".into())
        );
        assert_eq!(
            api_error_status(&obj(json!({"error": "max_output_tokens"}))),
            None
        );
        assert_eq!(
            api_error_status(&obj(json!({"error": "some_new_status"}))),
            Some("some_new_status".into())
        );
        assert_eq!(api_error_status(&obj(json!({}))), None);
        assert_eq!(api_error_status(&obj(json!({"error": ""}))), None);
        assert_eq!(api_error_status(&obj(json!({"error": "   "}))), None);
        assert_eq!(api_error_status(&obj(json!({"error": 42}))), None);
        assert_eq!(api_error_status(&obj(json!({"error": null}))), None);
    }

    fn error_envelope(status: &str, text: &str) -> Value {
        json!({
            "type": "assistant",
            "message": { "model": "<synthetic>", "content": [{ "type": "text", "text": text }] },
            "error": status,
            "request_id": "req_test",
        })
    }

    fn expect_error(res: ParseEventResult) -> HarnessError {
        match res {
            ParseEventResult::Chunk(HarnessChunk::Error(e)) => e,
            other => panic!("expected error chunk, got {other:?}"),
        }
    }

    #[test]
    fn rate_limit_is_recoverable_and_terminal() {
        let e = expect_error(parse_stream_json(&error_envelope(
            "rate_limit",
            "You've hit your session limit · resets 1:40pm (Europe/Amsterdam)",
        )));
        assert!(e.recoverable);
        assert!(e.terminal);
        assert!(e.error.contains("rate_limit"));
        assert!(!e.error.contains("session limit"));
    }

    #[test]
    fn other_api_errors_are_recoverable_not_terminal() {
        for status in [
            "authentication_failed",
            "oauth_org_not_allowed",
            "billing_error",
            "overloaded",
            "invalid_request",
            "model_not_found",
            "server_error",
            "unknown",
        ] {
            let e = expect_error(parse_stream_json(&error_envelope(
                status,
                "There's an issue",
            )));
            assert!(e.recoverable, "{status}");
            assert!(!e.terminal, "{status}");
        }
    }

    #[test]
    fn max_output_tokens_is_real_text() {
        let res = parse_stream_json(&error_envelope(
            "max_output_tokens",
            "a long partial answer",
        ));
        assert!(
            matches!(res, ParseEventResult::Chunk(HarnessChunk::Text(t)) if t == "a long partial answer")
        );
    }

    #[test]
    fn normal_replies_surface_verbatim_whatever_they_say() {
        for text in [
            "You have reached the limit for this proof.",
            "The limit reached as n approaches infinity is zero.",
            "Your query hit the row limit of 1000.",
            "You have hit the limit of my patience.",
            "Sure — the API has a rate limit of 50 requests per minute.",
            "You've hit your session limit · resets 1:40pm (Europe/Amsterdam)",
        ] {
            let res = parse_stream_json(&json!({
                "type": "assistant",
                "message": { "content": [{ "type": "text", "text": text }] },
            }));
            assert!(
                matches!(&res, ParseEventResult::Chunk(HarnessChunk::Text(t)) if t == text),
                "got {res:?}"
            );
        }
    }

    #[test]
    fn api_error_gate_ignores_non_assistant_envelopes() {
        let res =
            parse_stream_json(&json!({"type": "control_response", "error": "boom", "message": {}}));
        assert_eq!(res, ParseEventResult::None);
    }

    #[test]
    fn result_envelope_is_the_completion_marker() {
        let res = parse_stream_json(&json!({"type": "result"}));
        assert_eq!(
            res,
            ParseEventResult::Chunk(HarnessChunk::Done {
                final_text: String::new(),
                final_segment: None,
                meta: Map::new()
            })
        );
    }

    #[test]
    fn is_error_result_is_a_recoverable_error() {
        let e = expect_error(parse_stream_json(&json!({
            "type": "result",
            "subtype": "error_during_execution",
            "is_error": true,
        })));
        assert!(e.recoverable);
        assert!(e.error.contains("error_during_execution"));
    }

    #[test]
    fn result_with_max_output_tokens_completes() {
        assert!(matches!(
            parse_stream_json(&json!({"type": "result", "error": "max_output_tokens"})),
            ParseEventResult::Chunk(HarnessChunk::Done { .. })
        ));
    }

    #[test]
    fn assistant_text_and_precedence() {
        let res = parse_stream_json(&json!({
            "type": "assistant",
            "message": { "content": [
                { "type": "text", "text": "hello " },
                { "type": "text", "text": "world" }
            ]}
        }));
        assert!(
            matches!(res, ParseEventResult::Chunk(HarnessChunk::Text(t)) if t == "hello world")
        );

        let res = parse_stream_json(&json!({
            "type": "assistant",
            "message": { "content": [
                { "type": "text", "text": "hello" },
                { "type": "tool_use", "name": "Bash", "input": {} }
            ]}
        }));
        assert!(matches!(res, ParseEventResult::Chunk(HarnessChunk::Text(t)) if t == "hello"));
    }

    #[test]
    fn non_assistant_events_without_tool_result_are_none() {
        assert_eq!(
            parse_stream_json(&json!({"type": "system"})),
            ParseEventResult::None
        );
        assert_eq!(
            parse_stream_json(&json!({
                "type": "user",
                "message": { "content": [{ "type": "text", "text": "not surfaced" }] }
            })),
            ParseEventResult::None
        );
    }

    #[test]
    fn progress_for_tool_use_with_note_and_detail() {
        let res = parse_stream_json(&json!({
            "type": "assistant",
            "message": { "content": [{ "type": "tool_use", "name": "Bash", "input": {} }] }
        }));
        match res {
            ParseEventResult::Chunk(HarnessChunk::Progress { note, tool }) => {
                assert_eq!(note, "tool: Bash");
                let tool = tool.unwrap();
                assert_eq!(tool.title, "tool: Bash");
                assert_eq!(tool.name.as_deref(), Some("Bash"));
                assert_eq!(tool.kind, "execute");
                assert!(tool.locations.is_empty());
            }
            other => panic!("got {other:?}"),
        }
    }

    #[test]
    fn progress_note_surfaces_tool_input() {
        let res = parse_stream_json(&json!({
            "type": "assistant",
            "message": { "content": [
                { "type": "tool_use", "name": "Bash", "input": { "command": "git status" } }
            ]}
        }));
        match res {
            ParseEventResult::Chunk(HarnessChunk::Progress { note, tool }) => {
                assert_eq!(note, "Bash: git status");
                let t: ToolCallDetail = tool.unwrap();
                assert_eq!(t.title, "Bash: git status");
                assert_eq!(t.program.as_deref(), Some("git"));
                assert_eq!(t.phrase.as_deref(), Some("Checking git status"));
            }
            other => panic!("got {other:?}"),
        }
    }

    #[test]
    fn thinking_is_a_heartbeat_and_redacted_arms_the_fallback() {
        assert_eq!(
            parse_stream_json(&json!({
                "type": "assistant",
                "message": { "content": [{ "type": "thinking", "thinking": "internal" }] }
            })),
            ParseEventResult::Chunk(HarnessChunk::Heartbeat)
        );
        match parse_stream_json(&json!({
            "type": "assistant",
            "message": { "content": [{ "type": "redacted_thinking", "data": "encrypted" }] }
        })) {
            ParseEventResult::Capture(c) => {
                assert!(c.redacted);
                assert!(c.reasoning.is_none());
                assert_eq!(c.chunk, Some(HarnessChunk::Heartbeat));
            }
            other => panic!("got {other:?}"),
        }
    }

    #[test]
    fn stream_event_thinking_and_redacted_blocks() {
        match parse_stream_json(&json!({
            "type": "stream_event",
            "event": {
                "type": "content_block_delta",
                "delta": { "type": "thinking_delta", "thinking": "deep thought" }
            }
        })) {
            ParseEventResult::Capture(c) => {
                assert_eq!(c.reasoning.as_deref(), Some("deep thought"));
                assert_eq!(c.chunk, Some(HarnessChunk::Heartbeat));
            }
            other => panic!("got {other:?}"),
        }
        assert_eq!(
            parse_stream_json(&json!({
                "type": "stream_event",
                "event": {
                    "type": "content_block_delta",
                    "delta": { "type": "thinking_delta", "thinking": "  \n" }
                }
            })),
            ParseEventResult::Chunk(HarnessChunk::Heartbeat)
        );
        match parse_stream_json(&json!({
            "type": "stream_event",
            "event": {
                "type": "content_block_start",
                "content_block": { "type": "redacted_thinking", "data": "..." }
            }
        })) {
            ParseEventResult::Capture(c) => {
                assert!(c.redacted);
                assert_eq!(c.chunk, Some(HarnessChunk::Heartbeat));
            }
            other => panic!("got {other:?}"),
        }
        assert_eq!(
            parse_stream_json(&json!({
                "type": "stream_event",
                "event": {
                    "type": "content_block_start",
                    "content_block": { "type": "thinking", "thinking": "" }
                }
            })),
            ParseEventResult::None
        );
    }

    #[test]
    fn tool_result_heartbeats_and_thinking_plus_tool_result() {
        assert_eq!(
            parse_stream_json(&json!({
                "type": "assistant",
                "message": { "content": [{ "type": "tool_result", "tool_use_id": "abc", "content": "done" }] }
            })),
            ParseEventResult::Chunk(HarnessChunk::Heartbeat)
        );
        assert_eq!(
            parse_stream_json(&json!({
                "type": "user",
                "message": { "content": [{ "type": "tool_result", "tool_use_id": "abc", "content": "done" }] }
            })),
            ParseEventResult::Chunk(HarnessChunk::Heartbeat)
        );
        assert_eq!(
            parse_stream_json(&json!({
                "type": "assistant",
                "message": { "content": [
                    { "type": "thinking", "thinking": "hm..." },
                    { "type": "tool_result", "tool_use_id": "abc", "content": "ok" }
                ]}
            })),
            ParseEventResult::Chunk(HarnessChunk::Heartbeat)
        );
    }

    #[test]
    fn progress_wins_when_thinking_and_tool_use_coexist() {
        let res = parse_stream_json(&json!({
            "type": "assistant",
            "message": { "content": [
                { "type": "thinking", "thinking": "hm..." },
                { "type": "tool_use", "name": "Read", "input": {} }
            ]}
        }));
        match res {
            ParseEventResult::Chunk(HarnessChunk::Progress { note, tool }) => {
                assert_eq!(note, "tool: Read");
                let t = tool.unwrap();
                assert_eq!(t.title, "tool: Read");
                assert_eq!(t.name.as_deref(), Some("Read"));
                assert_eq!(t.kind, "read");
            }
            other => panic!("got {other:?}"),
        }
    }

    #[test]
    fn malformed_input_is_none() {
        for v in [
            json!(null),
            json!("string"),
            json!({}),
            json!({"type": "assistant"}),
            json!({"type": "assistant", "message": {}}),
        ] {
            assert_eq!(parse_stream_json(&v), ParseEventResult::None, "{v}");
        }
    }

    #[test]
    fn subagent_tripwire_is_terminal_and_recoverable() {
        for v in [
            json!({"type": "assistant", "subagent_type": "Explore"}),
            json!({"type": "assistant", "isSidechain": true}),
            json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "name": "Task"}]}}),
        ] {
            let e = expect_error(parse_stream_json(&v));
            assert!(e.recoverable && e.terminal, "{v}");
        }
        // An empty subagent_type is not lineage.
        assert!(!is_subagent_activity(&obj(json!({"subagent_type": ""}))));
    }

    #[test]
    fn tool_boundaries_preserve_parallel_ids_and_ignore_unmatched() {
        let b = claude_tool_boundaries(&json!({
            "type": "assistant",
            "message": { "content": [
                { "type": "tool_use", "id": "a" },
                { "type": "tool_use", "id": "b" }
            ]}
        }));
        assert_eq!(
            b,
            vec![
                ToolBoundary {
                    start: true,
                    id: "a".into()
                },
                ToolBoundary {
                    start: true,
                    id: "b".into()
                }
            ]
        );
        let b = claude_tool_boundaries(&json!({
            "type": "user",
            "message": { "content": [
                { "type": "tool_result", "tool_use_id": "b" },
                { "type": "tool_result", "tool_use_id": "a" }
            ]}
        }));
        assert_eq!(
            b,
            vec![
                ToolBoundary {
                    start: false,
                    id: "b".into()
                },
                ToolBoundary {
                    start: false,
                    id: "a".into()
                }
            ]
        );
        assert!(claude_tool_boundaries(&json!({
            "type": "assistant",
            "message": { "content": [{ "type": "tool_use" }] }
        }))
        .is_empty());
    }

    #[test]
    fn activity_classification() {
        use HarnessActivity::*;
        let ev = json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "name": "Bash"}]}});
        assert_eq!(
            claude_activity(
                &ev,
                &HarnessChunk::Progress {
                    note: "x".into(),
                    tool: None
                }
            ),
            Tool
        );
        let ev = json!({"type": "user", "message": {"content": [{"type": "tool_result"}]}});
        assert_eq!(claude_activity(&ev, &HarnessChunk::Heartbeat), Productive);
        assert_eq!(
            claude_activity(&json!({"type": "system"}), &HarnessChunk::Heartbeat),
            Model
        );
        assert_eq!(
            claude_activity(&json!({"type": "system"}), &HarnessChunk::Text("x".into())),
            Productive
        );
        let ev = json!({
            "type": "stream_event",
            "event": {"type": "content_block_delta", "delta": {"type": "thinking_delta", "thinking": "abc"}}
        });
        assert_eq!(claude_activity(&ev, &HarnessChunk::Heartbeat), Productive);
        let ev = json!({
            "type": "stream_event",
            "event": {"type": "content_block_delta", "delta": {"type": "thinking_delta", "thinking": " "}}
        });
        assert_eq!(claude_activity(&ev, &HarnessChunk::Heartbeat), Model);
        assert_eq!(
            claude_activity(&json!(null), &HarnessChunk::Heartbeat),
            Model
        );
        assert_eq!(
            claude_activity(&json!(null), &HarnessChunk::Text("x".into())),
            Productive
        );
    }

    fn cfg() -> ClaudeHarnessConfig {
        ClaudeHarnessConfig {
            bin: "claude".into(),
            model: "opus".into(),
            fallback_model: "sonnet".into(),
            reasoning_replay: None,
        }
    }

    fn bi<'a>(
        system_prompt: &'a str,
        tools_mode: Option<&'a ToolsMode>,
        system_prompt_file: Option<&'a str>,
        mcp_none: bool,
        foreground_mcp_config: Option<&'a str>,
        self_cmd: &'a [String],
        bounded: bool,
    ) -> BuildArgsInput<'a> {
        BuildArgsInput {
            system_prompt,
            tools_mode,
            system_prompt_file,
            mcp_none,
            foreground_mcp_config,
            self_cmd,
            bounded,
        }
    }

    fn arg_pair<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        let i = args.iter().position(|a| a == flag)?;
        args.get(i + 1).map(String::as_str)
    }

    #[test]
    fn injected_settings_deny_only_the_scheduler_tools() {
        let v: Value = serde_json::from_str(&claude_turn_settings(&["/bin/pb".into()])).unwrap();
        assert_eq!(
            v["permissions"]["deny"],
            json!(["CronCreate", "CronDelete", "CronList"])
        );
        assert_eq!(v["hooks"]["PreToolUse"][0]["matcher"], "Bash");
    }

    #[test]
    fn build_args_carries_settings_and_trim_flags() {
        let self_cmd = vec!["/bin/pb".to_string()];
        let args = build_args(&cfg(), bi("sys", None, None, false, None, &self_cmd, false));
        assert!(args.contains(&"--print".to_string()));
        assert_eq!(arg_pair(&args, "--model"), Some("opus"));
        assert_eq!(arg_pair(&args, "--fallback-model"), Some("sonnet"));
        assert_eq!(arg_pair(&args, "--disallowedTools"), Some("Workflow,Task"));
        assert!(args.contains(&"--disable-slash-commands".to_string()));
        assert!(args.contains(&"--exclude-dynamic-system-prompt-sections".to_string()));
        assert!(args.contains(&"--strict-mcp-config".to_string()));
        assert_eq!(arg_pair(&args, "--mcp-config"), Some(EMPTY_MCP_CONFIG));
        assert_eq!(arg_pair(&args, "--system-prompt"), Some("sys"));
        let settings = arg_pair(&args, "--settings").unwrap();
        let parsed: Value = serde_json::from_str(settings).unwrap();
        assert_eq!(
            parsed["permissions"]["deny"],
            json!(["CronCreate", "CronDelete", "CronList"])
        );
        assert!(!args.iter().any(|a| a == "--tools"));
    }

    #[test]
    fn build_args_tools_mode_shapes() {
        let self_cmd = vec!["/bin/pb".to_string()];
        let none = build_args(
            &cfg(),
            bi(
                "sys",
                Some(&ToolsMode::None),
                None,
                false,
                None,
                &self_cmd,
                false,
            ),
        );
        assert_eq!(arg_pair(&none, "--tools"), Some(""));
        let allow = build_args(
            &cfg(),
            bi(
                "sys",
                Some(&ToolsMode::Allow(vec!["Bash".into(), "Read".into()])),
                None,
                false,
                None,
                &self_cmd,
                false,
            ),
        );
        assert_eq!(arg_pair(&allow, "--tools"), Some("Bash,Read"));
        let empty = build_args(
            &cfg(),
            bi(
                "sys",
                Some(&ToolsMode::Allow(vec![])),
                None,
                false,
                None,
                &self_cmd,
                false,
            ),
        );
        assert!(!empty.iter().any(|a| a == "--tools"));
    }

    #[test]
    fn build_args_mcp_none_and_foreground_config() {
        let self_cmd = vec!["/bin/pb".to_string()];
        let none = build_args(
            &cfg(),
            bi(
                "sys",
                None,
                None,
                true,
                Some("{\"custom\":1}"),
                &self_cmd,
                false,
            ),
        );
        assert_eq!(arg_pair(&none, "--mcp-config"), Some(EMPTY_MCP_CONFIG));
        let fg = build_args(
            &cfg(),
            bi(
                "sys",
                None,
                None,
                false,
                Some("{\"custom\":1}"),
                &self_cmd,
                false,
            ),
        );
        assert_eq!(arg_pair(&fg, "--mcp-config"), Some("{\"custom\":1}"));
    }

    #[test]
    fn build_args_bounded_uses_bounded_settings_and_security_mcp() {
        let self_cmd = vec!["/bin/pb".to_string()];
        let settings = claude_bounded_settings();
        assert_eq!(settings["enableAllProjectMcpServers"], json!(false));
        assert_eq!(
            settings["permissions"]["allow"],
            json!(["mcp__phantombot__sandbox", "mcp__phantombot__broker"])
        );
        let deny = settings["permissions"]["deny"].as_array().unwrap();
        assert!(deny.iter().any(|d| d == "Bash"));
        assert!(deny.iter().any(|d| d == "CronCreate"));

        let mcp = security_mcp_config(&self_cmd);
        let v: Value = serde_json::from_str(&mcp).unwrap();
        assert_eq!(v["mcpServers"]["phantombot"]["type"], "stdio");
        assert_eq!(v["mcpServers"]["phantombot"]["command"], "/bin/pb");
        assert_eq!(
            v["mcpServers"]["phantombot"]["args"],
            json!(["__security_mcp"])
        );
    }

    #[test]
    fn build_args_system_prompt_file_and_empty_fallback() {
        let self_cmd = vec!["/bin/pb".to_string()];
        let mut c = cfg();
        c.fallback_model = String::new();
        let args = build_args(
            &c,
            bi(
                "sys",
                None,
                Some("/tmp/p.md"),
                false,
                None,
                &self_cmd,
                false,
            ),
        );
        assert_eq!(arg_pair(&args, "--system-prompt-file"), Some("/tmp/p.md"));
        assert!(!args.iter().any(|a| a == "--system-prompt"));
        assert!(!args.iter().any(|a| a == "--fallback-model"));
    }

    #[test]
    fn build_args_byte_identical_settings_json() {
        let self_cmd = vec!["/bin/pb".to_string()];
        assert_eq!(
            claude_turn_settings(&self_cmd),
            "{\"permissions\":{\"deny\":[\"CronCreate\",\"CronDelete\",\"CronList\"]},\"hooks\":{\"PreToolUse\":[{\"matcher\":\"Bash\",\"hooks\":[{\"type\":\"command\",\"command\":\"\\\"/bin/pb\\\" \\\"__body_guard\\\"\",\"timeout\":10}]}]}}"
        );
        assert_eq!(
            security_mcp_config(&self_cmd),
            "{\"mcpServers\":{\"phantombot\":{\"type\":\"stdio\",\"command\":\"/bin/pb\",\"args\":[\"__security_mcp\"]}}}"
        );
    }

    fn fake_claude(name: &str, body: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "pb-claude-test-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("claude");
        std::fs::write(&bin, format!("#!/bin/sh\n{body}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        (dir, bin)
    }

    #[test]
    fn available_checks_absolute_bin() {
        let (dir, bin) = fake_claude("avail", "exit 0");
        let mut c = cfg();
        c.bin = bin.to_string_lossy().into_owned();
        assert!(ClaudeHarness::with_platform(c.clone(), "linux").available());
        c.bin = dir.join("missing").to_string_lossy().into_owned();
        assert!(!ClaudeHarness::with_platform(c.clone(), "linux").available());
        c.bin = "claude".into();
        assert!(ClaudeHarness::with_platform(c, "linux").available());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invoke_streams_text_and_done_with_env() {
        let (dir, bin) = fake_claude(
            "stream",
            r#"cat >/dev/null
printf '%s\n' "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"trusted=$PHANTOMBOT_TRUSTED persona=$PHANTOMBOT_PERSONA\"}]}}"
printf '%s\n' '{"type":"result","subtype":"success","is_error":false}'"#,
        );
        let mut c = cfg();
        c.bin = bin.to_string_lossy().into_owned();
        c.fallback_model = String::new();
        let harness = ClaudeHarness::with_platform(c, "linux");
        let req = HarnessRequest {
            system_prompt: "sys".into(),
            user_message: "hi".into(),
            persona: Some("omar".into()),
            trusted: true,
            idle_timeout_ms: 5_000,
            hard_timeout_ms: Some(10_000),
            working_dir: Some(dir.clone()),
            ..Default::default()
        };
        let chunks: Vec<HarnessChunk> = harness.invoke(req).collect();
        assert!(
            chunks
                .iter()
                .any(|c| matches!(c, HarnessChunk::Text(t) if t == "trusted=1 persona=omar")),
            "{chunks:?}"
        );
        let done = chunks
            .iter()
            .find_map(|c| match c {
                HarnessChunk::Done { meta, .. } => Some(meta.clone()),
                _ => None,
            })
            .expect("done chunk");
        assert_eq!(
            done.get("harnessId").and_then(Value::as_str),
            Some("claude")
        );
        assert_eq!(done.get("model").and_then(Value::as_str), Some("opus"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_foreground_turn_carries_the_proxy_and_the_personas_secrets() {
        use crate::engine_scope::{run_in_engine_scope, EngineScope};
        let (dir, bin) = fake_claude(
            "tools",
            "cat >/dev/null; d=${0%/*}; printf '%s\\n' \"$@\" > $d/args; env > $d/env",
        );
        let persona = dir.join("data/phantombot/personas/kai");
        std::fs::create_dir_all(&persona).unwrap();
        let vault = crate::vault::resolve::open_or_create(&persona).unwrap();
        vault.set("GITHUB_PAT", "ghp").unwrap();
        let at = |d: &str| dir.join(d).display().to_string();
        let harness = ClaudeHarness::with_platform(
            ClaudeHarnessConfig {
                bin: bin.to_string_lossy().into_owned(),
                ..cfg()
            },
            "linux",
        );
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
    fn invoke_untrusted_turn_clears_trusted_env() {
        let (dir, bin) = fake_claude(
            "untrusted",
            r#"cat >/dev/null
printf '%s\n' "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"trusted=${PHANTOMBOT_TRUSTED:-unset}\"}]}}"
printf '%s\n' '{"type":"result","subtype":"success","is_error":false}'"#,
        );
        let mut c = cfg();
        c.bin = bin.to_string_lossy().into_owned();
        let harness = ClaudeHarness::with_platform(c, "linux");
        let req = HarnessRequest {
            system_prompt: "sys".into(),
            user_message: "hi".into(),
            trusted: false,
            idle_timeout_ms: 5_000,
            hard_timeout_ms: Some(10_000),
            working_dir: Some(dir.clone()),
            ..Default::default()
        };
        let chunks: Vec<HarnessChunk> = harness.invoke(req).collect();
        assert!(
            chunks
                .iter()
                .any(|c| matches!(c, HarnessChunk::Text(t) if t == "trusted=unset")),
            "{chunks:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invoke_missing_bin_is_a_recoverable_error_chunk() {
        let mut c = cfg();
        c.bin = "/definitely/missing/claude".into();
        let harness = ClaudeHarness::with_platform(c, "linux");
        let req = HarnessRequest {
            system_prompt: "sys".into(),
            user_message: "hi".into(),
            idle_timeout_ms: 5_000,
            ..Default::default()
        };
        let chunks: Vec<HarnessChunk> = harness.invoke(req).collect();
        assert!(
            matches!(&chunks[0], HarnessChunk::Error(e) if e.recoverable),
            "{chunks:?}"
        );
    }
}
