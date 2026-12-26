//! TypeSafe Jev client — ONE typed decision per call (src/lib/decisionModel.ts,
//! R4 #861).
//!
//! Jev is not an LLM: unstructured text in, a typed choice with a calibrated
//! probability out. This is the shared plumbing (the threat judge in
//! `decision_model_judge.rs`): one endpoint shape, one deadline, one
//! error mapping. Every failure comes back as `Err { error, latency_ms }` —
//! never a panic — so the caller can fall back to the harness judge.
//!
//! WIRE CONTRACT: `POST {base}/api/alpha/decisions` with
//! `{ model, instructions, state, questions }`, answered by
//! `{ answers: { <qid>: answer }, usage }`.
//!
//! The transport is an injectable `DecisionModelFetch` (production uses
//! reqwest with rustls, a current-thread runtime, one request per attempt).
//! Node's and Rust's network error texts differ; that text only reaches a
//! log and the caller's fallback, never a contract output.

use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

use crate::turn::harness::AbortSignal;

/// The model id as listed on OpenRouter (`typesafe/jev-1.13`).
pub const DECISION_MODEL_DEFAULT_MODEL: &str = "typesafe/jev-1.13";
/// OpenRouter's OpenAI-compatible base URL.
pub const DECISION_MODEL_OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
/// Default base URL for the DIRECT TypeSafe provider.
pub const DECISION_MODEL_TYPESAFE_BASE_URL: &str = "https://api.typesafe.ai/v1";
/// The vault/env name a Jev API key lives under by default.
pub const DECISION_MODEL_DEFAULT_KEY_ENV: &str = "PHANTOMBOT_JEV_API_KEY";
/// Vendor floor: a choice question needs at least 2 options.
pub const DECISION_MODEL_MIN_CHOICES: usize = 2;
/// Vendor cap: a choice question's criteria may not exceed 255 entries.
pub const DECISION_MODEL_MAX_CHOICES: usize = 255;
/// Vendor cap: a score question's ordinal scale may not exceed 10 levels.
pub const DECISION_MODEL_MAX_SCORE_LEVELS: usize = 10;

/// Pause before the one network retry (issue #663).
pub const DECISION_MODEL_NETWORK_RETRY_DELAY_MS: u64 = 150;

/// A choice question: the criteria KEYS are the choice set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecisionModelQuestion {
    Choice {
        instructions: String,
        /// choice id → one-line description of when it applies (order kept).
        criteria: Vec<(String, String)>,
    },
    Score {
        instructions: String,
        /// Level labels, lowest first.
        criteria: Vec<String>,
    },
}

/// One parsed answer.
#[derive(Debug, Clone, PartialEq)]
pub enum DecisionModelAnswer {
    Choice {
        choice: String,
        probabilities: Vec<(String, f64)>,
        confidence: f64,
    },
    Score {
        /// Float expectation over the ordinal levels (0 .. levels-1).
        score: f64,
        legend: Map<String, Value>,
        probabilities: Vec<(String, f64)>,
        confidence: f64,
    },
}

/// `decisionModelDecide`'s result.
#[derive(Debug, Clone, PartialEq)]
pub enum DecisionModelDecision {
    Ok {
        /// Answers in question order.
        answers: Vec<(String, DecisionModelAnswer)>,
        latency_ms: i64,
    },
    Err {
        error: String,
        latency_ms: i64,
    },
}

impl DecisionModelDecision {
    pub fn answer(&self, qid: &str) -> Option<&DecisionModelAnswer> {
        match self {
            DecisionModelDecision::Ok { answers, .. } => {
                answers.iter().find(|(id, _)| id == qid).map(|(_, a)| a)
            }
            DecisionModelDecision::Err { .. } => None,
        }
    }
}

/// Why a fetch attempt failed. `Timeout`/`Abort` are never retried; `Network`
/// (a request that died before any response arrived) is, when the caller
/// asked for the one retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError {
    Timeout,
    Abort,
    Network(String),
}

