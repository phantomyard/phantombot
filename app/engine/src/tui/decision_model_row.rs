//! The live Configure → Decision model row (`changeDecisionModel` in
//! `src/tui/App.tsx`), R8b.
//!
//! Configure → Decision model opens the decision-model walkthrough
//! ([`super::decision_model_flow::configure_decision_model`]) on the screen
//! bridge — provider first, frictionless reuse of an existing OpenRouter key,
//! model list, the independent judge/router consumers, the live probe — then
//! asks the confirm that spells out the consequence
//! ([`super::actions::describe_decision_model_change`]) and writes the block
//! through the CLI's own path ([`super::actions::apply_decision_model`]).
//!
//! A save ends on `maybePromptRestart` (`maybe_prompt_restart`): `[jev]` is
//! read at service start, so the restart is offered only when something was
//! actually SAVED — a cancelled confirm must not fire it.
//!
//! The answers that stop before the write carry `changeDecisionModel`'s own
//! notices from [`super::app_settings`]: `decision model unchanged`,
//! `decision model unchanged — rejected: <error>`,
//! `decision model unchanged — already set`, and `decision model failed:
//! <error>` for a failure before the flow (the config that cannot be read).
//!
//! Nothing here touches the terminal: the questions go through
//! [`DecisionModelRowQuestions`] (the screen bridge in the app, canned answers
//! in a test), the live model fetch and probe through [`DecisionModelFlowDeps`]
//! (the CLI's own checks in the app, scripted answers in a test) and the write
//! through [`ActionDeps`] (the live CLI paths in the app, a recording fake in
//! a test).

use crate::cli_prompt::{ChoosePrompt, ConfirmPrompt, Prompter, ValuePrompt};
use crate::cli_restart::maybe_prompt_restart;
use crate::config::{Config, DecisionModel as DecisionModelSettings};
use crate::decision_model_cli::{
    decision_model_update_equals, find_reusable_decision_model_keys, get_persona_secret,
    LiveDecisionModelDeps,
};
use crate::services::lifecycle::ServiceControl;

use super::actions::{self, ActionDeps, LiveActionDeps};
use super::app_flow::start_flow;
use super::app_questions::QuestionBridge;
use super::app_settings::{
    decision_model_applied_notice, decision_model_confirm, decision_model_failed,
    decision_model_gate, DecisionModelGate,
};
use super::app_shell::Shell;
use super::confirm::{ConfirmRequest, Consequence as ScreenConsequence};
use super::decision_model_flow::{
    configure_decision_model, DecisionModelFlowDeps, DecisionModelQuestions,
    ReusableDecisionModelKey, ValidateInput, ValidateResult,
};
use super::question_queue::QuestionPump;

/// `changeDecisionModel`'s questions: the flow's own
/// ([`DecisionModelQuestions`]) plus the confirm that guards the write and the
/// restart offer — the row raises those after the flow returned, so they are
/// not part of the flow's own questions.
pub trait DecisionModelRowQuestions: DecisionModelQuestions {
    /// `askConfirmValue` — yes/no; esc is the same answer as No.
    fn ask_confirm(&mut self, request: ConfirmRequest) -> bool;
}

impl DecisionModelRowQuestions for QuestionBridge<'_> {
    fn ask_confirm(&mut self, request: ConfirmRequest) -> bool {
        QuestionBridge::ask_confirm(self, request)
    }
}

/// The host's decision-model checks behind [`DecisionModelFlowDeps`]: the
/// reusable-key scan is the CLI's own
/// ([`find_reusable_decision_model_keys`]), the stored-credential lookup is
/// the persona vault's ([`get_persona_secret`]) and the live model fetch and
/// probe are the CLI's own checks ([`LiveDecisionModelDeps`]), so a key that
/// fails its probe never reaches the config.
struct LiveRowFlowDeps<'a> {
    config: &'a Config,
    persona: &'a str,
    reusable: Vec<ReusableDecisionModelKey>,
}

