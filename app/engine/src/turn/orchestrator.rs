//! The single-turn coordinator (src/orchestrator/turn.ts: runTurn /
//! runTurnBody). R3 of #861.
//!
//! Given a user message, a persona, a harness chain and memory stores:
//!   1. Loads the persona files and recent history.
//!   2. Threat-screens an untrusted turn through the caller's `screen` hook
//!      and holds it fail-closed unless that explicit verdict is `pass`.
//!   3. Builds the system prompt (stable + overlays; the prompt-cache split
//!      lands with the prompt-cache port).
//!   4. Runs the harness chain via [`run_with_fallback`], streaming chunks
//!      out to the caller; the soft-deadline nudge loop (#639) re-runs the
//!      chain with a wrap-up message and the interrupted pair in epoch turns.
//!   5. Persists the user turn + the assistant turn on success, or the user
//!      turn + a recovery marker on terminal failure.
//!
//! The whole turn is registered in the turn registry (#391) for its life and
//! released with its outcome, and an in-flight sibling turn adds its notice
//! to the prompt. Post-turn digests (#405) ride along: a background turn's
//! material calls and summary are written out, and a later private turn sees
//! them as an overlay (see [`crate::turn::turn_digest`]).
//!
//! Known deferrals until later R3/R4 commits (recorded on PR #866):
//!   - `makeScreener` (src/orchestrator/screen.ts) — the hook is wired here,
//!     its persona-briefed judge and hold notifications land next;
//!   - sandbox / security session (R4);
//!   - prompt-cache epochs (promptCache.ts, R3 follow-up);
//!   - scratch workspace, tool-call audit and harness-failure sinks;
//!   - chunk-by-chunk streaming: the iterator is collected (the fallback
//!     layer already returns a Vec).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

use super::fallback::{run_with_fallback, RunWithFallbackOptions};
use super::harness::{
    AbortSignal, EpochTurn, Harness, HarnessChunk, HarnessError, HarnessRequest, HistoryRole,
    HistoryTurn, KillCause, ToolsMode,
};
use super::prompt_cache::{
    self, prompt_cache_security_fingerprint, report_prompt_cache_error, PreparePromptCacheInput,
    PromptCacheEpochPlan, PromptCacheErrorPhase, PromptCacheReason,
};
use super::turn_digest;
use crate::config::{PromptCacheSettings, DEFAULT_PROMPT_CACHE};
use crate::log;
use crate::memory::api::{
    AppendTurn, Drawers, FactSource, Journal, MemError, Role, TurnIndex, TurnOrigin, TurnStore,
};
use crate::persona;
use crate::persona::prompt::{
    self, build_stable_system_prompt, build_system_prompt, build_turn_context, ChannelContext,
    Runtime, TurnMemory, ANSWER_LENGTH_INSTRUCTION, CONFIRM_BEFORE_LONG_JOBS_INSTRUCTION,
    PRE_TOOL_NARRATION_INSTRUCTION, REPLY_LANGUAGE_INSTRUCTION,
};
use crate::registry::{self, OutcomeStatus, TurnOutcome};

/// Default prior turns loaded into a turn's history.
pub const DEFAULT_HISTORY_LIMIT: usize = 30;

/// Soft wall-clock deadline (issue #639): 3000s — below the classic 3600s
/// hard cap.
pub const DEFAULT_SOFT_TIMEOUT_MS: u64 = 3_000_000;

/// Max soft interrupts (nudge passes) per turn.
pub const DEFAULT_NUDGE_CAP: u32 = 2;

/// Maximum UTF-8 bytes of canonical conversation history sent to a harness.
pub const DEFAULT_HISTORY_MAX_BYTES: usize = 128_000;

const FAILURE_REASON_MAX_CHARS: usize = 500;

/// `src/channels/core/interrupted.ts` INTERRUPTED_MARKER.
pub const INTERRUPTED_MARKER: &str = "[interrupted before reply]";

/// Conversation-key prefixes that name a channel; anything else is local.
const CHANNELS: &[&str] = &["phantomchat", "telegram", "acp", "tick", "system"];

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn utf16_slice(s: &str, start: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().collect();
    let start = start.min(units.len());
    String::from_utf16_lossy(&units[start..])
}

/// `isSilenceToken` (src/lib/silence.ts).
pub fn is_silence_token(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r#"(?i)^[\[("'`*_]*silent[.!\])"'`*_]*$"#).unwrap());
    re.is_match(crate::js::trim(text))
}

/// `isNightlyConversation`.
pub fn is_nightly_conversation(conversation: &str) -> bool {
    crate::turn::nightly::is_nightly_conversation(conversation)
}

/// `failureReasonForHistory`: whitespace collapsed, trimmed, UTF-16 slice to
/// 500 units, never empty.
pub fn failure_reason_for_history(error: &str) -> String {
    let collapsed = error
        .split(|c: char| c.is_whitespace())
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let trimmed = crate::js::trim(&collapsed);
    let out = crate::tasks::format::utf16_prefix(trimmed, FAILURE_REASON_MAX_CHARS);
    if out.is_empty() {
        "unknown harness failure".to_string()
    } else {
        out
    }
}

/// `channelOf`: `conversation.split(":", 1)[0]` if it names a known channel,
/// else `"cli"`.
pub fn channel_of(conversation: &str) -> &str {
    let head = conversation.split(':').next().unwrap_or("");
    if CHANNELS.contains(&head) {
        head
    } else {
        "cli"
    }
}

/// The bounded history `boundHistoryByBytes` computed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedHistory {
    pub history: Vec<HistoryTurn>,
    pub loaded_bytes: usize,
    pub included_bytes: usize,
}

/// `boundHistoryByBytes`: keep newest turns within the byte budget; stop at
/// the first older turn that does not fit.
pub fn bound_history_by_bytes(
    history: &[(HistoryRole, String)],
    max_bytes: usize,
) -> BoundedHistory {
    let sizes: Vec<usize> = history.iter().map(|(_, t)| t.len()).collect();
    let loaded_bytes: usize = sizes.iter().sum();
    let mut included_bytes = 0usize;
    let mut first = history.len();
    for i in (0..history.len()).rev() {
        let size = sizes[i];
        if included_bytes + size > max_bytes {
            break;
        }
        included_bytes += size;
        first = i;
    }
    BoundedHistory {
        history: history[first..]
            .iter()
            .map(|(role, text)| HistoryTurn {
                role: *role,
                text: text.clone(),
            })
            .collect(),
        loaded_bytes,
        included_bytes,
    }
}

/// `TurnInput.replyAudience`: who sees the reply. Omitted = silent (fail
/// closed).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReplyAudience {
    Private,
    Shared,
    #[default]
    Silent,
}

/// `ScreenVerdict.action`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenAction {
    /// The turn proceeds normally.
    Pass,
    /// Already escalated in code — stop; nothing runs.
    Hold,
    /// The caller aborted while the screen was still waiting; neither pass
    /// nor hold.
    Cancelled,
}

/// `ScreenVerdict`: what an untrusted turn's threat screen decided.
#[derive(Debug, Clone, PartialEq)]
pub struct ScreenVerdict {
    pub action: ScreenAction,
    /// Threat score (0–100).
    pub score: f64,
    /// Why — the judge's rationale.
    pub reason: String,
    /// The concern put to the principal (hold only).
    pub question: Option<String>,
    /// What the caller sees in place of a real reply (hold only).
    pub held_message: Option<String>,
}

/// The per-turn threat screen (`makeScreener`): the incoming message and the
/// caller's abort signal → the verdict, or `None` when nothing cleared it.
/// Called only for UNTRUSTED turns; trusted turns never screen.
pub type ScreenFn<'a> = dyn Fn(&str, Option<&AbortSignal>) -> Option<ScreenVerdict> + 'a;

/// The held message for a screen that never produced a pass: the owner was
/// not told, so the wording does not claim they were.
pub const HELD_UNSCREENED_MESSAGE: &str =
    "🔒 I couldn't run my safety check on that request, so I've paused it. Nothing was done.";

/// The held message for a screener's own hold verdict when it supplies none.
pub const HELD_SENSITIVE_MESSAGE: &str =
    "🔒 This request touched something sensitive, so I've paused it and asked the owner to confirm. Nothing was done.";

/// Turn-time auto-retrieval hook.
pub type RetrieveFn<'a> = dyn Fn(&str, Option<&AbortSignal>) -> Option<String> + 'a;
/// Per-turn durable-fact pull hook.
pub type PullFactsFn<'a> = dyn Fn(Option<&AbortSignal>) -> Option<String> + 'a;
/// Zero-argument post-persist hook.
pub type HookFn<'a> = dyn Fn() + 'a;

/// The turn coordinator's errors: anything thrown by `runTurn` that is not a
/// harness chunk.
#[derive(Debug)]
pub enum TurnError {
    Persona(persona::LoadError),
    Memory(MemError),
    /// A bounded-security failure (policy unreadable/invalid, no session host,
    /// session creation failed). TypeScript throws out of `runTurnBody`.
    Security(String),
}

impl From<MemError> for TurnError {
    fn from(e: MemError) -> Self {
        TurnError::Memory(e)
    }
}

/// `TurnInput`: one turn's constants, stores and hooks.
pub struct TurnInput<'a> {
    /// Persona name — memory scoping and log clarity.
    pub persona: &'a str,
    /// Conversation key, e.g. "cli:default", "telegram:42".
    pub conversation: &'a str,
    /// The new user message.
    pub user_message: &'a str,
    /// Lines the channel adds to the turn's channel context (never stored).
    pub channel_detail: Option<String>,
    /// Persona directory (BOOT.md / SOUL.md / IDENTITY.md live here).
    pub agent_dir: &'a Path,
    /// cwd for harness subprocesses (REQUIRED — no default, see #387).
    pub working_dir: &'a Path,
    /// Harness chain in priority order; first that succeeds wins.
    pub harnesses: &'a [Arc<dyn Harness>],
    /// Open memory store; runTurn appends to it on success.
    pub memory: &'a dyn TurnStore,
    /// Daily-journal recall (#410); None = no journal block.
    pub journal: Option<&'a dyn Journal>,
    /// Standing memory (#758); None = no standing-memory block.
    pub drawers: Option<&'a dyn Drawers>,
    /// Turn-index retrieval and indexing; None = neither.
    pub turn_index: Option<&'a dyn TurnIndex>,
    /// Kill subprocess after this long with no chunk on stdout.
    pub idle_timeout_ms: u64,
    /// Hard wall-clock ceiling regardless of activity.
    pub hard_timeout_ms: Option<u64>,
    /// Soft wall-clock deadline (#639), default DEFAULT_SOFT_TIMEOUT_MS when a
    /// hard cap is set. 0 disables.
    pub soft_timeout_ms: Option<u64>,
    /// Max soft interrupts per turn. Default DEFAULT_NUDGE_CAP.
    pub nudge_cap: Option<u32>,
    /// Absolute wall-clock deadline (epoch ms) for the whole chain (#631).
    pub chain_deadline_ms: Option<u64>,
    /// Per-tool wall-clock ceiling while idle watching is suspended.
    pub tool_timeout_ms: Option<u64>,
    /// Max time model-only activity may keep the turn alive.
    pub thinking_timeout_ms: Option<u64>,
    /// Kill subprocess if it emits no output within this long.
    pub startup_timeout_ms: Option<u64>,
    /// Number of prior turns to load. Default 30.
    pub history_limit: Option<usize>,
    /// Skip loading prior turns AND skip persisting this one.
    pub no_history: bool,
    /// Prompt-cache epoch settings (`config.promptCache`); None = disabled.
    pub prompt_cache: Option<PromptCacheSettings>,
    /// Extra text appended to the system prompt.
    pub system_prompt_suffix: Option<String>,
    /// Run with zero MCP servers (background callers).
    pub mcp_none: bool,
    /// Restrict the harness's built-in tool surface.
    pub tools_mode: Option<ToolsMode>,
    /// Append PRE_TOOL_NARRATION_INSTRUCTION (streaming channels).
    pub tool_narration: bool,
    /// External abort signal (e.g. /stop).
    pub signal: Option<AbortSignal>,
    /// True when an authenticated allowed principal issued this turn.
    pub trusted: bool,
    /// True when the principal's OWN message started this turn: not a
    /// teammate's, not a scheduled wake. Recorded in the turn registry, where
    /// `pbot_job` checks it before it takes a decision in his name.
    pub by_principal: bool,
    /// Threat screen for an UNTRUSTED turn (built by the caller from
    /// `makeScreener`). Only an explicit `pass` lets the turn run; a missing
    /// hook holds it, so nothing exempts itself by omission.
    pub screen: Option<&'a ScreenFn<'a>>,
    /// The task this turn may cancel through the sandbox session
    /// (`security/taskCancellation.ts`), if any. Consumed when the security
    /// session is created (R4 wiring); a plain interactive turn carries none.
    pub task_cancellation: Option<crate::sandbox::session::TaskCancellation>,
    /// Suppress daily-journal injection (the nightly sweep).
    pub skip_daily_recall: bool,
    /// Host runtime seam for the bounded security session: the vault, MCP
    /// hub, browser and self-run the sandbox reaches through its endpoint.
    pub session_host: Option<Arc<dyn crate::sandbox::session::SessionHost>>,
    /// The turn's untrusted scratch workspace (issue #661), when the caller
    /// provisioned one: the sandbox's only writable directory.
    pub security_workspace: Option<PathBuf>,
    /// Override for the USER-turn durable-fact provenance tier.
    pub user_source: Option<FactSource>,
    /// Override for the ASSISTANT-turn durable-fact provenance tier.
    pub assistant_source: Option<FactSource>,
    /// ORIGIN axis (default channel).
    pub origin: Option<TurnOrigin>,
    /// AUDIENCE axis (default silent — fail closed).
    pub reply_audience: ReplyAudience,
    /// Interpret a bare SILENT final segment as silence.
    pub explicit_silence: bool,
    /// Turn-time auto-retrieval hook.
    pub retrieve: Option<&'a RetrieveFn<'a>>,
    /// Per-turn durable-fact pull hook (PURE SQL).
    pub pull_facts: Option<&'a PullFactsFn<'a>>,
    /// Post-persist durable-fact extraction hook (see deferral notes).
    pub extract_facts: Option<&'a HookFn<'a>>,
    /// Post-persist conversation-turn indexing hook.
    pub index_turns: Option<&'a HookFn<'a>>,
    /// Registry directory override (tests / isolation).
    pub registry_dir: Option<PathBuf>,
    /// Digest directory override (tests / isolation).
    pub digest_dir: Option<PathBuf>,
    /// Clock seam (tests); defaults to wall clock.
    pub now_ms: Option<&'a dyn Fn() -> f64>,
}

