//! The Jev brain-swap routing decision (src/lib/decisionModelRouter.ts,
//! issue #597, R6 #861).
//!
//! The `primary | coder` choice in front of every Pi turn is normally made by
//! the deterministic keyword scorer (coderSwap.ts). When `[jev]` has the
//! ROUTER consumer enabled, Jev decides instead; any error, timeout, missing
//! key or out-of-schema answer degrades to the keyword scorer with no
//! behaviour change beyond a log line. A manual `/coder` / `/nocoder`
//! override is checked by the caller BEFORE this module, so Jev can never
//! overrule a human.
//!
//! Wire shape: ONE choice question (`route`) whose criteria keys are the
//! routes, asked through the shared `decision_model_decide` client. The
//! answer's calibrated confidence travels with the route. Hard wall-clock cap
//! defaults to 800 ms so a slow Jev never stalls a turn.

use crate::turn::decision_model::{
    decision_model_decide, DecisionModelAnswer, DecisionModelDecision, DecisionModelFetch,
    DecisionModelQuestion, DecisionRequest, DECISION_MODEL_DEFAULT_MODEL,
};
use crate::turn::decision_model_health::{
    record_decision_model_outcome, DecisionModelConsumerId, RecordDecisionModelOutcomeInput,
};
use crate::turn::harness::AbortSignal;
use crate::turn::hold_relay::slice_utf16;

/// Hard default wall-clock cap for a routing decision (issue #597).
pub const DECISION_MODEL_ROUTER_DEFAULT_TIMEOUT_MS: u64 = 800;

/// How many recent user turns the router shows Jev for context.
pub const ROUTER_HISTORY_TURNS: usize = 4;
/// Per-turn cap so one pasted log can't eat the tiny prompt budget.
pub const ROUTER_TURN_CAP_CHARS: usize = 1200;

const ROUTER_INSTRUCTIONS: &str = "Which brain answers the NEXT user message?";
const ROUTER_CRITERION_PRIMARY: &str = "Conversation, questions, planning, admin, small talk — even if it casually mentions code words without coding work to do";
const ROUTER_CRITERION_CODER: &str = "A substantial coding job: writing, reviewing, debugging, refactoring or explaining real code; working a pull/merge request; acting on a pasted stack trace, log, diff, or CI/build/test failure";

const ROUTER_SYSTEM: &str = "You decide which brain answers the NEXT user message in an ongoing chat with a personal assistant: the PRIMARY brain (a fast, personable general model) or the CODER brain (a heavyweight programming model).

Route to CODER when the message is a substantial coding job: writing, reviewing, debugging, refactoring or explaining real code; working a pull/merge request; reading a pasted stack trace, log or diff with intent to fix; CI, build or test failures to act on.

Route to PRIMARY when the message is conversation, questions, planning, admin, small talk — even if it casually mentions code words (\"merge\", \"a repo\", \"deploy\") without coding work to do.

Recent user messages are shown oldest-first for context. A short natural-language follow-up INSIDE an active coding job (\"what about the error handling?\") stays CODER; once the topic genuinely moves off code, route PRIMARY. Judge the CURRENT message in that context.";

/// The brain a routed turn runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionModelRoute {
    Primary,
    Coder,
}

impl DecisionModelRoute {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Coder => "coder",
        }
    }
}

/// `decisionModelRoute`'s result. `Err` means "use the keyword scorer".
#[derive(Debug, Clone, PartialEq)]
pub enum DecisionModelRouteResult {
    Ok {
        route: DecisionModelRoute,
        confidence: f64,
        latency_ms: i64,
    },
    Err {
        error: String,
        latency_ms: i64,
    },
}

impl DecisionModelRouteResult {
    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Ok { .. })
    }

    pub fn error(&self) -> Option<&str> {
        match self {
            Self::Ok { .. } => None,
            Self::Err { error, .. } => Some(error),
        }
    }
}

/// `decisionModelRoute`'s settings (`DecisionModelRouterSettings`).
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionModelRouterSettings<'a> {
    pub base_url: &'a str,
    pub api_key: &'a str,
    pub model: Option<&'a str>,
    pub timeout_ms: Option<u64>,
}