impl DecisionModelFlowDeps for LiveRowFlowDeps<'_> {
    fn existing(&self) -> Option<&DecisionModelSettings> {
        self.config.jev.as_ref()
    }

    fn reusable_keys(&self) -> &[ReusableDecisionModelKey] {
        &self.reusable
    }

    fn get_secret(&mut self, key_env: &str) -> Option<String> {
        get_persona_secret(self.config, self.persona, key_env)
    }

    fn fetch_models(
        &mut self,
        provider: &str,
        api_key: &str,
        base_url: Option<&str>,
    ) -> Vec<String> {
        LiveDecisionModelDeps::fetch_models(provider, api_key, base_url)
    }

    fn validate(&mut self, settings: &ValidateInput) -> ValidateResult {
        LiveDecisionModelDeps::validate(settings)
    }
}

/// `changeDecisionModel(target)` over injected deps: the flow, the gate, the
/// confirm, the write ([`super::actions::apply_decision_model`]) and the
/// restart offer.
///
/// Returns the notice the bar ends on, or `None` when the confirm was
/// declined (No or esc): nothing is written and the bar keeps its notice.
pub fn change_decision_model(
    persona: &str,
    config: &Config,
    q: &mut dyn DecisionModelRowQuestions,
    flow_deps: &mut dyn DecisionModelFlowDeps,
    deps: &mut dyn ActionDeps,
    svc: &mut dyn ServiceControl,
) -> Option<String> {
    let existing = config.jev.clone();
    let chosen = configure_decision_model(persona, q, flow_deps);
    let gate = decision_model_gate(chosen.as_ref(), |update| {
        decision_model_update_equals(existing.as_ref(), update)
    });
    let (update, summary) = match gate {
        DecisionModelGate::Proceed { update, summary } => (update.clone(), summary.to_string()),
        other => return other.notice(),
    };

    // The restart offer below belongs to a SAVE, not to a visit — a cancelled
    // confirm must not fire it.
    let consequence = actions::describe_decision_model_change(&update);
    if !q.ask_confirm(decision_model_confirm(persona, &summary, &consequence)) {
        return None;
    }
    let outcome = actions::apply_decision_model(config, persona, &update, deps);
    let notice = decision_model_applied_notice(&summary, outcome.ok, outcome.error.as_deref());
    if !outcome.ok {
        return Some(notice);
    }

    // Same post-apply hook the CLI runs: `[jev]` is read at service start, so
    // offer the restart when something was saved. A daemon that is not
    // running leaves the saved notice in place.
    let mut prompter = RestartPrompter { q, notice: None };
    maybe_prompt_restart(svc, &mut prompter);
    Some(prompter.notice.unwrap_or(notice))
}

/// The restart prompt (`maybePromptRestart`'s `askConfirmValue` callback and
/// the `note` that lands its answer on the notice bar).
struct RestartPrompter<'a> {
    q: &'a mut dyn DecisionModelRowQuestions,
    notice: Option<String>,
}

impl Prompter for RestartPrompter<'_> {
    fn intro(&mut self, _title: &str) {}
    fn outro(&mut self, _message: &str) {}

    /// `(body, title) => setNotice(title ? `${title}: ${body.split("\n")[0]}` : body)`.
    fn note(&mut self, title: &str, body: &str) {
        let first_line = body.lines().next().unwrap_or("");
        self.notice = Some(if title.is_empty() {
            body.to_string()
        } else {
            format!("{title}: {first_line}")
        });
    }

    fn choose(&mut self, _input: &ChoosePrompt) -> Option<String> {
        None
    }

    fn value(&mut self, _input: &ValuePrompt) -> Option<String> {
        None
    }

    /// `askConfirmValue({ title, consequence: { summary: "", detail: "",
    /// longRunning: false, restarts: true } })` — a confirm is never a cancel,
    /// so backing out counts as "no".
    fn confirm(&mut self, input: &ConfirmPrompt) -> Option<bool> {
        Some(self.q.ask_confirm(ConfirmRequest {
            title: input.title.clone(),
            consequence: ScreenConsequence {
                summary: None,
                detail: None,
                long_running: false,
                restarts: true,
            },
            danger: false,
            confirm_name: None,
        }))
    }
}

