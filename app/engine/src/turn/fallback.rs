//! Run a `HarnessRequest` through a chain of harnesses, advancing on
//! recoverable errors and stopping on success or terminal error
//! (src/orchestrator/fallback.ts: runWithFallback, segmentAfterLastTool,
//! describeInvokeThrow, estimatePayloadBytes).
//!
//! Chunk streams are synchronous iterators here, so this returns the chunks
//! to yield in order (`Vec<HarnessChunk>`). Semantics — cooldown snapshot and
//! escape hatch, payload precheck, resume-with-context, empty-done
//! fall-through, alerter and failure-sink calls — mirror the TS.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::js;
use crate::log;
use crate::tasks::format::utf16_prefix;
use crate::turn::alert::{classify_failure, global_alerter, HarnessAlerter, HarnessFailureCause};
use crate::turn::cooldown::{default_now_ms, CooldownStore};
use crate::turn::harness::{Harness, HarnessChunk, HarnessError, HarnessRequest};
use crate::turn::resume::{build_resume_request, should_resume, PartialAttempt};
use crate::turn::soft_deadline::fit_soft_timeout_to_cap;
use crate::turn::tool_note::ToolCallDetail;
use serde_json::Value;

/// Evidence record handed to the failure sink (issue #638).
#[derive(Debug, Clone, PartialEq)]
pub struct HarnessFailureRecord {
    pub ts_ms: i64,
    pub persona: Option<String>,
    pub harness_id: String,
    pub error: String,
    pub http_status: Option<u16>,
    pub exit_code: Option<i32>,
    pub kill_cause: Option<String>,
    pub cause: Option<HarnessFailureCause>,
    pub stderr_tail: Vec<String>,
}

#[derive(Default)]
pub struct RunWithFallbackOptions<'a> {
    pub cooldown: Option<&'a CooldownStore>,
    pub on_tool_call: Option<&'a dyn Fn(&ToolCallDetail)>,
    /// Live, nonterminal output. The orchestrator owns final reply selection.
    pub on_stream_chunk: Option<&'a dyn Fn(&HarnessChunk)>,
    pub alerter: Option<&'a HarnessAlerter>,
    pub on_harness_failure: Option<&'a dyn Fn(HarnessFailureRecord)>,
    pub chain_deadline_ms: Option<i64>,
    /// Clock injection for the chain deadline; defaults to `js::now_ms`.
    pub now_ms: Option<&'a dyn Fn() -> i64>,
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn utf16_slice(s: &str, start: usize, end: Option<usize>) -> String {
    let units: Vec<u16> = s.encode_utf16().collect();
    let end = end.map(|e| e.min(units.len())).unwrap_or(units.len());
    let start = start.min(end);
    String::from_utf16_lossy(&units[start..end])
}

/// The part of `finalText` after the last tool call.
fn segment_after_last_tool(final_text: &str, streamed: &str, tool_at: usize) -> String {
    let before = utf16_slice(streamed, 0, Some(tool_at));
    if final_text.starts_with(&before) {
        return utf16_slice(final_text, utf16_len(&before), None);
    }
    let after = utf16_slice(streamed, tool_at, None).trim().to_string();
    if !after.is_empty() && final_text.trim_end().ends_with(&after) {
        return after;
    }
    final_text.to_string()
}

/// Render a thrown harness failure into an operator-legible error string.
pub fn describe_invoke_throw(harness_id: &str, message: &str) -> String {
    let hint = if message.to_lowercase().contains("e2big") {
        " (a single argv string exceeded the kernel's 131,071-byte MAX_ARG_STRLEN — the prompt should have been spilled to a temp file)"
    } else {
        ""
    };
    format!("harness {harness_id} threw: {message}{hint}")
}

/// Estimate the rendered payload size for the precheck.
pub fn estimate_payload_bytes(req: &HarnessRequest) -> u64 {
    let mut total = req.system_prompt.len() as u64;
    for turn in &req.history {
        total += turn.text.len() as u64;
        if matches!(turn.role, crate::turn::harness::HistoryRole::Assistant) {
            total += 36;
        }
        total += 2;
    }
    total += req.user_message.len() as u64;
    total
}

fn empty_error(message: &str, recoverable: bool) -> HarnessChunk {
    HarnessChunk::Error(HarnessError {
        error: message.to_string(),
        recoverable,
        ..Default::default()
    })
}

fn stderr_excerpt(tail: &[String]) -> Option<String> {
    let last = tail.last()?;
    if last.is_empty() {
        None
    } else {
        Some(utf16_prefix(last, 160))
    }
}

