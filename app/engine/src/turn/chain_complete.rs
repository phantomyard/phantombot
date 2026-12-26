//! One-shot completions over the whole harness chain
//! (src/lib/chainComplete.ts: completeOverChain, HarnessCompletionError,
//! ChainFallThrough).
//!
//! Both durable-facts extraction and the threat judge used to call
//! `harnesses[0]` and stop there, so a quota window on the primary silently
//! dropped fact extraction and failed the screener open. This walks the chain
//! with the orchestrator's cooldown semantics: cooled harnesses are skipped
//! (unless everyone is cooled, then the chain runs in order anyway), a thrown
//! attempt cools the harness after classification, an empty completion falls
//! through WITHOUT cooling (#499), and a caller-side unusable answer
//! (`ChainFallThrough`) falls through without cooling too.

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{json, Value};

use crate::log;
use crate::turn::alert::classify_failure;
use crate::turn::cooldown::CooldownStore;
use crate::turn::harness::{AbortSignal, Harness, HarnessError};

/// `HarnessCompletionError`: the error chunk preserved with the fields the
/// cooldown classification needs (#595).
#[derive(Debug, Clone, PartialEq)]
pub struct CompletionFailure {
    pub message: String,
    pub http_status: Option<u16>,
    pub stderr_tail: Option<Vec<String>>,
    pub retry_after_ms: Option<u64>,
    pub recoverable: bool,
}

impl CompletionFailure {
    /// A bare error: classifies on the message alone.
    pub fn bare(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            http_status: None,
            stderr_tail: None,
            retry_after_ms: None,
            recoverable: true,
        }
    }

    /// `new HarnessCompletionError(chunk)`: carry the WHOLE error chunk.
    pub fn from_harness_error(err: &HarnessError) -> Self {
        Self {
            message: err.error.clone(),
            http_status: err.http_status,
            stderr_tail: if err.stderr_tail.is_empty() {
                None
            } else {
                Some(err.stderr_tail.clone())
            },
            retry_after_ms: err.retry_after_ms,
            recoverable: err.recoverable,
        }
    }
}

/// What an attempt can fail with.
#[derive(Debug, Clone, PartialEq)]
pub enum AttemptFailure {
    /// `ChainFallThrough`: the harness answered cleanly but the caller could
    /// not use it. Try the next harness; do NOT cool this one.
    FallThrough { cause: String, message: String },
    /// A harness failure (classified and cooled).
    Failed(CompletionFailure),
}

impl AttemptFailure {
    pub fn fall_through(cause: impl Into<String>, message: impl Into<String>) -> Self {
        AttemptFailure::FallThrough {
            cause: cause.into(),
            message: message.into(),
        }
    }
}

/// What `complete_over_chain` throws when nothing answered: the LAST error,
/// with its completion detail preserved.
#[derive(Debug, Clone, PartialEq)]
pub struct ChainCompleteError {
    pub message: String,
    pub detail: Option<CompletionFailure>,
}

impl std::fmt::Display for ChainCompleteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ChainCompleteError {}

/// The attempt callback: one harness in, its completion text out.
pub type AttemptFn<'a> = dyn FnMut(&Arc<dyn Harness>) -> Result<String, AttemptFailure> + 'a;

pub struct ChainCompleteOptions<'a> {
    /// Which feature is calling, for the logs ("durable-facts", "threat-judge").
    pub label: &'a str,
    /// The shared cooldown store; None = the process-wide default store.
    pub cooldown: Option<&'a CooldownStore>,
    /// The caller's abort signal: checked between attempts, never cooled.
    pub signal: Option<&'a AbortSignal>,
}

/// `nextEligibleId`: the next harness the chain will actually try — skipping
/// ones benched for cooldown.
fn next_eligible_id<'a>(
    harnesses: &'a [Arc<dyn Harness>],
    from: usize,
    cooled: &HashSet<String>,
) -> Option<&'a str> {
    harnesses
        .iter()
        .skip(from + 1)
        .find(|h| !cooled.contains(h.id()))
        .map(|h| h.id())
}

fn aborted(signal: Option<&AbortSignal>) -> bool {
    signal.is_some_and(|s| s.is_aborted())
}

