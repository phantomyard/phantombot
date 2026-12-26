//! The Brain setup in the TUI (`wizardBrain` / `changeBrain` in
//! `src/tui/App.tsx`), R8b.
//!
//! [`super::brain_onboarding::run_brain_onboarding`] owns the interview and
//! [`super::brain_onboarding::LiveBrainDeps`] its live stores; this module is
//! the app's end of it: the persona's own config, vault and daemon, the notice
//! the bar ends on, and the landing the result decides. Chat is earned by a
//! VERIFIED brain — one real one-shot turn through the primary; every other
//! exit lands in Configure, where the red `required` Brain row is the nudge.
//!
//! The wizard's brain steps and Configure's Brain row are the same flow in
//! TypeScript, so they share one seam here:
//!
//! - [`run_brain_setup`] — the live end: `LiveBrainDeps::load` for the
//!   persona and `run_brain_onboarding` on the screens. A persona whose stores
//!   cannot be read lands the same `brain setup failed: <message>` notice as
//!   `onboardBrain`'s `catch`.
//! - [`wizard_brain`] — the brain steps inside a flow that already has its
//!   question channel (`App.tsx`'s `wizardBrain`): the interview, then
//!   [`FlowQuestions::brain_landed`] so the loop applies the landing before
//!   the flow's own `FlowDone` notice. The flow's notice replaces the flow's
//!   own line only when it has something to say (`if (brainResult?.notice)`).
//! - [`start_change_brain`] — `HostCommand::Configure(ConfigureAction::ChangeBrain)`
//!   (Configure -> Brain row) on its own `tui-flow` thread: the same interview,
//!   landing chat only on a verified brain and staying put otherwise.
//!
//! Nothing here touches the terminal: the questions go through the app's
//! question bridge ([`QuestionBridge`]), the writes through the CLI's own
//! paths inside [`LiveBrainDeps`], and the landing is one message the loop
//! parks ([`ScreenQuestion::BrainLanded`](super::question_queue::ScreenQuestion::BrainLanded)).

use crate::services::platform::default_service_control;

use super::app_flow::start_flow;
use super::app_questions::QuestionBridge;
use super::app_shell::Shell;
use super::brain_flow::BrainQuestions;
use super::brain_onboarding::{
    run_brain_onboarding, BrainOnboardingResult, LiveBrainDeps, OnboardingDeps,
};
use super::question_queue::{BrainLanding, FlowQuestions, QuestionPump};

/// The notice `onboardBrain`'s `catch` lands when the persona's stores cannot
/// be loaded (`brain setup failed: <message>`).
pub fn brain_setup_failed(error: &str) -> String {
    format!("brain setup failed: {error}")
}

/// `wizardBrain(persona)` / `changeBrain(target)` over injected deps: the
/// interview and its result — `landing_is_chat` is whether a real turn
/// verified the brain, `notice` is the bar's line.
pub fn change_brain(
    q: &mut dyn BrainQuestions,
    deps: &mut dyn OnboardingDeps,
) -> BrainOnboardingResult {
    run_brain_onboarding(q, deps)
}

/// The live end of the Brain setup: the persona's own config, vault and
/// daemon ([`LiveBrainDeps`]), then the interview on the screens.
///
/// The config is loaded BEFORE the interview asks anything, exactly as
/// `onboardBrain` builds its deps first: an unreadable persona never gets
/// halfway through a setup that cannot be saved.
pub fn run_brain_setup(persona: &str, q: &mut dyn BrainQuestions) -> BrainOnboardingResult {
    let mut service = default_service_control();
    let mut deps = match LiveBrainDeps::load(persona, &mut *service) {
        Ok(deps) => deps,
        Err(error) => {
            return BrainOnboardingResult {
                landing_is_chat: false,
                notice: brain_setup_failed(&error),
            }
        }
    };
    change_brain(q, &mut deps)
}

/// The Brain steps of a flow that already holds the question channel: the
/// wizard's `onFinish` after it created (not resumed) a phantom, the OpenClaw
/// import started in the wizard, and Configure's Brain row.
///
/// Returns the notice the bar ends on: the flow's own when it has one, else
/// `fallback` (the line the flow already landed, e.g. the created notice).
///
/// The landing goes out BEFORE the row returns, so the loop applies it before
/// the flow's `FlowDone` notice — `if (brainResult?.notice) setNotice(...)`
/// then `setScreen(...)` in `App.tsx`.
pub fn wizard_brain(
    persona: &str,
    landing: BrainLanding,
    fallback: &str,
    questions: &mut FlowQuestions,
) -> String {
    let result = {
        let mut bridge = QuestionBridge::new(questions);
        run_brain_setup(persona, &mut bridge)
    };
    questions.brain_landed(landing, result.landing_is_chat);
    wizard_notice(&result, fallback)
}

