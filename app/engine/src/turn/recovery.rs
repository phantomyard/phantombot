//! Post-failure recovery reply (src/orchestrator/recovery.ts).
//!
//! When the harness chain is exhausted on a *recoverable* failure — most
//! often a wedged tool call tripping the idle timeout — the channel must NOT
//! surface the raw internal diagnostic. Instead the chain is re-prompted ONCE
//! for a short, human reply in the language of the user's message: a real
//! model reply rather than a hardcoded constant, so it matches the
//! conversation's language and the persona's tone.
//!
//! Guarantees:
//!   - Bounded: short idle/hard caps so a second wedge cannot double the
//!     latency the user already sat through on the failed turn.
//!   - Fresh chain: runs with its OWN `CooldownStore` so the failed turn's
//!     cooldown bookkeeping does not force recovery onto the weakest harness.
//!   - Non-recursive: a single `run_with_fallback` pass. If that also fails we
//!     return `None` and the caller stays silent — the original diagnostic is
//!     already in the journal via the orchestrator's logs.
//!   - Tool-free STRUCTURALLY: `tools_mode: None` + `mcp_none: true`, not
//!     just the prompt. Recovery re-feeds the same (possibly untrusted)
//!     message to a fresh run with no sandbox, so it must not be able to act
//!     — only write the snag note.

use std::path::PathBuf;
use std::sync::Arc;

use crate::log;
use crate::turn::cooldown::{default_now_ms, CooldownStore};
use crate::turn::fallback::{run_with_fallback, RunWithFallbackOptions};
use crate::turn::harness::{AbortSignal, Harness, HarnessChunk, HarnessRequest, ToolsMode};
use serde_json::Value;

/// Bounded budget for the recovery turn. It only has to emit a sentence or
/// two, so keep it tight — the user has already waited out the failed turn's
/// full idle window.
pub const RECOVERY_IDLE_TIMEOUT_MS: u64 = 30_000;
pub const RECOVERY_HARD_TIMEOUT_MS: u64 = 60_000;

/// `RecoveryReplyInput`.
pub struct RecoveryReplyInput<'a> {
    /// The harness chain the failed turn used.
    pub harnesses: &'a [Arc<dyn Harness>],
    /// The user's original message — carries the language to mirror.
    pub user_message: &'a str,
    /// Persona display name, for light tone framing. Optional.
    pub persona_name: Option<&'a str>,
    /// Subprocess working dir. Defaults to the running user's home.
    pub working_dir: Option<PathBuf>,
    /// Effective turn signal, including channel shutdown when applicable.
    pub signal: Option<&'a AbortSignal>,
}

/// `recoverySystemPrompt` (recovery.ts): the user's message is the only thing
/// that decides the reply language, so pointing at it is enough.
pub fn recovery_system_prompt(persona_name: Option<&str>) -> String {
    let who = match persona_name {
        Some(name) => format!("You are {name}, the user's personal assistant."),
        None => "You are the user's personal assistant.".to_string(),
    };
    let language = "Reply in the SAME LANGUAGE as the user's message below.";
    [
        who.as_str(),
        "",
        "Your previous attempt to answer the user's last message got stuck on",
        "an internal step and was aborted before you could reply. Nothing was",
        "sent to them yet.",
        "",
        "Write a brief, warm reply — one or two sentences — telling the user you",
        "hit a snag and didn't get through this time, and asking them to try",
        &format!("again. {language}"),
        "",
        "Hard rules:",
        "- Do NOT use any tools. Just write the message.",
        "- Do NOT mention timeouts, subprocesses, errors, or any technical detail.",
        "- Do NOT try to answer their actual question — you don't have an answer.",
        "- Keep it short and human; no long apologies.",
    ]
    .join("\n")
}