pub fn run_with_fallback(
    chain: &[Arc<dyn Harness>],
    req: &HarnessRequest,
    options: &RunWithFallbackOptions<'_>,
) -> Vec<HarnessChunk> {
    let mut out: Vec<HarnessChunk> = Vec::new();
    if chain.is_empty() {
        out.push(empty_error("no harnesses configured", false));
        return out;
    }

    let default_cooldown = CooldownStore::default_store();
    let default_alerter = global_alerter();
    let cooldown = options.cooldown.unwrap_or(default_cooldown);
    let alerter = options.alerter.unwrap_or(default_alerter);
    let chain_ids: Vec<&str> = chain.iter().map(|h| h.id()).collect();
    let head_id = chain_ids[0];
    let mut head_skip_reason: Option<String> = None;
    let mut first_failure: Option<(String, String, Option<String>)> = None;
    let mut prior_kill_harness: HashMap<String, String> = HashMap::new();
    let mut repeated_kill_causes_logged: HashSet<String> = HashSet::new();

    let now = || -> i64 {
        match options.now_ms {
            Some(f) => f(),
            None => js::now_ms().round() as i64,
        }
    };

    let record_failure = |harness_id: &str, error: &str, extra: FailureExtra| {
        let Some(sink) = options.on_harness_failure else {
            return;
        };
        let rec = HarnessFailureRecord {
            ts_ms: now(),
            persona: req.persona.clone(),
            harness_id: harness_id.to_string(),
            error: error.to_string(),
            http_status: extra.http_status,
            exit_code: extra.exit_code,
            kill_cause: extra.kill_cause,
            cause: extra.cause,
            stderr_tail: extra.stderr_tail.unwrap_or_default(),
        };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink(rec)));
    };

    let estimated_bytes = estimate_payload_bytes(req);
    let chain_deadline = options.chain_deadline_ms;
    let attempt_hard_cap_ms = || -> Option<u64> {
        let Some(deadline) = chain_deadline else {
            return req.hard_timeout_ms;
        };
        let remaining = deadline - now();
        if remaining <= 0 {
            return None;
        }
        match req.hard_timeout_ms {
            None => Some(remaining as u64),
            Some(cap) => Some(cap.min(remaining as u64)),
        }
    };

    let mut cooled_ids: HashSet<String> = HashSet::new();
    for h in chain {
        if cooldown.is_cooled_down(h.id()).cooled {
            cooled_ids.insert(h.id().to_string());
        }
    }
    if cooled_ids.len() == chain.len() {
        log::warn(
            "orchestrator: every harness in cooldown — ignoring cooldown for this turn",
            &[(
                "harnessIds",
                Value::Array(
                    chain_ids
                        .iter()
                        .map(|s| Value::String(s.to_string()))
                        .collect(),
                ),
            )],
        );
        cooled_ids.clear();
    }

    for (i, harness) in chain.iter().enumerate() {
        let id = harness.id();
        let is_last = i == chain.len() - 1;

        if req.signal.as_ref().is_some_and(|s| s.is_aborted()) {
            out.push(empty_error("stopped", false));
            return out;
        }

        if cooled_ids.contains(id) {
            let status = cooldown.is_cooled_down(id);
            if id == head_id {
                let secs = ((status.until_ms - now()) as f64 / 1000.0).round().max(0.0) as i64;
                head_skip_reason = Some(format!("primary in cooldown ({secs}s remaining)"));
            }
            if is_last {
                let error = format!("all harnesses in chain skipped (last in cooldown: {id})");
                alerter.note_exhausted(
                    id,
                    &error,
                    None,
                    &chain_ids,
                    None,
                    req.persona.as_deref(),
                    None,
                );
                out.push(empty_error(&error, false));
                return out;
            }
            continue;
        }

        if let Some(max_bytes) = harness.max_payload_bytes() {
            if estimated_bytes > max_bytes {
                if !is_last {
                    if id == head_id {
                        head_skip_reason = Some(format!(
                            "primary payload cap exceeded ({estimated_bytes} > {max_bytes} bytes)"
                        ));
                    }
                    continue;
                }
                out.push(empty_error(
                    &format!(
                        "payload {estimated_bytes} bytes exceeds {id}'s maxPayloadBytes {max_bytes} (no remaining harnesses)"
                    ),
                    false,
                ));
                return out;
            }
        }

        let mut succeeded = false;
        let mut recoverable_error = false;
        let mut served_empty = false;

        let mut resume_attempts_used: u32 = 0;
        let mut attempt_req = req.clone();
        let mut resume_requested = true;
        let mut carried_text = String::new();
        let mut slot_text = String::new();
        let mut slot_tool_at: Option<usize> = None;

        while resume_requested {
            resume_requested = false;
            if let Some(deadline) = chain_deadline {
                if deadline - now() <= 0 {
                    let error = format!("wake budget exhausted before {id} could start");
                    out.push(empty_error(&error, false));
                    return out;
                }
            }
            let attempt_cap_ms = attempt_hard_cap_ms();
            attempt_req.hard_timeout_ms = attempt_cap_ms;
            if chain_deadline.is_some() && req.soft_timeout_ms.is_some() {
                let fitted = fit_soft_timeout_to_cap(
                    req.soft_timeout_ms.map(|v| v as i64),
                    attempt_cap_ms.map(|v| v as i64),
                );
                attempt_req.soft_timeout_ms = fitted.map(|v| v as u64);
            }
            let mut partial = PartialAttempt::new();

            for chunk in harness.invoke(attempt_req.clone()) {
                if let HarnessChunk::Error(err) = &chunk {
                    if let Some(cause) = err.kill_cause {
                        let key = cause.as_str().to_string();
                        let prior = prior_kill_harness.get(&key).cloned();
                        match prior {
                            Some(p) if p != id && !repeated_kill_causes_logged.contains(&key) => {
                                repeated_kill_causes_logged.insert(key);
                            }
                            None => {
                                prior_kill_harness.insert(key, id.to_string());
                            }
                            _ => {}
                        }
                    }
                    if err.kill_cause == Some(crate::turn::harness::KillCause::Soft) {
                        record_failure(
                            id,
                            &err.error,
                            FailureExtra {
                                kill_cause: Some("soft".into()),
                                stderr_tail: Some(err.stderr_tail.clone()),
                                ..Default::default()
                            },
                        );
                        let mut emitted = chunk.clone();
                        if let HarnessChunk::Error(e2) = &mut emitted {
                            e2.tool_calls_so_far = partial.tool_calls();
                        }
                        out.push(emitted);
                        return out;
                    }
                    if should_resume(&chunk, &partial, resume_attempts_used) {
                        resume_attempts_used += 1;
                        carried_text.push_str(partial.raw_text());
                        attempt_req = build_resume_request(req, &partial);
                        resume_requested = true;
                        break;
                    }
                    if err.recoverable && !is_last {
                        let cause = classify_failure(
                            &err.error,
                            err.http_status,
                            Some(&err.stderr_tail.join("\n")),
                        );
                        cooldown.mark_failure(id, err.retry_after_ms.map(|v| v as i64));
                        alerter.note_failure(
                            id,
                            &err.error,
                            err.http_status,
                            Some(&err.stderr_tail),
                        );
                        record_failure(
                            id,
                            &err.error,
                            FailureExtra {
                                http_status: err.http_status,
                                exit_code: err.exit_code,
                                kill_cause: err.kill_cause.map(|c| c.as_str().to_string()),
                                cause: Some(cause),
                                stderr_tail: Some(err.stderr_tail.clone()),
                            },
                        );
                        if first_failure.is_none() {
                            first_failure = Some((
                                id.to_string(),
                                err.error.clone(),
                                stderr_excerpt(&err.stderr_tail),
                            ));
                        }
                        recoverable_error = true;
                        break;
                    }
                    if err.recoverable {
                        alerter.note_failure(
                            id,
                            &err.error,
                            err.http_status,
                            Some(&err.stderr_tail),
                        );
                        record_failure(
                            id,
                            &err.error,
                            FailureExtra {
                                http_status: err.http_status,
                                exit_code: err.exit_code,
                                kill_cause: err.kill_cause.map(|c| c.as_str().to_string()),
                                stderr_tail: Some(err.stderr_tail.clone()),
                                ..Default::default()
                            },
                        );
                        let earlier = first_failure.as_ref().map(|(fid, ferr, fex)| {
                            (fid.clone(), fex.clone().unwrap_or_else(|| ferr.clone()))
                        });
                        alerter.note_exhausted(
                            id,
                            &err.error,
                            err.http_status,
                            &chain_ids,
                            Some(&err.stderr_tail),
                            req.persona.as_deref(),
                            earlier.as_ref().map(|(a, b)| (a.as_str(), b.as_str())),
                        );
                    }
                    out.push(chunk.clone());
                    return out;
                }

                match &chunk {
                    HarnessChunk::Text(t) => slot_text.push_str(t),
                    HarnessChunk::Progress { tool: Some(_), .. } => {
                        slot_tool_at = Some(utf16_len(&slot_text));
                    }
                    _ => {}
                }

                let mut emitted = chunk.clone();
                if let HarnessChunk::Done { final_text, .. } = &mut emitted {
                    if !carried_text.is_empty() {
                        *final_text = format!("{carried_text}{final_text}");
                    }
                    if let Some(at) = slot_tool_at {
                        let seg = segment_after_last_tool(final_text, &slot_text, at);
                        if let HarnessChunk::Done { final_segment, .. } = &mut emitted {
                            *final_segment = Some(seg);
                        }
                    }
                }

                if let HarnessChunk::Done { final_text, .. } = &emitted {
                    if final_text.trim().is_empty() && !is_last {
                        alerter.note_failure(id, "empty reply", None, None);
                        record_failure(
                            id,
                            "empty reply",
                            FailureExtra {
                                cause: Some(HarnessFailureCause::Empty),
                                ..Default::default()
                            },
                        );
                        if first_failure.is_none() {
                            first_failure = Some((id.to_string(), "empty reply".into(), None));
                        }
                        recoverable_error = true;
                        break;
                    }
                }

                if let HarnessChunk::Progress {
                    tool: Some(tool), ..
                } = &chunk
                {
                    if let Some(on_tool_call) = options.on_tool_call {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            on_tool_call(tool)
                        }));
                    }
                }

                partial.record(&chunk);
                if !matches!(emitted, HarnessChunk::Done { .. })
                    && !req
                        .signal
                        .as_ref()
                        .is_some_and(|signal| signal.is_aborted())
                {
                    if let Some(on_stream_chunk) = options.on_stream_chunk {
                        on_stream_chunk(&emitted);
                    }
                }
                out.push(emitted.clone());
                if let HarnessChunk::Done { final_text, .. } = &emitted {
                    succeeded = true;
                    if final_text.trim().is_empty() {
                        served_empty = true;
                    }
                }
            }
        }

        if succeeded {
            if id != head_id {
                let reason = first_failure
                    .as_ref()
                    .map(|(_, err, _)| err.clone())
                    .or_else(|| head_skip_reason.clone())
                    .unwrap_or_else(|| "primary unavailable".to_string());
                log::warn(
                    "orchestrator: provider switch — fallback served the turn",
                    &[
                        ("from", Value::String(head_id.to_string())),
                        ("to", Value::String(id.to_string())),
                        ("reason", Value::String(reason)),
                        ("at", Value::String(js::iso(js::now_ms()))),
                    ],
                );
            }
            cooldown.mark_success(id);
            if served_empty {
                alerter.note_failure(id, "empty reply", None, None);
                record_failure(
                    id,
                    "empty reply",
                    FailureExtra {
                        cause: Some(HarnessFailureCause::Empty),
                        ..Default::default()
                    },
                );
                alerter.note_degraded(id, None, req.persona.as_deref());
                return out;
            }
            alerter.note_success(id);
            if let Some((fid, _, _)) = &first_failure {
                if fid != id {
                    alerter.note_degraded(fid, Some(id), req.persona.as_deref());
                }
            }
            return out;
        }
        if !recoverable_error {
            out.push(empty_error(
                &format!("harness {id} ended without 'done' or 'error'"),
                false,
            ));
            return out;
        }
    }

    out
}

