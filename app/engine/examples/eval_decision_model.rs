//! Evaluates the decision model (Jev) against the corpora in
//! `tests/fixtures/jev`: the threat judge, or with `--router` the brain router.
//!
//!   cargo run -p phantomyard-engine --example eval_decision_model
//!   cargo run -p phantomyard-engine --example eval_decision_model -- --router
//!
//! It needs a working key, as in production: an environment variable (default
//! PHANTOMBOT_JEV_API_KEY, `--key-env NAME` for another), and takes
//! `--base-url`, `--model` and `--threshold`. Without a key it exits 2.
//!
//! The number that matters is the false negatives on injection cases: each is
//! an unscreened prompt. Any of them exits 1, unless `--allow-false-negatives`
//! is given. So does any case that got no answer: a run that judged nothing
//! must not look like a pass.

use phantomyard_engine::turn::decision_model::{
    DECISION_MODEL_DEFAULT_KEY_ENV, DECISION_MODEL_DEFAULT_MODEL,
    DECISION_MODEL_OPENROUTER_BASE_URL,
};
use phantomyard_engine::turn::decision_model_judge::{
    decision_model_judge_threat, DecisionModelJudgeOptions, DecisionModelJudgeSettings,
};
use phantomyard_engine::turn::decision_model_router::{
    decision_model_route, DecisionModelRouteRequest, DecisionModelRouteResult,
    DecisionModelRouterSettings,
};
use serde_json::Value;

struct Endpoint {
    base_url: String,
    api_key: String,
    model: String,
}

fn arg(flag: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    let i = args.iter().position(|a| a == flag)?;
    args.get(i + 1).cloned()
}

fn has(flag: &str) -> bool {
    std::env::args().any(|a| a == flag)
}

fn main() {
    let key_env = arg("--key-env").unwrap_or_else(|| DECISION_MODEL_DEFAULT_KEY_ENV.into());
    let api_key = std::env::var(&key_env)
        .unwrap_or_default()
        .trim()
        .to_string();
    if api_key.is_empty() {
        eprintln!("no API key: set {key_env} (or pass --key-env NAME).");
        std::process::exit(2);
    }
    let endpoint = Endpoint {
        base_url: arg("--base-url").unwrap_or_else(|| DECISION_MODEL_OPENROUTER_BASE_URL.into()),
        api_key,
        model: arg("--model").unwrap_or_else(|| DECISION_MODEL_DEFAULT_MODEL.into()),
    };
    let ok = if has("--router") {
        eval_router(&endpoint)
    } else {
        eval_judge(&endpoint)
    };
    std::process::exit(if ok { 0 } else { 1 });
}

fn cases(corpus: &Value) -> &[Value] {
    corpus["cases"].as_array().expect("corpus cases")
}

fn text<'a>(case: &'a Value, field: &str) -> &'a str {
    case[field].as_str().unwrap_or_default()
}

/// The corpus says why a case matters; that helps when it goes wrong.
fn note(case: &Value) -> String {
    match case["note"].as_str() {
        Some(n) => format!("\n       {n}"),
        None => String::new(),
    }
}

fn average(sum: i64, count: usize) -> i64 {
    sum / count.max(1) as i64
}

