//! The `native` half of the Pi harness (src/harnesses/pi.ts): which model a
//! turn runs on, the key it carries, and the retries of a swapped turn. The
//! turn itself runs in `phantombot __native` ([`crate::native`]).
//!
//! What TypeScript did only for the embedded pi is gone with it: the key
//! reaches the child under one name instead of the provider's own, so there is
//! no stored login to strip and no `models.json` to write.

use std::collections::BTreeMap;
use std::collections::VecDeque;

use serde_json::json;

use super::pi::{PiHarness, ENV_PBOT_TOOLS, ENV_PI_API_KEY};
use crate::config::pi_custom_provider::custom_provider_allows_keyless;
use crate::config::pi_routing::{ENV_PHANTOMBOT_TMP_DIR, ENV_PI_KEY_ENV, ENV_PI_PROVIDER};
use crate::config::PiRouting;
use crate::js;
use crate::log;
use crate::native::cli::Request;
use crate::native::provider::{default_model, DEFAULT_PROVIDER};
use crate::persona::prompt::adapt_request_for_pbot_tools;
use crate::turn::alert::{classify_failure, HarnessFailureCause};
use crate::turn::argv_files::create_harness_temp_dir;
use crate::turn::coder_swap::{
    get_coder_swap_override, resolve_swap_model, CoderSwapMode, ConversationTurn, ResolveSwapInput,
    SwapDecision, TurnRole, CODER_SWAP_MAX_ATTEMPTS,
};
use crate::turn::decision_model::DecisionModelFetch;
use crate::turn::decision_model_router::{
    route_turn_through_decision_model, DecisionModelRoute, DecisionModelRouteResult,
    TurnRouteRequest,
};
use crate::turn::env::{self, ENV_SECURITY_SESSION};
use crate::turn::fallback::describe_invoke_throw;
use crate::turn::harness::{
    refused, AbortSignal, ChunkStream, Harness, HarnessChunk, HarnessError, HarnessRequest,
    HistoryRole, ToolsMode,
};
use crate::turn::killer::is_hard_cap_error;
use crate::turn::native_agent_dir::native_agent_env;
use crate::vault::spawn_env::harness_spawn_env;

fn text(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|v| !v.trim().is_empty())
}

pub(super) fn invoke(harness: &PiHarness, req: HarnessRequest) -> ChunkStream {
    let id = harness.id().to_string();
    start(harness, req, None).unwrap_or_else(|why| refused(describe_invoke_throw(&id, &why)))
}