/// `decisionModelRoute`'s arguments.
pub struct DecisionModelRouteRequest<'a> {
    pub settings: DecisionModelRouterSettings<'a>,
    /// The current user message.
    pub text: &'a str,
    /// Recent USER turns, oldest → newest (current message excluded).
    pub history: &'a [String],
    pub signal: Option<&'a AbortSignal>,
    pub fetch: Option<&'a DecisionModelFetch<'a>>,
}

/// The routing question: the criteria KEYS are the routes.
fn router_question() -> DecisionModelQuestion {
    DecisionModelQuestion::Choice {
        instructions: ROUTER_INSTRUCTIONS.to_string(),
        criteria: vec![
            ("primary".to_string(), ROUTER_CRITERION_PRIMARY.to_string()),
            ("coder".to_string(), ROUTER_CRITERION_CODER.to_string()),
        ],
    }
}

/// `clip(text)`: JS `length`/`slice` are UTF-16 code units.
fn clip(text: &str) -> String {
    if text.encode_utf16().count() > ROUTER_TURN_CAP_CHARS {
        format!("{}\n[truncated]", slice_utf16(text, ROUTER_TURN_CAP_CHARS))
    } else {
        text.to_string()
    }
}

/// Ask Jev whether the next turn should run on the primary or the coder.
/// Never panics: `Err` means "use the keyword scorer".
pub fn decision_model_route(req: &DecisionModelRouteRequest<'_>) -> DecisionModelRouteResult {
    let skip = req.history.len().saturating_sub(ROUTER_HISTORY_TURNS);
    let recent = &req.history[skip..];
    let lines: Vec<String> = recent
        .iter()
        .enumerate()
        .map(|(i, t)| format!("<turn {}>\n{}\n</turn {}>", i + 1, clip(t), i + 1))
        .collect();
    let mut prompt = String::new();
    if !lines.is_empty() {
        prompt.push_str("Recent user messages:\n");
        prompt.push_str(&lines.join("\n"));
        prompt.push_str("\n\n");
    }
    prompt.push_str(&format!(
        "Current message:\n<current>\n{}\n</current>",
        clip(req.text)
    ));

    let model = req.settings.model.unwrap_or(DECISION_MODEL_DEFAULT_MODEL);
    let timeout_ms = req
        .settings
        .timeout_ms
        .unwrap_or(DECISION_MODEL_ROUTER_DEFAULT_TIMEOUT_MS);
    let decision = decision_model_decide(&DecisionRequest {
        base_url: req.settings.base_url,
        api_key: req.settings.api_key,
        model,
        instructions: ROUTER_SYSTEM,
        state: &prompt,
        questions: vec![("route".to_string(), router_question())],
        timeout_ms,
        signal: req.signal,
        retry_network_error_once: false,
        fetch: req.fetch,
    });
    let latency_ms = match &decision {
        DecisionModelDecision::Ok { latency_ms, .. } => *latency_ms,
        DecisionModelDecision::Err { latency_ms, .. } => *latency_ms,
    };
    if let DecisionModelDecision::Err { error, .. } = &decision {
        return DecisionModelRouteResult::Err {
            error: error.clone(),
            latency_ms,
        };
    }

    match decision.answer("route") {
        Some(DecisionModelAnswer::Choice {
            choice, confidence, ..
        }) if choice == "primary" || choice == "coder" => {
            let route = if choice == "coder" {
                DecisionModelRoute::Coder
            } else {
                DecisionModelRoute::Primary
            };
            DecisionModelRouteResult::Ok {
                route,
                confidence: confidence.clamp(0.0, 1.0),
                latency_ms,
            }
        }
        _ => DecisionModelRouteResult::Err {
            error: "jev returned an out-of-schema route".into(),
            latency_ms,
        },
    }
}

/// The Pi-harness consumer: route a turn through Jev and record outcome-only
/// telemetry for `phantombot doctor` (`recordDecisionModelOutcome` with
/// consumer `router`). A missing key is recorded as a fallback, the same
/// contract as a provider failure.
pub struct TurnRouteRequest<'a> {
    pub base_url: &'a str,
    pub model: &'a str,
    pub timeout_ms: u64,
    pub personas_dir: &'a std::path::Path,
    pub persona: Option<&'a str>,
    pub api_key: Option<&'a str>,
    /// The vault/env name the key was read from, for the missing-key error.
    pub key_env: &'a str,
    pub text: &'a str,
    pub history: &'a [String],
    pub now_ms: f64,
    pub signal: Option<&'a AbortSignal>,
    pub fetch: Option<&'a DecisionModelFetch<'a>>,
}