pub fn complete_over_chain(
    harnesses: &[Arc<dyn Harness>],
    attempt: &mut AttemptFn<'_>,
    options: &ChainCompleteOptions<'_>,
) -> Result<String, ChainCompleteError> {
    if harnesses.is_empty() {
        return Err(ChainCompleteError {
            message: "no harnesses configured".to_string(),
            detail: None,
        });
    }
    let default_cooldown = CooldownStore::default_store();
    let cooldown = options.cooldown.unwrap_or(default_cooldown);

    let mut cooled: HashSet<String> = HashSet::new();
    for h in harnesses {
        if cooldown.is_cooled_down(h.id()).cooled {
            cooled.insert(h.id().to_string());
        }
    }
    if cooled.len() == harnesses.len() {
        let ids: Vec<Value> = harnesses
            .iter()
            .map(|h| Value::String(h.id().to_string()))
            .collect();
        log::warn(
            &format!(
                "{}: every harness in cooldown — trying anyway",
                options.label
            ),
            &[("harnessIds", Value::Array(ids))],
        );
        cooled.clear();
    }

    let mut last_error: Option<ChainCompleteError> = None;
    let mut attempted: usize = 0;
    let mut causes: Vec<(String, String)> = Vec::new();

    for (i, harness) in harnesses.iter().enumerate() {
        if aborted(options.signal) {
            break;
        }
        if cooled.contains(harness.id()) {
            causes.push((harness.id().to_string(), "cooldown_skipped".to_string()));
            continue;
        }
        attempted += 1;
        match attempt(harness) {
            Ok(text) => {
                if text.is_empty() {
                    // Empty but clean (#499): fall through, do NOT cool.
                    log::warn(
                        &format!(
                            "{}: harness returned empty — falling through",
                            options.label
                        ),
                        &[("harnessId", json!(harness.id()))],
                    );
                    last_error = Some(ChainCompleteError {
                        message: format!("{} returned an empty completion", harness.id()),
                        detail: None,
                    });
                    causes.push((harness.id().to_string(), "empty_completion".to_string()));
                    continue;
                }
                cooldown.mark_success(harness.id());
                return Ok(text);
            }
            Err(AttemptFailure::FallThrough { cause, message }) => {
                // An abort is the CALLER stopping us, not a harness fault.
                if aborted(options.signal) {
                    return Err(ChainCompleteError {
                        message,
                        detail: None,
                    });
                }
                let next = next_eligible_id(harnesses, i, &cooled);
                log::warn(
                    &format!(
                        "{}: harness answer unusable — falling through",
                        options.label
                    ),
                    &[
                        ("harnessId", json!(harness.id())),
                        ("cause", json!(cause)),
                        ("error", json!(message)),
                        ("nextHarnessId", next.map_or(Value::Null, Value::from)),
                    ],
                );
                last_error = Some(ChainCompleteError {
                    message,
                    detail: None,
                });
                causes.push((harness.id().to_string(), cause));
                continue;
            }
            Err(AttemptFailure::Failed(detail)) => {
                if aborted(options.signal) {
                    return Err(ChainCompleteError {
                        message: detail.message,
                        detail: None,
                    });
                }
                let stderr_joined = detail
                    .stderr_tail
                    .as_ref()
                    .map(|t| t.join("\n"))
                    .filter(|s| !s.is_empty());
                let cause = classify_failure(
                    &detail.message,
                    detail.http_status,
                    stderr_joined.as_deref(),
                );
                let status = cooldown.mark_failure(
                    harness.id(),
                    detail
                        .retry_after_ms
                        .map(|ms| ms.min(i64::MAX as u64) as i64),
                );
                let next = next_eligible_id(harnesses, i, &cooled);
                log::warn(
                    &format!("{}: harness failed — falling through", options.label),
                    &[
                        ("harnessId", json!(harness.id())),
                        ("error", json!(detail.message)),
                        (
                            "httpStatus",
                            detail.http_status.map_or(Value::Null, |s| json!(s)),
                        ),
                        ("cause", json!(cause.as_str())),
                        (
                            "retryAfterMs",
                            detail.retry_after_ms.map_or(Value::Null, |n| json!(n)),
                        ),
                        ("cooldownUntilMs", json!(status.until_ms)),
                        ("nextHarnessId", next.map_or(Value::Null, Value::from)),
                    ],
                );
                last_error = Some(ChainCompleteError {
                    message: detail.message.clone(),
                    detail: Some(detail),
                });
                causes.push((harness.id().to_string(), cause.as_str().to_string()));
            }
        }
    }

    if !aborted(options.signal) && !causes.is_empty() {
        let causes_json: Vec<Value> = causes
            .iter()
            .map(|(id, cause)| json!({"harnessId": id, "cause": cause}))
            .collect();
        log::emit(
            log::Level::Error,
            &format!("{}: no harness completed — chain exhausted", options.label),
            &[
                ("attempted", json!(attempted)),
                ("causes", Value::Array(causes_json)),
            ],
        );
    }

    Err(last_error.unwrap_or_else(|| ChainCompleteError {
        message: format!(
            "{}: no harness produced a completion (tried {})",
            options.label, attempted
        ),
        detail: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::harness::ChunkStream;

    struct FakeHarness {
        id: String,
    }

    impl Harness for FakeHarness {
        fn id(&self) -> &str {
            &self.id
        }
        fn available(&self) -> bool {
            true
        }
        fn invoke(&self, _req: crate::turn::harness::HarnessRequest) -> ChunkStream {
            Box::new(std::iter::empty())
        }
    }

    fn fake(id: &str) -> Arc<dyn Harness> {
        Arc::new(FakeHarness { id: id.to_string() })
    }

    fn opts<'a>(cooldown: &'a CooldownStore) -> ChainCompleteOptions<'a> {
        ChainCompleteOptions {
            label: "test",
            cooldown: Some(cooldown),
            signal: None,
        }
    }

    #[test]
    fn primary_answering_is_the_whole_story() {
        let cd = CooldownStore::new(|| 0.5, || 1_000_000);
        let chain = vec![fake("codex"), fake("pi")];
        let mut tried = Vec::new();
        let out = complete_over_chain(
            &chain,
            &mut |h| {
                tried.push(h.id().to_string());
                Ok("answer".to_string())
            },
            &opts(&cd),
        )
        .unwrap();
        assert_eq!(out, "answer");
        assert_eq!(tried, vec!["codex"]);
    }

    #[test]
    fn failing_primary_falls_over_to_next_harness() {
        let cd = CooldownStore::default_store();
        let chain = vec![fake("codex"), fake("pi")];
        let out = complete_over_chain(
            &chain,
            &mut |h| {
                if h.id() == "codex" {
                    Err(AttemptFailure::Failed(CompletionFailure::bare(
                        "codex exited with code 1",
                    )))
                } else {
                    Ok("from-pi".to_string())
                }
            },
            &opts(cd),
        )
        .unwrap();
        assert_eq!(out, "from-pi");
    }

    #[test]
    fn failing_attempt_cools_that_harness_and_success_clears() {
        let cd = CooldownStore::new(|| 0.5, || 1_000_000);
        let chain = vec![fake("codex"), fake("pi")];
        complete_over_chain(
            &chain,
            &mut |h| {
                if h.id() == "codex" {
                    Err(AttemptFailure::Failed(CompletionFailure::bare("boom")))
                } else {
                    Ok("ok".to_string())
                }
            },
            &opts(&cd),
        )
        .unwrap();
        assert!(cd.is_cooled_down("codex").cooled);
        assert!(!cd.is_cooled_down("pi").cooled);
    }

    #[test]
    fn already_cooled_harness_is_skipped_without_invoking() {
        let cd = CooldownStore::new(|| 0.5, || 1_000_000);
        cd.mark_failure("codex", None);
        let chain = vec![fake("codex"), fake("pi")];
        let mut tried = Vec::new();
        let out = complete_over_chain(
            &chain,
            &mut |h| {
                tried.push(h.id().to_string());
                Ok(format!("from-{}", h.id()))
            },
            &opts(&cd),
        )
        .unwrap();
        assert_eq!(out, "from-pi");
        assert_eq!(tried, vec!["pi"]);
    }

    #[test]
    fn every_harness_cooled_runs_anyway() {
        let cd = CooldownStore::new(|| 0.5, || 1_000_000);
        cd.mark_failure("codex", None);
        cd.mark_failure("pi", None);
        let chain = vec![fake("codex"), fake("pi")];
        let mut tried = Vec::new();
        let out = complete_over_chain(
            &chain,
            &mut |h| {
                tried.push(h.id().to_string());
                Ok(format!("from-{}", h.id()))
            },
            &opts(&cd),
        )
        .unwrap();
        assert_eq!(out, "from-codex");
        assert_eq!(tried, vec!["codex"]);
    }

    #[test]
    fn empty_completion_falls_through_without_cooling() {
        let cd = CooldownStore::new(|| 0.5, || 1_000_000);
        let chain = vec![fake("codex"), fake("pi")];
        let out = complete_over_chain(
            &chain,
            &mut |h| {
                if h.id() == "codex" {
                    Ok(String::new())
                } else {
                    Ok("from-pi".to_string())
                }
            },
            &opts(&cd),
        )
        .unwrap();
        assert_eq!(out, "from-pi");
        assert!(!cd.is_cooled_down("codex").cooled);
    }

    #[test]
    fn chain_fall_through_falls_through_without_cooling() {
        let cd = CooldownStore::new(|| 0.5, || 1_000_000);
        let chain = vec![fake("codex"), fake("pi")];
        let out = complete_over_chain(
            &chain,
            &mut |h| {
                if h.id() == "codex" {
                    Err(AttemptFailure::fall_through(
                        "unusable",
                        "no score in reply",
                    ))
                } else {
                    Ok("from-pi".to_string())
                }
            },
            &opts(&cd),
        )
        .unwrap();
        assert_eq!(out, "from-pi");
        assert!(!cd.is_cooled_down("codex").cooled);
    }

    #[test]
    fn everyone_failing_rethrows_the_last_error() {
        let cd = CooldownStore::new(|| 0.5, || 1_000_000);
        let chain = vec![fake("codex"), fake("pi")];
        let err = complete_over_chain(
            &chain,
            &mut |h| {
                Err(AttemptFailure::Failed(CompletionFailure::bare(format!(
                    "{} failed",
                    h.id()
                ))))
            },
            &opts(&cd),
        )
        .unwrap_err();
        assert_eq!(err.message, "pi failed");
    }

    #[test]
    fn empty_chain_throws() {
        let cd = CooldownStore::new(|| 0.5, || 1_000_000);
        let chain: Vec<Arc<dyn Harness>> = Vec::new();
        let err =
            complete_over_chain(&chain, &mut |_| Ok("x".to_string()), &opts(&cd)).unwrap_err();
        assert_eq!(err.message, "no harnesses configured");
    }

    #[test]
    fn abort_stops_the_chain_and_never_cools() {
        let cd = CooldownStore::new(|| 0.5, || 1_000_000);
        let signal = AbortSignal::new();
        signal.abort();
        let chain = vec![fake("codex"), fake("pi")];
        let mut tried = Vec::new();
        let err = complete_over_chain(
            &chain,
            &mut |h| {
                tried.push(h.id().to_string());
                Ok("x".to_string())
            },
            &ChainCompleteOptions {
                label: "test",
                cooldown: Some(&cd),
                signal: Some(&signal),
            },
        )
        .unwrap_err();
        assert!(tried.is_empty());
        assert!(!cd.is_cooled_down("codex").cooled);
        assert!(err.message.contains("no harness produced a completion"));
    }

    #[test]
    fn classifies_on_stderr_and_honours_provider_deadline() {
        let cd = CooldownStore::new(|| 0.5, || 1_000_000);
        let chain = vec![fake("codex"), fake("pi")];
        let err = complete_over_chain(
            &chain,
            &mut |h| {
                if h.id() == "codex" {
                    Err(AttemptFailure::Failed(CompletionFailure {
                        message: "codex exited with code 1".to_string(),
                        http_status: None,
                        stderr_tail: Some(vec!["429 Too Many Requests".to_string()]),
                        retry_after_ms: Some(4 * 3_600_000),
                        recoverable: true,
                    }))
                } else {
                    Ok("ok".to_string())
                }
            },
            &opts(&cd),
        )
        .unwrap();
        assert_eq!(err, "ok");
        let status = cd.is_cooled_down("codex");
        assert!(status.cooled);
        assert_eq!(status.until_ms, 1_000_000 + 4 * 3_600_000);
    }
}