fn start(
    harness: &PiHarness,
    mut req: HarnessRequest,
    fetch: Option<&DecisionModelFetch<'_>>,
) -> Result<ChunkStream, String> {
    let config = &harness.config;
    let id = harness.id().to_string();
    let pbot_tools = harness.pbot_tools_for(&req);
    (req.system_prompt, req.turn_context) =
        adapt_request_for_pbot_tools(&req.system_prompt, req.turn_context.as_deref(), pbot_tools);
    let spawn = harness_spawn_env(req.persona.as_deref())?;

    let routing = config.routing.clone().unwrap_or_default();
    let secret = config.api_key_env.as_deref().unwrap_or(ENV_PI_API_KEY);
    // "Use Pi's own config" also withholds the key: it may be another
    // persona's.
    let key = (routing.use_local_config != Some(true))
        .then(|| spawn.all.get(secret).map(|k| k.trim().to_string()))
        .flatten()
        .filter(|k| !k.is_empty());
    // A key without a provider belongs to the default one, as with pi.
    let provider = text(&routing.provider)
        .or(key.is_some().then_some(DEFAULT_PROVIDER))
        .map(str::to_string)
        .ok_or_else(|| {
            format!(
                "{id}: no provider configured. Choose one with 'phantombot harness' \
                 (or Configure → Brain)."
            )
        })?;
    if key.is_none() && !custom_provider_allows_keyless(Some(&provider)) {
        return Err(format!(
            "{id}: no API key found for provider '{provider}'. Save your {provider} API key once \
             with 'phantombot doctor --fix' (or Configure → Brain) and it is stored for every \
             native brain (secret {secret})."
        ));
    }
    let primary = text(&routing.primary_model)
        .or_else(|| default_model(&provider))
        .ok_or_else(|| {
            format!(
                "{id}: no model configured for provider '{provider}'. Choose one with \
                 'phantombot harness' (or Configure → Brain)."
            )
        })?
        .to_string();
    let decision = choose(harness, &req, &spawn.all, fetch);
    let swapped = decision.as_ref().is_some_and(|d| d.swapped);
    let model = decision
        .and_then(|d| d.model)
        .unwrap_or_else(|| primary.clone());

    let mut child_env = env::turn_env(&spawn.for_agent(req.persona.as_deref())?, &req);
    let mut set = |name: &str, value: Option<String>| match value {
        Some(value) => drop(child_env.insert(name.to_string(), value)),
        None => drop(child_env.remove(name)),
    };
    set(ENV_PBOT_TOOLS, pbot_tools.then(|| "1".into()));
    set(ENV_PI_API_KEY, key);
    set(ENV_PI_PROVIDER, Some(provider.clone()));
    set(ENV_PI_KEY_ENV, None);
    set(
        ENV_SECURITY_SESSION,
        req.security_session.as_ref().map(ToString::to_string),
    );
    if let Some(dir) = &req.tmp_base_dir {
        set(ENV_PHANTOMBOT_TMP_DIR, Some(dir.to_string_lossy().into()));
    }
    child_env.extend(native_agent_env(
        &crate::paths::xdg_data_home(),
        req.persona.as_deref(),
        None,
    ));

    let payload = super::pi::render_payload(&req);
    let payload_bytes = req.system_prompt.len() + payload.len();
    let temp = create_harness_temp_dir(req.tmp_base_dir.as_deref())
        .map_err(|e| format!("could not create temp dir: {e}"))?;
    let spill = |name: &str, body: &str| {
        temp.file(name, body)
            .map_err(|e| format!("could not spill {name}: {e}"))
    };
    let request = Request {
        provider,
        model: String::new(),
        base_url: routing.base_url.clone(),
        image_model: text(&routing.image_model).map(|m| js::trim(m).to_string()),
        no_tools: matches!(req.tools_mode, Some(ToolsMode::None)),
        system_file: spill("system-prompt.md", &req.system_prompt)?,
        prompt_file: spill("payload.md", &payload)?,
    };
    let command = config
        .command
        .clone()
        .unwrap_or_else(crate::sandbox::runner::self_command);
    // A sandboxed turn starts from a runtime-owned directory.
    let cwd = if req.security_session.is_some() {
        Some(super::pi::neutral_dir())
    } else {
        req.working_dir.clone()
    };
    let replay = config.reasoning_replay;
    let (signal, persona, conversation) = (
        req.signal.clone(),
        req.persona.clone(),
        req.conversation.clone(),
    );
    let harness_id = id.clone();
    let run: Attempt = Box::new(move |model| {
        // The files live as long as the attempts can be made.
        let _ = &temp;
        let request = Request {
            model: model.to_string(),
            ..request.clone()
        };
        let mut argv = command.clone();
        argv.extend(request.to_args());
        super::pi::run(super::pi::Run {
            argv,
            cwd: cwd.clone(),
            env: &child_env,
            req: req.clone(),
            harness_id: harness_id.clone(),
            payload_bytes,
            replay,
        })
    });
    if !swapped {
        let only = run(&model);
        return Ok(Box::new(Only { only, _run: run }));
    }
    Ok(Box::new(Ladder {
        run,
        coding: model,
        primary,
        attempt: 0,
        current: None,
        on_primary: false,
        produced: false,
        whitespace: String::new(),
        completion: None,
        ready: VecDeque::new(),
        over: false,
        signal,
        who: [persona, conversation],
    }))
}