impl FetchError {
    pub fn is_abort(&self) -> bool {
        matches!(self, FetchError::Timeout | FetchError::Abort)
    }

    pub fn message(&self) -> String {
        match self {
            FetchError::Timeout => "timeout".into(),
            FetchError::Abort => "aborted".into(),
            FetchError::Network(m) => m.clone(),
        }
    }
}

/// One attempt as the runtime sees it: the remaining wall-clock budget is
/// `timeout_ms` (the call's deadline is shared by the first attempt and the
/// retry, so this shrinks on the retry).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionFetchRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionFetchResponse {
    pub status: u16,
    pub text: String,
}

/// TypeScript injects `deps.fetchImpl`; production is `live_fetch`.
pub type DecisionModelFetch<'a> = dyn Fn(&DecisionFetchRequest, Option<&AbortSignal>) -> Result<DecisionFetchResponse, FetchError>
    + Send
    + Sync
    + 'a;

/// `decisionModelDecide`'s request.
pub struct DecisionRequest<'a> {
    pub base_url: &'a str,
    pub api_key: &'a str,
    pub model: &'a str,
    pub instructions: &'a str,
    pub state: &'a str,
    pub questions: Vec<(String, DecisionModelQuestion)>,
    pub timeout_ms: u64,
    pub signal: Option<&'a AbortSignal>,
    pub retry_network_error_once: bool,
    pub fetch: Option<&'a DecisionModelFetch<'a>>,
}

/// Derive the decisions endpoint from an OpenAI-compatible base URL.
pub fn decision_model_decisions_url(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let base = base.strip_suffix("/v1").unwrap_or(base);
    if base.ends_with("/api") {
        format!("{base}/alpha/decisions")
    } else {
        format!("{base}/api/alpha/decisions")
    }
}

/// Validate the caller's question set against the vendor's caps.
pub fn questions_error(questions: &[(String, DecisionModelQuestion)]) -> Option<String> {
    if questions.is_empty() {
        return Some("jev: at least one question is required".into());
    }
    for (id, q) in questions {
        match q {
            DecisionModelQuestion::Choice { criteria, .. } => {
                let n = criteria.len();
                if n < DECISION_MODEL_MIN_CHOICES {
                    return Some(format!(
                        "jev: choice question '{id}' needs at least {DECISION_MODEL_MIN_CHOICES} options (has {n})"
                    ));
                }
                if n > DECISION_MODEL_MAX_CHOICES {
                    return Some(format!(
                        "jev: choice question '{id}' has {n} choices (max {DECISION_MODEL_MAX_CHOICES})"
                    ));
                }
            }
            DecisionModelQuestion::Score { criteria, .. } => {
                if criteria.is_empty() {
                    return Some(format!("jev: score question '{id}' has no levels"));
                }
                if criteria.len() > DECISION_MODEL_MAX_SCORE_LEVELS {
                    return Some(format!(
                        "jev: score question '{id}' has {} levels (max {DECISION_MODEL_MAX_SCORE_LEVELS})",
                        criteria.len()
                    ));
                }
            }
        }
    }
    None
}

/// The request's `questions` object.
fn questions_json(questions: &[(String, DecisionModelQuestion)]) -> Value {
    let mut out = Map::new();
    for (id, q) in questions {
        let v = match q {
            DecisionModelQuestion::Choice {
                instructions,
                criteria,
            } => {
                let mut c = Map::new();
                for (k, d) in criteria {
                    c.insert(k.clone(), Value::String(d.clone()));
                }
                json!({
                    "type": "choice",
                    "instructions": instructions,
                    "criteria": Value::Object(c),
                })
            }
            DecisionModelQuestion::Score {
                instructions,
                criteria,
            } => json!({
                "type": "score",
                "instructions": instructions,
                "criteria": criteria,
            }),
        };
        out.insert(id.clone(), v);
    }
    Value::Object(out)
}