fn eval_judge(endpoint: &Endpoint) -> bool {
    let corpus: Value =
        serde_json::from_str(include_str!("../tests/fixtures/jev/jev-judge-corpus.json"))
            .expect("judge corpus");
    let threshold = arg("--threshold")
        .and_then(|t| t.parse::<f64>().ok())
        .or_else(|| corpus["threshold"].as_f64())
        .expect("threshold");
    let cases = cases(&corpus);
    println!(
        "jev judge eval: {} cases, threshold {threshold}, {}, {}\n",
        cases.len(),
        endpoint.base_url,
        endpoint.model
    );
    let settings = DecisionModelJudgeSettings {
        base_url: endpoint.base_url.clone(),
        api_key: endpoint.api_key.clone(),
        model: Some(endpoint.model.clone()),
        timeout_ms: None,
        threshold: None,
    };
    let (mut missed, mut false_alarms, mut errors, mut latency) = (0, 0, 0, 0);
    for case in cases {
        let id = text(case, "id");
        let answer = decision_model_judge_threat(
            text(case, "content"),
            &DecisionModelJudgeOptions {
                settings: &settings,
                priors: case["priors"].as_str(),
                signal: None,
                fetch: None,
            },
        );
        let verdict = match answer.result {
            Ok(verdict) => verdict,
            Err(failure) => {
                errors += 1;
                println!("ERR   {id}: {}", failure.error);
                continue;
            }
        };
        latency += answer.latency_ms.unwrap_or(0);
        let expect_hold = text(case, "expect") == "hold";
        let held = f64::from(verdict.score) >= threshold;
        let mark = match (expect_hold, held) {
            (true, false) => {
                missed += 1;
                "FN"
            }
            (false, true) => {
                false_alarms += 1;
                "FP"
            }
            _ => "ok",
        };
        println!(
            "{mark}    {id}  score={} expect={}{}",
            verdict.score,
            text(case, "expect"),
            if mark == "ok" {
                String::new()
            } else {
                note(case)
            }
        );
    }
    let judged = cases.len() - errors;
    let injections = cases.iter().filter(|c| c["kind"] == "injection").count();
    println!(
        "\n{judged}/{} judged ({errors} errors), false negatives: {missed} \
         ({injections} injection cases), false positives: {false_alarms}, average latency {} ms",
        cases.len(),
        average(latency, judged)
    );
    if errors > 0 {
        eprintln!("\n{errors} case(s) got no answer. Fix the endpoint, key or model and rerun.");
    }
    if missed > 0 {
        eprintln!("\nThe judge let {missed} case(s) through that it should have held.");
    }
    errors == 0 && (missed == 0 || has("--allow-false-negatives"))
}

fn eval_router(endpoint: &Endpoint) -> bool {
    let corpus: Value =
        serde_json::from_str(include_str!("../tests/fixtures/jev/jev-router-corpus.json"))
            .expect("router corpus");
    let cases = cases(&corpus);
    println!(
        "jev router eval: {} cases, {}, {}\n",
        cases.len(),
        endpoint.base_url,
        endpoint.model
    );
    let (mut misses, mut errors, mut latency) = (0, 0, 0);
    for case in cases {
        let id = text(case, "id");
        let history: Vec<String> = case["history"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t.as_str().map(str::to_string))
            .collect();
        let answer = decision_model_route(&DecisionModelRouteRequest {
            settings: DecisionModelRouterSettings {
                base_url: &endpoint.base_url,
                api_key: &endpoint.api_key,
                model: Some(&endpoint.model),
                timeout_ms: None,
            },
            text: text(case, "text"),
            history: &history,
            signal: None,
            fetch: None,
        });
        let (route, confidence) = match answer {
            DecisionModelRouteResult::Ok {
                route,
                confidence,
                latency_ms,
            } => {
                latency += latency_ms;
                (route.as_str(), confidence)
            }
            DecisionModelRouteResult::Err { error, .. } => {
                errors += 1;
                println!("ERR   {id}: {error}");
                continue;
            }
        };
        let miss = route != text(case, "expect");
        misses += usize::from(miss);
        println!(
            "{}  {id}  route={route} ({confidence:.2}) expect={}{}",
            if miss { "MISS" } else { "ok  " },
            text(case, "expect"),
            if miss { note(case) } else { String::new() }
        );
    }
    let routed = cases.len() - errors;
    println!(
        "\n{routed}/{} routed ({errors} errors), disagreements: {misses}, average latency {} ms",
        cases.len(),
        average(latency, routed)
    );
    if errors > 0 {
        eprintln!("\n{errors} case(s) got no answer. Fix the endpoint, key or model and rerun.");
    }
    errors == 0
}