/// Which model this turn runs on; `None` when there is no other brain to swap
/// to.
fn choose(
    harness: &PiHarness,
    req: &HarnessRequest,
    env: &BTreeMap<String, String>,
    fetch: Option<&DecisionModelFetch<'_>>,
) -> Option<SwapDecision> {
    let PiRouting {
        primary_model: primary,
        coding_model: coding,
        ..
    } = harness.config.routing.as_ref()?;
    if matches!(req.tools_mode, Some(ToolsMode::None))
        || text(coding).is_none()
        || coding == primary
    {
        return None;
    }
    let override_mode: Option<CoderSwapMode> = match (&req.persona, &req.conversation) {
        (Some(p), Some(c)) => get_coder_swap_override(p, c, None, None).ok().flatten(),
        _ => None,
    };
    let score = || {
        let history: Vec<ConversationTurn> = req
            .history
            .iter()
            .map(|t| ConversationTurn {
                role: match t.role {
                    HistoryRole::User => TurnRole::User,
                    HistoryRole::Assistant => TurnRole::Assistant,
                },
                text: t.text.clone(),
            })
            .collect();
        resolve_swap_model(&ResolveSwapInput {
            text: &req.user_message,
            override_mode,
            primary_model: primary.as_deref(),
            coding_model: coding.as_deref(),
            threshold: None,
            history: Some(&history),
            context: None,
        })
    };
    let decision = match (&harness.config.decision_model_router, override_mode) {
        (Some(router), None) => {
            let history: Vec<String> = req
                .history
                .iter()
                .filter(|t| t.role == HistoryRole::User)
                .map(|t| t.text.clone())
                .collect();
            match route_turn_through_decision_model(&TurnRouteRequest {
                base_url: &router.base_url,
                model: &router.model,
                timeout_ms: router.timeout_ms,
                personas_dir: &router.personas_dir,
                persona: req.persona.as_deref(),
                api_key: env.get(&router.key_env).map(String::as_str),
                key_env: &router.key_env,
                text: &req.user_message,
                history: &history,
                now_ms: js::now_ms(),
                signal: None,
                fetch,
            }) {
                DecisionModelRouteResult::Ok {
                    route, confidence, ..
                } => {
                    let swapped = route == DecisionModelRoute::Coder;
                    SwapDecision {
                        model: if swapped { coding } else { primary }.clone(),
                        swapped,
                        reason: format!(
                            "jev:{}@{confidence:.2}",
                            if swapped { "coder" } else { "primary" }
                        ),
                        score: 0,
                    }
                }
                DecisionModelRouteResult::Err { error, .. } => {
                    log::warn(
                        &format!(
                            "pi.invoke jev-router unavailable, using the keyword scorer: {error}"
                        ),
                        &[],
                    );
                    score()
                }
            }
        }
        _ => score(),
    };
    if decision.swapped {
        log::info(
            "pi.invoke coder-swap active",
            &[
                ("persona", json!(req.persona)),
                ("conversation", json!(req.conversation)),
                ("model", json!(decision.model)),
                ("reason", json!(decision.reason)),
            ],
        );
    }
    Some(decision)
}

/// Runs one attempt on the given model. Owns the turn's temp files.
type Attempt = Box<dyn Fn(&str) -> ChunkStream + Send>;

struct Only {
    only: ChunkStream,
    _run: Attempt,
}

impl Iterator for Only {
    type Item = HarnessChunk;

    fn next(&mut self) -> Option<HarnessChunk> {
        self.only.next()
    }
}

/// A swapped turn: up to [`CODER_SWAP_MAX_ATTEMPTS`] on the coding model, then
/// one on the primary. Only an attempt that produced nothing is repeated: a
/// tool that ran, or text on screen, must not come twice. A rate limit, a hard
/// cap and a stop are final too.
struct Ladder {
    run: Attempt,
    coding: String,
    primary: String,
    attempt: u32,
    current: Option<ChunkStream>,
    on_primary: bool,
    produced: bool,
    /// Leading blank text, held back until something real follows.
    whitespace: String,
    completion: Option<HarnessChunk>,
    ready: VecDeque<HarnessChunk>,
    over: bool,
    signal: Option<AbortSignal>,
    who: [Option<String>; 2],
}

impl Ladder {
    fn stopped(&self) -> bool {
        self.signal.as_ref().is_some_and(AbortSignal::is_aborted)
    }

    fn retry(&self, failure: &HarnessError) -> bool {
        let tail = failure.stderr_tail.join("\n");
        failure.recoverable
            && !failure.terminal
            && !self.produced
            && !is_hard_cap_error(&failure.error)
            && !self.stopped()
            && classify_failure(&failure.error, failure.http_status, Some(&tail))
                != HarnessFailureCause::RateLimit
    }

    fn finish(&mut self, chunk: HarnessChunk) {
        self.current = None;
        self.over = true;
        self.ready.push_back(chunk);
    }