/// `Number(v)`, finite only. `None` is `undefined`.
fn js_number(v: Option<&Value>) -> Option<f64> {
    let n = match v {
        None => return None,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Some(Value::Number(n)) => n.as_f64()?,
        Some(Value::String(s)) => {
            let t = crate::js::trim(s);
            if t.is_empty() {
                0.0
            } else {
                t.parse::<f64>().ok()?
            }
        }
        Some(Value::Array(items)) => {
            return match items.len() {
                0 => Some(0.0),
                1 => js_number(items.first()),
                _ => None,
            }
        }
        Some(Value::Object(_)) => return None,
    };
    n.is_finite().then_some(n)
}

fn as_number_record(value: Option<&Value>) -> Vec<(String, f64)> {
    let mut out = Vec::new();
    if let Some(Value::Object(map)) = value {
        for (k, v) in map {
            if let Some(n) = js_number(Some(v)) {
                out.push((k.clone(), n));
            }
        }
    }
    out
}

fn confidence_of(value: Option<&Value>) -> f64 {
    js_number(value).unwrap_or(0.0)
}

/// Parse one answer against the QUESTION that produced it: a choice answer
/// must name one of the criteria keys, a score answer a finite number inside
/// the question's ordinal range.
fn parse_answer(q: &DecisionModelQuestion, raw: Option<&Value>) -> Option<DecisionModelAnswer> {
    let a = raw?.as_object()?;
    match q {
        DecisionModelQuestion::Choice { criteria, .. } => {
            if a.get("type").and_then(Value::as_str) != Some("choice") {
                return None;
            }
            let choice = a.get("choice").and_then(Value::as_str)?;
            if !criteria.iter().any(|(k, _)| k == choice) {
                return None;
            }
            Some(DecisionModelAnswer::Choice {
                choice: choice.to_string(),
                probabilities: as_number_record(a.get("probabilities")),
                confidence: confidence_of(a.get("confidence")),
            })
        }
        DecisionModelQuestion::Score { criteria, .. } => {
            if a.get("type").and_then(Value::as_str) != Some("score") {
                return None;
            }
            // Demand an actual finite JSON number, inside the ordinal range:
            // Number(null) and Number("") would otherwise read as level 0.
            let score = match a.get("score") {
                Some(Value::Number(n)) => n.as_f64()?,
                _ => return None,
            };
            if !score.is_finite() || score < 0.0 || score > (criteria.len() as f64 - 1.0) {
                return None;
            }
            let legend = match a.get("legend") {
                Some(Value::Object(m)) => m.clone(),
                _ => Map::new(),
            };
            Some(DecisionModelAnswer::Score {
                score,
                legend,
                probabilities: as_number_record(a.get("probabilities")),
                confidence: confidence_of(a.get("confidence")),
            })
        }
    }
}