/// `generateRecoveryReply`: the trimmed recovery text, or `None` if even the
/// recovery turn failed (the caller then stays silent).
pub fn generate_recovery_reply(input: RecoveryReplyInput<'_>) -> Option<String> {
    if input.signal.is_some_and(|s| s.is_aborted()) {
        return None;
    }
    if input.harnesses.is_empty() {
        return None;
    }

    let req = HarnessRequest {
        system_prompt: recovery_system_prompt(input.persona_name),
        user_message: input.user_message.to_string(),
        history: Vec::new(),
        working_dir: Some(input.working_dir.clone().unwrap_or_else(crate::paths::home)),
        idle_timeout_ms: RECOVERY_IDLE_TIMEOUT_MS,
        hard_timeout_ms: Some(RECOVERY_HARD_TIMEOUT_MS),
        tools_mode: Some(ToolsMode::None),
        mcp_none: true,
        signal: input.signal.cloned(),
        ..Default::default()
    };

    // Fresh cooldown state: the failed turn just marked harnesses down, and we
    // want recovery to try the primary harness first rather than inherit that
    // penalty.
    let cooldown = CooldownStore::new(rand::random::<f64>, default_now_ms);
    let options = RunWithFallbackOptions {
        cooldown: Some(&cooldown),
        ..Default::default()
    };

    let mut text = String::new();
    for chunk in run_with_fallback(input.harnesses, &req, &options) {
        match chunk {
            HarnessChunk::Text(t) => text.push_str(&t),
            HarnessChunk::Done { final_text, .. } => {
                if !final_text.is_empty() {
                    text = final_text;
                }
            }
            HarnessChunk::Error(err) => {
                log::warn(
                    "recovery: reply generation failed",
                    &[("error", Value::String(err.error))],
                );
                return None;
            }
            _ => {}
        }
    }

    if input.signal.is_some_and(AbortSignal::is_aborted) {
        return None;
    }

    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::harness::{ChunkStream, HarnessError};
    use std::sync::Mutex;

    type Script = Box<dyn Fn(HarnessRequest) -> Vec<HarnessChunk> + Send + Sync>;

    struct MockHarness {
        id: String,
        calls: Mutex<Vec<HarnessRequest>>,
        script: Script,
    }

    impl MockHarness {
        fn new(
            id: &str,
            script: impl Fn(HarnessRequest) -> Vec<HarnessChunk> + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                id: id.to_string(),
                calls: Mutex::new(Vec::new()),
                script: Box::new(script),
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

    fn error(message: &str, recoverable: bool) -> Vec<HarnessChunk> {
        vec![HarnessChunk::Error(HarnessError {
            error: message.to_string(),
            recoverable,
            ..Default::default()
        })]
    }

    #[test]
    fn system_prompt_matches_typescript() {
        let expected = [
            "You are the user's personal assistant.",
            "",
            "Your previous attempt to answer the user's last message got stuck on",
            "an internal step and was aborted before you could reply. Nothing was",
            "sent to them yet.",
            "",
            "Write a brief, warm reply — one or two sentences — telling the user you",
            "hit a snag and didn't get through this time, and asking them to try",
            "again. Reply in the SAME LANGUAGE as the user's message below.",
            "",
            "Hard rules:",
            "- Do NOT use any tools. Just write the message.",
            "- Do NOT mention timeouts, subprocesses, errors, or any technical detail.",
            "- Do NOT try to answer their actual question — you don't have an answer.",
            "- Keep it short and human; no long apologies.",
        ]
        .join("\n");
        assert_eq!(recovery_system_prompt(None), expected);
        let named = recovery_system_prompt(Some("Omar"));
        assert_eq!(
            named,
            expected.replacen(
                "You are the user's personal assistant.",
                "You are Omar, the user's personal assistant.",
                1
            )
        );
    }

    #[test]
    fn request_is_tool_free_bounded_and_fresh() {
        let h = MockHarness::new("claude", |_| done("Sorry, hit a snag — try again?"));
        let chain: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let out = generate_recovery_reply(RecoveryReplyInput {
            harnesses: &chain,
            user_message: "do the thing",
            persona_name: Some("Omar"),
            working_dir: Some(PathBuf::from("/tmp/wd")),
            signal: None,
        });
        assert_eq!(out.as_deref(), Some("Sorry, hit a snag — try again?"));
        let req = h.last_request();
        assert_eq!(req.tools_mode, Some(ToolsMode::None));
        assert!(req.mcp_none);
        assert!(req.history.is_empty());
        assert_eq!(req.user_message, "do the thing");
        assert_eq!(req.idle_timeout_ms, RECOVERY_IDLE_TIMEOUT_MS);
        assert_eq!(req.hard_timeout_ms, Some(RECOVERY_HARD_TIMEOUT_MS));
        assert_eq!(req.working_dir, Some(PathBuf::from("/tmp/wd")));
        assert!(req.system_prompt.contains("You are Omar,"));
    }

    #[test]
    fn working_dir_defaults_to_home() {
        let h = MockHarness::new("claude", |_| done("ok"));
        let chain: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let _ = generate_recovery_reply(RecoveryReplyInput {
            harnesses: &chain,
            user_message: "hi",
            persona_name: None,
            working_dir: None,
            signal: None,
        });
        assert_eq!(h.last_request().working_dir, Some(crate::paths::home()));
    }

    #[test]
    fn final_text_wins_and_is_trimmed() {
        let h = MockHarness::new("claude", |_| {
            vec![
                HarnessChunk::Text("partial".into()),
                HarnessChunk::Done {
                    final_text: "  final answer \n".into(),
                    final_segment: None,
                    meta: serde_json::Map::new(),
                },
            ]
        });
        let chain: Vec<Arc<dyn Harness>> = vec![h];
        let out = generate_recovery_reply(RecoveryReplyInput {
            harnesses: &chain,
            user_message: "hi",
            persona_name: None,
            working_dir: None,
            signal: None,
        });
        assert_eq!(out.as_deref(), Some("final answer"));
    }

    #[test]
    fn streamed_text_is_used_when_done_is_empty() {
        let h = MockHarness::new("claude", |_| {
            vec![
                HarnessChunk::Text("snag ".into()),
                HarnessChunk::Text("note".into()),
                HarnessChunk::Done {
                    final_text: String::new(),
                    final_segment: None,
                    meta: serde_json::Map::new(),
                },
            ]
        });
        let chain: Vec<Arc<dyn Harness>> = vec![h];
        let out = generate_recovery_reply(RecoveryReplyInput {
            harnesses: &chain,
            user_message: "hi",
            persona_name: None,
            working_dir: None,
            signal: None,
        });
        assert_eq!(out.as_deref(), Some("snag note"));
    }

    #[test]
    fn empty_or_whitespace_reply_is_none() {
        let h = MockHarness::new("claude", |_| done("   \n "));
        let chain: Vec<Arc<dyn Harness>> = vec![h];
        assert!(generate_recovery_reply(RecoveryReplyInput {
            harnesses: &chain,
            user_message: "hi",
            persona_name: None,
            working_dir: None,
            signal: None,
        })
        .is_none());
    }

    #[test]
    fn error_chunk_returns_none() {
        let h = MockHarness::new("claude", |_| error("boom", false));
        let chain: Vec<Arc<dyn Harness>> = vec![h];
        assert!(generate_recovery_reply(RecoveryReplyInput {
            harnesses: &chain,
            user_message: "hi",
            persona_name: None,
            working_dir: None,
            signal: None,
        })
        .is_none());
    }

    #[test]
    fn recoverable_failure_advances_to_the_next_harness() {
        let first = MockHarness::new("claude", |_| error("overloaded", true));
        let second = MockHarness::new("pi", |_| done("try again"));
        let chain: Vec<Arc<dyn Harness>> = vec![first.clone(), second.clone()];
        let out = generate_recovery_reply(RecoveryReplyInput {
            harnesses: &chain,
            user_message: "hi",
            persona_name: None,
            working_dir: None,
            signal: None,
        });
        assert_eq!(out.as_deref(), Some("try again"));
        assert_eq!(first.call_count(), 1);
        assert_eq!(second.call_count(), 1);
    }

    #[test]
    fn channel_shutdown_skips_recovery_without_aborting_the_turn_controller() {
        let turn = AbortSignal::new();
        let shutdown = AbortSignal::new();
        let effective = AbortSignal::any([turn.clone(), shutdown.clone()]);
        let h = MockHarness::new("claude", |_| done("try again"));
        let chain: Vec<Arc<dyn Harness>> = vec![h.clone()];

        shutdown.abort_with_reason("shutdown");
        let out = generate_recovery_reply(RecoveryReplyInput {
            harnesses: &chain,
            user_message: "hi",
            persona_name: None,
            working_dir: None,
            signal: Some(&effective),
        });

        assert_eq!(out, None);
        assert_eq!(h.call_count(), 0);
        assert!(!turn.is_aborted());
    }

    #[test]
    fn shutdown_during_recovery_discards_the_reply() {
        let shutdown = AbortSignal::new();
        let effective = AbortSignal::any([AbortSignal::new(), shutdown.clone()]);
        let h = MockHarness::new("claude", move |_| {
            shutdown.abort_with_reason("shutdown");
            done("try again")
        });
        let chain: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let out = generate_recovery_reply(RecoveryReplyInput {
            harnesses: &chain,
            user_message: "hi",
            persona_name: None,
            working_dir: None,
            signal: Some(&effective),
        });

        assert_eq!(out, None);
        assert_eq!(h.call_count(), 1);
    }

    #[test]
    fn aborted_signal_returns_none_without_invoking() {
        let h = MockHarness::new("claude", |_| done("nope"));
        let chain: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let signal = AbortSignal::new();
        signal.abort();
        let out = generate_recovery_reply(RecoveryReplyInput {
            harnesses: &chain,
            user_message: "hi",
            persona_name: None,
            working_dir: None,
            signal: Some(&signal),
        });
        assert!(out.is_none());
        assert_eq!(h.call_count(), 0);
    }

    #[test]
    fn empty_chain_returns_none() {
        let chain: Vec<Arc<dyn Harness>> = Vec::new();
        assert!(generate_recovery_reply(RecoveryReplyInput {
            harnesses: &chain,
            user_message: "hi",
            persona_name: None,
            working_dir: None,
            signal: None,
        })
        .is_none());
    }

    /// Pre-R9 drift gate: the recovery prompt equals TypeScript's
    /// `recoverySystemPrompt` byte for byte, with and without a persona name
    /// (goldens recorded by tests/contract/record-prompt-goldens.ts).
    #[test]
    fn prompt_matches_typescript_goldens() {
        for (name, persona) in [
            ("recovery.named.txt", Some("Robbie")),
            ("recovery.unnamed.txt", None),
        ] {
            let p = format!(
                "{}/tests/fixtures/prompt/{name}",
                env!("CARGO_MANIFEST_DIR")
            );
            let want = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{p}: {e}"));
            assert_eq!(recovery_system_prompt(persona), want, "{name}");
        }
    }
}