    fn failed(&mut self, failure: HarnessError) {
        self.current = None;
        if !self.retry(&failure) {
            return self.finish(HarnessChunk::Error(failure));
        }
        let mut fields = vec![
            ("persona", json!(self.who[0])),
            ("conversation", json!(self.who[1])),
            ("model", json!(self.coding)),
            ("error", json!(failure.error)),
        ];
        if self.attempt < CODER_SWAP_MAX_ATTEMPTS {
            fields.push(("attempt", json!(self.attempt)));
            fields.push(("of", json!(CODER_SWAP_MAX_ATTEMPTS)));
            log::warn("pi.invoke coder-swap attempt failed — retrying", &fields);
        } else {
            fields.push(("fallbackModel", json!(self.primary)));
            log::warn(
                "pi.invoke coder-swap exhausted — falling back to primary",
                &fields,
            );
            self.on_primary = true;
        }
    }

    fn take(&mut self, chunk: Option<HarnessChunk>) {
        match chunk {
            Some(HarnessChunk::Error(failure)) => self.failed(failure),
            Some(done @ HarnessChunk::Done { .. }) => self.completion = Some(done),
            Some(HarnessChunk::Text(t)) if !self.produced && js::trim(&t).is_empty() => {
                self.whitespace.push_str(&t);
            }
            Some(chunk) => {
                if matches!(chunk, HarnessChunk::Text(_) | HarnessChunk::Progress { .. }) {
                    self.produced = true;
                    let held = std::mem::take(&mut self.whitespace);
                    if !held.is_empty() {
                        self.ready.push_back(HarnessChunk::Text(held));
                    }
                }
                self.ready.push_back(chunk);
            }
            None => match self.completion.take() {
                // Cancelled, or stopped without completing.
                None => self.over = true,
                Some(done) => {
                    let answered = matches!(&done, HarnessChunk::Done { final_text, .. }
                        if !js::trim(final_text).is_empty());
                    if self.produced || answered {
                        self.finish(done);
                    } else {
                        self.failed(HarnessError {
                            error:
                                "pi coder-swap completed without assistant text or tool execution"
                                    .into(),
                            recoverable: true,
                            ..Default::default()
                        });
                    }
                }
            },
        }
    }
}

impl Iterator for Ladder {
    type Item = HarnessChunk;