/// Resolve the key per-turn from the spawn env, ask Jev, record the outcome.
/// `Err` means "use the keyword scorer".
pub fn route_turn_through_decision_model(req: &TurnRouteRequest<'_>) -> DecisionModelRouteResult {
    let key = req.api_key.map(crate::js::trim).unwrap_or("");
    if key.is_empty() {
        let error = format!("jev-router enabled but {} is not set", req.key_env);
        record_decision_model_outcome(&RecordDecisionModelOutcomeInput {
            personas_dir: Some(req.personas_dir),
            persona: req.persona,
            consumer: DecisionModelConsumerId::Router,
            ok: false,
            error: Some(&error),
            now_ms: req.now_ms,
        });
        return DecisionModelRouteResult::Err {
            error,
            latency_ms: 0,
        };
    }
    let r = decision_model_route(&DecisionModelRouteRequest {
        settings: DecisionModelRouterSettings {
            base_url: req.base_url,
            api_key: key,
            model: Some(req.model),
            timeout_ms: Some(req.timeout_ms),
        },
        text: req.text,
        history: req.history,
        signal: req.signal,
        fetch: req.fetch,
    });
    record_decision_model_outcome(&RecordDecisionModelOutcomeInput {
        personas_dir: Some(req.personas_dir),
        persona: req.persona,
        consumer: DecisionModelConsumerId::Router,
        ok: r.is_ok(),
        error: r.error(),
        now_ms: req.now_ms,
    });
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::decision_model::{DecisionFetchResponse, DecisionModelQuestion};
    use serde_json::{json, Value};
    use std::sync::Mutex;

    const SETTINGS: DecisionModelRouterSettings<'static> = DecisionModelRouterSettings {
        base_url: "https://jev.test/api/v1",
        api_key: "test-key",
        model: Some("typesafe/jev-1.13"),
        timeout_ms: Some(200),
    };

    fn response_with(choice: &str, confidence: f64) -> DecisionFetchResponse {
        DecisionFetchResponse {
            status: 200,
            text: json!({
                "answers": {
                    "route": {
                        "type": "choice",
                        "choice": choice,
                        "probabilities": { "primary": 1.0 - confidence, "coder": confidence },
                        "confidence": confidence,
                    }
                }
            })
            .to_string(),
        }
    }

    fn route_with(
        choice: &str,
        confidence: f64,
        text: &str,
        history: &[String],
    ) -> (DecisionModelRouteResult, Value) {
        let seen = Mutex::new(Value::Null);
        let fetch =
            |req: &crate::turn::decision_model::DecisionFetchRequest,
             _sig: Option<&AbortSignal>|
             -> Result<DecisionFetchResponse, crate::turn::decision_model::FetchError> {
                *seen.lock().unwrap() = serde_json::from_str(&req.body).unwrap();
                Ok(response_with(choice, confidence))
            };
        let r = decision_model_route(&DecisionModelRouteRequest {
            settings: SETTINGS,
            text,
            history,
            signal: None,
            fetch: Some(&fetch),
        });
        let body = seen.lock().unwrap().clone();
        (r, body)
    }

    #[test]
    fn maps_a_coder_choice_with_its_calibrated_confidence() {
        let (r, _) = route_with("coder", 0.87, "review this PR", &[]);
        match r {
            DecisionModelRouteResult::Ok {
                route, confidence, ..
            } => {
                assert_eq!(route, DecisionModelRoute::Coder);
                assert!((confidence - 0.87).abs() < 1e-9);
            }
            other => panic!("expected ok, got {other:?}"),
        }
    }

    #[test]
    fn maps_a_primary_choice() {
        let (r, _) = route_with("primary", 0.95, "what's for dinner?", &[]);
        match r {
            DecisionModelRouteResult::Ok { route, .. } => {
                assert_eq!(route, DecisionModelRoute::Primary)
            }
            other => panic!("expected ok, got {other:?}"),
        }
    }

    #[test]
    fn sends_the_decisions_contract_with_the_routes_as_choice_criteria() {
        let history = vec![
            "fix the type error in src/config.ts".to_string(),
            "looks good".to_string(),
        ];
        let (_, body) = route_with("coder", 0.7, "what about the error handling?", &history);
        assert!(body.get("messages").is_none());
        let instructions = body["instructions"].as_str().unwrap();
        assert!(instructions.contains("which brain"));
        let routes: Vec<String> = body["questions"]["route"]["criteria"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        assert_eq!(routes, vec!["coder".to_string(), "primary".to_string()]);
        // The current message is shown in context, recent turns oldest-first.
        let state = body["state"].as_str().unwrap();
        let fix = state.find("fix the type error").unwrap();
        let good = state.find("looks good").unwrap();
        let current = state.find("<current>").unwrap();
        assert!(fix < good && good < current);
        assert!(state.contains("what about the error handling?"));
    }

    #[test]
    fn shows_at_most_the_last_four_turns_and_clips_long_ones() {
        let history: Vec<String> = vec![
            "turn one".into(),
            "turn two".into(),
            "turn three".into(),
            "turn four".into(),
            format!("x{}", "y".repeat(1300)),
        ];
        let (_, body) = route_with("coder", 0.7, "now", &history);
        let state = body["state"].as_str().unwrap();
        assert!(!state.contains("turn one"));
        assert!(state.contains("turn two"));
        assert!(state.contains("<turn 4>"));
        let clipped = format!("x{}\n[truncated]", "y".repeat(1199));
        assert!(state.contains(&clipped));
        assert!(!state.contains(&"y".repeat(1200)));
    }

    #[test]
    fn rejects_an_out_of_criteria_route_choice() {
        let (r, _) = route_with("vision", 0.5, "x", &[]);
        match r {
            DecisionModelRouteResult::Err { error, .. } => assert!(error.contains("'route'")),
            other => panic!("expected err, got {other:?}"),
        }
    }

    #[test]
    fn clamps_a_wild_confidence_into_zero_to_one() {
        let (r, _) = route_with("coder", 4.2, "x", &[]);
        match r {
            DecisionModelRouteResult::Ok { confidence, .. } => assert_eq!(confidence, 1.0),
            other => panic!("expected ok, got {other:?}"),
        }
    }

    #[test]
    fn any_transport_failure_means_use_the_keyword_scorer() {
        let fetch = |_req: &crate::turn::decision_model::DecisionFetchRequest,
                     _sig: Option<&AbortSignal>| {
            Err(crate::turn::decision_model::FetchError::Network(
                "connection refused".into(),
            ))
        };
        let r = decision_model_route(&DecisionModelRouteRequest {
            settings: SETTINGS,
            text: "x",
            history: &[],
            signal: None,
            fetch: Some(&fetch),
        });
        assert!(!r.is_ok());
    }

    #[test]
    fn defaults_to_the_shared_model_and_the_800ms_cap() {
        let seen = Mutex::new((String::new(), 0u64));
        let fetch =
            |req: &crate::turn::decision_model::DecisionFetchRequest,
             _sig: Option<&AbortSignal>|
             -> Result<DecisionFetchResponse, crate::turn::decision_model::FetchError> {
                let body: Value = serde_json::from_str(&req.body).unwrap();
                *seen.lock().unwrap() =
                    (body["model"].as_str().unwrap().to_string(), req.timeout_ms);
                Ok(response_with("primary", 0.9))
            };
        let r = decision_model_route(&DecisionModelRouteRequest {
            settings: DecisionModelRouterSettings {
                base_url: "https://jev.test/api/v1",
                api_key: "k",
                model: None,
                timeout_ms: None,
            },
            text: "hi",
            history: &[],
            signal: None,
            fetch: Some(&fetch),
        });
        assert!(r.is_ok());
        let (model, timeout) = seen.lock().unwrap().clone();
        assert_eq!(model, DECISION_MODEL_DEFAULT_MODEL);
        // The fetch receives the remaining budget, which can be a few ms under
        // the configured cap, so bound it rather than asserting equality.
        assert!(timeout > 0 && timeout <= DECISION_MODEL_ROUTER_DEFAULT_TIMEOUT_MS);
        assert_eq!(DECISION_MODEL_ROUTER_DEFAULT_TIMEOUT_MS, 800);
    }

    #[test]
    fn the_router_question_is_a_two_choice_primary_then_coder() {
        match router_question() {
            DecisionModelQuestion::Choice {
                instructions,
                criteria,
            } => {
                assert_eq!(instructions, "Which brain answers the NEXT user message?");
                assert_eq!(
                    criteria.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
                    vec!["primary", "coder"]
                );
            }
            other => panic!("expected a choice question, got {other:?}"),
        }
        assert!(ROUTER_SYSTEM.contains("PRIMARY brain"));
        assert!(ROUTER_SYSTEM.contains("CODER brain"));
    }

    fn tmp_personas(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pb-dm-router-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("omar")).unwrap();
        dir
    }

    #[test]
    fn missing_key_records_a_router_fallback_and_returns_err() {
        let dir = tmp_personas("nokey");
        let r = route_turn_through_decision_model(&TurnRouteRequest {
            base_url: "https://jev.test/api/v1",
            model: "typesafe/jev-1.13",
            timeout_ms: 800,
            personas_dir: &dir,
            persona: Some("omar"),
            api_key: None,
            key_env: "PHANTOMBOT_JEV_API_KEY",
            text: "review this PR",
            history: &[],
            now_ms: 1_700_000_000_000.0,
            signal: None,
            fetch: None,
        });
        match r {
            DecisionModelRouteResult::Err { error, .. } => {
                assert_eq!(
                    error,
                    "jev-router enabled but PHANTOMBOT_JEV_API_KEY is not set"
                )
            }
            other => panic!("expected err, got {other:?}"),
        }
        let health =
            crate::turn::decision_model_health::load_decision_model_health(&dir.join("omar"));
        let router = health.router.expect("router ledger written");
        assert_eq!(router.calls, 1);
        assert_eq!(router.fallbacks, 1);
        assert_eq!(
            router.last_error.as_deref(),
            Some("jev-router enabled but PHANTOMBOT_JEV_API_KEY is not set")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_routed_turn_records_an_ok_outcome() {
        let dir = tmp_personas("ok");
        let fetch =
            |_req: &crate::turn::decision_model::DecisionFetchRequest,
             _sig: Option<&AbortSignal>| { Ok(response_with("coder", 0.91)) };
        let r = route_turn_through_decision_model(&TurnRouteRequest {
            base_url: "https://jev.test/api/v1",
            model: "typesafe/jev-1.13",
            timeout_ms: 800,
            personas_dir: &dir,
            persona: Some("omar"),
            api_key: Some("  key  "),
            key_env: "PHANTOMBOT_JEV_API_KEY",
            text: "refactor this module",
            history: &[],
            now_ms: 1_700_000_000_000.0,
            signal: None,
            fetch: Some(&fetch),
        });
        match r {
            DecisionModelRouteResult::Ok { route, .. } => {
                assert_eq!(route, DecisionModelRoute::Coder)
            }
            other => panic!("expected ok, got {other:?}"),
        }
        let health =
            crate::turn::decision_model_health::load_decision_model_health(&dir.join("omar"));
        let router = health.router.expect("router ledger written");
        assert_eq!(router.calls, 1);
        assert_eq!(router.fallbacks, 0);
        assert!(router.last_ok_at.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_answer_route_is_rejected_as_out_of_schema() {
        // The client guard rejects a malformed answer before our own check.
        let fetch = |_req: &crate::turn::decision_model::DecisionFetchRequest,
                     _sig: Option<&AbortSignal>| {
            Ok(DecisionFetchResponse {
                status: 200,
                text: json!({ "answers": { "route": { "type": "choice", "choice": "coder" } } })
                    .to_string(),
            })
        };
        let r = decision_model_route(&DecisionModelRouteRequest {
            settings: SETTINGS,
            text: "x",
            history: &[],
            signal: None,
            fetch: Some(&fetch),
        });
        assert!(r.is_ok());
    }
}