/// The notice a finished Brain setup leaves on the bar: the flow's own when it
/// has something to say, otherwise the line the flow already landed
/// (`if (brainResult?.notice) setNotice(brainResult.notice)`).
pub fn wizard_notice(result: &BrainOnboardingResult, fallback: &str) -> String {
    if result.notice.is_empty() {
        fallback.to_string()
    } else {
        result.notice.clone()
    }
}

/// `HostCommand::Configure(ConfigureAction::ChangeBrain)` — the Configure ->
/// Brain row on its own `tui-flow` thread. The same interview as the wizard's
/// brain steps; only a verified brain leaves the screen for chat.
///
/// The persona is the one the app has selected (`target.name` in `App.tsx`).
pub fn start_change_brain(
    shell: &mut Shell,
    persona: String,
    wake: impl Fn() + Send + 'static,
) -> Option<QuestionPump> {
    start_flow(shell, "brain", wake, move |questions| {
        wizard_brain(&persona, BrainLanding::Configure, "", questions)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine_scope::{run_in_engine_scope, EngineScope};
    use crate::tui::app::RouterOptions;
    use crate::tui::app_dispatch::HostCommand;
    use crate::tui::app_questions::QuestionHost;
    use crate::tui::ask::AskRequest;
    use crate::tui::brain_test::{BrainTestRequest, BrainTestResult};
    use crate::tui::choose::ChooseRequest;
    use crate::tui::confirm::ConfirmRequest;
    use crate::tui::search_list::SearchListRequest;
    use std::collections::VecDeque;

    /// A question host with canned answers that records what it was asked.
    #[derive(Default)]
    struct Questions {
        choices: VecDeque<Option<String>>,
    }

    impl QuestionHost for Questions {
        fn ask_confirm(&mut self, _request: ConfirmRequest) -> bool {
            false
        }
        fn ask_value(&mut self, _request: AskRequest) -> Option<String> {
            None
        }
        fn ask_choice(&mut self, _request: ChooseRequest) -> Option<String> {
            self.choices.pop_front().flatten()
        }
        fn ask_search(&mut self, _request: SearchListRequest) -> Option<String> {
            None
        }
        fn ask_brain_test(
            &mut self,
            _request: BrainTestRequest,
            _probe: &mut dyn FnMut() -> crate::tui::app_questions::ProbeAnswer,
        ) -> BrainTestResult {
            BrainTestResult::Failure {
                retry: false,
                detail: String::new(),
            }
        }
        fn note(&mut self, _title: &str, _body: &str) {}
    }

    /// The host the threaded tests run on: a scratch config home, data home
    /// and persona directory, inside an engine scope so no real host is
    /// touched.
    fn on_a_host(config_toml: &str, body: impl FnOnce()) {
        let _env = crate::paths::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cleared: Vec<(&str, Option<String>)> = ["PI_API_KEY", "OPENROUTER_API_KEY"]
            .into_iter()
            .map(|name| (name, std::env::var(name).ok()))
            .collect();
        for (name, _) in &cleared {
            std::env::remove_var(name);
        }
        let dir = tempfile::tempdir().unwrap();
        let at = |d: &str| dir.path().join(d);
        let config_home = at("config");
        let data_home = at("data");
        let state_home = at("state");
        let config_path = config_home.join("phantombot").join("config.toml");
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        std::fs::write(&config_path, config_toml).unwrap();
        let persona_dir = data_home.join("phantombot").join("personas").join("lena");
        std::fs::create_dir_all(&persona_dir).unwrap();
        let scope = EngineScope {
            config_home: config_home.display().to_string(),
            data_home: data_home.display().to_string(),
            state_home: state_home.display().to_string(),
            ..Default::default()
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_in_engine_scope(scope, body)
        }));
        for (name, value) in cleared {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }

    fn shell() -> Shell {
        Shell::new(RouterOptions {
            start_persona: Some("lena".to_string()),
            default_persona: "lena".to_string(),
            ..Default::default()
        })
    }

    #[test]
    fn an_unreadable_persona_config_lands_the_setup_failed_notice() {
        on_a_host("this is not toml = = =", || {
            let mut host = Questions::default();
            let mut bridge = QuestionBridge::new(&mut host);
            let result = run_brain_setup("lena", &mut bridge);
            assert!(!result.landing_is_chat, "no config, no verified brain");
            assert!(
                result.notice.starts_with("brain setup failed: "),
                "got {:?}",
                result.notice
            );
            assert!(
                host.choices.is_empty(),
                "an unreadable persona is never asked a question"
            );
        });
    }

    #[test]
    fn start_change_brain_asks_the_primary_brain_and_an_esc_skips_without_moving() {
        on_a_host("default_persona = \"lena\"\n", || {
            use crate::tui::question_queue::ScreenQuestion;
            let mut sh = shell();
            let pump =
                start_change_brain(&mut sh, "lena".to_string(), || {}).expect("the row starts");
            assert!(sh.router.prompting(), "the latch is up while the row runs");
            let question = pump.next_question().expect("the picker is asked");
            let ScreenQuestion::Choice(request) = &question else {
                panic!("expected a Choose screen, got {question:?}");
            };
            assert_eq!(request.title, "Primary brain for lena");
            assert!(
                request.options.iter().any(|o| o.value == "skip"),
                "Skip stays the way out: {:?}",
                request.options
            );
            assert!(sh.park_question(question));
            // esc on the primary picker: skip, and the screen stays put.
            assert!(pump.answer_command(&HostCommand::Choose(None)));

            let landed = pump.next_question().expect("the landing is sent");
            assert_eq!(
                landed,
                ScreenQuestion::BrainLanded {
                    landing: BrainLanding::Configure,
                    landing_is_chat: false,
                }
            );
            assert!(sh.park_question(landed));
            assert_eq!(sh.router.screen(), crate::tui::app::Screen::Chat);

            let done = pump.next_question().expect("the row ends");
            assert_eq!(
                done,
                ScreenQuestion::FlowDone(
                    "no brain yet — Configure's Brain row (marked required) finishes setup"
                        .to_string()
                )
            );
            assert!(sh.park_question(done));
            assert_eq!(
                sh.router.notice(),
                Some("no brain yet — Configure's Brain row (marked required) finishes setup")
            );
            assert!(!sh.router.prompting());
            assert_eq!(
                sh.router.screen(),
                crate::tui::app::Screen::Chat,
                "an unverified brain never lands chat"
            );
        });
    }

    #[test]
    fn a_skipped_setup_on_configure_stays_on_configure() {
        on_a_host("default_persona = \"lena\"\n", || {
            use crate::tui::app::{Screen, StartScreen};
            let mut sh = Shell::new(RouterOptions {
                start_persona: Some("lena".to_string()),
                start_screen: Some(StartScreen::Configure),
                default_persona: "lena".to_string(),
                ..Default::default()
            });
            assert_eq!(sh.router.screen(), Screen::Persona);
            let pump =
                start_change_brain(&mut sh, "lena".to_string(), || {}).expect("the row starts");
            let question = pump.next_question().expect("the picker is asked");
            assert!(sh.park_question(question));
            assert!(pump.answer_command(&HostCommand::Choose(None)));
            let landed = pump.next_question().expect("the landing is sent");
            assert!(sh.park_question(landed));
            let done = pump.next_question().expect("the row ends");
            assert!(sh.park_question(done));
            assert_eq!(sh.router.screen(), Screen::Persona);
            assert!(!sh.router.prompting());
        });
    }

    #[test]
    fn a_brain_notice_replaces_the_flow_s_line_only_when_it_has_something_to_say() {
        let verified = BrainOnboardingResult {
            landing_is_chat: true,
            notice: "brain verified: Native".to_string(),
        };
        assert_eq!(
            wizard_notice(&verified, "created /p/personas/atlas · identity.json"),
            "brain verified: Native"
        );
        let silent = BrainOnboardingResult {
            landing_is_chat: false,
            notice: String::new(),
        };
        assert_eq!(
            wizard_notice(&silent, "created /p/personas/atlas · identity.json"),
            "created /p/personas/atlas · identity.json"
        );
    }
}