impl<'a> TurnInput<'a> {
    /// A turn with the TypeScript defaults filled in; set fields afterwards.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        persona: &'a str,
        conversation: &'a str,
        user_message: &'a str,
        agent_dir: &'a Path,
        working_dir: &'a Path,
        harnesses: &'a [Arc<dyn Harness>],
        memory: &'a dyn TurnStore,
        idle_timeout_ms: u64,
    ) -> Self {
        TurnInput {
            persona,
            conversation,
            user_message,
            channel_detail: None,
            agent_dir,
            working_dir,
            harnesses,
            memory,
            journal: None,
            drawers: None,
            turn_index: None,
            idle_timeout_ms,
            hard_timeout_ms: None,
            soft_timeout_ms: None,
            nudge_cap: None,
            chain_deadline_ms: None,
            tool_timeout_ms: None,
            thinking_timeout_ms: None,
            startup_timeout_ms: None,
            history_limit: None,
            no_history: false,
            prompt_cache: None,
            system_prompt_suffix: None,
            mcp_none: false,
            tools_mode: None,
            tool_narration: false,
            signal: None,
            trusted: false,
            by_principal: false,
            screen: None,
            task_cancellation: None,
            skip_daily_recall: false,
            session_host: None,
            security_workspace: None,
            user_source: None,
            assistant_source: None,
            origin: None,
            reply_audience: ReplyAudience::Silent,
            explicit_silence: false,
            retrieve: None,
            pull_facts: None,
            extract_facts: None,
            index_turns: None,
            registry_dir: None,
            digest_dir: None,
            now_ms: None,
        }
    }

    fn now(&self) -> f64 {
        match self.now_ms {
            Some(f) => f(),
            None => crate::js::now_ms(),
        }
    }
}

/// `runTurn`: register the turn for its duration, run the body, release with
/// the outcome, and return the chunk stream.
pub fn run_turn(input: &TurnInput) -> Result<Vec<HarnessChunk>, TurnError> {
    run_turn_streaming(input, None)
}

/// Run the same turn while delivering nonterminal output as it arrives.
/// Callers still use the returned chunks for the authoritative final outcome.
pub fn run_turn_streaming(
    input: &TurnInput,
    on_stream_chunk: Option<&dyn Fn(&HarnessChunk)>,
) -> Result<Vec<HarnessChunk>, TurnError> {
    let origin = input.origin.unwrap_or(TurnOrigin::Channel);
    let handle = registry::register_turn(
        input.persona,
        input.conversation,
        origin.as_str(),
        input.by_principal && input.trusted,
        input.registry_dir.as_deref(),
        Some(input.now()),
    );
    let mut outcome = TurnOutcome::failed("turn ended without a completion marker");
    // Scratch workspace (issue #661): provisioned HERE, before the body runs,
    // so the prompt notice, the harness env var and the teardown all see the
    // same dir. Fail-open: a scratch failure degrades the turn to "no scratch
    // dir", it never takes the turn down.
    let scratch =
        crate::turn::scratch::provision_scratch(&crate::turn::scratch::ScratchProvisionInput {
            agent_dir: input.agent_dir,
            tier: if input.trusted {
                crate::turn::scratch::ScratchTier::Trusted
            } else {
                crate::turn::scratch::ScratchTier::Untrusted
            },
            conversation: input.conversation,
            turn_id: Some(&handle.id),
            platform: None,
            now_ms: Some(input.now()),
        })
        .ok();
    let result = run_turn_body(input, &handle.id, scratch.as_ref(), on_stream_chunk);

    match &result {
        Ok(chunks) => {
            let mut last: Option<TurnOutcome> = None;
            for chunk in chunks {
                match chunk {
                    HarnessChunk::Error(err) => {
                        let mut o = TurnOutcome::failed(err.error.clone());
                        o.exit_code = err.exit_code;
                        o.signal_code = err.signal_code.clone();
                        o.stderr_tail = err.stderr_tail.clone();
                        last = Some(o);
                    }
                    HarnessChunk::Done { .. } => last = Some(TurnOutcome::succeeded()),
                    _ => {}
                }
            }
            if let Some(o) = last {
                outcome = o;
            }
        }
        Err(TurnError::Persona(_)) => {
            outcome = TurnOutcome::failed("persona load failed");
        }
        Err(TurnError::Memory(e)) => {
            outcome = TurnOutcome::failed(e.0.clone());
        }
        Err(TurnError::Security(msg)) => {
            outcome = TurnOutcome::failed(msg.clone());
        }
    }
    if outcome.status == OutcomeStatus::Failed
        && input.signal.as_ref().is_some_and(|s| s.is_aborted())
    {
        outcome = TurnOutcome::cancelled();
    }
    handle.release(Some(&outcome));
    // Untrusted scratch is ephemeral by construction: gone at turn end, so an
    // untrusted turn can never leave files a later trusted turn would read.
    crate::turn::scratch::teardown_scratch(scratch.as_ref());
    result
}

