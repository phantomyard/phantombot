//! The Pi harness (src/harnesses/pi.ts).
//!
//! Spawns `pi --print --mode json` with the system prompt and the full rendered
//! payload ALWAYS spilled to temp files (`--system-prompt <file>` and an
//! `@<file>` positional): pi ignores stdin in `--print` mode, and as the last
//! harness in the chain it must swallow whatever context the primary was
//! chewing. There is deliberately NO maxPayloadBytes.
//!
//! Ported in R3: the pure half (`parse_pi_event`, `pi_tool_boundary`,
//! `pi_activity`, `routing_models_for_child`, `with_max_old_space_size`,
//! `provider_env_var`), the host-mode `invoke` (argv, env, runner wiring) and
//! `build_args`. The NATIVE engine (embedded pi command, native agent dir,
//! auth-store strip, custom-provider models.json, jev router, coder-swap
//! ladder) waits on the embedded-pi + config-loader modules (R4/R6); a native
//! invoke returns a recoverable error chunk until then.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Map, Value};

use crate::config::PiRouting;
use crate::js;
use crate::turn::argv_files::{create_harness_temp_dir, HarnessTempDir};
use crate::turn::env;
use crate::turn::harness::{
    ChunkStream, Harness, HarnessChunk, HarnessError, HarnessModelInfo, HarnessRequest,
    ParseEventResult, ReasoningCapture, ToolsMode,
};
use crate::turn::killer::HarnessActivity;
use crate::turn::payload::render_conversation_payload;
use crate::turn::proc::spawn_in_new_session;
use crate::turn::runner::{
    run_harness_process, HarnessProcessSpec, ReasoningReplayOverrides, ToolBoundary,
};
use crate::turn::tool_note::{build_tool_call, ToolCallDetail};

pub const EXPECTED_PI_HEAP_MB: u64 = 2_048;
pub const ENV_PI_PROVIDER: &str = "PHANTOMBOT_PI_PROVIDER";
pub const ENV_PI_API_KEY: &str = "PHANTOMBOT_PI_API_KEY";
pub const ENV_PI_KEY_ENV: &str = "PHANTOMBOT_PI_KEY_ENV";
pub const ENV_PHANTOMBOT_TMP_DIR: &str = "PHANTOMBOT_TMP_DIR";
pub const ENV_ROUTING_JSON: &str = "PHANTOMBOT_ROUTING_JSON";
pub const ENV_PBOT_TOOLS: &str = "PHANTOMBOT_PBOT_TOOLS";
pub const ENV_SECURITY_SESSION: &str = "PHANTOMBOT_SECURITY_SESSION";
pub const ENV_PHANTOMBOT_PI_COMMAND: &str = "PHANTOMBOT_PI_COMMAND";

/// `PI_PROVIDER_CATALOG` (src/lib/piModels.ts) + `CUSTOM_PROVIDERS`:
/// provider id -> the native API-key env var pi resolves the key from.
pub const PI_PROVIDER_ENV: &[(&str, &str)] = &[
    ("anthropic", "ANTHROPIC_API_KEY"),
    ("ant-ling", "ANT_LING_API_KEY"),
    ("azure-openai-responses", "AZURE_OPENAI_API_KEY"),
    ("openai", "OPENAI_API_KEY"),
    ("deepseek", "DEEPSEEK_API_KEY"),
    ("nvidia", "NVIDIA_API_KEY"),
    ("google", "GEMINI_API_KEY"),
    ("mistral", "MISTRAL_API_KEY"),
    ("groq", "GROQ_API_KEY"),
    ("cerebras", "CEREBRAS_API_KEY"),
    ("cloudflare-ai-gateway", "CLOUDFLARE_API_KEY"),
    ("cloudflare-workers-ai", "CLOUDFLARE_API_KEY"),
    ("xai", "XAI_API_KEY"),
    ("openrouter", "OPENROUTER_API_KEY"),
    ("vercel-ai-gateway", "AI_GATEWAY_API_KEY"),
    ("zai", "ZAI_API_KEY"),
    ("zai-coding-cn", "ZAI_CODING_CN_API_KEY"),
    ("opencode", "OPENCODE_API_KEY"),
    ("opencode-go", "OPENCODE_API_KEY"),
    ("huggingface", "HF_TOKEN"),
    ("fireworks", "FIREWORKS_API_KEY"),
    ("together", "TOGETHER_API_KEY"),
    ("kimi-coding", "KIMI_API_KEY"),
    ("minimax", "MINIMAX_API_KEY"),
    ("minimax-cn", "MINIMAX_CN_API_KEY"),
    ("xiaomi", "XIAOMI_API_KEY"),
    ("xiaomi-token-plan-cn", "XIAOMI_TOKEN_PLAN_CN_API_KEY"),
    ("xiaomi-token-plan-ams", "XIAOMI_TOKEN_PLAN_AMS_API_KEY"),
    ("xiaomi-token-plan-sgp", "XIAOMI_TOKEN_PLAN_SGP_API_KEY"),
    // CUSTOM_PROVIDERS (issue #694)
    ("openai-compatible", "OPENAI_COMPATIBLE_API_KEY"),
    ("phantomops", "PHANTOOPS_API_KEY"),
];

/// `providerEnvVar`: the provider's native API-key env var, if known.
pub fn provider_env_var(provider_id: &str) -> Option<&'static str> {
    PI_PROVIDER_ENV
        .iter()
        .find(|(id, _)| *id == provider_id)
        .map(|(_, env_var)| *env_var)
}

/// `PiHarnessConfig.mode`: native = the engine embedded in this binary, host =
/// the host's own `pi` (`pi-host`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PiMode {
    Native,
    Host,
}

