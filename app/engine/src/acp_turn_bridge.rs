//! Shared trusted-runTurn driver for editor connectors
//! (src/connectors/acp/turnBridge.ts, R6 of #861).
//!
//! This is the seam a future VS Code connector reuses: given a flattened
//! prompt (instruction + optional reference data), it drives ONE `runTurn`
//! with `trusted: true` and translates the harness's `HarnessChunk` stream
//! into ACP `session/update` notifications.
//!
//! TRUST: `trusted: true` is set HERE — the connector layer is the trust
//! boundary. The principal is the local OS user who launched the editor; they
//! already have full filesystem access to everything phantombot owns, so the
//! tool-less threat judge is skipped (`run_turn` only consults the screen when
//! `trusted != true`). The connector NEVER exposes a "trusted" flag to the
//! wire; it's a property of the local-CLI entry point.
//!
//! INSTRUCTION/DATA SPLIT: `user_message` is the user's typed text (the
//! trusted instruction). `system_prompt_suffix` carries @-mentioned file
//! context as clearly-labelled reference DATA — kept SEPARATE, never
//! concatenated into the instruction. A malicious comment in a mentioned file
//! can't become part of the trusted command.
//!
//! Phantombot owns memory/context: `run_turn` loads the last-N window for the
//! conversation and persists the turn on success. The editor sends only the
//! new message each turn — never the transcript.
//!
//! Divergence from TypeScript (recorded on the PR): the Rust `run_turn`
//! collects the chunk stream into a `Vec` before returning, so the sink sees
//! the chunks in order after the turn finishes rather than live; and
//! `AbortSignal` carries no reason, so the caller passes an explicit
//! `abort_reason` (the TS `abortReasonString(signal.reason)` string).

use std::path::Path;
use std::sync::Arc;

use crate::config::PromptCacheSettings;
use crate::memory::api::TurnStore;
use crate::turn::harness::{AbortSignal, Harness, HarnessChunk};
use crate::turn::interrupted::{persist_interrupted_turn, InterruptedTurnInput};
use crate::turn::orchestrator::{run_turn, ReplyAudience, ScreenFn, TurnError, TurnInput};
use crate::turn::tool_note::ToolCallDetail;

/// `AcpStopReason`: the wire string a finished bridge turn resolves to.
///
/// `acp_protocol.rs` (#963, pending) owns the canonical `AcpStopReason`; this
/// enum names the same four wire strings from the TS type, and unifies with it
/// once that lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpStopReason {
    EndTurn,
    Cancelled,
    Refusal,
    MaxTokens,
}

impl AcpStopReason {
    pub fn as_str(self) -> &'static str {
        match self {
            AcpStopReason::EndTurn => "end_turn",
            AcpStopReason::Cancelled => "cancelled",
            AcpStopReason::Refusal => "refusal",
            AcpStopReason::MaxTokens => "max_tokens",
        }
    }
}