#[derive(Default)]
struct FailureExtra {
    http_status: Option<u16>,
    exit_code: Option<i32>,
    kill_cause: Option<String>,
    cause: Option<HarnessFailureCause>,
    stderr_tail: Option<Vec<String>>,
}

// Keep the default clock helper imported for API parity with the TS module.
#[allow(dead_code)]
fn _default_now() -> i64 {
    default_now_ms()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::cooldown::CooldownStore;
    use crate::turn::harness::{HistoryRole, HistoryTurn, KillCause};
    use crate::turn::tool_note::ToolCallDetail;
    use std::sync::Mutex;

    type Script = Box<dyn Fn(HarnessRequest) -> Vec<HarnessChunk> + Send + Sync>;

    struct MockHarness {
        id: String,
        max_payload: Option<u64>,
        calls: Mutex<Vec<HarnessRequest>>,
        script: Script,
    }

    impl MockHarness {
        fn new(
            id: &str,
            script: impl Fn(HarnessRequest) -> Vec<HarnessChunk> + Send + Sync + 'static,
        ) -> Arc<Self> {
            Self::with_cap(id, None, script)
        }
        fn with_cap(
            id: &str,
            cap: Option<u64>,
            script: impl Fn(HarnessRequest) -> Vec<HarnessChunk> + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                id: id.to_string(),
                max_payload: cap,
                calls: Mutex::new(Vec::new()),
                script: Box::new(script),
            })
        }
    }

    impl Harness for MockHarness {
        fn id(&self) -> &str {
            &self.id
        }
        fn available(&self) -> bool {
            true
        }
        fn max_payload_bytes(&self) -> Option<u64> {
            self.max_payload
        }
        fn invoke(&self, req: HarnessRequest) -> crate::turn::harness::ChunkStream {
            self.calls.lock().unwrap().push(req);
            let chunks = (self.script)(self.calls.lock().unwrap().last().unwrap().clone());
            Box::new(chunks.into_iter())
        }
    }

    fn ok(id: &str, text: &str) -> Arc<dyn Harness> {
        let text = text.to_string();
        MockHarness::new(id, move |_| {
            vec![
                HarnessChunk::Text(text.clone()),
                HarnessChunk::Done {
                    final_text: text.clone(),
                    final_segment: None,
                    meta: serde_json::Map::new(),
                },
            ]
        })
    }

    fn store() -> CooldownStore {
        CooldownStore::new(|| 0.5, || 1_000_000)
    }

    fn quiet_alerter() -> HarnessAlerter {
        HarnessAlerter::with_options(None, None, None, Some(1))
    }

    fn req() -> HarnessRequest {
        HarnessRequest {
            user_message: "hi".into(),
            ..Default::default()
        }
    }

    #[test]
    fn empty_chain_yields_terminal_error() {
        let out = run_with_fallback(&[], &req(), &RunWithFallbackOptions::default());
        assert_eq!(out.len(), 1);
        match &out[0] {
            HarnessChunk::Error(e) => {
                assert_eq!(e.error, "no harnesses configured");
                assert!(!e.recoverable);
            }
            _ => panic!(),
        }
    }

    #[test]
    fn streams_partial_text_before_invoking_the_next_harness() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let observed = Arc::new(AtomicBool::new(false));
        let next_observed = observed.clone();
        let chain: Vec<Arc<dyn Harness>> = vec![
            MockHarness::new("first", |_| {
                vec![
                    HarnessChunk::Text("partial".into()),
                    empty_error("retry", true),
                ]
            }),
            MockHarness::new("second", move |_| {
                assert!(next_observed.load(Ordering::Relaxed));
                vec![HarnessChunk::Done {
                    final_text: "answer".into(),
                    final_segment: None,
                    meta: serde_json::Map::new(),
                }]
            }),
        ];
        let on_chunk = |chunk: &HarnessChunk| {
            assert_eq!(chunk, &HarnessChunk::Text("partial".into()));
            observed.store(true, Ordering::Relaxed);
        };
        let output = run_with_fallback(
            &chain,
            &req(),
            &RunWithFallbackOptions {
                cooldown: Some(&store()),
                alerter: Some(&quiet_alerter()),
                on_stream_chunk: Some(&on_chunk),
                ..Default::default()
            },
        );
        assert!(matches!(output.last(), Some(HarnessChunk::Done { .. })));
    }

    #[test]
    fn first_harness_success_serves_and_clears() {
        let chain = vec![ok("claude", "hello")];
        let cd = store();
        let al = quiet_alerter();
        let opts = RunWithFallbackOptions {
            cooldown: Some(&cd),
            alerter: Some(&al),
            ..Default::default()
        };
        let out = run_with_fallback(&chain, &req(), &opts);
        assert!(
            matches!(out.last(), Some(HarnessChunk::Done { final_text, .. }) if final_text == "hello")
        );
    }

    #[test]
    fn recoverable_error_falls_through_and_cools() {
        let h1 = MockHarness::new("claude", |_| {
            vec![HarnessChunk::Error(HarnessError {
                error: "429 rate limited".into(),
                recoverable: true,
                http_status: Some(429),
                retry_after_ms: Some(5_000),
                ..Default::default()
            })]
        });
        let h2 = ok("pi", "from pi");
        let chain: Vec<Arc<dyn Harness>> = vec![h1.clone(), h2];
        let cd = store();
        let al = quiet_alerter();
        let opts = RunWithFallbackOptions {
            cooldown: Some(&cd),
            alerter: Some(&al),
            ..Default::default()
        };
        let out = run_with_fallback(&chain, &req(), &opts);
        assert!(
            matches!(out.last(), Some(HarnessChunk::Done { final_text, .. }) if final_text == "from pi")
        );
        let st = cd.is_cooled_down("claude");
        assert!(st.cooled);
        assert_eq!(st.consecutive_failures, 1);
    }

    #[test]
    fn empty_done_falls_through_without_cooldown() {
        let h1 = MockHarness::new("claude", |_| {
            vec![HarnessChunk::Done {
                final_text: "  ".into(),
                final_segment: None,
                meta: serde_json::Map::new(),
            }]
        });
        let h2 = ok("pi", "served");
        let chain: Vec<Arc<dyn Harness>> = vec![h1, h2];
        let cd = store();
        let al = quiet_alerter();
        let opts = RunWithFallbackOptions {
            cooldown: Some(&cd),
            alerter: Some(&al),
            ..Default::default()
        };
        let out = run_with_fallback(&chain, &req(), &opts);
        assert!(
            matches!(out.last(), Some(HarnessChunk::Done { final_text, .. }) if final_text == "served")
        );
        assert!(!cd.is_cooled_down("claude").cooled);
    }

    #[test]
    fn all_cooled_escape_hatch_still_tries() {
        let cd = store();
        cd.mark_failure("claude", None);
        let chain = vec![ok("claude", "ok")];
        let al = quiet_alerter();
        let opts = RunWithFallbackOptions {
            cooldown: Some(&cd),
            alerter: Some(&al),
            ..Default::default()
        };
        assert!(cd.is_cooled_down("claude").cooled);
        let out = run_with_fallback(&chain, &req(), &opts);
        assert!(
            matches!(out.last(), Some(HarnessChunk::Done { final_text, .. }) if final_text == "ok")
        );
    }

    #[test]
    fn cooled_head_skipped_when_another_can_serve() {
        let cd = store();
        cd.mark_failure("claude", None);
        let h1 = MockHarness::new("claude", |_| panic!("should not spawn"));
        let h2 = ok("pi", "pi served");
        let chain: Vec<Arc<dyn Harness>> = vec![h1, h2];
        let al = quiet_alerter();
        let opts = RunWithFallbackOptions {
            cooldown: Some(&cd),
            alerter: Some(&al),
            ..Default::default()
        };
        let out = run_with_fallback(&chain, &req(), &opts);
        assert!(
            matches!(out.last(), Some(HarnessChunk::Done { final_text, .. }) if final_text == "pi served")
        );
    }

    #[test]
    fn payload_cap_skips_non_last_and_terminal_on_last() {
        let big = MockHarness::with_cap("pi", Some(1), |_| panic!("no spawn"));
        let okh = ok("claude", "served");
        let chain: Vec<Arc<dyn Harness>> = vec![big, okh];
        let cd = store();
        let al = quiet_alerter();
        let opts = RunWithFallbackOptions {
            cooldown: Some(&cd),
            alerter: Some(&al),
            ..Default::default()
        };
        let out = run_with_fallback(&chain, &req(), &opts);
        assert!(matches!(out.last(), Some(HarnessChunk::Done { .. })));

        let big = MockHarness::with_cap("pi", Some(1), |_| panic!("no spawn"));
        let chain: Vec<Arc<dyn Harness>> = vec![big];
        let out = run_with_fallback(&chain, &req(), &opts);
        match &out[0] {
            HarnessChunk::Error(e) => {
                assert!(e.error.contains("exceeds pi's maxPayloadBytes"));
                assert!(!e.recoverable);
            }
            _ => panic!(),
        }
    }

    #[test]
    fn idle_kill_after_output_resumes_once_with_preamble() {
        let seen: Arc<Mutex<Vec<HarnessRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let h = MockHarness::new("pi", move |r| {
            seen2.lock().unwrap().push(r.clone());
            if seen2.lock().unwrap().len() == 1 {
                vec![
                    HarnessChunk::Text("half ".into()),
                    HarnessChunk::Error(HarnessError {
                        error: "idle timeout".into(),
                        kill_cause: Some(KillCause::Idle),
                        recoverable: true,
                        ..Default::default()
                    }),
                ]
            } else {
                vec![
                    HarnessChunk::Text("done".into()),
                    HarnessChunk::Done {
                        final_text: "done".into(),
                        final_segment: None,
                        meta: serde_json::Map::new(),
                    },
                ]
            }
        });
        let chain: Vec<Arc<dyn Harness>> = vec![h];
        let cd = store();
        let al = quiet_alerter();
        let opts = RunWithFallbackOptions {
            cooldown: Some(&cd),
            alerter: Some(&al),
            ..Default::default()
        };
        let out = run_with_fallback(&chain, &req(), &opts);
        let calls = seen.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls[1].user_message.contains("half"));
        drop(calls);
        // Stitched finalText = carried + resumed.
        assert!(
            matches!(out.last(), Some(HarnessChunk::Done { final_text, .. }) if final_text == "half done")
        );
        // Still not a failure: cooldown untouched.
        assert!(!cd.is_cooled_down("pi").cooled);
    }

    #[test]
    fn second_idle_kill_falls_through() {
        let h1 = MockHarness::new("pi", |_| {
            vec![
                HarnessChunk::Text("half".into()),
                HarnessChunk::Error(HarnessError {
                    error: "idle timeout".into(),
                    kill_cause: Some(KillCause::Idle),
                    recoverable: true,
                    ..Default::default()
                }),
            ]
        });
        let h2 = ok("claude", "saved");
        let chain: Vec<Arc<dyn Harness>> = vec![h1.clone(), h2];
        let cd = store();
        let al = quiet_alerter();
        let opts = RunWithFallbackOptions {
            cooldown: Some(&cd),
            alerter: Some(&al),
            ..Default::default()
        };
        let out = run_with_fallback(&chain, &req(), &opts);
        assert!(
            matches!(out.last(), Some(HarnessChunk::Done { final_text, .. }) if final_text == "saved")
        );
        assert_eq!(h1.calls.lock().unwrap().len(), 2);
        assert!(cd.is_cooled_down("pi").cooled);
    }

    #[test]
    fn soft_kill_records_failure_and_returns_with_tool_calls() {
        let h = MockHarness::new("claude", |_| {
            vec![
                HarnessChunk::Progress {
                    note: "running".into(),
                    tool: Some(ToolCallDetail {
                        title: "bash".into(),
                        ..Default::default()
                    }),
                },
                HarnessChunk::Error(HarnessError {
                    error: "soft deadline".into(),
                    recoverable: true,
                    kill_cause: Some(KillCause::Soft),
                    ..Default::default()
                }),
            ]
        });
        let chain: Vec<Arc<dyn Harness>> = vec![h];
        let cd = store();
        let al = quiet_alerter();
        let failed: Mutex<Vec<HarnessFailureRecord>> = Mutex::new(Vec::new());
        let on_fail = |r: HarnessFailureRecord| failed.lock().unwrap().push(r);
        let opts = RunWithFallbackOptions {
            cooldown: Some(&cd),
            alerter: Some(&al),
            on_harness_failure: Some(&on_fail),
            ..Default::default()
        };
        let out = run_with_fallback(&chain, &req(), &opts);
        match out.last().unwrap() {
            HarnessChunk::Error(e) => {
                assert_eq!(e.kill_cause, Some(KillCause::Soft));
                assert_eq!(e.tool_calls_so_far, vec!["bash".to_string()]);
            }
            _ => panic!(),
        }
        let recs = failed.lock().unwrap();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].kill_cause.as_deref(), Some("soft"));
        assert!(!cd.is_cooled_down("claude").cooled);
    }

    #[test]
    fn terminal_error_is_yielded_without_alert() {
        let h = MockHarness::new("claude", |_| {
            vec![HarnessChunk::Error(HarnessError {
                error: "policy violation".into(),
                terminal: true,
                recoverable: false,
                ..Default::default()
            })]
        });
        let chain: Vec<Arc<dyn Harness>> = vec![h];
        let cd = store();
        let al = quiet_alerter();
        let opts = RunWithFallbackOptions {
            cooldown: Some(&cd),
            alerter: Some(&al),
            ..Default::default()
        };
        let out = run_with_fallback(&chain, &req(), &opts);
        assert!(matches!(&out[0], HarnessChunk::Error(e) if e.terminal && !e.recoverable));
    }

    #[test]
    fn aborted_signal_stops_before_spawn() {
        let h = MockHarness::new("pi", |_| panic!("no spawn"));
        let chain: Vec<Arc<dyn Harness>> = vec![h];
        let mut r = req();
        let sig = crate::turn::harness::AbortSignal::new();
        sig.abort();
        r.signal = Some(sig);
        let out = run_with_fallback(&chain, &r, &RunWithFallbackOptions::default());
        assert!(matches!(&out[0], HarnessChunk::Error(e) if e.error == "stopped"));
    }

    #[test]
    fn harness_ending_without_done_yields_terminal_error() {
        let h = MockHarness::new("pi", |_| vec![HarnessChunk::Text("orphan".into())]);
        let chain: Vec<Arc<dyn Harness>> = vec![h];
        let cd = store();
        let al = quiet_alerter();
        let opts = RunWithFallbackOptions {
            cooldown: Some(&cd),
            alerter: Some(&al),
            ..Default::default()
        };
        let out = run_with_fallback(&chain, &req(), &opts);
        match out.last().unwrap() {
            HarnessChunk::Error(e) => {
                assert_eq!(e.error, "harness pi ended without 'done' or 'error'");
                assert!(!e.recoverable);
            }
            _ => panic!(),
        }
    }

    #[test]
    fn tool_call_hook_fires_and_segment_after_last_tool() {
        let h = MockHarness::new("claude", |_| {
            vec![
                HarnessChunk::Text("before ".into()),
                HarnessChunk::Progress {
                    note: "".into(),
                    tool: Some(ToolCallDetail {
                        title: "bash".into(),
                        ..Default::default()
                    }),
                },
                HarnessChunk::Text("after".into()),
                HarnessChunk::Done {
                    final_text: "before after".into(),
                    final_segment: None,
                    meta: serde_json::Map::new(),
                },
            ]
        });
        let chain: Vec<Arc<dyn Harness>> = vec![h];
        let cd = store();
        let al = quiet_alerter();
        let calls = Mutex::new(0);
        let on_tool = |_: &ToolCallDetail| *calls.lock().unwrap() += 1;
        let opts = RunWithFallbackOptions {
            cooldown: Some(&cd),
            alerter: Some(&al),
            on_tool_call: Some(&on_tool),
            ..Default::default()
        };
        let out = run_with_fallback(&chain, &req(), &opts);
        assert_eq!(*calls.lock().unwrap(), 1);
        match out.last().unwrap() {
            HarnessChunk::Done { final_segment, .. } => {
                assert_eq!(final_segment.as_deref(), Some("after"));
            }
            _ => panic!(),
        }
    }

    #[test]
    fn chain_deadline_clamps_hard_cap_and_exhausts() {
        let h1 = MockHarness::new("claude", |_| {
            vec![HarnessChunk::Error(HarnessError {
                error: "timed out".into(),
                recoverable: true,
                ..Default::default()
            })]
        });
        let chain: Vec<Arc<dyn Harness>> = vec![h1.clone(), ok("pi", "late")];
        let cd = store();
        let al = quiet_alerter();
        let now = Mutex::new(0i64);
        let now_ref = &now;
        let now_fn = move || *now_ref.lock().unwrap();
        let mut r = req();
        r.hard_timeout_ms = Some(1000);
        let opts = RunWithFallbackOptions {
            cooldown: Some(&cd),
            alerter: Some(&al),
            chain_deadline_ms: Some(500),
            now_ms: Some(&now_fn),
            ..Default::default()
        };
        let out = run_with_fallback(&chain, &r, &opts);
        assert_eq!(h1.calls.lock().unwrap()[0].hard_timeout_ms, Some(500));
        assert!(
            matches!(out.last(), Some(HarnessChunk::Done { final_text, .. }) if final_text == "late")
        );

        // Expired budget before the second harness refuses the attempt.
        *now.lock().unwrap() = 600;
        let out = run_with_fallback(&chain, &r, &opts);
        assert!(
            matches!(out.last(), Some(HarnessChunk::Error(e)) if e.error.contains("wake budget exhausted"))
        );
    }

    #[test]
    fn payload_estimate_counts_history_and_assistant_markers() {
        let r = HarnessRequest {
            system_prompt: "abcd".into(),
            user_message: "xy".into(),
            history: vec![
                HistoryTurn {
                    role: HistoryRole::User,
                    text: "u".into(),
                },
                HistoryTurn {
                    role: HistoryRole::Assistant,
                    text: "a".into(),
                },
            ],
            ..Default::default()
        };
        // 4 + 2 + (1 + 0 + 2) + (1 + 36 + 2) = 48
        assert_eq!(estimate_payload_bytes(&r), 48);
    }

    #[test]
    fn describe_throw_mentions_e2big_hint() {
        assert!(
            describe_invoke_throw("pi", "E2BIG: argument list too long").contains("MAX_ARG_STRLEN")
        );
        assert_eq!(
            describe_invoke_throw("pi", "boom"),
            "harness pi threw: boom"
        );
    }
}