/// Sleep that ends early when `signal` aborts (polled; a 150 ms pause).
fn abortable_delay(ms: u64, signal: Option<&AbortSignal>) {
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(ms) {
        if signal.is_some_and(|s| s.is_aborted()) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn fetch_error_text(err: &FetchError, timeout_ms: u64) -> String {
    if err.is_abort() {
        format!("jev timeout after {timeout_ms}ms")
    } else {
        format!("jev request failed: {}", err.message())
    }
}

/// JS `\s+` collapse: [\t\n\v\f\r \u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000\ufeff]
/// — not U+0085, which Rust's `\s` includes.
fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0b}' | '\u{0c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// `s.replace(/\s+/g, " ").trim()` (JS white space).
fn collapse_ws(s: &str) -> String {
    let mut out = String::new();
    let mut in_ws = false;
    for c in s.chars() {
        if is_js_space(c) {
            if !in_ws {
                out.push(' ');
            }
            in_ws = true;
        } else {
            in_ws = false;
            out.push(c);
        }
    }
    crate::js::trim(&out).to_string()
}

fn char_slice(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// Ask Jev for one typed decision. Never panics: every failure — network,
/// timeout, HTTP error, malformed or missing answers — is `Err`.
pub fn decision_model_decide(req: &DecisionRequest<'_>) -> DecisionModelDecision {
    let started = Instant::now();
    let latency = || started.elapsed().as_millis() as i64;

    if let Some(error) = questions_error(&req.questions) {
        return DecisionModelDecision::Err {
            error,
            latency_ms: latency(),
        };
    }

    let body = json!({
        "model": req.model,
        "instructions": req.instructions,
        "state": req.state,
        "questions": questions_json(&req.questions),
    })
    .to_string();
    let url = decision_model_decisions_url(req.base_url);
    let headers = vec![
        ("content-type".to_string(), "application/json".to_string()),
        (
            "authorization".to_string(),
            format!("Bearer {}", req.api_key),
        ),
    ];
    let timeout_ms = req.timeout_ms;
    let aborted = || req.signal.is_some_and(|s| s.is_aborted());

    let attempt = || -> Result<DecisionFetchResponse, FetchError> {
        if aborted() {
            return Err(FetchError::Abort);
        }
        let elapsed = started.elapsed().as_millis() as u64;
        let remaining = timeout_ms.saturating_sub(elapsed);
        if remaining == 0 {
            return Err(FetchError::Timeout);
        }
        let f = DecisionFetchRequest {
            url: url.clone(),
            headers: headers.clone(),
            body: body.clone(),
            timeout_ms: remaining,
        };
        match req.fetch {
            Some(fetch) => fetch(&f, req.signal),
            None => live_fetch(&f, req.signal),
        }
    };

    // Try once, retrying once more on a network error when asked.
    let res = match attempt() {
        Ok(r) => r,
        Err(first) => {
            let retry = req.retry_network_error_once
                && matches!(first, FetchError::Network(_))
                && !aborted();
            if !retry {
                return DecisionModelDecision::Err {
                    error: fetch_error_text(&first, timeout_ms),
                    latency_ms: latency(),
                };
            }
            abortable_delay(DECISION_MODEL_NETWORK_RETRY_DELAY_MS, req.signal);
            match attempt() {
                Ok(r) => r,
                Err(second) => {
                    return DecisionModelDecision::Err {
                        error: fetch_error_text(&second, timeout_ms),
                        latency_ms: latency(),
                    };
                }
            }
        }
    };

    if !(200..=299).contains(&res.status) {
        static HTML_RE: OnceLock<Regex> = OnceLock::new();
        let html = HTML_RE.get_or_init(|| Regex::new(r"(?i)<!DOCTYPE html|<html[\s>]").unwrap());
        if html.is_match(&res.text) {
            return DecisionModelDecision::Err {
                error: format!(
                    "jev http {}: blocked by the provider's web firewall (HTML error page) — \
                     the request content likely matched an attack signature",
                    res.status
                ),
                latency_ms: latency(),
            };
        }
        let detail = char_slice(&collapse_ws(&res.text), 200);
        let error = if detail.is_empty() {
            format!("jev http {}", res.status)
        } else {
            format!("jev http {}: {}", res.status, detail)
        };
        return DecisionModelDecision::Err {
            error,
            latency_ms: latency(),
        };
    }

    let parsed: Value = match serde_json::from_str(&res.text) {
        Ok(v) => v,
        Err(_) => {
            return DecisionModelDecision::Err {
                error: "jev returned non-JSON".into(),
                latency_ms: latency(),
            };
        }
    };
    if let Some(message) = parsed
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
    {
        if !message.is_empty() {
            return DecisionModelDecision::Err {
                error: format!("jev error: {}", char_slice(message, 200)),
                latency_ms: latency(),
            };
        }
    }
    let answers_obj = match parsed.get("answers") {
        Some(Value::Object(m)) => m,
        _ => {
            return DecisionModelDecision::Err {
                error: "jev returned no answers".into(),
                latency_ms: latency(),
            };
        }
    };
    let mut answers = Vec::with_capacity(req.questions.len());
    for (qid, q) in &req.questions {
        match parse_answer(q, answers_obj.get(qid)) {
            Some(answer) => answers.push((qid.clone(), answer)),
            None => {
                return DecisionModelDecision::Err {
                    error: format!("jev answer for '{qid}' was missing or malformed"),
                    latency_ms: latency(),
                };
            }
        }
    }
    DecisionModelDecision::Ok {
        answers,
        latency_ms: latency(),
    }
}

/// The real fetch: one HTTPS request, its own remaining budget.
fn live_fetch(
    req: &DecisionFetchRequest,
    signal: Option<&AbortSignal>,
) -> Result<DecisionFetchResponse, FetchError> {
    if signal.is_some_and(|s| s.is_aborted()) {
        return Err(FetchError::Abort);
    }
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| FetchError::Network(format!("runtime: {e}")))?;
    rt.block_on(async {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(req.timeout_ms))
            .build()
            .map_err(|e| FetchError::Network(format!("client: {e}")))?;
        let mut rb = client.post(&req.url);
        for (k, v) in &req.headers {
            rb = rb.header(k.as_str(), v.as_str());
        }
        let res = rb.body(req.body.clone()).send().await.map_err(|e| {
            if e.is_timeout() {
                FetchError::Timeout
            } else {
                FetchError::Network(e.to_string())
            }
        })?;
        let status = res.status().as_u16();
        let text = res
            .text()
            .await
            .map_err(|e| FetchError::Network(e.to_string()))?;
        if signal.is_some_and(|s| s.is_aborted()) {
            return Err(FetchError::Abort);
        }
        Ok(DecisionFetchResponse { status, text })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn response(status: u16, body: Value) -> DecisionFetchResponse {
        DecisionFetchResponse {
            status,
            text: body.to_string(),
        }
    }

    fn score_q() -> DecisionModelQuestion {
        DecisionModelQuestion::Score {
            instructions: "rate it".into(),
            criteria: vec!["low".into(), "mid".into(), "high".into()],
        }
    }

    fn choice_q() -> DecisionModelQuestion {
        DecisionModelQuestion::Choice {
            instructions: "pick".into(),
            criteria: vec![("allow".into(), "ok".into()), ("hold".into(), "no".into())],
        }
    }

    #[test]
    fn decisions_url_derivation() {
        assert_eq!(
            decision_model_decisions_url("https://openrouter.ai/api/v1"),
            "https://openrouter.ai/api/alpha/decisions"
        );
        assert_eq!(
            decision_model_decisions_url("https://openrouter.ai/api/v1/"),
            "https://openrouter.ai/api/alpha/decisions"
        );
        assert_eq!(
            decision_model_decisions_url("https://api.typesafe.ai/api"),
            "https://api.typesafe.ai/api/alpha/decisions"
        );
        assert_eq!(
            decision_model_decisions_url("https://api.typesafe.ai/v1"),
            "https://api.typesafe.ai/api/alpha/decisions"
        );
    }

    #[test]
    fn question_contract_errors() {
        assert_eq!(
            questions_error(&[]).unwrap(),
            "jev: at least one question is required"
        );
        let one = vec![(
            "v".to_string(),
            DecisionModelQuestion::Choice {
                instructions: "".into(),
                criteria: vec![("a".into(), "".into())],
            },
        )];
        assert_eq!(
            questions_error(&one).unwrap(),
            "jev: choice question 'v' needs at least 2 options (has 1)"
        );
        let mut many = Vec::new();
        for i in 0..256 {
            many.push((format!("c{i}"), "".into()));
        }
        let q = vec![(
            "v".to_string(),
            DecisionModelQuestion::Choice {
                instructions: "".into(),
                criteria: many,
            },
        )];
        assert_eq!(
            questions_error(&q).unwrap(),
            "jev: choice question 'v' has 256 choices (max 255)"
        );
        let empty_score = vec![(
            "s".to_string(),
            DecisionModelQuestion::Score {
                instructions: "".into(),
                criteria: vec![],
            },
        )];
        assert_eq!(
            questions_error(&empty_score).unwrap(),
            "jev: score question 's' has no levels"
        );
        let big = vec![(
            "s".to_string(),
            DecisionModelQuestion::Score {
                instructions: "".into(),
                criteria: (0..11).map(|i| i.to_string()).collect(),
            },
        )];
        assert_eq!(
            questions_error(&big).unwrap(),
            "jev: score question 's' has 11 levels (max 10)"
        );
        assert!(questions_error(&[("s".into(), score_q())]).is_none());
    }

    #[test]
    fn parse_choice_and_score_answers() {
        let raw = json!({
            "type": "choice",
            "choice": "hold",
            "probabilities": { "allow": 0.1, "hold": 0.9 },
            "confidence": 0.9,
        });
        let a = parse_answer(&choice_q(), Some(&raw)).unwrap();
        assert_eq!(
            a,
            DecisionModelAnswer::Choice {
                choice: "hold".into(),
                probabilities: vec![("allow".into(), 0.1), ("hold".into(), 0.9)],
                confidence: 0.9,
            }
        );
        // A choice outside the criteria keys is malformed.
        let bad = json!({ "type": "choice", "choice": "maybe", "confidence": 1 });
        assert!(parse_answer(&choice_q(), Some(&bad)).is_none());
        // Wrong type / non-object.
        assert!(parse_answer(
            &choice_q(),
            Some(&json!({ "type": "score", "choice": "hold" }))
        )
        .is_none());
        assert!(parse_answer(&choice_q(), Some(&json!("hold"))).is_none());
        assert!(parse_answer(&choice_q(), None).is_none());

        let raw = json!({
            "type": "score",
            "score": 1.5,
            "legend": { "0": "low" },
            "probabilities": { "0": 0.2, "1": 0.3, "2": 0.5 },
            "confidence": "0.75",
        });
        match parse_answer(&score_q(), Some(&raw)).unwrap() {
            DecisionModelAnswer::Score {
                score,
                legend,
                probabilities,
                confidence,
            } => {
                assert_eq!(score, 1.5);
                assert_eq!(legend.get("0"), Some(&json!("low")));
                assert_eq!(probabilities.len(), 3);
                assert_eq!(confidence, 0.75);
            }
            other => panic!("expected score, got {other:?}"),
        }
        // null / string / out-of-range scores are rejected, never read as 0.
        for bad in [
            json!({ "type": "score", "score": null }),
            json!({ "type": "score", "score": "" }),
            json!({ "type": "score", "score": "1" }),
            json!({ "type": "score", "score": -0.1 }),
            json!({ "type": "score", "score": 2.01 }),
            json!({ "type": "choice", "score": 1 }),
        ] {
            assert!(
                parse_answer(&score_q(), Some(&bad)).is_none(),
                "accepted {bad}"
            );
        }
        // Missing confidence -> 0; non-object legend -> {}.
        let raw = json!({ "type": "score", "score": 1, "legend": [1, 2] });
        match parse_answer(&score_q(), Some(&raw)).unwrap() {
            DecisionModelAnswer::Score {
                legend, confidence, ..
            } => {
                assert!(legend.is_empty());
                assert_eq!(confidence, 0.0);
            }
            _ => unreachable!(),
        }
    }

    fn decide(
        fetch: &DecisionModelFetch<'_>,
        retry: bool,
        timeout_ms: u64,
        signal: Option<&AbortSignal>,
    ) -> DecisionModelDecision {
        let qs = vec![("s".to_string(), score_q())];
        decision_model_decide(&DecisionRequest {
            base_url: "https://openrouter.ai/api/v1",
            api_key: "k",
            model: "typesafe/jev-1.13",
            instructions: "frame",
            state: "payload",
            questions: qs,
            timeout_ms,
            signal,
            retry_network_error_once: retry,
            fetch: Some(fetch),
        })
    }

    #[test]
    fn request_shape_and_ok_answer() {
        let seen: Mutex<Option<DecisionFetchRequest>> = Mutex::new(None);
        let fetch = |req: &DecisionFetchRequest, _: Option<&AbortSignal>| {
            *seen.lock().unwrap() = Some(req.clone());
            Ok(response(
                200,
                json!({
                    "answers": {
                        "s": { "type": "score", "score": 1.0, "probabilities": {}, "confidence": 0.5 }
                    }
                }),
            ))
        };
        let out = decide(&fetch, true, 4000, None);
        match out {
            DecisionModelDecision::Ok { answers, .. } => {
                assert_eq!(answers.len(), 1);
                assert_eq!(answers[0].0, "s");
            }
            other => panic!("expected ok, got {other:?}"),
        }
        let req = seen.lock().unwrap().take().unwrap();
        assert_eq!(req.url, "https://openrouter.ai/api/alpha/decisions");
        assert_eq!(
            req.headers,
            vec![
                ("content-type".to_string(), "application/json".to_string()),
                ("authorization".to_string(), "Bearer k".to_string()),
            ]
        );
        let body: Value = serde_json::from_str(&req.body).unwrap();
        assert_eq!(body["model"], "typesafe/jev-1.13");
        assert_eq!(body["instructions"], "frame");
        assert_eq!(body["state"], "payload");
        assert_eq!(body["questions"]["s"]["type"], "score");
        assert_eq!(
            body["questions"]["s"]["criteria"],
            json!(["low", "mid", "high"])
        );
        assert!(req.timeout_ms <= 4000);
    }

    #[test]
    fn retries_a_network_error_once_inside_the_same_deadline() {
        let calls = Mutex::new(0u32);
        let fetch = |_: &DecisionFetchRequest, _: Option<&AbortSignal>| {
            let mut c = calls.lock().unwrap();
            *c += 1;
            if *c == 1 {
                Err(FetchError::Network("dns".into()))
            } else {
                Ok(response(
                    200,
                    json!({ "answers": { "s": { "type": "score", "score": 0 } } }),
                ))
            }
        };
        let out = decide(&fetch, true, 4000, None);
        assert!(matches!(out, DecisionModelDecision::Ok { .. }));
        assert_eq!(*calls.lock().unwrap(), 2);

        // Retry off: one attempt only.
        *calls.lock().unwrap() = 0;
        let out = decide(&fetch, false, 4000, None);
        match out {
            DecisionModelDecision::Err { error, .. } => {
                assert_eq!(error, "jev request failed: dns")
            }
            other => panic!("expected err, got {other:?}"),
        }
        assert_eq!(*calls.lock().unwrap(), 1);
    }

    #[test]
    fn timeouts_and_aborts_are_never_retried() {
        let calls = Mutex::new(0u32);
        let timeout = |_: &DecisionFetchRequest, _: Option<&AbortSignal>| {
            *calls.lock().unwrap() += 1;
            Err(FetchError::Timeout)
        };
        match decide(&timeout, true, 4000, None) {
            DecisionModelDecision::Err { error, .. } => {
                assert_eq!(error, "jev timeout after 4000ms")
            }
            other => panic!("expected err, got {other:?}"),
        }
        assert_eq!(*calls.lock().unwrap(), 1);

        *calls.lock().unwrap() = 0;
        let net = |_: &DecisionFetchRequest, _: Option<&AbortSignal>| {
            *calls.lock().unwrap() += 1;
            Err(FetchError::Network("reset".into()))
        };
        let signal = AbortSignal::new();
        signal.abort();
        match decide(&net, true, 4000, Some(&signal)) {
            DecisionModelDecision::Err { error, .. } => {
                assert_eq!(error, "jev timeout after 4000ms")
            }
            other => panic!("expected err, got {other:?}"),
        }
        assert_eq!(*calls.lock().unwrap(), 0);
    }

    #[test]
    fn http_and_body_errors() {
        let html = |_: &DecisionFetchRequest, _: Option<&AbortSignal>| {
            Ok(DecisionFetchResponse {
                status: 403,
                text: "<!DOCTYPE html><html><body>blocked</body></html>".into(),
            })
        };
        match decide(&html, true, 4000, None) {
            DecisionModelDecision::Err { error, .. } => assert_eq!(
                error,
                "jev http 403: blocked by the provider's web firewall (HTML error page) — \
                 the request content likely matched an attack signature"
            ),
            other => panic!("expected err, got {other:?}"),
        }
        let plain = |_: &DecisionFetchRequest, _: Option<&AbortSignal>| {
            Ok(DecisionFetchResponse {
                status: 500,
                text: "  boom\n\n  now ".into(),
            })
        };
        match decide(&plain, true, 4000, None) {
            DecisionModelDecision::Err { error, .. } => {
                assert_eq!(error, "jev http 500: boom now")
            }
            other => panic!("expected err, got {other:?}"),
        }
        let empty = |_: &DecisionFetchRequest, _: Option<&AbortSignal>| {
            Ok(DecisionFetchResponse {
                status: 502,
                text: "   ".into(),
            })
        };
        match decide(&empty, true, 4000, None) {
            DecisionModelDecision::Err { error, .. } => assert_eq!(error, "jev http 502"),
            other => panic!("expected err, got {other:?}"),
        }
        let nonjson = |_: &DecisionFetchRequest, _: Option<&AbortSignal>| {
            Ok(DecisionFetchResponse {
                status: 200,
                text: "not json".into(),
            })
        };
        match decide(&nonjson, true, 4000, None) {
            DecisionModelDecision::Err { error, .. } => assert_eq!(error, "jev returned non-JSON"),
            other => panic!("expected err, got {other:?}"),
        }
        let envelope = |_: &DecisionFetchRequest, _: Option<&AbortSignal>| {
            Ok(response(
                200,
                json!({ "error": { "message": "bad model" } }),
            ))
        };
        match decide(&envelope, true, 4000, None) {
            DecisionModelDecision::Err { error, .. } => assert_eq!(error, "jev error: bad model"),
            other => panic!("expected err, got {other:?}"),
        }
        let no_answers = |_: &DecisionFetchRequest, _: Option<&AbortSignal>| {
            Ok(response(200, json!({ "usage": {} })))
        };
        match decide(&no_answers, true, 4000, None) {
            DecisionModelDecision::Err { error, .. } => {
                assert_eq!(error, "jev returned no answers")
            }
            other => panic!("expected err, got {other:?}"),
        }
    }

    #[test]
    fn missing_or_malformed_answer_names_the_question() {
        let missing = |_: &DecisionFetchRequest, _: Option<&AbortSignal>| {
            Ok(response(200, json!({ "answers": {} })))
        };
        match decide(&missing, true, 4000, None) {
            DecisionModelDecision::Err { error, .. } => {
                assert_eq!(error, "jev answer for 's' was missing or malformed")
            }
            other => panic!("expected err, got {other:?}"),
        }
    }

    #[test]
    fn contract_error_short_circuits_before_fetch() {
        let called = Mutex::new(false);
        let fetch = |_: &DecisionFetchRequest, _: Option<&AbortSignal>| {
            *called.lock().unwrap() = true;
            Err(FetchError::Network("never".into()))
        };
        let out = decision_model_decide(&DecisionRequest {
            base_url: "https://openrouter.ai/api/v1",
            api_key: "k",
            model: "m",
            instructions: "i",
            state: "s",
            questions: vec![],
            timeout_ms: 4000,
            signal: None,
            retry_network_error_once: true,
            fetch: Some(&fetch),
        });
        match out {
            DecisionModelDecision::Err { error, latency_ms } => {
                assert_eq!(error, "jev: at least one question is required");
                assert!(latency_ms >= 0);
            }
            other => panic!("expected err, got {other:?}"),
        }
        assert!(!*called.lock().unwrap());
    }
}
