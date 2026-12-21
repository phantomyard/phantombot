//! The harness contract (src/harnesses/types.ts). One implementation per AI
//! CLI; the tool loop runs inside the subprocess and phantombot only sees the
//! chunks that come back out.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// `HistoryTurn.role`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryRole {
    User,
    Assistant,
}

/// `HistoryTurn`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryTurn {
    pub role: HistoryRole,
    pub text: String,
}

/// `PromptEpochTurn` (payload.ts): a completed cache-epoch turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpochTurn {
    pub turn_context: String,
    pub user_message: String,
    pub assistant_message: String,
}

/// `HarnessRequest.toolsMode`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolsMode {
    /// Zero tools (claude/pi) or read-only (codex): the threat judge.
    None,
    /// Positive grant of named built-ins; only claude honours it.
    Allow(Vec<String>),
}

/// The `AbortSignal` a channel's /stop fires. Cloned into the harness runner.
#[derive(Debug, Clone, Default)]
pub struct AbortSignal(Arc<AtomicBool>);

impl AbortSignal {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn abort(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
    pub fn is_aborted(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// `HarnessRequest`. Timeouts in ms, as in TypeScript.
#[derive(Debug, Clone, Default)]
pub struct HarnessRequest {
    pub system_prompt: String,
    pub turn_context: Option<String>,
    pub epoch_turns: Vec<EpochTurn>,
    pub user_message: String,
    pub history: Vec<HistoryTurn>,
    pub persona: Option<String>,
    pub conversation: Option<String>,
    pub turn_id: Option<String>,
    pub working_dir: Option<PathBuf>,
    pub tmp_base_dir: Option<PathBuf>,
    pub scratch_dir: Option<PathBuf>,
    pub trusted: bool,
    pub idle_timeout_ms: u64,
    pub hard_timeout_ms: Option<u64>,
    pub soft_timeout_ms: Option<u64>,
    pub tool_timeout_ms: Option<u64>,
    pub thinking_timeout_ms: Option<u64>,
    pub startup_timeout_ms: Option<u64>,
    pub signal: Option<AbortSignal>,
    pub tools_mode: Option<ToolsMode>,
    /// `mcpMode: "none"`.
    pub mcp_none: bool,
    /// `securitySession`: typed by R4 (security/types.ts).
    pub security_session: Option<serde_json::Value>,
}

/// `ToolCallDetail` (toolNote.ts): ACP kind + clickable locations.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ToolCallDetail {
    pub kind: String,
    pub locations: Vec<String>,
}

/// Why the kill coordinator killed the subprocess (`killCause`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillCause {
    Timeout,
    Idle,
    Tool,
    Startup,
    Aborted,
    Policy,
    Abandoned,
    Soft,
}

impl KillCause {
    pub fn as_str(self) -> &'static str {
        match self {
            KillCause::Timeout => "timeout",
            KillCause::Idle => "idle",
            KillCause::Tool => "tool",
            KillCause::Startup => "startup",
            KillCause::Aborted => "aborted",
            KillCause::Policy => "policy",
            KillCause::Abandoned => "abandoned",
            KillCause::Soft => "soft",
        }
    }
}

/// The `error` variant of `HarnessChunk`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HarnessError {
    pub error: String,
    /// true = try the next harness; false = abort the turn.
    pub recoverable: bool,
    pub http_status: Option<u16>,
    pub retry_after_ms: Option<u64>,
    /// Terminal policy violation: suppress all further output.
    pub terminal: bool,
    pub kill_cause: Option<KillCause>,
    pub tool_in_flight_at_kill: bool,
    /// Set only by the orchestrator's soft-deadline path.
    pub tool_calls_so_far: Vec<String>,
    /// Last ~20 stderr lines, each capped at 500 chars.
    pub stderr_tail: Vec<String>,
    pub exit_code: Option<i32>,
    pub signal_code: Option<String>,
}

/// `HarnessChunk`.
#[derive(Debug, Clone, PartialEq)]
pub enum HarnessChunk {
    Text(String),
    Heartbeat,
    Progress {
        note: String,
        tool: Option<ToolCallDetail>,
    },
    /// Model-reasoning replay: live surface only, never persisted.
    Replay(String),
    Done {
        final_text: String,
        final_segment: Option<String>,
        meta: serde_json::Map<String, serde_json::Value>,
    },
    Error(HarnessError),
}

/// What a harness parser hands back when a stream event carries reasoning
/// (`ReasoningCapture`, reasoningReplay.ts). `reasoning` is always model-written
/// text; `chunk` is processed downstream as if the parser had returned it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ReasoningCapture {
    pub reasoning: Option<String>,
    /// The stream carried a `redacted_thinking` block (claude).
    pub redacted: bool,
    pub chunk: Option<HarnessChunk>,
}

/// `ParseEventResult`: a normal chunk, a reasoning capture, or nothing.
#[derive(Debug, Clone, PartialEq)]
pub enum ParseEventResult {
    Chunk(HarnessChunk),
    Capture(ReasoningCapture),
    None,
}

/// `HarnessModelInfo`: presentational only (/status, /model).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HarnessModelInfo {
    pub model: String,
    pub provider: Option<String>,
    pub coding_model: Option<String>,
    pub image_model: Option<String>,
    pub fallback_model: Option<String>,
}

/// The chunk stream `invoke` returns; consumed until `Done` or `Error`.
pub type ChunkStream = Box<dyn Iterator<Item = HarnessChunk> + Send>;

/// `Harness`.
pub trait Harness: Send + Sync {
    /// Stable identifier (the chain id).
    fn id(&self) -> &str;
    fn model_info(&self) -> Option<HarnessModelInfo> {
        None
    }
    /// Payload budget in bytes (pi: ARG_MAX). None = unbounded.
    fn max_payload_bytes(&self) -> Option<u64> {
        None
    }
    fn supports_security_session(&self) -> bool {
        false
    }
    /// Is the binary present and minimally callable?
    fn available(&self) -> bool;
    fn invoke(&self, req: HarnessRequest) -> ChunkStream;
}