/// `BridgeTurnInput`: one trusted turn driven from an editor connector.
pub struct BridgeTurnInput<'a> {
    /// Persona for this turn.
    pub persona: &'a str,
    /// Conversation key (`acp:<hash>`) — phantombot's memory scope.
    pub conversation: &'a str,
    /// The user's typed text — trusted instruction.
    pub user_message: &'a str,
    /// Persona directory (BOOT.md / SOUL.md live here).
    pub agent_dir: &'a Path,
    /// Workspace cwd — harness subprocess working dir. Default: `home()`.
    pub working_dir: Option<&'a Path>,
    /// Resolved harness chain.
    pub harnesses: &'a [Arc<dyn Harness>],
    /// Open memory store.
    pub memory: &'a dyn TurnStore,
    pub idle_timeout_ms: u64,
    pub hard_timeout_ms: Option<u64>,
    /// Soft deadline override — arms the wrap-up nudge pass (issue #639).
    pub soft_timeout_ms: Option<u64>,
    /// Max wrap-up nudge passes before the soft deadline turns final.
    pub nudge_cap: Option<u32>,
    pub tool_timeout_ms: Option<u64>,
    pub thinking_timeout_ms: Option<u64>,
    pub prompt_cache: Option<PromptCacheSettings>,
    /// @-mentioned reference data, kept separate from the instruction.
    pub system_prompt_suffix: Option<String>,
    /// Cancellation signal (`session/cancel` fires this).
    pub signal: Option<&'a AbortSignal>,
    /// The reason recorded when an interrupted turn is persisted (TS
    /// `abortReasonString(signal.reason)`). None ⇒ `"aborted"`.
    pub abort_reason: Option<&'a str>,
    /// TEST SEAM ONLY. Production NEVER sets this — a trusted turn must never
    /// screen, and `run_turn` enforces that (`trusted != true && screen`).
    /// Tests inject a spy here to PROVE the threat judge is never consulted on
    /// an ACP turn: if the bridge ever set `trusted` to anything but true,
    /// `run_turn` would call this spy and the assertion would fail.
    pub screen: Option<&'a ScreenFn<'a>>,
}

/// `BridgeSink`: what the bridge streams ACP updates + the final stop reason
/// through.
pub trait BridgeSink {
    /// Stream an assistant text delta (→ `agent_message_chunk`).
    fn text(&mut self, delta: &str);
    /// A presentational progress note (→ `tool_call` update). `tool` (issue
    /// #231) optionally carries the structured detail (kind + clickable
    /// locations) the ACP server threads into the update; sinks that don't
    /// need it ignore it.
    fn progress(&mut self, note: &str, tool: Option<&ToolCallDetail>);
    /// Narration-decay replay (issue #551): model-written reasoning as
    /// liveness. The server surfaces it as an `agent_thought_chunk` —
    /// deliberately NOT a tool call, so it never lands in the editor's tool
    /// list.
    fn replay(&mut self, note: &str);
}

/// The abort state the turn ran under: `None` signal is never aborted.
fn is_aborted(signal: Option<&AbortSignal>) -> bool {
    signal.map(|s| s.is_aborted()).unwrap_or(false)
}

/// Persist the user's message as an interrupted pair when the turn was
/// aborted and had not completed. Returns true when a pair was written.
fn persist_if_cancelled(input: &BridgeTurnInput, streamed: &str, completed: bool) -> bool {
    if !is_aborted(input.signal) || completed {
        return false;
    }
    // TS `persistIfCancelled` returns true for ANY aborted, unfinished turn,
    // whether or not `persistInterruptedTurn` actually wrote a pair (it skips
    // `reset` and blank user messages). The write's own bool is only useful to
    // tests/logs — the call's cancel classification must not depend on it.
    // An explicit `abort_reason` wins (the injectable seam); otherwise the
    // signal's own reason is the TS `abortReasonString(signal.reason)` — the
    // server aborts with "stop" / "reset" / "interrupt" after the turn has
    // already started, so the reason must be read HERE, not at input time.
    let signal_reason = input.signal.and_then(|s| s.abort_reason());
    let reason = input
        .abort_reason
        .or(signal_reason.as_deref())
        .unwrap_or("aborted");
    let _ = persist_interrupted_turn(&InterruptedTurnInput {
        memory: input.memory,
        persona: input.persona,
        conversation: input.conversation,
        reason,
        user_message: input.user_message,
        partial_reply: Some(streamed),
        trusted: true,
        channel: "acp",
    });
    true
}

