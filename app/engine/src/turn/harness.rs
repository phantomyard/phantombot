//! The harness contract (src/harnesses/types.ts). One implementation per AI
//! CLI; the tool loop runs inside the subprocess and phantombot only sees the
//! chunks that come back out.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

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
///
/// Carries the abort REASON alongside the flag: TS calls
/// `controller.abort("stop")` / `abort("reset")`, and the reset reason is
/// load-bearing — `turn::interrupted::persist_interrupted_turn` skips when the
/// folded reason is `"reset"` so a synthetic interrupted pair is not written
/// above the watermark `/reset` just set. A parameterless `abort()` folds to
/// `"aborted"`, the DOM default.
#[derive(Debug, Clone, Default)]
pub struct AbortSignal {
    aborted: Arc<AtomicBool>,
    reason: Arc<Mutex<Option<String>>>,
}

impl AbortSignal {
    pub fn new() -> Self {
        Self::default()
    }
    /// `controller.abort()` with no argument — the DOM default reason.
    pub fn abort(&self) {
        self.abort_with_reason("aborted");
    }
    /// `controller.abort(reason)` — e.g. `"stop"` or `"reset"`.
    pub fn abort_with_reason(&self, reason: &str) {
        *self.reason.lock().unwrap() = Some(reason.to_string());
        self.aborted.store(true, Ordering::SeqCst);
    }
    pub fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }
    /// `abortReasonString(signal.reason)` folded to a plain string: `None`
    /// until aborted, then the given reason (or `"aborted"` for a
    /// parameterless abort).
    pub fn abort_reason(&self) -> Option<String> {
        if !self.is_aborted() {
            return None;
        }
        Some(
            self.reason
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| "aborted".to_string()),
        )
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

/// `ToolCallDetail` (toolNote.ts): title + ACP kind + clickable locations.
pub use crate::turn::tool_note::ToolCallDetail;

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

/// A turn that never started; the next harness in the chain takes over.
pub fn refused(error: impl Into<String>) -> ChunkStream {
    let error = HarnessError {
        error: error.into(),
        recoverable: true,
        ..Default::default()
    };
    Box::new(std::iter::once(HarnessChunk::Error(error)))
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abort_signal_carries_the_reason_and_folds_the_parameterless_default() {
        let sig = AbortSignal::new();
        assert_eq!(sig.abort_reason(), None);
        sig.abort_with_reason("reset");
        assert!(sig.is_aborted());
        assert_eq!(sig.abort_reason().as_deref(), Some("reset"));
        // the clone handed to the runner shares the reason
        let clone = sig.clone();
        assert_eq!(clone.abort_reason().as_deref(), Some("reset"));

        let plain = AbortSignal::new();
        plain.abort();
        assert_eq!(plain.abort_reason().as_deref(), Some("aborted"));
    }
}