/// The row's live work: the config (loaded the way `App.tsx` loads it), the
/// CLI's own reusable-key scan behind the flow deps, and [`change_decision_model`]
/// over the live write deps and the platform's service control.
pub fn run_change_decision_model(
    persona: &str,
    q: &mut dyn DecisionModelRowQuestions,
) -> Option<String> {
    let config = match crate::config::load_for_persona(persona) {
        Ok(config) => config,
        Err(error) => return Some(decision_model_failed(&error.to_string())),
    };
    let get_secret =
        |config: &Config, persona: &str, name: &str| get_persona_secret(config, persona, name);
    let reusable = find_reusable_decision_model_keys(&config, persona, None, &get_secret);
    let mut flow_deps = LiveRowFlowDeps {
        config: &config,
        persona,
        reusable,
    };
    let mut service = crate::services::platform::default_service_control();
    change_decision_model(
        persona,
        &config,
        q,
        &mut flow_deps,
        &mut LiveActionDeps,
        &mut *service,
    )
}

/// `HostCommand::Configure(ConfigureAction::Open(ConfigureTarget::DecisionModel))`
/// — the row on its own `tui-flow` thread, its questions parked on their
/// screens by the loop through the app's question bridge ([`QuestionBridge`]).
///
/// The persona is the one the app has selected (`target.name` in `App.tsx`).
pub fn start_change_decision_model(
    shell: &mut Shell,
    persona: String,
    wake: impl Fn() + Send + 'static,
) -> Option<QuestionPump> {
    start_flow(shell, "decision-model", wake, move |questions| {
        let mut bridge = QuestionBridge::new(questions);
        run_change_decision_model(&persona, &mut bridge).unwrap_or_default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli_restart::testing::FakeService;
    use crate::cli_restart::RESTART_QUESTION;
    use crate::config::{DecisionConsumer as ConsumerSettings, DecisionJudge as JudgeSettings};
    use crate::decision_model_cli::SetSecretResult;
    use crate::memory::embed_job::EmbedProgress;
    use crate::services::lifecycle::{restart_command, ServiceControlResult};
    use crate::state::State;
    use crate::tui::app::RouterOptions;
    use crate::tui::app_dispatch::HostCommand;
    use crate::tui::app_questions::{ProbeAnswer, QuestionHost};
    use crate::tui::ask::AskRequest;
    use crate::tui::brain_test::{BrainTestRequest, BrainTestResult};
    use crate::tui::chat_session::testing::test_config;
    use crate::tui::choose::ChooseRequest;
    use crate::tui::decision_model_flow::{
        ChooseInput, DecisionModelConfigUpdate, SearchAnswer, SearchInput, TestBrainOutcome,
        TestBrainRequest, TestProbeResult, ValueInput,
    };
    use crate::tui::memory_flow::EmbeddingConfigUpdate;
    use crate::tui::question_queue::ScreenQuestion;
    use crate::tui::search_list::SearchListRequest;
    use crate::voice::VoiceConfig;
    use std::collections::VecDeque;
    use std::io::Write;
    use std::path::Path;

    const REUSE_ENV: &str = "OPENROUTER_API_KEY";

    /// A question host with canned answers that records what it was asked.
    #[derive(Default)]
    struct Questions {
        choices: VecDeque<Option<String>>,
        values: VecDeque<Option<String>>,
        confirms: VecDeque<bool>,
        asked_choices: Vec<ChooseInput>,
        asked_values: Vec<ValueInput>,
        asked_confirms: Vec<ConfirmRequest>,
    }

    impl Questions {
        fn new(choices: Vec<Option<&str>>, values: Vec<Option<&str>>, confirms: Vec<bool>) -> Self {
            Questions {
                choices: choices.into_iter().map(|c| c.map(str::to_string)).collect(),
                values: values.into_iter().map(|c| c.map(str::to_string)).collect(),
                confirms: confirms.into(),
                ..Default::default()
            }
        }
    }

    impl DecisionModelQuestions for Questions {
        fn choose(&mut self, input: ChooseInput) -> Option<String> {
            self.asked_choices.push(input);
            self.choices.pop_front().flatten()
        }
        fn value(&mut self, input: ValueInput) -> Option<String> {
            self.asked_values.push(input);
            self.values.pop_front().flatten()
        }
        fn search(&mut self, _input: SearchInput) -> SearchAnswer {
            SearchAnswer::Unsupported
        }
        fn test_brain(
            &mut self,
            _request: TestBrainRequest,
            _probe: &mut dyn FnMut() -> TestProbeResult,
        ) -> Option<TestBrainOutcome> {
            None
        }
    }

    impl DecisionModelRowQuestions for Questions {
        fn ask_confirm(&mut self, request: ConfirmRequest) -> bool {
            self.asked_confirms.push(request);
            self.confirms.pop_front().unwrap_or(false)
        }
    }

    /// The flow's live checks, scripted: reusable keys, models and probe.
    struct Flow {
        existing: Option<DecisionModelSettings>,
        reusable: Vec<ReusableDecisionModelKey>,
        models: Vec<String>,
        validate: ValidateResult,
        validated: Vec<ValidateInput>,
    }

    impl Flow {
        fn new(existing: Option<DecisionModelSettings>) -> Self {
            Flow {
                existing,
                reusable: Vec::new(),
                models: Vec::new(),
                validate: ValidateResult {
                    ok: true,
                    error: None,
                },
                validated: Vec::new(),
            }
        }

        fn reusable(mut self, env: &str, label: &str) -> Self {
            self.reusable.push(ReusableDecisionModelKey {
                env: env.to_string(),
                label: label.to_string(),
            });
            self
        }
    }

    impl DecisionModelFlowDeps for Flow {
        fn existing(&self) -> Option<&DecisionModelSettings> {
            self.existing.as_ref()
        }
        fn reusable_keys(&self) -> &[ReusableDecisionModelKey] {
            &self.reusable
        }
        fn get_secret(&mut self, key_env: &str) -> Option<String> {
            (key_env == REUSE_ENV).then(|| "sk-or-reused".to_string())
        }
        fn fetch_models(
            &mut self,
            _provider: &str,
            _api_key: &str,
            _base_url: Option<&str>,
        ) -> Vec<String> {
            self.models.clone()
        }
        fn validate(&mut self, settings: &ValidateInput) -> ValidateResult {
            self.validated.push(settings.clone());
            self.validate.clone()
        }
    }

    /// The recording action deps: the decision-model write is logged.
    struct FakeDeps {
        calls: Vec<String>,
        write: Result<(), String>,
    }

    impl Default for FakeDeps {
        fn default() -> Self {
            FakeDeps {
                calls: Vec::new(),
                write: Ok(()),
            }
        }
    }

    impl ActionDeps for FakeDeps {
        fn agent_persona(&mut self) -> Option<String> {
            None
        }
        fn apply_embedding_config(
            &mut self,
            _config: &Config,
            _persona: &str,
            _update: &EmbeddingConfigUpdate,
        ) -> Result<(), String> {
            Ok(())
        }
        fn run_reembed(
            &mut self,
            _persona: &str,
            _on_progress: Option<&mut dyn FnMut(&EmbedProgress)>,
            _out: &mut dyn Write,
            _err: &mut dyn Write,
        ) -> i32 {
            0
        }
        fn apply_voice_config(
            &mut self,
            _config: &Config,
            _persona: &str,
            _voice: &VoiceConfig,
            _api_key: Option<&str>,
        ) -> Result<(), String> {
            Ok(())
        }
        fn apply_decision_model_config(
            &mut self,
            _config: &Config,
            persona: &str,
            update: &DecisionModelConfigUpdate,
        ) -> Result<(), String> {
            self.calls.push(format!(
                "apply_decision_model_config:{persona}:{}:{}",
                update.provider, update.key_env
            ));
            self.write.clone()
        }
        fn write_autostart_personas(
            &mut self,
            _config: &mut Config,
            _picked: &[String],
        ) -> Result<Vec<String>, String> {
            Ok(Vec::new())
        }
        fn write_autostart_mode(
            &mut self,
            _config: &mut Config,
            _persona: &str,
            _mode: Option<&str>,
        ) -> Result<(), String> {
            Ok(())
        }
        fn sync_heartbeat_instances(&mut self, _personas: &[String]) {}
        fn write_update_channel(
            &mut self,
            _config: &mut Config,
            _channel: &str,
        ) -> Result<(), String> {
            Ok(())
        }
        fn archive_persona(&mut self, _dir: &Path, _persona: &str) -> Result<String, String> {
            Ok(String::new())
        }
        fn remove_native_agent_dir(&mut self, _persona: &str) -> Result<(), String> {
            Ok(())
        }
        fn load_state(&mut self) -> Result<State, String> {
            Ok(State::default())
        }
        fn save_state(&mut self, _state: &State) -> Result<(), String> {
            Ok(())
        }
        fn set_secret(
            &mut self,
            _config: &Config,
            _name: &str,
            _value: &str,
            _persona: &str,
        ) -> SetSecretResult {
            SetSecretResult {
                ok: true,
                persona: None,
                error: None,
            }
        }
        fn unset_secret(
            &mut self,
            _config: &Config,
            _name: &str,
            _persona: &str,
        ) -> SetSecretResult {
            SetSecretResult {
                ok: true,
                persona: None,
                error: None,
            }
        }
        fn restart_service(&mut self) -> ServiceControlResult {
            self.calls.push("restart_service".to_string());
            ServiceControlResult {
                ok: true,
                stderr: None,
            }
        }
    }

    fn config_with(jev: Option<DecisionModelSettings>) -> Config {
        let mut config = test_config(
            Path::new("/tmp/personas").to_path_buf(),
            Path::new("/tmp/memory.sqlite").to_path_buf(),
        );
        config.default_persona = "lena".to_string();
        config.jev = jev;
        config
    }

    fn empty_config() -> Config {
        config_with(None)
    }

    fn settings(
        provider: &str,
        key_env: &str,
        judge_on: bool,
        router_on: bool,
    ) -> DecisionModelSettings {
        DecisionModelSettings {
            provider: provider.to_string(),
            stated_provider: None,
            model: "openrouter/auto".to_string(),
            base_url: Some("https://openrouter.ai/api/v1".to_string()),
            key_env: key_env.to_string(),
            api_key: None,
            judge: JudgeSettings {
                enabled: judge_on,
                timeout_ms: 1500,
                threshold: 0.5,
            },
            router: ConsumerSettings {
                enabled: router_on,
                timeout_ms: 3000,
            },
        }
    }

    fn active_service() -> FakeService {
        FakeService {
            active: true,
            ..Default::default()
        }
    }

    // --- the flow's own turns ------------------------------------------------

    #[test]
    fn a_cancelled_flow_leaves_the_decision_model_unchanged() {
        let config = empty_config();
        let mut q = Questions::new(vec![None], vec![], vec![]);
        let mut flow = Flow::new(None);
        let mut deps = FakeDeps::default();
        let mut svc = active_service();
        let notice = change_decision_model("lena", &config, &mut q, &mut flow, &mut deps, &mut svc);
        assert_eq!(notice.as_deref(), Some("decision model unchanged"));
        assert_eq!(q.asked_choices.len(), 1);
        assert_eq!(q.asked_choices[0].title, "Decision model for lena");
        assert!(q.asked_confirms.is_empty(), "no confirm after a cancel");
        assert!(deps.calls.is_empty(), "nothing is written after a cancel");
        assert!(svc.calls.is_empty());
    }

    #[test]
    fn a_failed_probe_lands_the_rejected_notice_and_writes_nothing() {
        let config = empty_config();
        // provider → openrouter, credential → new key, typed key, model pick,
        // consumers, "test now" (validate runs and fails).
        let mut q = Questions::new(
            vec![
                Some("openrouter"),
                Some("new"),
                Some("openrouter/auto"),
                Some("both"),
                Some("test"),
            ],
            vec![Some("sk-or-new")],
            vec![],
        );
        let mut flow = Flow::new(None);
        flow.validate = ValidateResult {
            ok: false,
            error: Some("401 Unauthorized".to_string()),
        };
        let mut deps = FakeDeps::default();
        let mut svc = active_service();
        let notice = change_decision_model("lena", &config, &mut q, &mut flow, &mut deps, &mut svc);
        assert_eq!(
            notice.as_deref(),
            Some("decision model unchanged — rejected: 401 Unauthorized")
        );
        // The key box is masked and never echoed back.
        assert!(q.asked_values[0].masked);
        assert_eq!(q.asked_values[0].title, "OpenRouter API key for lena");
        assert!(q.asked_confirms.is_empty(), "no confirm after a rejection");
        assert!(deps.calls.is_empty());
        assert!(svc.calls.is_empty());
    }

    #[test]
    fn keeping_an_already_set_off_choice_is_already_set() {
        let config = config_with(Some(settings("openrouter", "JEV_API_KEY", false, false)));
        let mut q = Questions::new(vec![Some("off")], vec![], vec![]);
        let mut flow = Flow::new(config.jev.clone());
        let mut deps = FakeDeps::default();
        let mut svc = active_service();
        let notice = change_decision_model("lena", &config, &mut q, &mut flow, &mut deps, &mut svc);
        assert_eq!(
            notice.as_deref(),
            Some("decision model unchanged — already set")
        );
        assert!(
            q.asked_confirms.is_empty(),
            "no confirm when nothing changes"
        );
        assert!(deps.calls.is_empty());
        assert!(svc.calls.is_empty());
    }

    #[test]
    fn a_reused_openrouter_key_asks_the_model_and_consumers_and_saves() {
        let config = empty_config();
        // provider → openrouter, credential → reuse, model pick, consumers,
        // test now (validate stands green).
        let mut q = Questions::new(
            vec![
                Some("openrouter"),
                Some("reuse:OPENROUTER_API_KEY"),
                Some("openrouter/auto"),
                Some("judge"),
                Some("test"),
            ],
            vec![],
            vec![true, true],
        );
        let mut flow = Flow::new(None).reusable(
            REUSE_ENV,
            "the OpenRouter key already used for brain routing",
        );
        let mut deps = FakeDeps::default();
        let mut svc = active_service();
        let notice = change_decision_model("lena", &config, &mut q, &mut flow, &mut deps, &mut svc);
        // No token box on the reuse path — nothing new to store.
        assert!(q.asked_values.is_empty());
        // The write confirm speaks the consequence and comes before the write.
        let write = &q.asked_confirms[0];
        assert_eq!(
            write.title,
            "Set lena's decision model to openrouter (openrouter/auto) · judge on · router off · reusing OPENROUTER_API_KEY?"
        );
        assert!(!write.danger);
        assert_eq!(
            deps.calls,
            vec![format!(
                "apply_decision_model_config:lena:openrouter:{REUSE_ENV}"
            )]
        );
        // A save is followed by the restart question.
        let restart = &q.asked_confirms[1];
        assert_eq!(restart.title, RESTART_QUESTION);
        assert!(restart.consequence.restarts);
        assert_eq!(svc.calls, vec!["rerender", "restart"]);
        assert_eq!(notice.as_deref(), Some("Restart: restarted"));
    }

    #[test]
    fn a_declined_write_confirm_writes_nothing_and_never_offers_a_restart() {
        let config = config_with(Some(settings("openrouter", "JEV_API_KEY", true, true)));
        let mut q = Questions::new(vec![Some("off")], vec![], vec![false]);
        let mut flow = Flow::new(config.jev.clone());
        let mut deps = FakeDeps::default();
        let mut svc = active_service();
        let notice = change_decision_model("lena", &config, &mut q, &mut flow, &mut deps, &mut svc);
        assert_eq!(notice, None, "a declined confirm leaves the bar alone");
        assert!(
            deps.calls.is_empty(),
            "no write when the confirm is declined"
        );
        assert_eq!(
            q.asked_confirms.len(),
            1,
            "no restart prompt after a decline"
        );
        assert!(svc.calls.is_empty());
    }

    #[test]
    fn off_is_confirmed_and_saved_then_offers_the_restart() {
        let config = config_with(Some(settings("openrouter", "JEV_API_KEY", true, true)));
        let mut q = Questions::new(vec![Some("off")], vec![], vec![true, true]);
        let mut flow = Flow::new(config.jev.clone());
        let mut deps = FakeDeps::default();
        let mut svc = active_service();
        let notice = change_decision_model("lena", &config, &mut q, &mut flow, &mut deps, &mut svc);
        let write = &q.asked_confirms[0];
        assert_eq!(
            write.title,
            "Set lena's decision model to off (settings kept)?"
        );
        assert_eq!(
            write.consequence.summary.as_deref(),
            Some("points nothing — the decision model stays disabled at the decision model (TypeSafe Jev), then restarts the daemon")
        );
        assert_eq!(
            deps.calls,
            vec!["apply_decision_model_config:lena:openrouter:JEV_API_KEY"]
        );
        assert_eq!(q.asked_confirms[1].title, RESTART_QUESTION);
        assert_eq!(svc.calls, vec!["rerender", "restart"]);
        assert_eq!(notice.as_deref(), Some("Restart: restarted"));
    }

    #[test]
    fn a_declined_restart_lands_the_skip_note() {
        let config = config_with(Some(settings("openrouter", "JEV_API_KEY", true, true)));
        let mut q = Questions::new(vec![Some("off")], vec![], vec![true, false]);
        let mut flow = Flow::new(config.jev.clone());
        let mut deps = FakeDeps::default();
        let mut svc = active_service();
        let notice = change_decision_model("lena", &config, &mut q, &mut flow, &mut deps, &mut svc);
        assert_eq!(
            notice.as_deref(),
            Some(
                format!(
                    "Restart: skipped — restart later with: {}",
                    restart_command(None, None)
                )
                .as_str()
            )
        );
        assert_eq!(svc.calls, vec!["rerender"]);
    }

    #[test]
    fn a_stopped_service_keeps_the_saved_notice() {
        let config = config_with(Some(settings("openrouter", "JEV_API_KEY", true, true)));
        let mut q = Questions::new(vec![Some("off")], vec![], vec![true]);
        let mut flow = Flow::new(config.jev.clone());
        let mut deps = FakeDeps::default();
        let mut svc = FakeService::default();
        let notice = change_decision_model("lena", &config, &mut q, &mut flow, &mut deps, &mut svc);
        assert_eq!(
            notice.as_deref(),
            Some("decision model saved: off (settings kept)")
        );
        assert_eq!(q.asked_confirms.len(), 1);
        // The unit upgrade always runs; a stopped daemon asks nothing.
        assert_eq!(svc.calls, vec!["rerender"]);
    }

    #[test]
    fn a_failed_write_lands_its_error_and_never_offers_a_restart() {
        let config = config_with(Some(settings("openrouter", "JEV_API_KEY", true, true)));
        let mut q = Questions::new(vec![Some("off")], vec![], vec![true]);
        let mut flow = Flow::new(config.jev.clone());
        let mut deps = FakeDeps {
            write: Err("config.toml is read-only".to_string()),
            ..Default::default()
        };
        let mut svc = active_service();
        let notice = change_decision_model("lena", &config, &mut q, &mut flow, &mut deps, &mut svc);
        assert_eq!(notice.as_deref(), Some("failed: config.toml is read-only"));
        assert_eq!(
            q.asked_confirms.len(),
            1,
            "no restart prompt after a failed write"
        );
        assert!(svc.calls.is_empty());
    }

    // --- the question bridge -------------------------------------------------

    /// A question host for the bridge: the screens' answers, canned.
    #[derive(Default)]
    struct ScreenHost {
        choices: VecDeque<Option<String>>,
        confirms: VecDeque<bool>,
        asked_choices: Vec<ChooseRequest>,
        asked_confirms: Vec<ConfirmRequest>,
    }

    impl QuestionHost for ScreenHost {
        fn ask_confirm(&mut self, request: ConfirmRequest) -> bool {
            self.asked_confirms.push(request);
            self.confirms.pop_front().unwrap_or(false)
        }
        fn ask_value(&mut self, _request: AskRequest) -> Option<String> {
            None
        }
        fn ask_choice(&mut self, request: ChooseRequest) -> Option<String> {
            self.asked_choices.push(request);
            self.choices.pop_front().flatten()
        }
        fn ask_search(&mut self, _request: SearchListRequest) -> Option<String> {
            None
        }
        fn ask_brain_test(
            &mut self,
            _request: BrainTestRequest,
            _probe: &mut dyn FnMut() -> ProbeAnswer,
        ) -> BrainTestResult {
            BrainTestResult::Failure {
                retry: false,
                detail: String::new(),
            }
        }
        fn note(&mut self, _title: &str, _body: &str) {}
    }

    #[test]
    fn the_question_bridge_answers_the_flow_and_the_rows_confirm() {
        let config = config_with(Some(settings("openrouter", "JEV_API_KEY", true, true)));
        let mut host = ScreenHost {
            choices: [Some("off".to_string())].into_iter().collect(),
            confirms: [false].into_iter().collect(),
            ..Default::default()
        };
        let mut bridge = QuestionBridge::new(&mut host);
        let mut flow = Flow::new(config.jev.clone());
        let mut deps = FakeDeps::default();
        let mut svc = active_service();
        let notice =
            change_decision_model("lena", &config, &mut bridge, &mut flow, &mut deps, &mut svc);
        // The host answered No on the write confirm: nothing written.
        assert_eq!(notice, None);
        assert_eq!(host.asked_choices.len(), 1);
        let options: Vec<String> = host.asked_choices[0]
            .options
            .iter()
            .map(|o| o.value.clone())
            .collect();
        assert_eq!(options, vec!["openrouter", "typesafe", "off"]);
        assert_eq!(host.asked_confirms.len(), 1);
        assert!(deps.calls.is_empty());
    }

    // --- the row on its tui-flow thread --------------------------------------

    #[test]
    fn start_change_decision_model_parks_the_picker_and_lands_the_notice() {
        let mut shell = Shell::new(RouterOptions {
            start_persona: Some("lena".to_string()),
            default_persona: "lena".to_string(),
            ..Default::default()
        });
        let pump =
            start_change_decision_model(&mut shell, "lena".to_string(), || {}).expect("pump");
        assert!(shell.router.prompting(), "the latch goes up with the flow");
        let parked = pump.next_question().expect("the provider picker is asked");
        let ScreenQuestion::Choice(request) = &parked else {
            panic!("the provider picker is parked first, got {parked:?}");
        };
        assert_eq!(request.title, "Decision model for lena");
        assert!(shell.park_question(parked));
        // esc on the picker: nothing to change.
        assert!(pump.answer_command(&HostCommand::Choose(None)));
        let done = pump.next_question().expect("the flow ends");
        assert_eq!(
            done,
            ScreenQuestion::FlowDone("decision model unchanged".to_string())
        );
        assert!(shell.park_question(done));
        assert_eq!(shell.router.notice(), Some("decision model unchanged"));
        assert!(!shell.router.prompting());
    }
}