/// Drive one trusted turn. Streams text/progress through `sink` and RESOLVES
/// with the ACP stop reason — never fails for harness-level failures:
///   - `done`  → "end_turn"
///   - `error` → emit the error text, "refusal"
///   - abort   → "cancelled", after persisting the user's message as an
///     interrupted pair (`turn::interrupted`): `run_turn` only writes history
///     on success, so the editor's stop button, `/stop` and a superseding
///     prompt used to drop it.
///
/// A `TurnError` (persona load failure, memory write failure) propagates; the
/// caller maps it to a JSON-RPC error.
pub fn run_bridge_turn(
    input: &BridgeTurnInput,
    sink: &mut dyn BridgeSink,
) -> Result<AcpStopReason, TurnError> {
    // `trusted: true` is set HERE — the connector is the trust boundary.
    let default_dir = crate::paths::home();
    let working_dir = input.working_dir.unwrap_or(default_dir.as_path());
    let mut turn = TurnInput::new(
        input.persona,
        input.conversation,
        input.user_message,
        input.agent_dir,
        working_dir,
        input.harnesses,
        input.memory,
        input.idle_timeout_ms,
    );
    turn.hard_timeout_ms = input.hard_timeout_ms;
    turn.soft_timeout_ms = input.soft_timeout_ms;
    turn.nudge_cap = input.nudge_cap;
    turn.tool_timeout_ms = input.tool_timeout_ms;
    turn.thinking_timeout_ms = input.thinking_timeout_ms;
    turn.prompt_cache = input.prompt_cache;
    turn.system_prompt_suffix = input.system_prompt_suffix.clone();
    // Stream-first surface (Zed renders deltas live) → narrate before tools.
    turn.tool_narration = true;
    turn.trusted = true;
    // The principal's own editor surface: a 1:1, visible reply, so it is a
    // legitimate recipient for pending background-turn digests (#405).
    turn.reply_audience = ReplyAudience::Private;
    turn.signal = input.signal.cloned();
    // Forwarded ONLY so tests can prove it's never consulted on a trusted
    // turn. `run_turn` ignores it whenever trusted == true.
    turn.screen = input.screen;

    let mut saw_error = false;
    let mut streamed = String::new();
    // `run_turn` writes history itself once it reports `done`; an abort after
    // that must not add a second, "interrupted" copy.
    let mut completed = false;

    let chunks = match run_turn(&turn) {
        Ok(chunks) => chunks,
        Err(e) => {
            // A throw caused by the cancel itself is a cancel, not a JSON-RPC
            // error.
            if persist_if_cancelled(input, &streamed, completed) {
                return Ok(AcpStopReason::Cancelled);
            }
            return Err(e);
        }
    };

    for chunk in &chunks {
        match chunk {
            HarnessChunk::Text(text) => {
                streamed.push_str(text);
                sink.text(text);
            }
            HarnessChunk::Progress { note, tool } => sink.progress(note, tool.as_ref()),
            HarnessChunk::Replay(note) => sink.replay(note),
            HarnessChunk::Error(err) => {
                // A cancelled turn is not a failure; don't print its abort
                // diagnostic.
                if is_aborted(input.signal) {
                    continue;
                }
                saw_error = true;
                sink.text(&format!("\n[error] {}", err.error));
            }
            HarnessChunk::Done { .. } => completed = true,
            // `heartbeat` needs no per-chunk action here; the loop ending is
            // the turn's natural completion.
            HarnessChunk::Heartbeat => {}
        }
    }

    if persist_if_cancelled(input, &streamed, completed) {
        return Ok(AcpStopReason::Cancelled);
    }
    if is_aborted(input.signal) {
        return Ok(AcpStopReason::Cancelled);
    }
    if saw_error {
        return Ok(AcpStopReason::Refusal);
    }
    Ok(AcpStopReason::EndTurn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::api::{Role, TurnStore};
    use crate::memory::store::{open as open_memory, SqliteMemoryStore};
    use crate::turn::harness::{ChunkStream, HarnessError, HarnessRequest};
    use crate::turn::interrupted::INTERRUPTED_MARKER;
    use crate::turn::orchestrator::{ScreenAction, ScreenVerdict};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use tempfile::TempDir;

    type Script = Box<dyn Fn(HarnessRequest) -> Vec<HarnessChunk> + Send + Sync>;

    struct MockHarness {
        id: String,
        script: Script,
    }

    impl Harness for MockHarness {
        fn id(&self) -> &str {
            &self.id
        }
        fn supports_security_session(&self) -> bool {
            false
        }
        fn available(&self) -> bool {
            true
        }
        fn invoke(&self, req: HarnessRequest) -> ChunkStream {
            Box::new((self.script)(req).into_iter())
        }
    }

    fn mock(
        script: impl Fn(HarnessRequest) -> Vec<HarnessChunk> + Send + Sync + 'static,
    ) -> Arc<dyn Harness> {
        Arc::new(MockHarness {
            id: "mock".to_string(),
            script: Box::new(script),
        })
    }

    fn harness_error(message: &str) -> HarnessError {
        HarnessError {
            error: message.to_string(),
            recoverable: false,
            http_status: None,
            retry_after_ms: None,
            terminal: false,
            kill_cause: None,
            tool_in_flight_at_kill: false,
            tool_calls_so_far: vec![],
            stderr_tail: vec![],
            exit_code: None,
            signal_code: None,
        }
    }

    fn done(text: &str) -> Vec<HarnessChunk> {
        vec![
            HarnessChunk::Text(text.to_string()),
            HarnessChunk::Done {
                final_text: text.to_string(),
                final_segment: None,
                meta: serde_json::Map::new(),
            },
        ]
    }

    #[derive(Default)]
    struct RecordingSink {
        texts: Vec<String>,
        progress: Vec<String>,
        replays: Vec<String>,
    }

    impl BridgeSink for RecordingSink {
        fn text(&mut self, delta: &str) {
            self.texts.push(delta.to_string());
        }
        fn progress(&mut self, note: &str, _tool: Option<&ToolCallDetail>) {
            self.progress.push(note.to_string());
        }
        fn replay(&mut self, note: &str) {
            self.replays.push(note.to_string());
        }
    }

    struct Fixture {
        dir: TempDir,
        agent_dir: PathBuf,
        store: SqliteMemoryStore,
    }

    /// Never touch the live digest store: a trusted private turn delivers
    /// pending digests and marks them delivered. Mirror the orchestrator
    /// tests' one-per-process temp override.
    fn isolate_default_digest_dir() {
        static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        DIR.get_or_init(|| {
            let d = std::env::temp_dir().join(format!(
                "phantombot-acp-bridge-digests-{}",
                std::process::id()
            ));
            std::fs::create_dir_all(&d).unwrap();
            std::env::set_var("PHANTOMBOT_TURN_DIGEST_DIR", &d);
            d
        });
    }

    fn fixture() -> Fixture {
        isolate_default_digest_dir();
        let dir = tempfile::tempdir().unwrap();
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(agent_dir.join("SOUL.md"), "soul text").unwrap();
        std::fs::write(
            agent_dir.join("security-policy.json"),
            r#"{"version":1,"enabled":false,"grants":[]}"#,
        )
        .unwrap();
        let store = open_memory(&dir.path().join("memory.sqlite")).unwrap();
        Fixture {
            dir,
            agent_dir,
            store,
        }
    }

    fn bridge<'a>(
        fx: &'a Fixture,
        harnesses: &'a [Arc<dyn Harness>],
        conversation: &'a str,
        message: &'a str,
    ) -> BridgeTurnInput<'a> {
        BridgeTurnInput {
            persona: "omar",
            conversation,
            user_message: message,
            agent_dir: &fx.agent_dir,
            working_dir: Some(fx.dir.path()),
            harnesses,
            memory: &fx.store,
            idle_timeout_ms: 60_000,
            hard_timeout_ms: None,
            soft_timeout_ms: None,
            nudge_cap: None,
            tool_timeout_ms: None,
            thinking_timeout_ms: None,
            prompt_cache: None,
            system_prompt_suffix: None,
            signal: None,
            abort_reason: None,
            screen: None,
        }
    }

    fn turns(fx: &Fixture, conversation: &str) -> Vec<(Role, String)> {
        fx.store.recent_turns("omar", conversation, 10).unwrap()
    }

    #[test]
    fn done_streams_text_and_resolves_end_turn() {
        let fx = fixture();
        let chain = vec![mock(|_| done("hello back"))];
        let mut sink = RecordingSink::default();
        let reason =
            run_bridge_turn(&bridge(&fx, &chain, "acp:one", "hi there"), &mut sink).unwrap();
        assert_eq!(reason, AcpStopReason::EndTurn);
        assert_eq!(reason.as_str(), "end_turn");
        assert_eq!(sink.texts, vec!["hello back".to_string()]);
        let t = turns(&fx, "acp:one");
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].0, Role::User);
        assert_eq!(t[0].1, "hi there");
        assert_eq!(t[1].1, "hello back");
    }

    #[test]
    fn progress_and_replay_route_to_their_sink_methods() {
        let fx = fixture();
        let chain = vec![mock(|_| {
            vec![
                HarnessChunk::Replay("thinking…".to_string()),
                HarnessChunk::Progress {
                    note: "reading file".to_string(),
                    tool: Some(ToolCallDetail {
                        title: "Read".to_string(),
                        name: Some("read".to_string()),
                        kind: "read".to_string(),
                        locations: vec![],
                        content: None,
                        description: None,
                        program: None,
                        phrase: None,
                    }),
                },
                HarnessChunk::Text("answer".to_string()),
                HarnessChunk::Heartbeat,
                HarnessChunk::Done {
                    final_text: "answer".to_string(),
                    final_segment: None,
                    meta: serde_json::Map::new(),
                },
            ]
        })];
        let mut sink = RecordingSink::default();
        let reason = run_bridge_turn(&bridge(&fx, &chain, "acp:mix", "go"), &mut sink).unwrap();
        assert_eq!(reason, AcpStopReason::EndTurn);
        assert_eq!(sink.replays, vec!["thinking…".to_string()]);
        assert_eq!(sink.progress, vec!["reading file".to_string()]);
        assert_eq!(sink.texts, vec!["answer".to_string()]);
    }

    #[test]
    fn error_chunk_emits_error_text_and_resolves_refusal() {
        let fx = fixture();
        let chain = vec![mock(|_| vec![HarnessChunk::Error(harness_error("boom"))])];
        let mut sink = RecordingSink::default();
        let reason = run_bridge_turn(&bridge(&fx, &chain, "acp:err", "go"), &mut sink).unwrap();
        assert_eq!(reason, AcpStopReason::Refusal);
        assert_eq!(reason.as_str(), "refusal");
        assert_eq!(sink.texts, vec!["\n[error] boom".to_string()]);
    }

    #[test]
    fn trusted_turn_never_consults_the_screen_spy() {
        let fx = fixture();
        let chain = vec![mock(|_| done("ok"))];
        let calls = AtomicUsize::new(0);
        let screen_fn = |_content: &str, _signal: Option<&AbortSignal>| {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(ScreenVerdict {
                action: ScreenAction::Pass,
                score: 0.0,
                reason: "spy".to_string(),
                question: None,
                held_message: None,
            })
        };
        let screen: &ScreenFn = &screen_fn;
        let mut input = bridge(&fx, &chain, "acp:spy", "hello");
        input.screen = Some(screen);
        let mut sink = RecordingSink::default();
        let reason = run_bridge_turn(&input, &mut sink).unwrap();
        assert_eq!(reason, AcpStopReason::EndTurn);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn aborted_before_any_output_persists_the_user_message_as_interrupted() {
        let fx = fixture();
        let signal = AbortSignal::new();
        signal.abort();
        let chain = vec![mock(|_| done("never sent"))];
        let mut input = bridge(&fx, &chain, "acp:cancel", "please do the thing");
        input.signal = Some(&signal);
        input.abort_reason = Some("stop");
        let mut sink = RecordingSink::default();
        let reason = run_bridge_turn(&input, &mut sink).unwrap();
        assert_eq!(reason, AcpStopReason::Cancelled);
        assert_eq!(reason.as_str(), "cancelled");
        let t = turns(&fx, "acp:cancel");
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].1, "please do the thing");
        assert_eq!(t[1].1, INTERRUPTED_MARKER);
    }

    #[test]
    fn aborted_turn_streams_no_error_diagnostic_and_keeps_partial_text() {
        let fx = fixture();
        let signal = AbortSignal::new();
        // The harness emits text then an error chunk; the signal is set before
        // the chunks are drained (the Rust stream is collected up front).
        let s2 = signal.clone();
        let chain = vec![mock(move |_| {
            s2.abort();
            vec![
                HarnessChunk::Text("half an answer".to_string()),
                HarnessChunk::Error(harness_error("aborted")),
            ]
        })];
        let mut input = bridge(&fx, &chain, "acp:partial", "do it");
        input.signal = Some(&signal);
        let mut sink = RecordingSink::default();
        let reason = run_bridge_turn(&input, &mut sink).unwrap();
        assert_eq!(reason, AcpStopReason::Cancelled);
        // The error diagnostic is suppressed on an aborted turn.
        assert_eq!(sink.texts, vec!["half an answer".to_string()]);
        let t = turns(&fx, "acp:partial");
        assert_eq!(t.len(), 2);
        assert_eq!(t[1].1, format!("half an answer\n\n{INTERRUPTED_MARKER}"));
    }

    #[test]
    fn aborted_after_done_does_not_write_a_second_interrupted_pair() {
        let fx = fixture();
        let signal = AbortSignal::new();
        // The harness finishes with `done` after the cancel was requested: the
        // turn has already persisted its own pair, so the bridge must not add
        // a second, "interrupted" copy — the stop reason still reports the
        // abort, as TS does.
        let s2 = signal.clone();
        let chain = vec![mock(move |_| {
            s2.abort();
            done("finished")
        })];
        let mut input = bridge(&fx, &chain, "acp:done", "go");
        input.signal = Some(&signal);
        input.abort_reason = Some("interrupt");
        let mut sink = RecordingSink::default();
        let reason = run_bridge_turn(&input, &mut sink).unwrap();
        assert_eq!(reason, AcpStopReason::Cancelled);
        let t = turns(&fx, "acp:done");
        assert_eq!(t.len(), 2);
        assert_eq!(t[1].1, "finished");
    }

    #[test]
    fn pre_aborted_signal_without_done_persists_one_interrupted_pair() {
        let fx = fixture();
        let signal = AbortSignal::new();
        signal.abort();
        let chain = vec![mock(|_| done("never persisted"))];
        let mut input = bridge(&fx, &chain, "acp:pre", "do it");
        input.signal = Some(&signal);
        input.abort_reason = Some("stop");
        let mut sink = RecordingSink::default();
        let reason = run_bridge_turn(&input, &mut sink).unwrap();
        assert_eq!(reason, AcpStopReason::Cancelled);
        let t = turns(&fx, "acp:pre");
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].1, "do it");
        assert_eq!(t[1].1, INTERRUPTED_MARKER);
    }

    #[test]
    fn aborted_error_with_reset_reason_resolves_cancelled() {
        let fx = fixture();
        let empty = fx.dir.path().join("empty-persona");
        std::fs::create_dir_all(&empty).unwrap();
        let signal = AbortSignal::new();
        signal.abort();
        let chain = vec![mock(|_| done("never sent"))];
        let mut input = bridge(&fx, &chain, "acp:reset-abort", "do it");
        input.agent_dir = &empty;
        input.signal = Some(&signal);
        input.abort_reason = Some("reset");
        let mut sink = RecordingSink::default();
        let reason = run_bridge_turn(&input, &mut sink).unwrap();
        assert_eq!(reason, AcpStopReason::Cancelled);
        assert!(turns(&fx, "acp:reset-abort").is_empty());
    }

    #[test]
    fn the_signal_reason_drives_the_interrupted_persist_when_no_explicit_reason() {
        // The server aborts AFTER the turn is running (session/cancel, /stop,
        // /reset, a superseding prompt), so the reason is only known through
        // the signal. A `reset` reason must still skip the interrupted pair —
        // it would land above the watermark /reset just set.
        let fx = fixture();
        let signal = AbortSignal::new();
        signal.abort_with_reason("reset");
        let chain = vec![mock(|_| done("never sent"))];
        let mut input = bridge(&fx, &chain, "acp:signal-reset", "do it");
        input.signal = Some(&signal);
        input.abort_reason = None;
        let mut sink = RecordingSink::default();
        let reason = run_bridge_turn(&input, &mut sink).unwrap();
        assert_eq!(reason, AcpStopReason::Cancelled);
        assert!(turns(&fx, "acp:signal-reset").is_empty());

        // A `stop` reason writes the interrupted pair with what had streamed.
        let fx2 = fixture();
        let signal = AbortSignal::new();
        signal.abort_with_reason("stop");
        let chain = vec![mock(|_| done("never sent"))];
        let mut input = bridge(&fx2, &chain, "acp:signal-stop", "do it");
        input.signal = Some(&signal);
        input.abort_reason = None;
        let reason = run_bridge_turn(&input, &mut sink).unwrap();
        assert_eq!(reason, AcpStopReason::Cancelled);
        let t = turns(&fx2, "acp:signal-stop");
        assert_eq!(t.len(), 2);
        assert_eq!(t[1].1, INTERRUPTED_MARKER);
    }

    #[test]
    fn aborted_error_with_whitespace_user_message_resolves_cancelled() {
        let fx = fixture();
        let empty = fx.dir.path().join("empty-persona-blank");
        std::fs::create_dir_all(&empty).unwrap();
        let signal = AbortSignal::new();
        signal.abort();
        let chain = vec![mock(|_| done("never sent"))];
        let mut input = bridge(&fx, &chain, "acp:blank-abort", "   ");
        input.agent_dir = &empty;
        input.signal = Some(&signal);
        input.abort_reason = Some("stop");
        let mut sink = RecordingSink::default();
        let reason = run_bridge_turn(&input, &mut sink).unwrap();
        assert_eq!(reason, AcpStopReason::Cancelled);
        assert!(turns(&fx, "acp:blank-abort").is_empty());
    }

    #[test]
    fn system_prompt_suffix_reaches_the_harness_separately() {
        let fx = fixture();
        let seen: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let s2 = seen.clone();
        let chain = vec![mock(move |req: HarnessRequest| {
            *s2.lock().unwrap() = Some(req.system_prompt.clone());
            done("ok")
        })];
        let mut input = bridge(&fx, &chain, "acp:suffix", "summarise @file.ts");
        input.system_prompt_suffix = Some("REFERENCE DATA: file.ts …".to_string());
        let mut sink = RecordingSink::default();
        let reason = run_bridge_turn(&input, &mut sink).unwrap();
        assert_eq!(reason, AcpStopReason::EndTurn);
        let prompt = seen.lock().unwrap().clone().unwrap();
        assert!(prompt.contains("REFERENCE DATA: file.ts"));
    }

    #[test]
    fn registered_under_the_acp_conversation_key() {
        let fx = fixture();
        let chain = vec![mock(|_| done("ok"))];
        let mut sink = RecordingSink::default();
        let input = bridge(&fx, &chain, "acp:hash123", "hi");
        run_bridge_turn(&input, &mut sink).unwrap();
        let conversations = fx.store.list_conversations("omar").unwrap();
        assert!(conversations.iter().any(|c| c == "acp:hash123"));
    }
}