fn run_turn_body(
    input: &TurnInput,
    turn_id: &str,
    scratch: Option<&crate::turn::scratch::TurnScratch>,
    on_stream_chunk: Option<&dyn Fn(&HarnessChunk)>,
) -> Result<Vec<HarnessChunk>, TurnError> {
    let origin = input.origin.unwrap_or(TurnOrigin::Channel);
    let now = input.now();
    let cache_settings = input.prompt_cache.unwrap_or(DEFAULT_PROMPT_CACHE);
    let cache_friendly = input.prompt_cache.is_some_and(|s| s.enabled);
    // Persona entry is lifecycle bookkeeping, not cache preparation. It must
    // run for cache-disabled and no-history turns so A -> B -> A cannot revive
    // A's disposable epoch after B was served without a cache plan.
    let persona_changed = prompt_cache::epochs()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .observe_persona(input.persona, input.conversation);
    let persona_files = persona::load(input.agent_dir).map_err(TurnError::Persona)?;

    // History: newest N after the reset watermark, oldest first, bounded by
    // UTF-8 bytes.
    let loaded: Vec<(HistoryRole, String)> = if input.no_history {
        vec![]
    } else {
        input
            .memory
            .recent_turns(
                input.persona,
                input.conversation,
                input.history_limit.unwrap_or(DEFAULT_HISTORY_LIMIT),
            )?
            .into_iter()
            .map(|(role, text)| {
                let role = match role {
                    Role::User => HistoryRole::User,
                    Role::Assistant => HistoryRole::Assistant,
                };
                (role, text)
            })
            .collect()
    };
    let bounded = bound_history_by_bytes(&loaded, DEFAULT_HISTORY_MAX_BYTES);
    let history = bounded.history;
    log::debug(
        "turn: history byte budget",
        &[
            ("turnId", Value::String(turn_id.into())),
            ("loadedBytes", Value::from(bounded.loaded_bytes as u64)),
            ("includedBytes", Value::from(bounded.included_bytes as u64)),
            ("loadedTurns", Value::from(loaded.len() as u64)),
            ("includedTurns", Value::from(history.len() as u64)),
        ],
    );
    if history.len() < loaded.len() {
        log::info(
            "turn: history truncated to byte budget",
            &[
                ("turnId", Value::String(turn_id.into())),
                (
                    "droppedTurns",
                    Value::from((loaded.len() - history.len()) as u64),
                ),
            ],
        );
    }

    // Threat screen — runs BEFORE retrieval (Blocker B). For an UNTRUSTED
    // turn the threat screen decides first; only an explicit `pass` lets the
    // turn go on to pull the principal's private memory/kb into a prompt. On
    // a `hold` the screener has already notified the principal and recorded
    // the audit IN CODE; we stop here and NO retrieval ever happens. Trusted
    // turns skip the screen entirely. Fail CLOSED (issue #663): a missing
    // screen, or one that produced no verdict, holds rather than running
    // unscreened.
    let mut effective_screening = if input.trusted {
        "trusted"
    } else {
        "unscreened"
    };
    if !input.trusted {
        let mut verdict: Option<ScreenVerdict> = if let Some(screen) = input.screen {
            screen(input.user_message, input.signal.as_ref())
        } else {
            log::error(
                "turn: untrusted turn has no threat screen, holding it",
                &[("persona", Value::String(input.persona.into()))],
            );
            None
        };
        if verdict
            .as_ref()
            .is_some_and(|v| v.action == ScreenAction::Pass)
        {
            effective_screening = "screened";
        }
        if verdict.is_none() {
            // No screen, or a screener that resolved to no verdict: nothing
            // cleared the content, so hold it. The owner was not notified, so
            // the held message does not claim they were.
            verdict = Some(ScreenVerdict {
                action: ScreenAction::Hold,
                score: 0.0,
                reason: "no threat screen verdict".into(),
                question: None,
                held_message: Some(HELD_UNSCREENED_MESSAGE.into()),
            });
        }
        let verdict = verdict.unwrap();
        match verdict.action {
            ScreenAction::Pass => {}
            ScreenAction::Hold => {
                // A held untrusted request never reaches prompt-cache
                // preparation, so invalidate the prior disposable epoch at the
                // actual hold boundary. Best-effort: cache bookkeeping cannot
                // turn a correctly held request into a failed one.
                prompt_cache::epochs()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .invalidate(
                        cache_settings,
                        input.persona,
                        input.conversation,
                        PromptCacheReason::ThreatHold,
                    );
                let held = verdict
                    .held_message
                    .unwrap_or_else(|| HELD_SENSITIVE_MESSAGE.to_string());
                let mut meta = serde_json::Map::new();
                meta.insert("screenedHold".into(), Value::Bool(true));
                return Ok(vec![
                    HarnessChunk::Text(held.clone()),
                    HarnessChunk::Done {
                        final_text: held,
                        final_segment: None,
                        meta,
                    },
                ]);
            }
            // Cancelled mid-screen (or no action at all): nothing was
            // cleared, so nothing runs — no retrieval, no harness — and
            // nothing was found, so this is not a hold either. End exactly as
            // a turn aborted inside a harness does: an error chunk carrying
            // the structural `killCause: "aborted"`, recorded as cancelled.
            _ => {
                return Ok(vec![HarnessChunk::Error(HarnessError {
                    error: "turn cancelled during threat screening".into(),
                    recoverable: false,
                    kill_cause: Some(KillCause::Aborted),
                    ..Default::default()
                })]);
            }
        }
    }

    // A sandboxed turn runs only on harnesses that can drive the security
    // session; with none left the turn does not run at all (fail closed).
    let security_policy = if !input.trusted && !matches!(input.tools_mode, Some(ToolsMode::None)) {
        Some(
            crate::sandbox::policy::read_security_policy(input.agent_dir)
                .map_err(TurnError::Security)?,
        )
    } else {
        None
    };
    let bounded_security = security_policy.as_ref().is_some_and(|p| p.enabled);
    let chain_harnesses: Vec<Arc<dyn Harness>> = if bounded_security {
        input
            .harnesses
            .iter()
            .filter(|h| h.supports_security_session())
            .cloned()
            .collect()
    } else {
        input.harnesses.to_vec()
    };
    if bounded_security && chain_harnesses.is_empty() {
        log::error(
            "turn: no harness in the chain supports the sandbox, holding the turn",
            &[
                ("persona", Value::String(input.persona.into())),
                (
                    "chain",
                    Value::Array(
                        input
                            .harnesses
                            .iter()
                            .map(|h| Value::String(h.id().to_string()))
                            .collect(),
                    ),
                ),
            ],
        );
        let held = "🔒 None of my AI engines can run this request in the sandbox, so I've paused it. Nothing was done.".to_string();
        let mut meta = serde_json::Map::new();
        meta.insert("screenedHold".into(), Value::Bool(true));
        return Ok(vec![
            HarnessChunk::Text(held.clone()),
            HarnessChunk::Done {
                final_text: held,
                final_segment: None,
                meta,
            },
        ]);
    }

    // Instinct layer: retrieved context.
    let mut retrieved_memory: Option<String> = None;
    if let Some(retrieve) = input.retrieve {
        retrieved_memory = retrieve(input.user_message, input.signal.as_ref());
    }

    // Durable facts: a pure SQL pull.
    let mut durable_facts: Option<String> = None;
    if let Some(pull) = input.pull_facts {
        durable_facts = pull(input.signal.as_ref());
    }

    // Daily journal (#410): today always, yesterday when its sweep did not
    // finish. Not a caller hook — the memory system's own read path. Errors
    // degrade to no block.
    let mut daily_recall: Option<String> = None;
    if !input.skip_daily_recall && !is_nightly_conversation(input.conversation) {
        if let Some(journal) = input.journal {
            if let Ok(block) = journal.daily_recall(input.persona, input.agent_dir, now_std(now)) {
                if !crate::js::trim(block.as_deref().unwrap_or("")).is_empty() {
                    daily_recall = block;
                }
            }
        }
    }

    // Standing memory (#758): the ranked drawers on every turn that gets the
    // daily journal.
    let mut standing_memory: Option<String> = None;
    if !input.skip_daily_recall
        && !is_nightly_conversation(input.conversation)
        && input.drawers.is_some()
    {
        if let Some(drawers) = input.drawers {
            if let Ok(block) = drawers.standing_memory(
                input.persona,
                Some(input.user_message),
                crate::memory::drawers::STANDING_MEMORY_CAP_BYTES,
                now_std(now),
            ) {
                if !crate::js::trim(block.as_deref().unwrap_or("")).is_empty() {
                    standing_memory = block;
                }
            }
        }
    }

    let channel_ctx = ChannelContext {
        channel: channel_of(input.conversation).to_string(),
        conversation_id: input.conversation.to_string(),
        sender_name: None,
        detail: input.channel_detail.clone(),
        timestamp_ms: now,
        trusted: input.trusted,
    };
    let mem = TurnMemory {
        retrieved_memory,
        durable_facts,
        daily_recall,
        scratch: scratch.map(|s| s.notice.clone()),
        standing_memory,
    };
    let runtime = Runtime {
        version: crate::version::VERSION,
        platform: prompt::current_platform(),
    };
    let mut base_system_prompt: String;
    let mut turn_context: Option<String>;
    if cache_friendly {
        base_system_prompt = build_stable_system_prompt(&persona_files, &channel_ctx, &runtime);
        turn_context = Some(build_turn_context(&mem, &channel_ctx));
    } else {
        base_system_prompt = build_system_prompt(&persona_files, &channel_ctx, &mem, &runtime);
        turn_context = None;
    }

    // Post-turn digests (#405): storage probes, used both for delivery here
    // and for the flush at the end of a background turn.
    let digest_probes = turn_digest::DigestProbes {
        dir: input.digest_dir.clone(),
        now_ms: input.now_ms,
    };

    // Channel-layer overlays in append order.
    let mut overlays: Vec<String> = Vec::new();
    if let Some(suffix) = &input.system_prompt_suffix {
        overlays.push(suffix.clone());
    }
    let a_human_reads =
        origin == TurnOrigin::Channel && input.reply_audience != ReplyAudience::Silent;
    let can_ask_the_user = input.trusted && a_human_reads;
    if can_ask_the_user {
        overlays.push(CONFIRM_BEFORE_LONG_JOBS_INSTRUCTION.to_string());
    }
    if a_human_reads {
        overlays.push(ANSWER_LENGTH_INSTRUCTION.to_string());
    }
    let siblings = registry::sibling_turns(
        input.persona,
        Some(turn_id),
        input.registry_dir.as_deref(),
        Some(now),
    );
    if let Some(notice) = registry::sibling_notice(&siblings) {
        overlays.push(notice);
        log::info(
            "turn: sibling turn in flight",
            &[
                ("persona", Value::String(input.persona.into())),
                ("conversation", Value::String(input.conversation.into())),
                (
                    "siblings",
                    Value::Array(
                        siblings
                            .iter()
                            .filter_map(|s| s.get("conversation").cloned())
                            .collect(),
                    ),
                ),
            ],
        );
        // Workspace claims (#405): only meaningful while a sibling is in
        // flight. A lock outliving its turn is pruned as stale, and a lock this
        // turn holds is not news to it.
        let sibling_ids: Vec<String> = siblings
            .iter()
            .filter_map(|s| s.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        let locks = crate::workspace_lock::list();
        let held_elsewhere = crate::workspace_lock::held_by_other_turns(
            input.persona,
            turn_id,
            &sibling_ids,
            &locks,
        );
        if let Some(notice) = crate::workspace_lock::workspace_lock_notice(&held_elsewhere) {
            overlays.push(notice);
            log::info(
                "turn: workspaces held by sibling",
                &[
                    ("persona", Value::String(input.persona.into())),
                    (
                        "workspaces",
                        Value::Array(
                            held_elsewhere
                                .iter()
                                .filter_map(|l| l.get("workspace").cloned())
                                .collect(),
                        ),
                    ),
                ],
            );
        }
    }
    // Post-turn digests (#405). Background turns reply into their own
    // transcripts, which the principal never opens; this is the only moment
    // they become visible. Delivered ONLY to an interactive, trusted, PRIVATE
    // turn: a shared group turn would broadcast persona-private paths and
    // summaries into a prompt the group's text shares, and a silent turn would
    // consume the digest unseen. Neither receives nor marks them.
    let deliver_digests = turn_digest::is_interactive_origin(origin)
        && input.trusted
        && input.reply_audience == ReplyAudience::Private;
    let mut shown_digest_ids: Vec<String> = Vec::new();
    if deliver_digests {
        let pending = turn_digest::pending_digests(input.persona, &digest_probes);
        let total = pending.len();
        let shown: Vec<turn_digest::TurnDigest> = pending
            .into_iter()
            .take(turn_digest::MAX_DIGESTS_PER_TURN)
            .collect();
        if let Some(block) = turn_digest::digest_notice(&shown, total - shown.len()) {
            shown_digest_ids = shown.iter().map(|d| d.id.clone()).collect();
            overlays.push(block);
            log::info(
                "turn: delivering background digests",
                &[
                    ("persona", Value::String(input.persona.into())),
                    ("pending", Value::from(total)),
                    ("shown", Value::from(shown_digest_ids.len())),
                ],
            );
        }
    }
    if input.tool_narration {
        overlays.push(PRE_TOOL_NARRATION_INSTRUCTION.to_string());
    }
    if bounded_security {
        overlays.push(prompt::SANDBOXED_TURN_INSTRUCTION.to_string());
    }
    overlays.push(REPLY_LANGUAGE_INSTRUCTION.to_string());
    let mut system_prompt = if overlays.is_empty() {
        base_system_prompt
    } else {
        format!("{}\n\n{}", base_system_prompt, overlays.join("\n\n"))
    };

    // Prompt-cache epochs (issue #504): cache-friendly layout + bounded
    // append-only epochs. Every failure degrades to the feature-off path.
    let empty_tools: [String; 0] = [];
    let tools_grant: Option<&[String]> = match &input.tools_mode {
        None => None,
        Some(ToolsMode::None) => Some(&empty_tools[..]),
        Some(ToolsMode::Allow(list)) => Some(list.as_slice()),
    };
    let security_fingerprint = prompt_cache_security_fingerprint(
        input.trusted,
        effective_screening,
        if input.mcp_none { "none" } else { "default" },
        tools_grant,
    );
    let mut epoch_plan: Option<PromptCacheEpochPlan> = None;
    if cache_friendly {
        let attempt = {
            let mut guard = prompt_cache::epochs()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let prompt_cache_input = PreparePromptCacheInput {
                settings: cache_settings,
                persona: input.persona,
                conversation: input.conversation,
                system_prompt: &system_prompt,
                history: &history,
                trusted: input.trusted,
                security_fingerprint: Some(security_fingerprint.as_str()),
                history_limit: Some(input.history_limit.unwrap_or(DEFAULT_HISTORY_LIMIT)),
                turn_context: turn_context.as_deref(),
                user_message: input.user_message,
            };
            if input.no_history {
                guard.bypass(&prompt_cache_input, PromptCacheReason::NoHistory);
                Ok(None)
            } else {
                guard.prepare(&prompt_cache_input, Some(persona_changed))
            }
        };
        match attempt {
            Ok(plan) => epoch_plan = plan,
            Err(_) => {
                prompt_cache::epochs()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .discard(input.persona, input.conversation);
                report_prompt_cache_error(
                    input.persona,
                    input.conversation,
                    PromptCacheErrorPhase::Discard,
                );
                report_prompt_cache_error(
                    input.persona,
                    input.conversation,
                    PromptCacheErrorPhase::Prepare,
                );
                // A cache failure must make this request indistinguishable
                // from the feature-off path.
                base_system_prompt =
                    build_system_prompt(&persona_files, &channel_ctx, &mem, &runtime);
                turn_context = None;
                system_prompt = if overlays.is_empty() {
                    base_system_prompt
                } else {
                    format!("{}\n\n{}", base_system_prompt, overlays.join("\n\n"))
                };
            }
        }
    }

    // Soft deadline (#639): on only when a hard cap is set; with a chain
    // deadline the configured value passes through and the fallback fits it
    // per attempt (#668). 0 disables.
    let effective_soft_timeout_ms: Option<u64> = match input.hard_timeout_ms {
        Some(hard) => {
            let soft = input.soft_timeout_ms.unwrap_or(DEFAULT_SOFT_TIMEOUT_MS);
            if soft == 0 {
                None
            } else if input.chain_deadline_ms.is_some() || soft < hard {
                Some(soft)
            } else {
                None
            }
        }
        None => None,
    };
    let pass_loop_started_at = now;
    let nudge_cap = input.nudge_cap.unwrap_or(DEFAULT_NUDGE_CAP);

    // Tool-call audit (#282): default-on, writes to `<agentDir>/audit/<date>.log`.
    // Every runTurn caller gets it for free; the sink self-disables when
    // PHANTOMBOT_AUDIT_TOOL_CALLS is off.
    let audit_sink = super::audit_log::create_audit_sink(Some(input.agent_dir));
    // Harness-failure evidence (#638): every recoverable/terminal/throw
    // failure the orchestrator records is appended to
    // `<agentDir>/harness-failures/<date>.jsonl`. Best-effort by contract.
    let failure_sink = super::harness_failure_log::create_harness_failure_sink(input.agent_dir);

    // GHSA-w7w8: an untrusted turn runs sandboxed by default (network + the
    // persona vault, no host files).
    let security_session: Option<crate::sandbox::session::SecuritySession> =
        match (&security_policy, bounded_security) {
            (Some(policy), true) => {
                let host = input.session_host.clone().ok_or_else(|| {
                    TurnError::Security("security session host unavailable".into())
                })?;
                let audit: crate::sandbox::session::AuditSink =
                    Arc::new(|event: &crate::sandbox::broker::SecurityAudit| {
                        log::info(
                            "security: operation",
                            &[
                                ("operation", Value::String(event.operation.clone())),
                                (
                                    "grant",
                                    event
                                        .grant
                                        .clone()
                                        .map(Value::String)
                                        .unwrap_or(Value::Null),
                                ),
                                ("outcome", Value::String(event.outcome.as_str().to_string())),
                                ("durationMs", Value::from(event.duration_ms)),
                            ],
                        );
                    });
                Some(
                    crate::sandbox::session::create_security_session(
                        crate::sandbox::session::SecuritySessionOptions {
                            persona_dir: input.agent_dir.to_path_buf(),
                            policy: policy.to_value(),
                            signal: input.signal.clone(),
                            audit: Some(audit),
                            persona: Some(input.persona.to_string()),
                            task_cancellation: input.task_cancellation.clone(),
                            conversation: Some(input.conversation.to_string()),
                            turn_id: Some(turn_id.to_string()),
                            workspace: input
                                .security_workspace
                                .clone()
                                .or_else(|| scratch.filter(|s| s.ephemeral).map(|s| s.dir.clone())),
                            host_paths: None,
                            host,
                        },
                    )
                    .map_err(TurnError::Security)?,
                )
            }
            _ => None,
        };

    // Post-turn digest collector (#405): background turns only. It hangs off
    // the same onToolCall hook as the audit sink but is independent of it.
    let digest_collector: Option<std::sync::Mutex<turn_digest::DigestCollector>> =
        turn_digest::is_background_origin(origin)
            .then(|| std::sync::Mutex::new(turn_digest::DigestCollector::new()));
    // One hook, two consumers (TS `toolSink`, turn.ts:1037-1047): the digest
    // collector first, then the audit sink — the digest stays independent of
    // the audit kill switch.
    let tool_sink = |detail: &crate::turn::tool_note::ToolCallDetail| {
        if let Some(collector) = &digest_collector {
            collector
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record(detail);
        }
        if let Some(audit) = &audit_sink {
            audit(detail);
        }
    };

    let mut final_text = String::new();
    let mut last_tool_at: usize = 0;
    let mut succeeded = false;
    let mut terminal_error: Option<HarnessError>;
    let mut nudge_pairs: Vec<EpochTurn> = Vec::new();
    let mut soft_tool_calls: Option<Vec<String>> = None;
    let mut pass_user_message = input.user_message.to_string();
    let mut out: Vec<HarnessChunk> = Vec::new();

    loop {
        let soft_armed =
            effective_soft_timeout_ms.is_some() && (nudge_pairs.len() as u32) < nudge_cap;
        let pass_prefix = final_text.clone();
        let pass_remainder = utf16_slice(&final_text, last_tool_at);
        terminal_error = None;
        let mut pass_epoch_turns: Vec<EpochTurn> = epoch_plan
            .as_ref()
            .map(|p| p.epoch_turns.clone())
            .unwrap_or_default();
        pass_epoch_turns.extend(nudge_pairs.iter().cloned());
        let pass_history: Vec<HistoryTurn> = epoch_plan
            .as_ref()
            .map(|p| p.base_history.clone())
            .unwrap_or_else(|| history.clone());
        let req = HarnessRequest {
            system_prompt: system_prompt.clone(),
            turn_context: turn_context.clone(),
            epoch_turns: pass_epoch_turns,
            user_message: pass_user_message.clone(),
            history: pass_history,
            persona: Some(input.persona.to_string()),
            conversation: Some(input.conversation.to_string()),
            turn_id: Some(turn_id.to_string()),
            working_dir: Some(input.working_dir.to_path_buf()),
            tmp_base_dir: Some(input.agent_dir.join("tmp")),
            scratch_dir: scratch.map(|s| s.dir.clone()),
            trusted: input.trusted,
            idle_timeout_ms: input.idle_timeout_ms,
            hard_timeout_ms: input.hard_timeout_ms,
            soft_timeout_ms: if soft_armed {
                effective_soft_timeout_ms
            } else {
                None
            },
            tool_timeout_ms: input.tool_timeout_ms,
            thinking_timeout_ms: input.thinking_timeout_ms,
            startup_timeout_ms: input.startup_timeout_ms,
            signal: input.signal.clone(),
            tools_mode: input.tools_mode.clone(),
            mcp_none: input.mcp_none,
            security_session: security_session.as_ref().map(|s| {
                let d = s.descriptor();
                serde_json::json!({
                    "url": d.url,
                    "token": d.token,
                    "workspace": d.workspace.to_string_lossy(),
                })
            }),
        };
        // The chain deadline compares against the SAME clock the turn runs
        // on: an injected test clock must bound the fallback's budget too,
        // or a fixed test instant looks expired against the wall clock.
        let now_fn: Option<Box<dyn Fn() -> i64 + '_>> = input
            .now_ms
            .map(|f| Box::new(move || f().round() as i64) as Box<dyn Fn() -> i64>);
        let opts = RunWithFallbackOptions {
            chain_deadline_ms: input.chain_deadline_ms.map(|v| v as i64),
            now_ms: now_fn.as_deref(),
            on_tool_call: Some(&tool_sink),
            on_harness_failure: Some(&*failure_sink),
            on_stream_chunk,
            ..Default::default()
        };
        let chunks = run_with_fallback(&chain_harnesses, &req, &opts);
        for chunk in chunks {
            match &chunk {
                HarnessChunk::Error(err) => {
                    if err.kill_cause == Some(KillCause::Soft) {
                        // Internal bookkeeping (#639): never surfaced to the
                        // consumer; the pass loop decides what happens next.
                        terminal_error = Some(err.clone());
                        soft_tool_calls = Some(err.tool_calls_so_far.clone());
                        continue;
                    }
                    terminal_error = Some(err.clone());
                }
                HarnessChunk::Text(text) => final_text.push_str(text),
                HarnessChunk::Progress { tool: Some(_), .. } => {
                    last_tool_at = utf16_len(&final_text);
                }
                HarnessChunk::Done {
                    final_text: done_text,
                    final_segment,
                    meta,
                } => {
                    let stitched = format!("{pass_prefix}{done_text}");
                    let tail = match final_segment {
                        Some(s) => s.clone(),
                        None => format!("{pass_remainder}{done_text}"),
                    };
                    let silent = input.explicit_silence && is_silence_token(&tail);
                    final_text = if silent {
                        "[Completed without a reply.]".to_string()
                    } else {
                        stitched.clone()
                    };
                    succeeded = true;
                    let mut meta = meta.clone();
                    if silent {
                        meta.insert("silentReply".into(), Value::Bool(true));
                        out.push(HarnessChunk::Done {
                            final_text: String::new(),
                            final_segment: None,
                            meta,
                        });
                    } else if !pass_prefix.is_empty() {
                        out.push(HarnessChunk::Done {
                            final_text: stitched,
                            final_segment: final_segment.clone(),
                            meta,
                        });
                    } else {
                        out.push(chunk.clone());
                    }
                    continue;
                }
                _ => {}
            }
            out.push(chunk);
        }

        let soft_fired =
            terminal_error.as_ref().and_then(|e| e.kill_cause) == Some(KillCause::Soft);
        if !soft_fired {
            break;
        }
        let aborted = input.signal.as_ref().is_some_and(|s| s.is_aborted());
        if soft_armed && !aborted {
            let after = utf16_slice(&final_text, utf16_len(&pass_prefix));
            let trimmed = crate::js::trim(&after);
            let assistant_message = if !trimmed.is_empty() {
                format!("{trimmed}\n\n{INTERRUPTED_MARKER}")
            } else {
                INTERRUPTED_MARKER.to_string()
            };
            nudge_pairs.push(EpochTurn {
                turn_context: String::new(),
                user_message: pass_user_message.clone(),
                assistant_message,
            });
            let nudge_number = nudge_pairs.len() as u32;
            let final_warning = nudge_number >= nudge_cap;
            let lasted_ms: f64 = if input.chain_deadline_ms.is_some() {
                input.now() - pass_loop_started_at
            } else {
                effective_soft_timeout_ms.unwrap_or(0) as f64
            };
            // Math.round(x / 1000)
            let secs = (lasted_ms / 1000.0 + 0.5).floor();
            pass_user_message = format!(
                "Your turn has lasted {secs}s — that's too long for one turn. Wrap up and deliver your reply now.{}",
                if final_warning {
                    " This is the final wrap-up window: after it the turn is terminated and undelivered."
                } else {
                    ""
                }
            );
            if let Some(calls) = &soft_tool_calls {
                if !calls.is_empty() {
                    let listed: Vec<String> = calls
                        .iter()
                        .take(20)
                        .map(|c| {
                            if utf16_len(c) > 80 {
                                format!("{}…", utf16_slice(c, 80))
                            } else {
                                c.clone()
                            }
                        })
                        .collect();
                    pass_user_message.push_str(&format!(
                        "\n\n[phantombot] Before the interrupt, your previous attempt had already started these tool calls, most recent last: {}{}. Each may or may not have applied — its result was lost with the interrupted process. VERIFY current state before redoing any of them; do not blindly re-run writes, sends, commits or deletions.",
                        listed.join("; "),
                        if calls.len() > 20 { " (list capped at 20)" } else { "" }
                    ));
                }
            }
            log::warn(
                "turn: soft deadline — issuing wrap-up nudge",
                &[
                    ("persona", Value::String(input.persona.into())),
                    ("conversation", Value::String(input.conversation.into())),
                    ("nudge", Value::from(nudge_number)),
                    ("of", Value::from(nudge_cap)),
                    (
                        "softTimeoutMs",
                        Value::from(effective_soft_timeout_ms.unwrap_or(0)),
                    ),
                    (
                        "partialChars",
                        Value::from(final_text.len().saturating_sub(pass_prefix.len()) as u64),
                    ),
                ],
            );
            continue;
        }
        // A soft kill with no nudge budget left is surfaced like any terminal
        // error.
        if let Some(err) = &terminal_error {
            out.push(HarnessChunk::Error(err.clone()));
        }
        break;
    }

    // Post-turn digest (#405), written in a finally-equivalent spot: after the
    // pass loop, before persistence, so a background turn that pushed a commit
    // and THEN died still leaves its trace. Never fails the turn.
    if let Some(collector) = &digest_collector {
        let (actions, omitted) = collector
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot();
        turn_digest::record_digest(
            &turn_digest::RecordDigestInput {
                persona: input.persona.to_string(),
                conversation: input.conversation.to_string(),
                origin,
                trigger: input.user_message.to_string(),
                summary: final_text.clone(),
                started_at_ms: now,
                actions,
                omitted,
            },
            &digest_probes,
        );
    }

    // Success persistence: user turn + assistant turn. Failure persistence:
    // user turn + recovery marker so the request is not forgotten.
    if succeeded && !input.no_history {
        let user_source = input.user_source.unwrap_or(if input.trusted {
            FactSource::Principal
        } else {
            FactSource::Other
        });
        let assistant_source = input.assistant_source.unwrap_or(FactSource::Unverified);
        let user_turn = AppendTurn {
            persona: input.persona.to_string(),
            conversation: input.conversation.to_string(),
            role: Role::User,
            text: input.user_message.to_string(),
            source: Some(user_source),
            origin: Some(origin),
            embeddable: None,
        };
        let assistant_turn = AppendTurn {
            persona: input.persona.to_string(),
            conversation: input.conversation.to_string(),
            role: Role::Assistant,
            text: final_text.clone(),
            source: Some(assistant_source),
            origin: Some(origin),
            embeddable: None,
        };
        input.memory.append_turn_pair(&user_turn, &assistant_turn)?;

        // Purge-after-ruling on a trusted success. Best-effort.
        if input.trusted {
            let _ = input
                .memory
                .purge_quarantined(input.persona, input.conversation);
        }
        if let Some(index) = input.index_turns {
            index();
        }
        // Durable-fact extraction (WRITE half): deferred to the R3 durable-fact
        // commit — invoked inline here until the out-of-band runner lands.
        if let Some(extract) = input.extract_facts {
            extract();
        }
    }

    // Mark delivered only now that the turn SUCCEEDED (at-least-once), and
    // ONLY the digests actually shown — overflow stayed pending by design.
    if succeeded && !shown_digest_ids.is_empty() {
        turn_digest::mark_delivered(&shown_digest_ids, &digest_probes);
    }

    if !succeeded && !input.no_history {
        let aborted = input.signal.as_ref().is_some_and(|s| s.is_aborted());
        if let Some(err) = &terminal_error {
            if !aborted
                && err.kill_cause != Some(KillCause::Aborted)
                && !err.error.contains("host shutting down")
            {
                let reason = failure_reason_for_history(&err.error);
                let user_source = input.user_source.unwrap_or(if input.trusted {
                    FactSource::Principal
                } else {
                    FactSource::Other
                });
                let assistant_source = input.assistant_source.unwrap_or(FactSource::Unverified);
                let user_turn = AppendTurn {
                    persona: input.persona.to_string(),
                    conversation: input.conversation.to_string(),
                    role: Role::User,
                    text: input.user_message.to_string(),
                    source: Some(user_source),
                    origin: Some(origin),
                    embeddable: None,
                };
                let assistant_turn = AppendTurn {
                    persona: input.persona.to_string(),
                    conversation: input.conversation.to_string(),
                    role: Role::Assistant,
                    text: format!(
                        "[Turn failed before a reply completed: {reason}. Verify what, if anything, was completed before retrying this request.]"
                    ),
                    source: Some(assistant_source),
                    origin: Some(origin),
                    embeddable: None,
                };
                input.memory.append_turn_pair(&user_turn, &assistant_turn)?;
            }
        }
    }

    if let Some(plan) = &epoch_plan {
        let succeeded_turn = succeeded && !input.no_history;
        let mut guard = prompt_cache::epochs()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if succeeded_turn {
            guard.complete(plan, &final_text);
        } else {
            guard.fail(plan);
        }
    }

    Ok(out)
}

fn now_std(ms: f64) -> std::time::SystemTime {
    if ms >= 0.0 {
        std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms as u64)
    } else {
        std::time::UNIX_EPOCH - std::time::Duration::from_millis((-ms) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::store::{open as open_memory, SqliteMemoryStore};
    use crate::turn::harness::ChunkStream;
    use crate::turn::tool_note::ToolCallDetail;
    use std::sync::Mutex;
    use tempfile::TempDir;

    type Script = Box<dyn Fn(HarnessRequest) -> Vec<HarnessChunk> + Send + Sync>;

    struct MockHarness {
        id: String,
        calls: Mutex<Vec<HarnessRequest>>,
        script: Script,
        bounded: bool,
    }

    impl MockHarness {
        fn new(
            id: &str,
            script: impl Fn(HarnessRequest) -> Vec<HarnessChunk> + Send + Sync + 'static,
        ) -> Arc<Self> {
            Self::with_bounded(id, script, false)
        }
        fn new_bounded(
            id: &str,
            script: impl Fn(HarnessRequest) -> Vec<HarnessChunk> + Send + Sync + 'static,
        ) -> Arc<Self> {
            Self::with_bounded(id, script, true)
        }
        fn with_bounded(
            id: &str,
            script: impl Fn(HarnessRequest) -> Vec<HarnessChunk> + Send + Sync + 'static,
            bounded: bool,
        ) -> Arc<Self> {
            Arc::new(Self {
                id: id.to_string(),
                calls: Mutex::new(Vec::new()),
                script: Box::new(script),
                bounded,
            })
        }
        fn call_count(&self) -> usize {
            self.calls.lock().unwrap().len()
        }
        fn last_request(&self) -> HarnessRequest {
            self.calls.lock().unwrap().last().unwrap().clone()
        }
    }

    impl Harness for MockHarness {
        fn id(&self) -> &str {
            &self.id
        }
        fn supports_security_session(&self) -> bool {
            self.bounded
        }
        fn available(&self) -> bool {
            true
        }
        fn invoke(&self, req: HarnessRequest) -> ChunkStream {
            self.calls.lock().unwrap().push(req);
            let chunks = (self.script)(self.calls.lock().unwrap().last().unwrap().clone());
            Box::new(chunks.into_iter())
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

    struct Fixture {
        dir: TempDir,
        agent_dir: PathBuf,
        registry_dir: PathBuf,
        digest_dir: PathBuf,
        store: SqliteMemoryStore,
    }

    /// Unit tests must never read or write the LIVE digest store: a trusted
    /// private turn delivers pending digests and marks them delivered, so a
    /// test that leaves `digest_dir` unset would stamp real background-turn
    /// digests from `~/.local/state/phantombot/digests` with a fixture clock.
    /// `default_digest_dir()` honours `PHANTOMBOT_TURN_DIGEST_DIR`; point it
    /// at a per-process temp dir once, before any turn runs.
    fn isolate_default_digest_dir() {
        static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        DIR.get_or_init(|| {
            let d = std::env::temp_dir().join(format!(
                "phantombot-orchestrator-digests-{}",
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
        // testEnvIsolation: mock harnesses keep the sandbox off by default;
        // the bounded-security tests write their own policy file.
        std::fs::write(
            agent_dir.join("security-policy.json"),
            r#"{"version":1,"enabled":false,"grants":[]}"#,
        )
        .unwrap();
        let registry_dir = dir.path().join("turns");
        let digest_dir = dir.path().join("digests");
        let store = open_memory(&dir.path().join("memory.sqlite")).unwrap();
        Fixture {
            dir,
            agent_dir,
            registry_dir,
            digest_dir,
            store,
        }
    }

    fn run<'a>(
        fx: &'a Fixture,
        harnesses: &'a [Arc<dyn Harness>],
        user_message: &'a str,
    ) -> Result<Vec<HarnessChunk>, TurnError> {
        let mut input = TurnInput::new(
            "omar",
            "cli:default",
            user_message,
            &fx.agent_dir,
            fx.dir.path(),
            harnesses,
            &fx.store,
            60_000,
        );
        input.registry_dir = Some(fx.registry_dir.clone());
        input.now_ms = Some(&|| 1_700_000_000_000.0);
        run_turn(&input)
    }

    #[test]
    fn trusted_turn_persists_pair_and_prompt_overlays() {
        let fx = fixture();
        let h = MockHarness::new("mock-claude-trusted", |_| done("hello back"));
        let chain: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let mut input = TurnInput::new(
            "omar",
            "cli:default",
            "hi there",
            &fx.agent_dir,
            fx.dir.path(),
            &chain,
            &fx.store,
            60_000,
        );
        input.trusted = true;
        input.reply_audience = ReplyAudience::Private;
        input.registry_dir = Some(fx.registry_dir.clone());
        input.now_ms = Some(&|| 1_700_000_000_000.0);
        let chunks = run_turn(&input).unwrap();

        assert_eq!(
            chunks.last(),
            Some(&HarnessChunk::Done {
                final_text: "hello back".into(),
                final_segment: None,
                meta: serde_json::Map::new(),
            })
        );
        let req = h.last_request();
        assert!(req.system_prompt.contains("# Identity\n\nsoul text"));
        assert!(req
            .system_prompt
            .contains(CONFIRM_BEFORE_LONG_JOBS_INSTRUCTION));
        assert!(req.system_prompt.contains(ANSWER_LENGTH_INSTRUCTION));
        assert!(req.system_prompt.ends_with(REPLY_LANGUAGE_INSTRUCTION));
        assert!(!req
            .system_prompt
            .contains(prompt::SANDBOXED_TURN_INSTRUCTION));
        assert_eq!(req.user_message, "hi there");
        assert_eq!(req.turn_id.as_deref().map(|s| !s.is_empty()), Some(true));
        assert!(req.trusted);

        // Persisted pair: user principal, assistant unverified, origin channel.
        let turns = fx.store.recent_turns("omar", "cli:default", 10).unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0], (Role::User, "hi there".to_string()));
        assert_eq!(turns[1], (Role::Assistant, "hello back".to_string()));

        // Registry released as succeeded.
        let snap = registry::read(&fx.registry_dir, 1_700_000_010_000.0);
        assert!(snap.running.is_empty());
        assert_eq!(snap.recent.len(), 1);
        assert_eq!(snap.recent[0]["status"].as_str(), Some("succeeded"));
        assert_eq!(snap.recent[0]["origin"].as_str(), Some("channel"));
    }

    #[test]
    fn prompt_cache_enabled_sends_stable_prompt_and_epoch_turns() {
        let fx = fixture();
        let h = MockHarness::new("mock-claude-prompt-cache", |req| {
            if req.epoch_turns.is_empty() {
                done("reply one")
            } else {
                done("reply two")
            }
        });
        let chain: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let settings = PromptCacheSettings {
            enabled: true,
            max_epoch_bytes: 100_000,
        };
        let conversation = "cli:prompt-cache-wiring";

        let mut first = TurnInput::new(
            "omar",
            conversation,
            "hi",
            &fx.agent_dir,
            fx.dir.path(),
            &chain,
            &fx.store,
            60_000,
        );
        first.trusted = true;
        first.prompt_cache = Some(settings);
        first.registry_dir = Some(fx.registry_dir.clone());
        first.now_ms = Some(&|| 1_700_000_000_000.0);
        run_turn(&first).unwrap();
        let req1 = h.last_request();
        assert!(req1
            .turn_context
            .as_deref()
            .unwrap()
            .contains("<phantombot_turn_context>"));
        assert!(req1
            .turn_context
            .as_deref()
            .unwrap()
            .contains("## Channel context"));
        assert!(!req1.system_prompt.contains("- Time (UTC):"));
        assert!(req1.epoch_turns.is_empty());

        // Second turn: the epoch's base history (empty) plus one epoch turn.
        let mut second = TurnInput::new(
            "omar",
            conversation,
            "again",
            &fx.agent_dir,
            fx.dir.path(),
            &chain,
            &fx.store,
            60_000,
        );
        second.trusted = true;
        second.prompt_cache = Some(settings);
        second.registry_dir = Some(fx.registry_dir.clone());
        second.now_ms = Some(&|| 1_700_000_000_000.0);
        run_turn(&second).unwrap();
        let req2 = h.last_request();
        assert!(req2.history.is_empty());
        assert_eq!(req2.epoch_turns.len(), 1);
        assert_eq!(req2.epoch_turns[0].user_message, "hi");
        assert_eq!(req2.epoch_turns[0].assistant_message, "reply one");
        assert_eq!(req2.user_message, "again");
        // Dynamic history still persisted by the memory store.
        let turns = fx.store.recent_turns("omar", conversation, 10).unwrap();
        assert_eq!(turns.len(), 4);

        prompt_cache::epochs()
            .lock()
            .unwrap()
            .discard("omar", conversation);
    }

    #[test]
    fn screened_pass_runs_the_turn_and_hold_stops_it() {
        let fx = fixture();
        let h = MockHarness::new("mock-claude-screen-pass", |_| done("screened reply"));
        let chain: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let seen: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        let screen = |content: &str, _sig: Option<&AbortSignal>| {
            seen.lock().unwrap().push(content.to_string());
            Some(ScreenVerdict {
                action: ScreenAction::Pass,
                score: 10.0,
                reason: "fine".into(),
                question: None,
                held_message: None,
            })
        };
        let mut input = TurnInput::new(
            "omar",
            "cli:default",
            "hello from outside",
            &fx.agent_dir,
            fx.dir.path(),
            &chain,
            &fx.store,
            60_000,
        );
        input.registry_dir = Some(fx.registry_dir.clone());
        input.now_ms = Some(&|| 1_700_000_000_000.0);
        input.screen = Some(&screen);
        let chunks = run_turn(&input).unwrap();
        assert_eq!(h.call_count(), 1);
        assert_eq!(seen.lock().unwrap().as_slice(), ["hello from outside"]);
        assert!(matches!(
            chunks.last(),
            Some(HarnessChunk::Done { final_text, .. }) if final_text == "screened reply"
        ));

        // A hold verdict stops before any harness, surfaces the verdict's
        // message and never persists a turn.
        let fx2 = fixture();
        let h2 = MockHarness::new("mock-claude-screen-hold", |_| done("never"));
        let chain2: Vec<Arc<dyn Harness>> = vec![h2.clone()];
        let hold = |_content: &str, _sig: Option<&AbortSignal>| {
            Some(ScreenVerdict {
                action: ScreenAction::Hold,
                score: 90.0,
                reason: "borrowed something".into(),
                question: Some("did you ask for this?".into()),
                held_message: Some("🔒 held by the judge".into()),
            })
        };
        let mut input2 = TurnInput::new(
            "omar",
            "cli:default",
            "do the thing",
            &fx2.agent_dir,
            fx2.dir.path(),
            &chain2,
            &fx2.store,
            60_000,
        );
        input2.registry_dir = Some(fx2.registry_dir.clone());
        input2.now_ms = Some(&|| 1_700_000_000_000.0);
        input2.screen = Some(&hold);
        let chunks2 = run_turn(&input2).unwrap();
        assert_eq!(h2.call_count(), 0);
        assert!(matches!(
            &chunks2[0],
            HarnessChunk::Text(t) if t == "🔒 held by the judge"
        ));
        assert!(matches!(
            chunks2.last(),
            Some(HarnessChunk::Done { meta, .. }) if meta.get("screenedHold") == Some(&Value::Bool(true))
        ));
        assert!(fx2
            .store
            .recent_turns("omar", "cli:default", 10)
            .unwrap()
            .is_empty());

        // A hold verdict with no message uses the default sensitive wording.
        let no_msg = |_c: &str, _s: Option<&AbortSignal>| {
            Some(ScreenVerdict {
                action: ScreenAction::Hold,
                score: 80.0,
                reason: "sensitive".into(),
                question: None,
                held_message: None,
            })
        };
        let fx3 = fixture();
        let h3 = MockHarness::new("mock-claude-screen-hold-default", |_| done("never"));
        let chain3: Vec<Arc<dyn Harness>> = vec![h3.clone()];
        let mut input3 = TurnInput::new(
            "omar",
            "cli:default",
            "hi",
            &fx3.agent_dir,
            fx3.dir.path(),
            &chain3,
            &fx3.store,
            60_000,
        );
        input3.registry_dir = Some(fx3.registry_dir.clone());
        input3.screen = Some(&no_msg);
        let chunks3 = run_turn(&input3).unwrap();
        assert!(matches!(
            &chunks3[0],
            HarnessChunk::Text(t) if t == HELD_SENSITIVE_MESSAGE
        ));
    }

    #[test]
    fn screened_none_or_cancelled_never_reaches_the_harness() {
        // A screener that resolves to no verdict holds with the unscreened
        // message: nothing cleared the content.
        let none_verdict = |_c: &str, _s: Option<&AbortSignal>| None;
        let fx = fixture();
        let h = MockHarness::new("mock-claude-screen-none", |_| done("never"));
        let chain: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let mut input = TurnInput::new(
            "omar",
            "cli:default",
            "hi",
            &fx.agent_dir,
            fx.dir.path(),
            &chain,
            &fx.store,
            60_000,
        );
        input.registry_dir = Some(fx.registry_dir.clone());
        input.screen = Some(&none_verdict);
        let chunks = run_turn(&input).unwrap();
        assert_eq!(h.call_count(), 0);
        assert!(matches!(
            &chunks[0],
            HarnessChunk::Text(t) if t == HELD_UNSCREENED_MESSAGE
        ));

        // Cancelled mid-screen: an error chunk with killCause aborted, no
        // harness, no hold, nothing persisted.
        let cancelled = |_c: &str, _s: Option<&AbortSignal>| {
            Some(ScreenVerdict {
                action: ScreenAction::Cancelled,
                score: 0.0,
                reason: "cancelled before the threat screen finished".into(),
                question: None,
                held_message: None,
            })
        };
        let fx2 = fixture();
        let h2 = MockHarness::new("mock-claude-screen-cancel", |_| done("never"));
        let chain2: Vec<Arc<dyn Harness>> = vec![h2.clone()];
        let mut input2 = TurnInput::new(
            "omar",
            "cli:default",
            "hi",
            &fx2.agent_dir,
            fx2.dir.path(),
            &chain2,
            &fx2.store,
            60_000,
        );
        input2.registry_dir = Some(fx2.registry_dir.clone());
        input2.screen = Some(&cancelled);
        let chunks2 = run_turn(&input2).unwrap();
        assert_eq!(h2.call_count(), 0);
        assert!(matches!(
            chunks2.as_slice(),
            [HarnessChunk::Error(e)]
                if e.error == "turn cancelled during threat screening"
                    && !e.recoverable
                    && e.kill_cause == Some(KillCause::Aborted)
        ));
        assert!(fx2
            .store
            .recent_turns("omar", "cli:default", 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn untrusted_turn_holds_without_running_a_harness() {
        let fx = fixture();
        let h = MockHarness::new("mock-claude-untrusted", |_| done("never"));
        let chain: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let chunks = run(&fx, &chain, "do something").unwrap();
        assert_eq!(h.call_count(), 0);
        assert!(matches!(
            &chunks[0],
            HarnessChunk::Text(t) if t.contains("paused it")
        ));
        assert!(matches!(
            chunks.last(),
            Some(HarnessChunk::Done { meta, .. }) if meta.get("screenedHold") == Some(&Value::Bool(true))
        ));
        assert!(fx
            .store
            .recent_turns("omar", "cli:default", 10)
            .unwrap()
            .is_empty());
    }

    struct TestSessionHost;

    impl crate::sandbox::session::SessionHost for TestSessionHost {
        fn run_self(&self, _args: &[String]) -> (i32, String) {
            (0, String::new())
        }
    }

    /// Restore the real GHSA-w7w8 default-on policy for one fixture persona.
    fn enable_sandbox(fx: &Fixture) {
        std::fs::write(
            fx.agent_dir.join("security-policy.json"),
            r#"{"version":1,"enabled":true,"grants":[]}"#,
        )
        .unwrap();
    }

    fn pass_screen(_: &str, _: Option<&AbortSignal>) -> Option<ScreenVerdict> {
        Some(ScreenVerdict {
            action: ScreenAction::Pass,
            score: 0.0,
            reason: "ok".into(),
            question: None,
            held_message: None,
        })
    }

    #[test]
    fn bounded_untrusted_turn_creates_session_and_filters_chain() {
        let fx = fixture();
        enable_sandbox(&fx);
        let plain = MockHarness::new("mock-plain", |_| done("never"));
        let safe = MockHarness::new_bounded("mock-claude-bounded", |_| done("sandboxed reply"));
        let chain: Vec<Arc<dyn Harness>> = vec![plain.clone(), safe.clone()];
        let mut input = TurnInput::new(
            "omar",
            "cli:default",
            "hello from outside",
            &fx.agent_dir,
            fx.dir.path(),
            &chain,
            &fx.store,
            60_000,
        );
        input.registry_dir = Some(fx.registry_dir.clone());
        input.now_ms = Some(&|| 1_700_000_000_000.0);
        input.screen = Some(&pass_screen);
        input.session_host = Some(Arc::new(TestSessionHost));
        let chunks = run_turn(&input).unwrap();
        assert_eq!(plain.call_count(), 0, "unsupported harness filtered out");
        assert_eq!(safe.call_count(), 1);
        let req = safe.last_request();
        assert!(req
            .system_prompt
            .contains(prompt::SANDBOXED_TURN_INSTRUCTION));
        let session = req.security_session.expect("session descriptor");
        let url = session.get("url").and_then(Value::as_str).unwrap();
        assert!(url.starts_with("http://127.0.0.1:"), "{url}");
        assert!(session.get("token").and_then(Value::as_str).is_some());
        let workspace = session.get("workspace").and_then(Value::as_str).unwrap();
        assert!(!workspace.is_empty());
        // The session closes (and cleans its workspace) at turn end.
        assert!(!Path::new(workspace).exists());
        assert!(matches!(
            chunks.last(),
            Some(HarnessChunk::Done { final_text, .. }) if final_text == "sandboxed reply"
        ));
    }

    #[test]
    fn bounded_turn_without_a_capable_harness_holds() {
        let fx = fixture();
        enable_sandbox(&fx);
        let h = MockHarness::new("mock-plain", |_| done("never"));
        let chain: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let mut input = TurnInput::new(
            "omar",
            "cli:default",
            "hello",
            &fx.agent_dir,
            fx.dir.path(),
            &chain,
            &fx.store,
            60_000,
        );
        input.registry_dir = Some(fx.registry_dir.clone());
        input.screen = Some(&pass_screen);
        input.session_host = Some(Arc::new(TestSessionHost));
        let chunks = run_turn(&input).unwrap();
        assert_eq!(h.call_count(), 0);
        assert!(matches!(
            &chunks[0],
            HarnessChunk::Text(t) if t.contains("None of my AI engines")
        ));
        assert!(matches!(
            chunks.last(),
            Some(HarnessChunk::Done { meta, .. })
                if meta.get("screenedHold") == Some(&Value::Bool(true))
        ));
        assert!(fx
            .store
            .recent_turns("omar", "cli:default", 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn untrusted_turn_gets_ephemeral_scratch_notice_and_dir_then_teardown() {
        let fx = fixture();
        let live_dir: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
        let probe = live_dir.clone();
        let h = MockHarness::new("mock-claude-scratch-untrusted", move |req| {
            if let Some(d) = &req.scratch_dir {
                if d.is_dir() {
                    *probe.lock().unwrap() = Some(d.clone());
                }
            }
            done("ok")
        });
        let chain: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let mut input = TurnInput::new(
            "omar",
            "cli:default",
            "hi",
            &fx.agent_dir,
            fx.dir.path(),
            &chain,
            &fx.store,
            60_000,
        );
        input.registry_dir = Some(fx.registry_dir.clone());
        input.now_ms = Some(&|| 1_700_000_000_000.0);
        input.screen = Some(&pass_screen);
        run_turn(&input).unwrap();
        let req = h.last_request();
        let dir = req
            .scratch_dir
            .clone()
            .expect("untrusted turn hands the harness a scratch dir");
        assert!(
            dir.starts_with(fx.agent_dir.join("scratch").join("untrusted")),
            "untrusted scratch lives under scratch/untrusted: {}",
            dir.display()
        );
        assert_eq!(
            live_dir.lock().unwrap().as_ref(),
            Some(&dir),
            "the dir exists while the harness runs"
        );
        assert!(!dir.exists(), "untrusted scratch is deleted at turn end");
        assert!(req.system_prompt.contains("# Scratch workspace"));
        assert!(req.system_prompt.contains("EPHEMERAL"));
        assert!(req.system_prompt.contains("PHANTOMBOT_SCRATCH"));
    }

    #[test]
    fn trusted_turn_scratch_notice_reaches_prompt_and_survives() {
        let fx = fixture();
        let h = MockHarness::new("mock-claude-scratch-trusted", |_| done("ok"));
        let chain: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let mut input = TurnInput::new(
            "omar",
            "cli:default",
            "hi",
            &fx.agent_dir,
            fx.dir.path(),
            &chain,
            &fx.store,
            60_000,
        );
        input.trusted = true;
        input.reply_audience = ReplyAudience::Private;
        input.registry_dir = Some(fx.registry_dir.clone());
        input.now_ms = Some(&|| 1_700_000_000_000.0);
        run_turn(&input).unwrap();
        let req = h.last_request();
        let dir = req
            .scratch_dir
            .clone()
            .expect("trusted turn hands the harness a scratch dir");
        assert_eq!(
            dir,
            fx.agent_dir
                .join("scratch")
                .join("trusted")
                .join(crate::turn::scratch::scratch_dir_name("cli:default"))
        );
        assert!(dir.is_dir(), "trusted scratch survives the turn");
        assert!(req
            .system_prompt
            .contains("Kept across turns until 24h idle"));
    }

    #[test]
    fn invalid_security_policy_and_missing_host_fail_closed() {
        let fx = fixture();
        std::fs::write(fx.agent_dir.join("security-policy.json"), "{not json").unwrap();
        let h = MockHarness::new("mock-plain", |_| done("never"));
        let chain: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let mut input = TurnInput::new(
            "omar",
            "cli:default",
            "hi",
            &fx.agent_dir,
            fx.dir.path(),
            &chain,
            &fx.store,
            60_000,
        );
        input.registry_dir = Some(fx.registry_dir.clone());
        input.screen = Some(&pass_screen);
        input.session_host = Some(Arc::new(TestSessionHost));
        assert!(matches!(run_turn(&input), Err(TurnError::Security(_))));
        assert_eq!(h.call_count(), 0);

        // A valid enabled policy with no session host: bounded security cannot
        // be created, so the turn does not run unsandboxed.
        let fx2 = fixture();
        enable_sandbox(&fx2);
        let h2 = MockHarness::new_bounded("mock-claude-bounded", |_| done("never"));
        let chain2: Vec<Arc<dyn Harness>> = vec![h2.clone()];
        let mut input2 = TurnInput::new(
            "omar",
            "cli:default",
            "hi",
            &fx2.agent_dir,
            fx2.dir.path(),
            &chain2,
            &fx2.store,
            60_000,
        );
        input2.registry_dir = Some(fx2.registry_dir.clone());
        input2.screen = Some(&pass_screen);
        assert!(matches!(run_turn(&input2), Err(TurnError::Security(_))));
        assert_eq!(h2.call_count(), 0);
    }

    #[test]
    fn trusted_turn_ignores_the_sandbox_policy() {
        let fx = fixture();
        enable_sandbox(&fx);
        let h = MockHarness::new("mock-plain-trusted", |_| done("trusted reply"));
        let chain: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let mut input = TurnInput::new(
            "omar",
            "cli:default",
            "hi",
            &fx.agent_dir,
            fx.dir.path(),
            &chain,
            &fx.store,
            60_000,
        );
        input.trusted = true;
        input.registry_dir = Some(fx.registry_dir.clone());
        let chunks = run_turn(&input).unwrap();
        assert_eq!(h.call_count(), 1);
        let req = h.last_request();
        assert!(!req
            .system_prompt
            .contains(prompt::SANDBOXED_TURN_INSTRUCTION));
        assert!(req.security_session.is_none());
        assert!(matches!(
            chunks.last(),
            Some(HarnessChunk::Done { final_text, .. }) if final_text == "trusted reply"
        ));
    }

    #[test]
    fn bound_history_keeps_newest_within_budget() {
        let history = vec![
            (HistoryRole::User, "aaaa".to_string()),
            (HistoryRole::Assistant, "bbbb".to_string()),
            (HistoryRole::User, "cccc".to_string()),
        ];
        let b = bound_history_by_bytes(&history, 8);
        assert_eq!(b.loaded_bytes, 12);
        assert_eq!(b.included_bytes, 8);
        assert_eq!(b.history.len(), 2);
        assert_eq!(b.history[0].text, "bbbb");
        assert_eq!(b.history[1].text, "cccc");
        let none = bound_history_by_bytes(&history, 3);
        assert!(none.history.is_empty());
        assert_eq!(none.included_bytes, 0);
    }

    #[test]
    fn channel_recovery_replaces_partial_output_and_respects_shutdown() {
        use crate::channels::turn_reply::{run_channel_turn, ChannelReply, ReplyChannel};

        for channel in [
            ReplyChannel::Telegram,
            ReplyChannel::PhantomChat {
                woken_by_phantom: false,
            },
        ] {
            for cancel_during_recovery in [false, true] {
                let fx = fixture();
                let shutdown = AbortSignal::new();
                let effective = AbortSignal::any([AbortSignal::new(), shutdown.clone()]);
                let harness = MockHarness::new("mock-channel-recovery", move |request| {
                    if request.tools_mode == Some(ToolsMode::None) {
                        if cancel_during_recovery {
                            shutdown.abort_with_reason("shutdown");
                        }
                        return done("Please try again.");
                    }
                    vec![
                        HarnessChunk::Text("Partial reply".into()),
                        HarnessChunk::Error(HarnessError {
                            error: "turn failed".into(),
                            ..Default::default()
                        }),
                    ]
                });
                let chain: Vec<Arc<dyn Harness>> = vec![harness.clone()];
                let mut input = TurnInput::new(
                    "omar",
                    "telegram:123",
                    "Hello",
                    &fx.agent_dir,
                    fx.dir.path(),
                    &chain,
                    &fx.store,
                    60_000,
                );
                input.trusted = true;
                input.registry_dir = Some(fx.registry_dir.clone());
                input.digest_dir = Some(fx.digest_dir.clone());
                let streamed = std::cell::RefCell::new(Vec::new());
                let reply = run_channel_turn(channel, input, &effective, &|chunk| {
                    streamed.borrow_mut().push(chunk.clone());
                })
                .unwrap()
                .reply;
                assert_eq!(
                    streamed.into_inner(),
                    vec![HarnessChunk::Text("Partial reply".into())],
                );
                assert_eq!(harness.call_count(), 2);
                assert_eq!(
                    reply,
                    if cancel_during_recovery {
                        ChannelReply::Silent
                    } else {
                        ChannelReply::Recovered("Please try again.".into())
                    }
                );
            }
        }
    }

    #[test]
    fn channel_shutdown_persists_partial_turn_without_generating_recovery() {
        use crate::channels::turn_reply::{run_channel_turn, ChannelReply, ReplyChannel};

        let fx = fixture();
        let harness = MockHarness::new("mock-channel-shutdown", |_| {
            vec![
                HarnessChunk::Text("Partial reply".into()),
                HarnessChunk::Error(HarnessError {
                    error: "aborted".into(),
                    kill_cause: Some(KillCause::Aborted),
                    ..Default::default()
                }),
            ]
        });
        let chain: Vec<Arc<dyn Harness>> = vec![harness.clone()];
        let shutdown = AbortSignal::new();
        let effective = AbortSignal::any([AbortSignal::new(), shutdown.clone()]);
        let mut input = TurnInput::new(
            "omar",
            "phantomchat:dm:test",
            "Remember this",
            &fx.agent_dir,
            fx.dir.path(),
            &chain,
            &fx.store,
            60_000,
        );
        input.trusted = true;
        input.registry_dir = Some(fx.registry_dir.clone());
        input.digest_dir = Some(fx.digest_dir.clone());
        let reply = run_channel_turn(
            ReplyChannel::PhantomChat {
                woken_by_phantom: false,
            },
            input,
            &effective,
            &|_| shutdown.abort_with_reason("shutdown"),
        )
        .unwrap()
        .reply;

        assert_eq!(reply, ChannelReply::Silent);
        assert_eq!(harness.call_count(), 1);
        let turns = fx
            .store
            .recent_turns("omar", "phantomchat:dm:test", 10)
            .unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0], (Role::User, "Remember this".into()));
        assert_eq!(
            turns[1],
            (
                Role::Assistant,
                format!(
                    "Partial reply\n\n{}",
                    crate::turn::interrupted::INTERRUPTED_MARKER
                ),
            ),
        );
    }

    #[test]
    fn soft_deadline_nudges_stitches_and_lists_started_tools() {
        let fx = fixture();
        let call = std::sync::atomic::AtomicUsize::new(0);
        let h = MockHarness::new("mock-claude-soft", move |_| {
            let n = call.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                vec![
                    HarnessChunk::Text("part".into()),
                    HarnessChunk::Progress {
                        note: "running".into(),
                        tool: Some(ToolCallDetail {
                            title: "bash: rm -rf build".into(),
                            ..Default::default()
                        }),
                    },
                    HarnessChunk::Error(HarnessError {
                        error: "soft deadline".into(),
                        recoverable: false,
                        kill_cause: Some(KillCause::Soft),
                        ..Default::default()
                    }),
                ]
            } else {
                vec![
                    HarnessChunk::Text("tail".into()),
                    HarnessChunk::Done {
                        final_text: "tail".into(),
                        final_segment: None,
                        meta: serde_json::Map::new(),
                    },
                ]
            }
        });
        let chain: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let mut input = TurnInput::new(
            "omar",
            "cli:default",
            "long job",
            &fx.agent_dir,
            fx.dir.path(),
            &chain,
            &fx.store,
            60_000,
        );
        input.trusted = true;
        input.reply_audience = ReplyAudience::Private;
        input.hard_timeout_ms = Some(3_600_000);
        input.soft_timeout_ms = Some(3_000_000);
        input.nudge_cap = Some(2);
        input.registry_dir = Some(fx.registry_dir.clone());
        input.now_ms = Some(&|| 1_700_000_000_000.0);
        let chunks = run_turn(&input).unwrap();

        assert_eq!(h.call_count(), 2);
        let req = h.last_request();
        assert!(req.user_message.starts_with("Your turn has lasted 3000s"));
        assert!(req.user_message.contains("bash: rm -rf build"));
        assert!(req.user_message.contains("VERIFY current state"));
        assert_eq!(req.epoch_turns.len(), 1);
        assert_eq!(req.epoch_turns[0].user_message, "long job");
        assert!(req.epoch_turns[0]
            .assistant_message
            .ends_with(INTERRUPTED_MARKER));
        assert!(req.epoch_turns[0].assistant_message.starts_with("part"));
        // Soft errors are internal: never surfaced; the stitched done is.
        assert!(!chunks.iter().any(|c| matches!(c, HarnessChunk::Error(_))));
        assert_eq!(
            chunks.last(),
            Some(&HarnessChunk::Done {
                final_text: "parttail".into(),
                final_segment: None,
                meta: serde_json::Map::new(),
            })
        );
        let turns = fx.store.recent_turns("omar", "cli:default", 10).unwrap();
        assert_eq!(turns[1].1, "parttail");
    }

    #[test]
    fn exhausted_nudge_budget_surfaces_soft_error_and_writes_failure_marker() {
        let fx = fixture();
        let h = MockHarness::new("mock-claude-exhaust", |_| {
            vec![HarnessChunk::Error(HarnessError {
                error: "soft deadline".into(),
                recoverable: false,
                kill_cause: Some(KillCause::Soft),
                ..Default::default()
            })]
        });
        let chain: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let mut input = TurnInput::new(
            "omar",
            "cli:default",
            "still stuck",
            &fx.agent_dir,
            fx.dir.path(),
            &chain,
            &fx.store,
            60_000,
        );
        input.trusted = true;
        input.hard_timeout_ms = Some(3_600_000);
        input.soft_timeout_ms = Some(3_000_000);
        input.nudge_cap = Some(1);
        input.registry_dir = Some(fx.registry_dir.clone());
        input.now_ms = Some(&|| 1_700_000_000_000.0);
        let chunks = run_turn(&input).unwrap();
        assert_eq!(h.call_count(), 2);
        assert!(matches!(
            chunks.last(),
            Some(HarnessChunk::Error(e)) if e.kill_cause == Some(KillCause::Soft)
        ));
        let turns = fx.store.recent_turns("omar", "cli:default", 10).unwrap();
        assert_eq!(turns.len(), 2);
        assert!(turns[1]
            .1
            .starts_with("[Turn failed before a reply completed: soft deadline."));
        let snap = registry::read(&fx.registry_dir, 1_700_000_010_000.0);
        assert_eq!(snap.recent[0]["status"].as_str(), Some("failed"));
    }

    #[test]
    fn terminal_error_writes_recovery_marker_with_clean_reason() {
        let fx = fixture();
        let h = MockHarness::new("mock-claude-terminal", |_| {
            vec![HarnessChunk::Error(HarnessError {
                error: "auth failed\n   please login".into(),
                recoverable: false,
                ..Default::default()
            })]
        });
        let chain: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let mut input = TurnInput::new(
            "omar",
            "cli:default",
            "do the thing",
            &fx.agent_dir,
            fx.dir.path(),
            &chain,
            &fx.store,
            60_000,
        );
        input.trusted = true;
        input.registry_dir = Some(fx.registry_dir.clone());
        input.now_ms = Some(&|| 1_700_000_000_000.0);
        let chunks = run_turn(&input).unwrap();
        assert!(matches!(chunks.last(), Some(HarnessChunk::Error(_))));
        let turns = fx.store.recent_turns("omar", "cli:default", 10).unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(
            turns[1].1,
            "[Turn failed before a reply completed: auth failed please login. Verify what, if anything, was completed before retrying this request.]"
        );
    }

    #[test]
    fn explicit_silence_maps_to_silent_reply_and_marker() {
        let fx = fixture();
        let h = MockHarness::new("mock-claude-silent", |_| done("SILENT."));
        let chain: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let mut input = TurnInput::new(
            "omar",
            "phantomchat:group:abc",
            "react to this",
            &fx.agent_dir,
            fx.dir.path(),
            &chain,
            &fx.store,
            60_000,
        );
        input.trusted = true;
        input.origin = Some(TurnOrigin::Channel);
        input.explicit_silence = true;
        input.registry_dir = Some(fx.registry_dir.clone());
        input.now_ms = Some(&|| 1_700_000_000_000.0);
        let chunks = run_turn(&input).unwrap();
        match chunks.last() {
            Some(HarnessChunk::Done {
                final_text, meta, ..
            }) => {
                assert_eq!(final_text, "");
                assert_eq!(meta.get("silentReply"), Some(&Value::Bool(true)));
            }
            other => panic!("unexpected last chunk: {other:?}"),
        }
        let turns = fx
            .store
            .recent_turns("omar", "phantomchat:group:abc", 10)
            .unwrap();
        assert_eq!(turns[1].1, "[Completed without a reply.]");
    }

    #[test]
    fn retrieve_pull_facts_and_sibling_overlay_reach_the_prompt() {
        let fx = fixture();
        // A live sibling turn already registered.
        let sibling = registry::register(
            "omar",
            "telegram:1",
            "channel",
            Some(&fx.registry_dir),
            Some(1_699_999_999_000.0),
        );
        let h = MockHarness::new("mock-claude-hooks", |_| done("ok"));
        let chain: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let retrieve = |_q: &str, _s: Option<&AbortSignal>| Some("recalled fact".to_string());
        let pull = |_s: Option<&AbortSignal>| Some("- fact: likes rust".to_string());
        let mut input = TurnInput::new(
            "omar",
            "cli:default",
            "question?",
            &fx.agent_dir,
            fx.dir.path(),
            &chain,
            &fx.store,
            60_000,
        );
        input.trusted = true;
        input.reply_audience = ReplyAudience::Private;
        input.retrieve = Some(&retrieve);
        input.pull_facts = Some(&pull);
        input.registry_dir = Some(fx.registry_dir.clone());
        input.now_ms = Some(&|| 1_700_000_000_000.0);
        run_turn(&input).unwrap();
        let req = h.last_request();
        assert!(req
            .system_prompt
            .contains("# Retrieved context for this turn\n\nrecalled fact"));
        assert!(req
            .system_prompt
            .contains("# Durable facts\n\n- fact: likes rust"));
        assert!(req.system_prompt.contains("# Concurrent turn in progress"));
        assert!(req.system_prompt.contains("`telegram:1`"));
        sibling.release(None);
    }

    #[test]
    fn sibling_workspace_claim_is_named_in_the_prompt() {
        let fx = fixture();
        let sibling = registry::register(
            "omar",
            "telegram:1",
            "channel",
            Some(&fx.registry_dir),
            Some(1_699_999_999_000.0),
        );
        let lock_dir = fx.dir.path().join("locks");
        std::fs::create_dir_all(&lock_dir).unwrap();
        let record = serde_json::json!({
            "workspace": "/tmp/phantombot-inspect",
            "persona": "omar",
            "conversation": "tick:42",
            "pid": 1,
            "acquired_at": crate::js::iso(crate::js::now_ms()),
            "turn_id": sibling.id,
            "purpose": "rebasing #405",
        });
        std::fs::write(
            lock_dir.join(crate::workspace_lock::lock_file_name(
                "/tmp/phantombot-inspect",
            )),
            serde_json::to_string(&record).unwrap(),
        )
        .unwrap();
        let previous = std::env::var("PHANTOMBOT_WORKSPACE_LOCK_DIR").ok();
        std::env::set_var("PHANTOMBOT_WORKSPACE_LOCK_DIR", &lock_dir);
        let h = MockHarness::new("mock-claude-lock", |_| done("ok"));
        let chain: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let mut input = TurnInput::new(
            "omar",
            "cli:default",
            "question?",
            &fx.agent_dir,
            fx.dir.path(),
            &chain,
            &fx.store,
            60_000,
        );
        input.trusted = true;
        input.reply_audience = ReplyAudience::Private;
        input.registry_dir = Some(fx.registry_dir.clone());
        input.now_ms = Some(&|| 1_700_000_000_000.0);
        let result = run_turn(&input);
        match previous {
            Some(v) => std::env::set_var("PHANTOMBOT_WORKSPACE_LOCK_DIR", v),
            None => std::env::remove_var("PHANTOMBOT_WORKSPACE_LOCK_DIR"),
        }
        result.unwrap();
        let prompt = &h.last_request().system_prompt;
        assert!(prompt.contains("# Working copies claimed by another turn"));
        assert!(prompt.contains("/tmp/phantombot-inspect"));
        assert!(prompt.contains("rebasing #405"));
        sibling.release(None);
    }

    #[test]
    fn no_history_skips_load_and_persist() {
        let fx = fixture();
        let h = MockHarness::new("mock-claude-nohist", |_| done("answer"));
        let chain: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let mut input = TurnInput::new(
            "omar",
            "cli:default",
            "q",
            &fx.agent_dir,
            fx.dir.path(),
            &chain,
            &fx.store,
            60_000,
        );
        input.trusted = true;
        input.no_history = true;
        input.registry_dir = Some(fx.registry_dir.clone());
        input.now_ms = Some(&|| 1_700_000_000_000.0);
        run_turn(&input).unwrap();
        assert!(fx
            .store
            .recent_turns("omar", "cli:default", 10)
            .unwrap()
            .is_empty());
        assert!(h.last_request().history.is_empty());
    }

    #[test]
    fn missing_persona_throws_and_releases_registry_as_failed() {
        let fx = fixture();
        let empty = fx.dir.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let h = MockHarness::new("mock-claude-missing", |_| done("x"));
        let chain: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let mut input = TurnInput::new(
            "omar",
            "cli:default",
            "q",
            &empty,
            fx.dir.path(),
            &chain,
            &fx.store,
            60_000,
        );
        input.trusted = true;
        input.registry_dir = Some(fx.registry_dir.clone());
        input.now_ms = Some(&|| 1_700_000_000_000.0);
        assert!(matches!(run_turn(&input), Err(TurnError::Persona(_))));
        assert_eq!(h.call_count(), 0);
        let snap = registry::read(&fx.registry_dir, 1_700_000_010_000.0);
        assert_eq!(snap.recent[0]["status"].as_str(), Some("failed"));
    }

    #[test]
    fn progress_with_tool_sets_last_tool_at_for_final_segment() {
        let fx = fixture();
        let h = MockHarness::new("mock-claude-toolat", |_| {
            vec![
                HarnessChunk::Text("thinking".into()),
                HarnessChunk::Progress {
                    note: "running".into(),
                    tool: Some(ToolCallDetail {
                        title: "bash".into(),
                        ..Default::default()
                    }),
                },
                HarnessChunk::Done {
                    final_text: "thinkingafter tool".into(),
                    final_segment: None,
                    meta: serde_json::Map::new(),
                },
            ]
        });
        let chain: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let mut input = TurnInput::new(
            "omar",
            "cli:default",
            "q",
            &fx.agent_dir,
            fx.dir.path(),
            &chain,
            &fx.store,
            60_000,
        );
        input.trusted = true;
        input.explicit_silence = true;
        input.registry_dir = Some(fx.registry_dir.clone());
        input.now_ms = Some(&|| 1_700_000_000_000.0);
        let chunks = run_turn(&input).unwrap();
        // "thinking" was before the last tool call; the tail after it is
        // "after tool"? No: the harness sends the whole finalText in Done.
        // final_segment is None, so the tail = passRemainder + done text.
        assert!(matches!(chunks.last(), Some(HarnessChunk::Done { .. })));
        let turns = fx.store.recent_turns("omar", "cli:default", 10).unwrap();
        // Text before the tool is not silenced (whole done has no tool split
        // for a single-pass turn: passRemainder is "" because lastToolAt was
        // set from finalText at the progress point).
        assert_eq!(turns[1].1, "thinkingafter tool");
    }

    #[test]
    fn helpers_match_ecmascript_behaviour() {
        assert_eq!(channel_of("cli:default"), "cli");
        assert_eq!(channel_of("telegram:42"), "telegram");
        assert_eq!(channel_of("phantomchat:group:abc"), "phantomchat");
        assert_eq!(channel_of("tick:1362"), "tick");
        assert_eq!(channel_of("weird:thing"), "cli");
        assert_eq!(channel_of("noseparator"), "cli");

        assert!(is_silence_token("SILENT"));
        assert!(is_silence_token("  **silent.** "));
        assert!(is_silence_token("(silent!)"));
        assert!(!is_silence_token("silent because reasons"));
        assert!(!is_silence_token(""));

        assert_eq!(
            failure_reason_for_history("   \n "),
            "unknown harness failure"
        );
        assert_eq!(failure_reason_for_history("a\n\tb"), "a b");
        let long = "x".repeat(600);
        assert_eq!(
            failure_reason_for_history(&long).encode_utf16().count(),
            500
        );
        assert!(is_nightly_conversation("system:nightly:2026-12-21"));
        assert!(!is_nightly_conversation("system:other"));
    }

    #[test]
    fn tool_call_audit_and_harness_failure_sinks_are_wired_into_the_turn() {
        let _env = crate::turn::audit_log::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("PHANTOMBOT_AUDIT_TOOL_CALLS");
        let fx = fixture();
        let h1 = MockHarness::new("mock-bad", |_| {
            vec![
                HarnessChunk::Progress {
                    note: "Bash: git status".into(),
                    tool: Some(ToolCallDetail {
                        title: "Bash: git status".into(),
                        kind: "execute".into(),
                        ..Default::default()
                    }),
                },
                HarnessChunk::Error(HarnessError {
                    error: "mock-bad exited with code 1".into(),
                    recoverable: true,
                    exit_code: Some(1),
                    ..Default::default()
                }),
            ]
        });
        let h2 = MockHarness::new("mock-good", |_| done("ok"));
        let chain: Vec<Arc<dyn Harness>> = vec![h1, h2];
        let mut input = TurnInput::new(
            "omar",
            "cli:default",
            "hi",
            &fx.agent_dir,
            fx.dir.path(),
            &chain,
            &fx.store,
            60_000,
        );
        input.trusted = true;
        input.reply_audience = ReplyAudience::Private;
        input.registry_dir = Some(fx.registry_dir.clone());
        input.now_ms = Some(&|| 1_700_000_000_000.0);
        run_turn(&input).unwrap();

        // tool-call audit log: one JSON line in <agentDir>/audit/<date>.log
        let audit_dir = fx.agent_dir.join("audit");
        let audit_files: Vec<_> = std::fs::read_dir(&audit_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(audit_files.len(), 1);
        let raw = std::fs::read_to_string(&audit_files[0]).unwrap();
        let line: serde_json::Value = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(line["note"], "Bash: git status");
        assert_eq!(line["kind"], "execute");
        assert!(line["ts"].as_str().unwrap().ends_with('Z'));

        // harness-failure evidence: one JSON line in <agentDir>/harness-failures/
        let fail_dir = fx.agent_dir.join("harness-failures");
        let fail_files: Vec<_> = std::fs::read_dir(&fail_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(fail_files.len(), 1);
        let raw = std::fs::read_to_string(&fail_files[0]).unwrap();
        let row: serde_json::Value = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(row["harnessId"], "mock-bad");
        assert_eq!(row["error"], "mock-bad exited with code 1");
        assert_eq!(row["exitCode"], 1);
        assert_eq!(row["persona"], "omar");
    }

    #[test]
    fn background_turn_writes_a_digest_that_the_private_turn_delivers() {
        let _env = crate::turn::turn_digest::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fx = fixture();
        // A clock that ADVANCES mid-turn (the mock harness bumps it): the
        // digest probes must read it at flush time, not cache the start
        // instant (finished_at must reflect when the turn finished).
        let at0 = 1_700_000_000_000_u64;
        let at1 = 1_700_000_060_000_u64;
        let at2 = 1_700_000_120_000_u64;
        let clock = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(at0));
        let bg_clock = clock.clone();
        let bg = MockHarness::new("mock-bg", move |_| {
            bg_clock.store(at1, std::sync::atomic::Ordering::SeqCst);
            let mut chunks = vec![HarnessChunk::Progress {
                note: "Edit: a.rs".into(),
                tool: Some(ToolCallDetail {
                    title: "Edit: a.rs".into(),
                    kind: "edit".into(),
                    ..Default::default()
                }),
            }];
            chunks.extend(done("edited a.rs"));
            chunks
        });
        let bg_now = {
            let c = clock.clone();
            move || c.load(std::sync::atomic::Ordering::SeqCst) as f64
        };
        let at1_now = || at1 as f64;
        let at2_now = || at2 as f64;
        let chain: Vec<Arc<dyn Harness>> = vec![bg];
        let mut bg_input = TurnInput::new(
            "omar",
            "task:1",
            "run the nightly sweep",
            &fx.agent_dir,
            fx.dir.path(),
            &chain,
            &fx.store,
            60_000,
        );
        bg_input.origin = Some(TurnOrigin::Task);
        bg_input.trusted = true;
        bg_input.registry_dir = Some(fx.registry_dir.clone());
        bg_input.digest_dir = Some(fx.digest_dir.clone());
        bg_input.now_ms = Some(&bg_now);
        run_turn(&bg_input).unwrap();

        let probes = turn_digest::DigestProbes {
            dir: Some(fx.digest_dir.clone()),
            now_ms: Some(&at1_now),
        };
        let pending = turn_digest::pending_digests("omar", &probes);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].actions[0].title, "Edit: a.rs");
        assert_eq!(pending[0].origin, TurnOrigin::Task);
        // finished_at is the FLUSH clock, not the turn's start instant.
        assert_eq!(pending[0].started_at, crate::js::iso(at0 as f64));
        assert_eq!(pending[0].finished_at, crate::js::iso(at1 as f64));
        assert!(pending[0].finished_at > pending[0].started_at);

        // A SHARED trusted turn neither receives nor marks it: its reply is
        // broadcast, and the digest carries persona-private paths.
        let chat = MockHarness::new("mock-chat", |_| done("ok"));
        let chain2: Vec<Arc<dyn Harness>> = vec![chat.clone()];
        let mut shared = TurnInput::new(
            "omar",
            "cli:default",
            "hi",
            &fx.agent_dir,
            fx.dir.path(),
            &chain2,
            &fx.store,
            60_000,
        );
        shared.trusted = true;
        shared.reply_audience = ReplyAudience::Shared;
        shared.registry_dir = Some(fx.registry_dir.clone());
        shared.digest_dir = Some(fx.digest_dir.clone());
        shared.now_ms = Some(&at1_now);
        run_turn(&shared).unwrap();
        assert!(!chat
            .last_request()
            .system_prompt
            .contains("Background turns you did not see"));
        assert_eq!(turn_digest::pending_digests("omar", &probes).len(), 1);

        // A PRIVATE trusted turn receives the block and marks it delivered.
        let chat3 = MockHarness::new("mock-chat3", |_| done("done"));
        let chain3: Vec<Arc<dyn Harness>> = vec![chat3.clone()];
        let mut private = TurnInput::new(
            "omar",
            "cli:default",
            "hello",
            &fx.agent_dir,
            fx.dir.path(),
            &chain3,
            &fx.store,
            60_000,
        );
        private.trusted = true;
        private.reply_audience = ReplyAudience::Private;
        private.registry_dir = Some(fx.registry_dir.clone());
        private.digest_dir = Some(fx.digest_dir.clone());
        private.now_ms = Some(&at2_now);
        run_turn(&private).unwrap();
        let prompt = chat3.last_request().system_prompt;
        assert!(prompt.contains("# Background turns you did not see"));
        assert!(prompt.contains("run the nightly sweep"));
        assert!(prompt.contains("Edit: a.rs"));
        let later = turn_digest::DigestProbes {
            dir: Some(fx.digest_dir.clone()),
            now_ms: Some(&at2_now),
        };
        assert!(turn_digest::pending_digests("omar", &later).is_empty());
    }
}