/// `PiHarnessConfig`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PiHarnessConfig {
    pub id: Option<String>,
    pub bin: String,
    pub mode: Option<PiMode>,
    /// Native only: override the embedded-pi argv prefix (test seam).
    pub command: Option<Vec<String>>,
    pub routing: Option<PiRouting>,
    pub api_key_env: Option<String>,
    pub max_old_space_mb: Option<u64>,
    /// The Jev brain-swap router (issue #597); consumed by the native engine.
    pub decision_model_router: Option<crate::turn::chain::DecisionModelRouter>,
    /// Narration-decay replay overrides. None = defaults (`DEFAULT_REASONING_REPLAY`).
    pub reasoning_replay: Option<ReasoningReplayOverrides>,
}

/// The per-attempt argv inputs (`PiHarness.buildArgs`).
pub struct PiBuildArgsInput<'a> {
    /// The spilled system-prompt file (`--system-prompt <file>`).
    pub system_prompt_file: &'a str,
    /// `@<payload file>` (always a temp file: pi reads it from argv).
    pub payload_arg: &'a str,
    /// This attempt's model (the coding swap, or the primary).
    pub model: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub tools_mode: Option<&'a ToolsMode>,
    /// Native-mode relayed key, when one resolved.
    pub pi_api_key: Option<&'a str>,
    /// The provider's native key env var (None ⇒ legacy `--api-key` argv).
    pub native_key_env: Option<&'a str>,
    pub security_session: bool,
    /// Managed capability-routing extension dir (native only).
    pub extension: Option<&'a str>,
}

/// Build the pi argv for ONE attempt. Everything except `--model` is
/// model-independent and rebuilt identically per attempt.
pub fn build_args(input: PiBuildArgsInput<'_>) -> Vec<String> {
    let PiBuildArgsInput {
        system_prompt_file,
        payload_arg,
        model,
        provider,
        tools_mode,
        pi_api_key,
        native_key_env,
        security_session,
        extension,
    } = input;
    let mut argv = base_args(system_prompt_file);
    if security_session {
        push_security_flags(&mut argv);
    }
    if let Some(ext) = extension {
        argv.push("--extension".into());
        argv.push(ext.to_string());
    }
    if let Some(p) = provider {
        argv.push("--provider".into());
        argv.push(p.to_string());
    }
    if let Some(m) = model {
        argv.push("--model".into());
        argv.push(m.to_string());
    }
    if matches!(tools_mode, Some(ToolsMode::None)) {
        argv.push("--no-tools".into());
    }
    if let Some(key) = pi_api_key {
        if native_key_env.is_none() {
            argv.push("--api-key".into());
            argv.push(key.to_string());
        }
    }
    argv.push(payload_arg.to_string());
    argv
}

/// `baseArgs` up to and including `--no-session` (+ the security flags).
fn base_args(system_prompt_file: &str) -> Vec<String> {
    let args: Vec<String> = vec![
        "--print".into(),
        "--mode".into(),
        "json".into(),
        "--system-prompt".into(),
        system_prompt_file.to_string(),
        "--offline".into(),
        "--no-session".into(),
    ];
    args
}

/// Add the bounded-turn flags (security session).
fn push_security_flags(args: &mut Vec<String>) {
    args.push("--no-extensions".into());
    args.push("--no-skills".into());
    args.push("--no-context-files".into());
    args.push("--no-prompt-templates".into());
    args.push("--tools".into());
    args.push("sandbox,broker".into());
}

/// `withMaxOldSpaceSize`: append the explicit cap (Node uses the last flag).
pub fn with_max_old_space_size(node_options: Option<&str>, max_old_space_mb: u64) -> String {
    let cap = format!("--max-old-space-size={max_old_space_mb}");
    match node_options.map(str::trim).filter(|s| !s.is_empty()) {
        Some(inherited) => format!("{inherited} {cap}"),
        None => cap,
    }
}

/// `routingModelsForChild`: the delegate-model subset the capability-routing
/// extension consumes (no coding model).
pub fn routing_models_for_child(routing: Option<&PiRouting>) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(r) = routing else {
        return out;
    };
    if let Some(primary) = r.primary_model.as_deref().map(str::trim) {
        if !primary.is_empty() {
            out.insert("primaryModel".into(), Value::String(primary.to_string()));
        }
    }
    if let Some(image) = r.image_model.as_deref().map(str::trim) {
        if !image.is_empty() {
            out.insert("imageModel".into(), Value::String(image.to_string()));
        }
    }
    out
}

fn str_field<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key).and_then(Value::as_str)
}

fn is_object(v: Option<&Value>) -> Option<&Map<String, Value>> {
    v.and_then(Value::as_object)
}

fn non_null(v: Option<&Value>) -> Option<&Value> {
    v.filter(|v| !v.is_null())
}

fn first_string<'a>(values: &[Option<&'a str>]) -> Option<&'a str> {
    values
        .iter()
        .flatten()
        .copied()
        .find(|s| !js::trim(s).is_empty())
}