    fn next(&mut self) -> Option<HarnessChunk> {
        loop {
            if let Some(chunk) = self.ready.pop_front() {
                return Some(chunk);
            }
            if self.over {
                return None;
            }
            if let Some(current) = &mut self.current {
                let chunk = current.next();
                if self.on_primary {
                    return chunk;
                }
                self.take(chunk);
                continue;
            }
            if self.stopped() {
                self.over = true;
                return None;
            }
            self.whitespace.clear();
            self.completion = None;
            let model = if self.on_primary {
                &self.primary
            } else {
                self.attempt += 1;
                &self.coding
            };
            self.current = Some((self.run)(model));
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::engine_scope::{run_in_engine_scope, EngineScope};
    use crate::turn::chain::DecisionModelRouter;
    use crate::turn::pi::{PiHarnessConfig, PiMode};

    const ANSWER: &str = r#"echo '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"'$model'"}}'; echo '{"type":"turn_end"}'"#;

    struct Fixture {
        dir: tempfile::TempDir,
        harness: PiHarness,
        req: HarnessRequest,
    }

    /// A persona `kai` with a vault, and a brain that is a shell script. The
    /// script finds its model in `$model` and its arguments and environment
    /// in the files `args` and `env`.
    fn fixture(script: &str) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let persona = dir.path().join("data/phantombot/personas/kai");
        std::fs::create_dir_all(&persona).unwrap();
        let vault = crate::vault::resolve::open_or_create(&persona).unwrap();
        vault.set(ENV_PI_API_KEY, " sk-vault ").unwrap();
        vault.set("GITHUB_PAT", "ghp").unwrap();
        let at = dir.path().display();
        let script = format!(
            "for a in \"$@\"; do [ \"$last\" = --model ] && model=$a; \
             [ \"$last\" = --prompt ] && cp \"$a\" {at}/prompt; last=$a; done\n\
             echo \"$model\" >> {at}/models\nprintf '%s\\n' \"$@\" > {at}/args\nenv > {at}/env\n\
             pwd > {at}/cwd\n{script}\n"
        );
        let harness = PiHarness::new(PiHarnessConfig {
            mode: Some(PiMode::Native),
            command: Some(vec!["/bin/sh".into(), "-c".into(), script, "sh".into()]),
            routing: Some(PiRouting {
                provider: Some("openrouter".into()),
                primary_model: Some("main".into()),
                coding_model: Some("coder".into()),
                image_model: Some("eyes".into()),
                ..Default::default()
            }),
            ..Default::default()
        });
        let req = HarnessRequest {
            system_prompt: "You are Kai.".into(),
            user_message: "hello".into(),
            persona: Some("kai".into()),
            conversation: Some("c1".into()),
            working_dir: Some(dir.path().to_path_buf()),
            tmp_base_dir: Some(dir.path().join("tmp")),
            idle_timeout_ms: 20_000,
            ..Default::default()
        };
        Fixture { dir, harness, req }
    }

    impl Fixture {
        fn routing(&mut self) -> &mut PiRouting {
            self.harness.config.routing.as_mut().unwrap()
        }

        fn turn_with(&self, fetch: Option<&DecisionModelFetch<'_>>) -> Vec<HarnessChunk> {
            let at = |d: &str| self.dir.path().join(d).display().to_string();
            let scope = EngineScope {
                config_home: at("config"),
                data_home: at("data"),
                state_home: at("state"),
                ..Default::default()
            };
            run_in_engine_scope(scope, || {
                match start(&self.harness, self.req.clone(), fetch) {
                    Ok(chunks) => chunks.collect(),
                    Err(why) => refused(why).collect(),
                }
            })
        }

        fn turn(&self) -> Vec<HarnessChunk> {
            self.turn_with(None)
        }

        fn file(&self, name: &str) -> String {
            std::fs::read_to_string(self.dir.path().join(name)).unwrap_or_default()
        }
    }

    fn answer(chunks: &[HarnessChunk]) -> &str {
        match chunks.last() {
            Some(HarnessChunk::Done { final_text, .. }) => final_text,
            other => panic!("not a finished turn: {other:?}"),
        }
    }

    fn error(chunks: &[HarnessChunk]) -> &HarnessError {
        match chunks.last() {
            Some(HarnessChunk::Error(e)) => e,
            other => panic!("not a failed turn: {other:?}"),
        }
    }

    #[test]
    fn a_turn_carries_the_vaults_key_by_environment_only() {
        let f = fixture(ANSWER);
        assert_eq!(answer(&f.turn()), "main");
        let args: Vec<String> = f.file("args").lines().map(str::to_string).collect();
        assert_eq!(
            args[..5],
            ["__native", "--provider", "openrouter", "--model", "main"]
        );
        assert_eq!(args[5..7], ["--image-model", "eyes"]);
        assert!(!args.iter().any(|a| a.contains("sk-") || a == "--no-tools"));
        let env = f.file("env");
        for line in [
            "PHANTOMBOT_PI_API_KEY=sk-vault",
            "PHANTOMBOT_PBOT_TOOLS=1",
            "PHANTOMBOT_PERSONA=kai",
            "GITHUB_PAT=ghp",
        ] {
            assert!(env.lines().any(|l| l == line), "{line}");
        }
        assert!(env.contains("PI_CODING_AGENT_DIR="));
        assert!(f.file("prompt").contains("hello"));
        // The prompt files go with the turn.
        assert_eq!(
            std::fs::read_dir(f.dir.path().join("tmp")).unwrap().count(),
            0
        );
    }

    #[test]
    fn a_sandboxed_turn_starts_outside_the_workspace_without_tools_of_ours() {
        let mut f = fixture(ANSWER);
        f.req.security_session = Some(json!({"id": "s"}));
        answer(&f.turn());
        assert_eq!(f.file("cwd").trim(), "/");
        let env = f.file("env");
        assert!(env.contains(r#"PHANTOMBOT_SECURITY_SESSION={"id":"s"}"#));
        assert!(!env.contains("PHANTOMBOT_PBOT_TOOLS"));
    }

    #[test]
    fn a_turn_that_cannot_authenticate_never_starts() {
        let mut f = fixture(ANSWER);
        f.harness.config.api_key_env = Some("PHANTOMBOT_PI_API_KEY_OTHER".into());
        let chunks = f.turn();
        let e = error(&chunks);
        assert!(e.recoverable);
        assert!(
            e.error
                .contains("no API key found for provider 'openrouter'")
                && e.error.contains("PHANTOMBOT_PI_API_KEY_OTHER"),
            "{}",
            e.error
        );
        // "Use Pi's own config" withholds the key.
        f.harness.config.api_key_env = None;
        f.routing().use_local_config = Some(true);
        assert!(error(&f.turn()).error.contains("no API key"));
        assert_eq!(f.file("models"), "");
        // An endpoint of the operator's own may need none.
        f.routing().provider = Some("openai-compatible".into());
        assert_eq!(answer(&f.turn()), "main");
        assert!(!f.file("env").contains("PHANTOMBOT_PI_API_KEY="));
    }

    #[test]
    fn an_unset_model_is_the_providers_default() {
        let mut f = fixture(ANSWER);
        f.routing().primary_model = None;
        assert_eq!(answer(&f.turn()), default_model("openrouter").unwrap());
        // A key with no provider is Google's; with neither there is no brain.
        f.routing().provider = None;
        assert_eq!(answer(&f.turn()), default_model(DEFAULT_PROVIDER).unwrap());
        f.harness.config.api_key_env = Some("PHANTOMBOT_PI_API_KEY_OTHER".into());
        assert!(error(&f.turn()).error.contains("no provider configured"));
    }

    const CODE: &str = "please review PR #1144 and fix the failing cargo clippy build";

    #[test]
    fn a_silent_coding_brain_is_retried_and_then_the_primary_answers() {
        let mut f = fixture(&format!("[ $model = coder ] && exit 1\n{ANSWER}"));
        f.req.user_message = CODE.into();
        assert_eq!(answer(&f.turn()), "main");
        assert_eq!(f.file("models"), "coder\ncoder\ncoder\nmain\n");

        // The judge never leaves the primary.
        f.req.tools_mode = Some(ToolsMode::None);
        answer(&f.turn());
        assert!(f.file("models").ends_with("main\nmain\n"));
        assert!(f.file("args").contains("--no-tools"));
    }

    #[test]
    fn a_coding_brain_that_got_somewhere_or_is_out_of_quota_is_not_repeated() {
        let tool = r#"echo '{"type":"tool_execution_start","toolName":"bash"}'; exit 1"#;
        for (script, texts) in [(tool, 0), ("echo '429 too many requests' >&2; exit 1", 0)] {
            let mut f = fixture(script);
            f.req.user_message = CODE.into();
            let chunks = f.turn();
            error(&chunks);
            assert_eq!(f.file("models"), "coder\n", "{script}");
            let got = chunks.iter().filter(|c| matches!(c, HarnessChunk::Text(_)));
            assert_eq!(got.count(), texts);
        }
    }

    #[test]
    fn an_attempt_that_ends_empty_leaves_nothing_on_screen() {
        let blank = r#"echo '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":" "}}'; echo '{"type":"turn_end"}'"#;
        let mut f = fixture(&format!(
            "if [ $model = coder ]; then {blank}; exit; fi\n{ANSWER}"
        ));
        f.req.user_message = CODE.into();
        let chunks = f.turn();
        assert_eq!(answer(&chunks), "main");
        let text: String = chunks
            .iter()
            .filter_map(|c| match c {
                HarnessChunk::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "main");
        assert_eq!(f.file("models"), "coder\ncoder\ncoder\nmain\n");
    }

    #[test]
    fn a_router_without_its_key_leaves_the_choice_to_the_scorer() {
        let mut f = fixture(ANSWER);
        f.harness.config.decision_model_router = Some(DecisionModelRouter {
            base_url: "http://127.0.0.1:9".into(),
            model: "jev".into(),
            key_env: "JEV_KEY_UNSET".into(),
            timeout_ms: 100,
            personas_dir: f.dir.path().join("data/phantombot/personas"),
        });
        f.req.user_message = CODE.into();
        assert_eq!(answer(&f.turn()), "coder");
        f.req.user_message = "good morning".into();
        assert_eq!(answer(&f.turn()), "main");
    }
}