fn extract_useful_arg_detail(args: Option<&Value>) -> Option<String> {
    let record = args.and_then(Value::as_object)?;
    for key in [
        "command",
        "cmd",
        "file_path",
        "filePath",
        "path",
        "query",
        "pattern",
        "prompt",
    ] {
        let Some(value) = record.get(key) else {
            continue;
        };
        if let Some(s) = value.as_str() {
            let trimmed = js::trim(s);
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        if let Some(items) = value.as_array() {
            let joined = items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ");
            let trimmed = js::trim(&joined);
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// `buildAssistantToolCall`: a named streaming tool-call record becomes a real
/// tool detail; a nameless one with useful args becomes `tool: <detail>`.
fn build_assistant_tool_call(ame: &Map<String, Value>) -> Option<ToolCallDetail> {
    let partial = is_object(ame.get("partial"));
    let tool_name = first_string(&[
        str_field(ame, "toolName"),
        str_field(ame, "tool_name"),
        str_field(ame, "name"),
        partial.and_then(|p| str_field(p, "toolName")),
        partial.and_then(|p| str_field(p, "tool_name")),
        partial.and_then(|p| str_field(p, "name")),
    ]);
    // JS `??`: null and undefined are both nullish.
    let args = non_null(ame.get("args"))
        .or_else(|| non_null(ame.get("input")))
        .or_else(|| partial.and_then(|p| non_null(p.get("args"))))
        .or_else(|| partial.and_then(|p| non_null(p.get("input"))))
        .or_else(|| partial.and_then(|p| non_null(p.get("parameters"))));
    if let Some(name) = tool_name {
        return Some(build_tool_call(Some(name), args));
    }
    let detail = extract_useful_arg_detail(args)?;
    Some(ToolCallDetail {
        title: format!("tool: {detail}"),
        kind: "other".into(),
        locations: Vec::new(),
        ..Default::default()
    })
}

/// `parsePiEvent`: one pi stream-json line → a chunk, a reasoning capture, or
/// nothing.
pub fn parse_pi_event(parsed: &Value) -> ParseEventResult {
    let Some(obj) = parsed.as_object() else {
        return ParseEventResult::None;
    };
    let ty = str_field(obj, "type");

    // tool_execution_start is a top-level event pi emits just before it invokes
    // a tool. Emit as progress so the channel flushes buffered narration first.
    if ty == Some("tool_execution_start") {
        // pi 0.79.x renamed `tool_name` → `toolName`; accept both.
        let tool_name = str_field(obj, "toolName").or_else(|| str_field(obj, "tool_name"));
        let args = obj.get("args").or_else(|| obj.get("input"));
        let tool = build_tool_call(tool_name, args);
        return ParseEventResult::Chunk(HarnessChunk::Progress {
            note: tool.title.clone(),
            tool: Some(tool),
        });
    }

    // Mid-run tool progress (the coder delegate forwarding its child): a
    // payload-less heartbeat (piActivity classifies it "tool").
    if ty == Some("tool_execution_update") {
        return ParseEventResult::Chunk(HarnessChunk::Heartbeat);
    }

    // turn_end is pi's end-of-turn COMPLETION signal: a payload-less `done`
    // marker so runHarnessProcess can tell a finished turn from an exit-0 that
    // stopped mid-task (issue #352). agent_end is deliberately NOT one.
    if ty == Some("turn_end") {
        return ParseEventResult::Chunk(HarnessChunk::Done {
            final_text: String::new(),
            final_segment: None,
            meta: Map::new(),
        });
    }

    if ty != Some("message_update") {
        return ParseEventResult::None;
    }

    let Some(ame) = obj.get("assistantMessageEvent").and_then(Value::as_object) else {
        // Bare `message_update` (usage only): a liveness heartbeat.
        return ParseEventResult::Chunk(HarnessChunk::Heartbeat);
    };

    let Some(ame_type) = str_field(ame, "type") else {
        return ParseEventResult::None;
    };

    if ame_type == "text_delta" {
        if let Some(delta) = str_field(ame, "delta") {
            if !delta.is_empty() {
                return ParseEventResult::Chunk(HarnessChunk::Text(delta.to_string()));
            }
        }
        return ParseEventResult::None;
    }

    if ame_type == "thinking_delta" {
        if let Some(delta) = str_field(ame, "delta") {
            if !js::trim(delta).is_empty() {
                return ParseEventResult::Capture(ReasoningCapture {
                    reasoning: Some(delta.to_string()),
                    redacted: false,
                    chunk: Some(HarnessChunk::Heartbeat),
                });
            }
        }
        return ParseEventResult::Chunk(HarnessChunk::Heartbeat);
    }

    if ame_type.starts_with("toolcall") || ame_type.starts_with("tool_use") {
        return match build_assistant_tool_call(ame) {
            Some(tool) => ParseEventResult::Chunk(HarnessChunk::Progress {
                note: tool.title.clone(),
                tool: Some(tool),
            }),
            None => ParseEventResult::Chunk(HarnessChunk::Heartbeat),
        };
    }

    // thinking_delta + anything else → heartbeat (content never surfaced).
    ParseEventResult::Chunk(HarnessChunk::Heartbeat)
}

/// `piToolBoundary`: pair tool_execution_start/end by tool call id.
pub fn pi_tool_boundary(parsed: &Value) -> Vec<ToolBoundary> {
    let Some(obj) = parsed.as_object() else {
        return Vec::new();
    };
    let ty = str_field(obj, "type");
    let start = match ty {
        Some("tool_execution_start") => true,
        Some("tool_execution_end") => false,
        _ => return Vec::new(),
    };
    let id = str_field(obj, "toolCallId").or_else(|| str_field(obj, "tool_call_id"));
    let Some(id) = id.filter(|id| !id.is_empty()) else {
        return Vec::new();
    };
    vec![ToolBoundary {
        start,
        id: id.to_string(),
    }]
}

/// `piActivity`: idle-watchdog classification.
pub fn pi_activity(parsed: &Value, chunk: &HarnessChunk) -> HarnessActivity {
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
    // tool_execution_start AND _update are genuine in-tool activity.
    let ty = str_field(obj, "type");
    if ty == Some("tool_execution_start") || ty == Some("tool_execution_update") {
        return HarnessActivity::Tool;
    }
    if let Some(ame) = obj.get("assistantMessageEvent").and_then(Value::as_object) {
        if let Some(ame_type) = str_field(ame, "type") {
            // Reasoning is PROGRESS, not just liveness (2026-11-03).
            if ame_type == "thinking_delta" {
                if let Some(delta) = str_field(ame, "delta") {
                    if !js::trim(delta).is_empty() {
                        return HarnessActivity::Productive;
                    }
                }
            }
            // toolcall_* / tool_use_* stream noise is the MODEL composing a
            // call, not execution (issue #641): model-class, bounded by the
            // thinking ceiling.
            if ame_type.starts_with("toolcall") || ame_type.starts_with("tool_use") {
                return HarnessActivity::Model;
            }
        }
    }
    if matches!(chunk, HarnessChunk::Heartbeat) {
        HarnessActivity::Model
    } else {
        HarnessActivity::Productive
    }
}

/// `renderPayload` (Pi): the conversation payload pi gets as its `@<file>`.
pub fn render_payload(req: &HarnessRequest) -> String {
    render_conversation_payload(
        &req.history,
        &req.epoch_turns,
        req.turn_context.as_deref(),
        &req.user_message,
    )
}

/// The `PiHarness` (src/harnesses/pi.ts).
pub struct PiHarness {
    pub config: PiHarnessConfig,
}

impl PiHarness {
    pub fn new(config: PiHarnessConfig) -> Self {
        Self { config }
    }

    pub fn mode(&self) -> PiMode {
        self.config.mode.unwrap_or(PiMode::Host)
    }

    /// `this.id`: `config.id ?? (mode === "native" ? "native" : "pi-host")`.
    pub fn id_value(&self) -> String {
        if let Some(id) = &self.config.id {
            return id.clone();
        }
        match self.mode() {
            PiMode::Native => "native".into(),
            PiMode::Host => "pi-host".into(),
        }
    }

    /// Routing applies to native mode only; a host pi decides for itself.
    fn routing(&self) -> Option<&PiRouting> {
        if self.mode() == PiMode::Native {
            self.config.routing.as_ref()
        } else {
            None
        }
    }

    /// `pbotToolsFor`: whether this spawn hosts the pbot_* tools.
    pub fn pbot_tools_for(&self, req: &HarnessRequest) -> bool {
        self.mode() == PiMode::Native
            && req.security_session.is_none()
            && !matches!(req.tools_mode, Some(ToolsMode::None))
            && !req.mcp_none
    }

    /// The argv prefix to spawn: the embedded engine, or the host binary.
    fn command(&self) -> Vec<String> {
        match self.mode() {
            PiMode::Native => match &self.config.command {
                Some(cmd) => cmd.clone(),
                // The embedded pi engine lands with R4/R6; callers in native
                // mode get a recoverable error chunk until then.
                None => Vec::new(),
            },
            PiMode::Host => vec![self.config.bin.clone()],
        }
    }
}

impl Harness for PiHarness {
    fn id(&self) -> &str {
        // The trait borrows; the computed id is stable for the harness's life.
        // `id_value` allocates, so keep the static-shape id on the config.
        if let Some(id) = &self.config.id {
            return id.as_str();
        }
        match self.mode() {
            PiMode::Native => "native",
            PiMode::Host => "pi-host",
        }
    }

    fn model_info(&self) -> Option<HarnessModelInfo> {
        if self.mode() != PiMode::Native {
            return Some(HarnessModelInfo {
                model: "(host pi configuration)".into(),
                ..Default::default()
            });
        }
        let r = self.routing();
        Some(HarnessModelInfo {
            model: r
                .and_then(|r| r.primary_model.clone())
                .unwrap_or_else(|| "(pi default)".into()),
            provider: r.and_then(|r| r.provider.clone()),
            coding_model: r.and_then(|r| r.coding_model.clone()),
            image_model: r.and_then(|r| r.image_model.clone()),
            fallback_model: None,
        })
    }

    fn supports_security_session(&self) -> bool {
        self.mode() == PiMode::Native
    }

    fn available(&self) -> bool {
        // The embedded engine ships inside this binary — it cannot be missing.
        if self.mode() == PiMode::Native {
            return true;
        }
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

    fn invoke(&self, raw_req: HarnessRequest) -> ChunkStream {
        if self.mode() == PiMode::Native {
            // Native mode needs the embedded-pi command + native agent dir +
            // auth-store strip + custom-provider models.json (R4/R6). Refuse
            // loudly as a recoverable error so the chain can fall through.
            let chunks = vec![HarnessChunk::Error(HarnessError {
                error: "pi.invoke native engine is not ported yet (embedded pi lands with R4/R6)"
                    .into(),
                recoverable: true,
                ..Default::default()
            })];
            return Box::new(chunks.into_iter());
        }

        // Host mode: no routing, no relayed key.
        let req = raw_req;
        let pbot_tools = false;
        let payload = render_payload(&req);
        let total_bytes = req.system_prompt.len() + payload.len();

        let temp: Option<HarnessTempDir> =
            match create_harness_temp_dir(req.tmp_base_dir.as_deref()) {
                Ok(t) => Some(t),
                Err(e) => {
                    let chunks = vec![HarnessChunk::Error(HarnessError {
                        error: format!("pi.invoke could not create temp dir: {e}"),
                        recoverable: true,
                        ..Default::default()
                    })];
                    return Box::new(chunks.into_iter());
                }
            };
        let temp_ref = temp.as_ref().expect("temp dir present");
        let system_prompt_arg = match temp_ref.file("system-prompt.md", &req.system_prompt) {
            Ok(p) => p.to_string_lossy().into_owned(),
            Err(e) => {
                drop(temp);
                let chunks = vec![HarnessChunk::Error(HarnessError {
                    error: format!("pi.invoke could not spill the system prompt: {e}"),
                    recoverable: true,
                    ..Default::default()
                })];
                return Box::new(chunks.into_iter());
            }
        };
        let payload_arg = match temp_ref.file("payload.md", &payload) {
            Ok(p) => format!("@{}", p.to_string_lossy()),
            Err(e) => {
                drop(temp);
                let chunks = vec![HarnessChunk::Error(HarnessError {
                    error: format!("pi.invoke could not spill the payload: {e}"),
                    recoverable: true,
                    ..Default::default()
                })];
                return Box::new(chunks.into_iter());
            }
        };

        let security_session = req.security_session.is_some();
        let mut args = base_args(&system_prompt_arg);
        if security_session {
            push_security_flags(&mut args);
        }
        if matches!(req.tools_mode, Some(ToolsMode::None)) {
            args.push("--no-tools".into());
        }
        args.push(payload_arg);

        // Env: daemon env + persona scoping (the vault layer lands with the
        // Rust config loader / R6). Host mode never gets phantombot's key.
        let base = env::process_env();
        let scratch = req
            .scratch_dir
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned());
        let mut child_env = env::with_persona_env(
            &base,
            req.persona.as_deref(),
            req.conversation.as_deref(),
            req.turn_id.as_deref(),
            scratch.as_deref(),
            req.trusted,
        );
        if pbot_tools {
            child_env.insert(ENV_PBOT_TOOLS.into(), "1".into());
        } else {
            child_env.remove(ENV_PBOT_TOOLS);
        }
        if let Some(max_mb) = self.config.max_old_space_mb {
            let next =
                with_max_old_space_size(child_env.get("NODE_OPTIONS").map(String::as_str), max_mb);
            child_env.insert("NODE_OPTIONS".into(), next);
        }
        child_env.insert(ENV_PI_PROVIDER.into(), String::new());
        child_env.insert(ENV_PI_API_KEY.into(), String::new());
        child_env.insert(ENV_PI_KEY_ENV.into(), String::new());
        child_env.insert(ENV_PHANTOMBOT_PI_COMMAND.into(), String::new());
        child_env.remove(ENV_SECURITY_SESSION);
        if let Some(session) = &req.security_session {
            child_env.insert(ENV_SECURITY_SESSION.into(), session.to_string());
        }
        if let Some(tmp_base) = &req.tmp_base_dir {
            child_env.insert(
                ENV_PHANTOMBOT_TMP_DIR.into(),
                tmp_base.to_string_lossy().into_owned(),
            );
        }

        // A sandboxed turn starts pi from a runtime-owned directory.
        let cwd: Option<PathBuf> = if security_session {
            Some(if cfg!(windows) {
                PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into()))
                    .join("System32")
            } else {
                PathBuf::from("/")
            })
        } else {
            req.working_dir.clone()
        };

        let mut argv = self.command();
        argv.extend(args);
        let proc: Arc<dyn crate::turn::runner::HarnessProcess> =
            match spawn_in_new_session(&argv, cwd.as_deref(), &child_env) {
                Ok(p) => Arc::new(p),
                Err(e) => {
                    drop(temp);
                    let chunks = vec![HarnessChunk::Error(HarnessError {
                        error: format!("pi.invoke spawn failed: {e}"),
                        recoverable: true,
                        ..Default::default()
                    })];
                    return Box::new(chunks.into_iter());
                }
            };

        let harness_id = self.id().to_string();
        let spec = HarnessProcessSpec {
            proc,
            req,
            harness_id: harness_id.clone(),
            // Pi delivers its payload via argv (stdin ignored).
            stdin_payload: None,
            parse_event: Box::new(parse_pi_event),
            tool_boundary: Some(Box::new(pi_tool_boundary)),
            reasoning_replay: Some(self.config.reasoning_replay.unwrap_or_default()),
            activity: Box::new(pi_activity),
            build_done_meta: Box::new(move |_, _| {
                let mut meta = Map::new();
                meta.insert("harnessId".into(), Value::String(harness_id.clone()));
                meta.insert("payloadBytes".into(), Value::Number(total_bytes.into()));
                meta
            }),
            progress_note_limit: None,
            on_non_json_line: None,
            on_stderr_line: None,
            flush_tail: false,
            // pi derives completion from turn_end (the `done` marker above).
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
    use serde_json::json;

    fn chunk(res: ParseEventResult) -> HarnessChunk {
        match res {
            ParseEventResult::Chunk(c) => c,
            other => panic!("expected chunk, got {other:?}"),
        }
    }

    #[test]
    fn pi_tool_boundaries_pair_by_id_and_ignore_unmatched() {
        assert_eq!(
            pi_tool_boundary(&json!({"type": "tool_execution_start", "toolCallId": "a"})),
            vec![ToolBoundary {
                start: true,
                id: "a".into()
            }]
        );
        assert_eq!(
            pi_tool_boundary(&json!({"type": "tool_execution_end", "tool_call_id": "b"})),
            vec![ToolBoundary {
                start: false,
                id: "b".into()
            }]
        );
        assert!(pi_tool_boundary(&json!({"type": "tool_execution_end"})).is_empty());
        assert!(
            pi_tool_boundary(&json!({"type": "tool_execution_start", "toolCallId": ""})).is_empty()
        );
    }

    #[test]
    fn text_delta_extracts_text() {
        let res = parse_pi_event(&json!({
            "type": "message_update",
            "assistantMessageEvent": {
                "type": "text_delta",
                "contentIndex": 1,
                "delta": "hi",
                "partial": {}
            },
            "message": {}
        }));
        assert_eq!(chunk(res), HarnessChunk::Text("hi".into()));
    }

    #[test]
    fn thinking_delta_is_payloadless_heartbeat_with_reasoning_capture() {
        let res = parse_pi_event(&json!({
            "type": "message_update",
            "assistantMessageEvent": {
                "type": "thinking_delta",
                "contentIndex": 0,
                "delta": "internal reasoning",
                "partial": {}
            },
            "message": {}
        }));
        match res {
            ParseEventResult::Capture(c) => {
                assert_eq!(c.reasoning.as_deref(), Some("internal reasoning"));
                assert_eq!(c.chunk, Some(HarnessChunk::Heartbeat));
                assert!(!c.redacted);
            }
            other => panic!("expected capture, got {other:?}"),
        }
    }

    #[test]
    fn tool_execution_start_progress_with_camel_and_snake_fields() {
        let c = chunk(parse_pi_event(&json!({
            "type": "tool_execution_start",
            "toolName": "bash"
        })));
        match c {
            HarnessChunk::Progress { note, tool } => {
                assert_eq!(note, "tool: bash");
                let tool = tool.unwrap();
                assert_eq!(tool.title, "tool: bash");
                assert_eq!(tool.name.as_deref(), Some("bash"));
                assert_eq!(tool.kind, "execute");
                assert!(tool.locations.is_empty());
            }
            other => panic!("expected progress, got {other:?}"),
        }

        let c = chunk(parse_pi_event(&json!({
            "type": "tool_execution_start",
            "tool_name": "run_shell_command"
        })));
        match c {
            HarnessChunk::Progress { note, tool } => {
                assert_eq!(note, "tool: run_shell_command");
                assert_eq!(tool.unwrap().name.as_deref(), Some("run_shell_command"));
            }
            other => panic!("expected progress, got {other:?}"),
        }
    }

    #[test]
    fn tool_execution_start_surfaces_args_in_the_note() {
        let c = chunk(parse_pi_event(&json!({
            "type": "tool_execution_start",
            "toolName": "bash",
            "args": { "command": "npm test" }
        })));
        match c {
            HarnessChunk::Progress { note, tool } => {
                assert_eq!(note, "bash: npm test");
                let tool = tool.unwrap();
                assert_eq!(tool.title, "bash: npm test");
                assert_eq!(tool.kind, "execute");
                assert_eq!(tool.program.as_deref(), Some("npm"));
                assert_eq!(tool.phrase.as_deref(), Some("Running tests"));
            }
            other => panic!("expected progress, got {other:?}"),
        }
    }

    #[test]
    fn tool_execution_start_without_a_name_is_bare_tool() {
        let c = chunk(parse_pi_event(&json!({"type": "tool_execution_start"})));
        match c {
            HarnessChunk::Progress { note, tool } => {
                assert_eq!(note, "tool");
                let tool = tool.unwrap();
                assert_eq!(tool.title, "tool");
                assert_eq!(tool.kind, "other");
                assert!(tool.name.is_none());
                assert!(tool.locations.is_empty());
            }
            other => panic!("expected progress, got {other:?}"),
        }
    }

    #[test]
    fn tool_execution_update_is_a_payloadless_heartbeat() {
        let c = chunk(parse_pi_event(&json!({
            "type": "tool_execution_update",
            "toolName": "coder",
            "toolCallId": "abc",
            "args": {},
            "partialResult": { "content": [{ "type": "text", "text": "coder: working…" }] }
        })));
        assert_eq!(c, HarnessChunk::Heartbeat);
    }

    #[test]
    fn anonymous_toolcall_and_tool_use_noise_is_heartbeat() {
        for ame_type in [
            "toolcall_start",
            "toolcall_delta",
            "toolcall_end",
            "tool_use_start",
            "tool_use_end",
            "tool_use",
        ] {
            let c = chunk(parse_pi_event(&json!({
                "type": "message_update",
                "assistantMessageEvent": { "type": ame_type, "contentIndex": 0 },
                "message": {}
            })));
            assert_eq!(c, HarnessChunk::Heartbeat, "{ame_type}");
        }
    }

    #[test]
    fn named_assistant_toolcall_is_progress() {
        let c = chunk(parse_pi_event(&json!({
            "type": "message_update",
            "assistantMessageEvent": {
                "type": "toolcall_start",
                "contentIndex": 0,
                "toolName": "bash",
                "args": { "command": "npm test" }
            },
            "message": {}
        })));
        match c {
            HarnessChunk::Progress { note, tool } => {
                assert_eq!(note, "bash: npm test");
                let tool = tool.unwrap();
                assert_eq!(tool.program.as_deref(), Some("npm"));
                assert_eq!(tool.phrase.as_deref(), Some("Running tests"));
            }
            other => panic!("expected progress, got {other:?}"),
        }
    }

    #[test]
    fn nameless_toolcall_with_useful_args_is_progress_other() {
        let c = chunk(parse_pi_event(&json!({
            "type": "message_update",
            "assistantMessageEvent": {
                "type": "toolcall_delta",
                "contentIndex": 0,
                "partial": { "input": { "file_path": "/tmp/example.txt" } }
            },
            "message": {}
        })));
        match c {
            HarnessChunk::Progress { note, tool } => {
                assert_eq!(note, "tool: /tmp/example.txt");
                let tool = tool.unwrap();
                assert_eq!(tool.title, "tool: /tmp/example.txt");
                assert_eq!(tool.kind, "other");
                assert!(tool.locations.is_empty());
            }
            other => panic!("expected progress, got {other:?}"),
        }
    }

    #[test]
    fn text_and_thinking_markers_are_heartbeats() {
        for ame_type in ["text_start", "text_end", "thinking_start", "thinking_end"] {
            let c = chunk(parse_pi_event(&json!({
                "type": "message_update",
                "assistantMessageEvent": { "type": ame_type, "contentIndex": 0 },
                "message": {}
            })));
            assert_eq!(c, HarnessChunk::Heartbeat, "{ame_type}");
        }
    }

    #[test]
    fn ignores_lifecycle_events() {
        for t in [
            "session",
            "agent_start",
            "turn_start",
            "agent_end",
            "agent_settled",
            "message_start",
            "message_end",
        ] {
            assert_eq!(
                parse_pi_event(&json!({ "type": t })),
                ParseEventResult::None,
                "{t}"
            );
        }
    }

    #[test]
    fn turn_end_is_a_payloadless_done_marker() {
        assert_eq!(
            chunk(parse_pi_event(
                &json!({ "type": "turn_end", "message": {}, "toolResults": [] })
            )),
            HarnessChunk::Done {
                final_text: String::new(),
                final_segment: None,
                meta: Map::new()
            }
        );
        assert_eq!(
            parse_pi_event(&json!({"type": "agent_end", "messages": []})),
            ParseEventResult::None
        );
    }

    #[test]
    fn empty_text_delta_is_ignored() {
        assert_eq!(
            parse_pi_event(&json!({
                "type": "message_update",
                "assistantMessageEvent": {
                    "type": "text_delta",
                    "contentIndex": 1,
                    "delta": "",
                    "partial": {}
                },
                "message": {}
            })),
            ParseEventResult::None
        );
    }

    #[test]
    fn malformed_input_is_none() {
        assert_eq!(parse_pi_event(&json!(null)), ParseEventResult::None);
        assert_eq!(parse_pi_event(&json!("string")), ParseEventResult::None);
        assert_eq!(parse_pi_event(&json!({})), ParseEventResult::None);
        assert_eq!(parse_pi_event(&json!({"type": 42})), ParseEventResult::None);
    }

    #[test]
    fn bare_message_update_is_a_model_heartbeat() {
        let parsed = json!({
            "type": "message_update",
            "usage": { "input": 0, "output": 0, "totalTokens": 0 }
        });
        let res = parse_pi_event(&parsed);
        assert_eq!(chunk(res.clone()), HarnessChunk::Heartbeat);
        let c = chunk(res);
        assert_eq!(pi_activity(&parsed, &c), HarnessActivity::Model);
    }

    #[test]
    fn activity_classification() {
        // tool_execution_update / _start are in-tool activity.
        let parsed = json!({"type": "tool_execution_update", "toolName": "coder"});
        assert_eq!(
            pi_activity(&parsed, &HarnessChunk::Heartbeat),
            HarnessActivity::Tool
        );
        let parsed = json!({"type": "tool_execution_start", "toolName": "coder"});
        assert_eq!(
            pi_activity(&parsed, &HarnessChunk::Heartbeat),
            HarnessActivity::Tool
        );
        // A plain thinking heartbeat stays model.
        let parsed = json!({
            "type": "message_update",
            "assistantMessageEvent": { "type": "thinking_delta", "contentIndex": 0 },
            "message": {}
        });
        assert_eq!(
            pi_activity(&parsed, &HarnessChunk::Heartbeat),
            HarnessActivity::Model
        );
        // toolcall_* stream noise is model, not tool (issue #641).
        for ame_type in [
            "toolcall_start",
            "toolcall_delta",
            "toolcall_end",
            "tool_use_start",
            "tool_use_end",
            "tool_use",
        ] {
            let parsed = json!({
                "type": "message_update",
                "assistantMessageEvent": { "type": ame_type, "contentIndex": 0 },
                "message": {}
            });
            assert_eq!(
                pi_activity(&parsed, &HarnessChunk::Heartbeat),
                HarnessActivity::Model,
                "{ame_type}"
            );
        }
        // A NAMED toolcall is still model — composition, not execution.
        let parsed = json!({
            "type": "message_update",
            "assistantMessageEvent": {
                "type": "toolcall_start",
                "contentIndex": 0,
                "toolName": "bash",
                "args": { "command": "npm test" }
            },
            "message": {}
        });
        let res = chunk(parse_pi_event(&parsed));
        assert!(matches!(res, HarnessChunk::Progress { .. }));
        assert_eq!(pi_activity(&parsed, &res), HarnessActivity::Model);
        // Text is productive.
        assert_eq!(
            pi_activity(
                &json!({"type": "message_update"}),
                &HarnessChunk::Text("hi".into())
            ),
            HarnessActivity::Productive
        );
    }

    #[test]
    fn with_max_old_space_size_appends_the_cap() {
        assert_eq!(
            with_max_old_space_size(Some("--max-old-space-size=512"), 2048),
            "--max-old-space-size=512 --max-old-space-size=2048"
        );
        assert_eq!(
            with_max_old_space_size(None, 2048),
            "--max-old-space-size=2048"
        );
        assert_eq!(
            with_max_old_space_size(Some("   "), 1024),
            "--max-old-space-size=1024"
        );
        assert_eq!(
            with_max_old_space_size(Some("--trace-gc --max-old-space-size=512"), 2048),
            "--trace-gc --max-old-space-size=512 --max-old-space-size=2048"
        );
    }

    #[test]
    fn routing_models_for_child_drops_blank_and_coding() {
        let r = PiRouting {
            provider: Some("openrouter".into()),
            base_url: None,
            primary_model: Some("  p  ".into()),
            image_model: Some("".into()),
            coding_model: Some("c".into()),
            use_local_config: None,
        };
        let m = routing_models_for_child(Some(&r));
        assert_eq!(m.get("primaryModel"), Some(&json!("p")));
        assert!(m.get("imageModel").is_none());
        assert!(m.get("codingModel").is_none());
        assert!(routing_models_for_child(None).is_empty());
    }

    #[test]
    fn provider_env_var_lookup() {
        assert_eq!(provider_env_var("openrouter"), Some("OPENROUTER_API_KEY"));
        assert_eq!(
            provider_env_var("openai-compatible"),
            Some("OPENAI_COMPATIBLE_API_KEY")
        );
        assert_eq!(provider_env_var("phantomops"), Some("PHANTOOPS_API_KEY"));
        assert_eq!(provider_env_var("nope"), None);
    }

    #[test]
    fn build_args_order_matches_ts() {
        let args = build_args(PiBuildArgsInput {
            system_prompt_file: "/tmp/sp.md",
            payload_arg: "@/tmp/payload.md",
            model: Some("m1"),
            provider: Some("openrouter"),
            tools_mode: None,
            pi_api_key: None,
            native_key_env: None,
            security_session: false,
            extension: None,
        });
        assert_eq!(
            args,
            vec![
                "--print",
                "--mode",
                "json",
                "--system-prompt",
                "/tmp/sp.md",
                "--offline",
                "--no-session",
                "--provider",
                "openrouter",
                "--model",
                "m1",
                "@/tmp/payload.md"
            ]
        );
    }

    #[test]
    fn build_args_tools_none_and_legacy_api_key() {
        let args = build_args(PiBuildArgsInput {
            system_prompt_file: "/tmp/sp.md",
            payload_arg: "@/tmp/p.md",
            model: None,
            provider: Some("weird"),
            tools_mode: Some(&ToolsMode::None),
            pi_api_key: Some("sk-x"),
            native_key_env: None,
            security_session: false,
            extension: Some("/ext"),
        });
        let joined = args.join(" ");
        assert!(joined
            .contains("--extension /ext --provider weird --no-tools --api-key sk-x @/tmp/p.md"));
        assert!(!joined.contains("--model"));

        // A catalog provider's key travels via env, never argv.
        let args = build_args(PiBuildArgsInput {
            system_prompt_file: "/tmp/sp.md",
            payload_arg: "@/tmp/p.md",
            model: None,
            provider: Some("openrouter"),
            tools_mode: None,
            pi_api_key: Some("sk-x"),
            native_key_env: Some("OPENROUTER_API_KEY"),
            security_session: false,
            extension: None,
        });
        assert!(!args.iter().any(|a| a == "--api-key"));
    }

    #[test]
    fn host_mode_model_info_and_id() {
        let h = PiHarness::new(PiHarnessConfig {
            bin: "pi".into(),
            ..Default::default()
        });
        assert_eq!(h.id(), "pi-host");
        assert_eq!(h.model_info().unwrap().model, "(host pi configuration)");
        assert!(!h.supports_security_session());

        let h = PiHarness::new(PiHarnessConfig {
            id: Some("pi-primary".into()),
            mode: Some(PiMode::Native),
            routing: Some(PiRouting {
                provider: Some("openrouter".into()),
                primary_model: Some("p".into()),
                coding_model: Some("c".into()),
                image_model: Some("i".into()),
                ..Default::default()
            }),
            ..Default::default()
        });
        assert_eq!(h.id(), "pi-primary");
        let info = h.model_info().unwrap();
        assert_eq!(info.model, "p");
        assert_eq!(info.provider.as_deref(), Some("openrouter"));
        assert_eq!(info.coding_model.as_deref(), Some("c"));
        assert_eq!(info.image_model.as_deref(), Some("i"));
        assert!(h.supports_security_session());
        assert!(h.available());
    }

    #[test]
    fn pbot_tools_for_rules() {
        let h = PiHarness::new(PiHarnessConfig {
            mode: Some(PiMode::Native),
            ..Default::default()
        });
        let req = HarnessRequest::default();
        assert!(h.pbot_tools_for(&req));
        assert!(!h.pbot_tools_for(&HarnessRequest {
            security_session: Some(json!({})),
            ..Default::default()
        }));
        assert!(!h.pbot_tools_for(&HarnessRequest {
            tools_mode: Some(ToolsMode::None),
            ..Default::default()
        }));
        assert!(!h.pbot_tools_for(&HarnessRequest {
            mcp_none: true,
            ..Default::default()
        }));
        let host = PiHarness::new(PiHarnessConfig::default());
        assert!(!host.pbot_tools_for(&req));
    }

    #[test]
    fn render_payload_matches_conversation_payload() {
        use crate::turn::harness::{HistoryRole, HistoryTurn};
        let req = HarnessRequest {
            history: vec![HistoryTurn {
                role: HistoryRole::Assistant,
                text: "a".into(),
            }],
            user_message: "hi".into(),
            ..Default::default()
        };
        assert_eq!(
            render_payload(&req),
            "<previous_response>\na\n</previous_response>\n\nhi"
        );
    }

    #[test]
    fn native_invoke_refuses_with_recoverable_error() {
        let h = PiHarness::new(PiHarnessConfig {
            mode: Some(PiMode::Native),
            ..Default::default()
        });
        let chunks: Vec<HarnessChunk> = h.invoke(HarnessRequest::default()).collect();
        match &chunks[..] {
            [HarnessChunk::Error(e)] => {
                assert!(e.recoverable);
                assert!(e.error.contains("native engine is not ported yet"));
            }
            other => panic!("expected one error chunk, got {other:?}"),
        }
    }
}
