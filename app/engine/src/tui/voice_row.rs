//! The live Configure → Voice row (`changeVoice` in `src/tui/App.tsx`), R8b.
//!
//! Configure → Voice opens the provider picker ([`voice_prompt`]) and runs the
//! walkthrough the `phantombot voice` CLI runs ([`super::voice_flow`]) on the
//! screen bridge — key keep/replace, voice ID, model and voice for an
//! OpenAI-compatible endpoint, the live checks before anything is stored — then
//! asks the confirm that spells out the consequence
//! ([`super::actions::describe_voice_change`]) and writes the block through the
//! CLI's own path ([`super::actions::apply_voice`]). Nothing is previewed: the
//! phantom's first spoken turn is the audition.
//!
//! A save ends on `maybePromptRestart` (`maybe_prompt_restart`): the voice
//! block is read on the next service spawn, so the restart is offered only
//! when something was actually SAVED.
//!
//! The answers that stop before the write carry `changeVoice`'s own notices
//! from [`super::app_settings`]: `voice unchanged`, `voice unchanged —
//! <rejected>`, and `voice failed: <error>` for a failure before the flow
//! (the config that cannot be read).
//!
//! Nothing here touches the terminal: the questions go through
//! [`VoiceRowQuestions`] (the screen bridge in the app, canned answers in a
//! test), the live checks through [`VoiceFlowDeps`] (the CLI's own probes in
//! the app, a scripted stub in a test) and the write through [`ActionDeps`]
//! (the live CLI paths in the app, a recording fake in a test).

use crate::cli_prompt::{ChoosePrompt, ConfirmPrompt, Prompter, ValuePrompt};
use crate::cli_restart::maybe_prompt_restart;
use crate::config::Config;
use crate::services::lifecycle::ServiceControl;
use crate::voice::{VoiceHttp, VoiceProvider};
use crate::voice_cli::{voice_config_from, LiveVoiceFlowDeps};

use super::actions::{self, ActionDeps, LiveActionDeps};
use super::app_flow::start_flow;
use super::app_questions::QuestionBridge;
use super::app_settings::{
    voice_applied_notice, voice_confirm, voice_failed, voice_gate, voice_prompt, VoiceGate,
};
use super::app_shell::Shell;
use super::choose::ChooseRequest;
use super::confirm::{ConfirmRequest, Consequence as ScreenConsequence};
use super::question_queue::QuestionPump;
use super::voice_flow::{configure_voice, VoiceFlowDeps, VoiceQuestions};

/// `changeVoice`'s questions: the flow's own ([`VoiceQuestions`]) plus the two
/// the row itself raises — the provider picker before the flow, and the write
/// confirm (and the restart prompt) after it.
pub trait VoiceRowQuestions: VoiceQuestions {
    /// `askChoice` for the provider picker: the picked value, or `None` when
    /// the user backed out (esc).
    fn pick_provider(&mut self, request: ChooseRequest) -> Option<String>;
    /// `askConfirmValue` — yes/no; esc is the same answer as No.
    fn ask_confirm(&mut self, request: ConfirmRequest) -> bool;
}

impl VoiceRowQuestions for QuestionBridge<'_> {
    fn pick_provider(&mut self, request: ChooseRequest) -> Option<String> {
        QuestionBridge::ask_choice(self, request)
    }

    fn ask_confirm(&mut self, request: ConfirmRequest) -> bool {
        QuestionBridge::ask_confirm(self, request)
    }
}

/// `changeVoice` — the Configure → Voice row, from the provider picker to the
/// notice.
///
/// Returns the notice the bar ends on, or `None` when the write confirm was
/// declined (No or esc): nothing is written and the bar keeps its notice.
pub fn change_voice(
    persona: &str,
    config: &Config,
    q: &mut dyn VoiceRowQuestions,
    flow_deps: &mut dyn VoiceFlowDeps,
    deps: &mut dyn ActionDeps,
    svc: &mut dyn ServiceControl,
) -> Option<String> {
    let current = flow_deps
        .existing()
        .map(|voice| voice.provider)
        .unwrap_or(VoiceProvider::None);
    // esc on the picker is "did nothing" — no walkthrough, no write.
    let Some(pick) = q.pick_provider(voice_prompt(persona, current)) else {
        return Some("voice unchanged".to_string());
    };
    let Some(provider) = VoiceProvider::parse(&pick) else {
        return Some("voice unchanged".to_string());
    };

    let result = configure_voice(persona, provider, q, flow_deps);
    let gate = voice_gate(result.as_ref());
    let (voice, api_key, summary) = match gate {
        VoiceGate::Proceed {
            voice,
            api_key,
            summary,
        } => (voice, api_key, summary),
        other => return other.notice(),
    };

    // The restart offer below belongs to a SAVE, not to a visit — a cancelled
    // confirm must not fire it.
    let consequence = actions::describe_voice_change(voice);
    if !q.ask_confirm(voice_confirm(persona, summary, &consequence)) {
        return None;
    }
    let outcome = actions::apply_voice(config, persona, voice, api_key, deps);
    let notice = voice_applied_notice(summary, outcome.ok, outcome.error.as_deref());
    if !outcome.ok {
        return Some(notice);
    }

    // Same post-apply hook the CLI runs: the voice block is read on the next
    // service spawn, so offer the restart when something was saved. A daemon
    // that is not running leaves the saved notice in place.
    let mut prompter = RestartPrompter { q, notice: None };
    maybe_prompt_restart(svc, &mut prompter);
    Some(prompter.notice.unwrap_or(notice))
}

/// The restart prompt (`maybePromptRestart`'s `askConfirmValue` callback and
/// the `note` that lands its answer on the notice bar).
struct RestartPrompter<'a> {
    q: &'a mut dyn VoiceRowQuestions,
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
/// CLI's own live voice checks behind [`VoiceFlowDeps`], and [`change_voice`]
/// over the live write deps and the platform's service control.
///
/// The HTTP seam is injected so the network probes stay off the wire in a
/// test; [`run_change_voice`] wraps the real one.
fn row(persona: &str, q: &mut dyn VoiceRowQuestions, http: &mut dyn VoiceHttp) -> Option<String> {
    let config = match crate::config::load_for_persona(persona) {
        Ok(config) => config,
        Err(error) => return Some(voice_failed(&error.to_string())),
    };
    let existing = voice_config_from(&config.voice);
    let mut flow_deps = LiveVoiceFlowDeps::new(&config, persona, &existing, http);
    let mut service = crate::services::platform::default_service_control();
    change_voice(
        persona,
        &config,
        q,
        &mut flow_deps,
        &mut LiveActionDeps,
        &mut *service,
    )
}

/// The live `changeVoice(target)` row: returns the notice the bar ends on.
pub fn run_change_voice(persona: &str, q: &mut dyn VoiceRowQuestions) -> Option<String> {
    let mut http = crate::voice::LiveVoiceHttp;
    row(persona, q, &mut http)
}

/// [`run_change_voice`] with the HTTP seam injected (tests).
pub fn run_change_voice_with(
    persona: &str,
    q: &mut dyn VoiceRowQuestions,
    http: &mut dyn VoiceHttp,
) -> Option<String> {
    row(persona, q, http)
}

/// `HostCommand::Configure(ConfigureAction::ChangeVoice)` — the row on its
/// own `tui-flow` thread: the questions go through the app's question bridge
/// ([`QuestionBridge`]) and the loop parks them on their screens, exactly like
/// every other flow-backed row ([`start_flow`]).
///
/// The persona is the one the app has selected (`target.name` in `App.tsx`);
/// the service control is built on the worker thread, where it is used.
pub fn start_change_voice(
    shell: &mut Shell,
    persona: String,
    wake: impl Fn() + Send + 'static,
) -> Option<QuestionPump> {
    start_flow(shell, "voice", wake, move |questions| {
        let mut bridge = QuestionBridge::new(questions);
        run_change_voice(&persona, &mut bridge).unwrap_or_default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli_restart::testing::FakeService;
    use crate::cli_restart::RESTART_QUESTION;
    use crate::decision_model_cli::SetSecretResult;
    use crate::memory::embed_job::EmbedProgress;
    use crate::services::lifecycle::{restart_command, ServiceControlResult};
    use crate::state::State;
    use crate::tui::app::RouterOptions;
    use crate::tui::app_dispatch::HostCommand;
    use crate::tui::app_questions::ProbeAnswer;
    use crate::tui::ask::AskRequest;
    use crate::tui::brain_test::{BrainTestRequest, BrainTestResult};
    use crate::tui::chat_session::testing::test_config;
    use crate::tui::choose::ChooseRequest;
    use crate::tui::decision_model_flow::DecisionModelConfigUpdate;
    use crate::tui::memory_flow::EmbeddingConfigUpdate;
    use crate::tui::question_queue::ScreenQuestion;
    use crate::tui::search_list::SearchListRequest;
    use crate::tui::voice_flow::{
        ChooseInput, ConfirmInput, KeyValidation, SearchAnswer, StoredCredential, ValueInput,
    };
    use crate::voice::{
        OpenAIAudioModality, OpenAIAudioModelOption, OpenAIVoiceCheck, VoiceConfig,
    };
    use std::collections::VecDeque;
    use std::io::Write;
    use std::path::Path;

    /// A question host with canned answers that records what it was asked.
    #[derive(Default)]
    struct Questions {
        picks: VecDeque<Option<String>>,
        choices: VecDeque<Option<String>>,
        values: VecDeque<Option<String>>,
        confirms: VecDeque<bool>,
        asked_picker: Vec<ChooseRequest>,
        asked_choices: Vec<ChooseInput>,
        asked_values: Vec<ValueInput>,
        asked_confirms: Vec<ConfirmRequest>,
    }

    impl Questions {
        fn new(
            picks: Vec<Option<&str>>,
            choices: Vec<Option<&str>>,
            values: Vec<Option<&str>>,
            confirms: Vec<bool>,
        ) -> Self {
            Questions {
                picks: picks.into_iter().map(|c| c.map(str::to_string)).collect(),
                choices: choices.into_iter().map(|c| c.map(str::to_string)).collect(),
                values: values.into_iter().map(|c| c.map(str::to_string)).collect(),
                confirms: confirms.into(),
                ..Default::default()
            }
        }
    }

    impl VoiceQuestions for Questions {
        fn choose(&mut self, input: ChooseInput) -> Option<String> {
            self.asked_choices.push(input);
            self.choices.pop_front().flatten()
        }
        fn value(&mut self, input: ValueInput) -> Option<String> {
            self.asked_values.push(input);
            self.values.pop_front().flatten()
        }
        fn confirm(&mut self, input: ConfirmInput) -> Option<bool> {
            let _ = input;
            Some(self.confirms.pop_front().unwrap_or(false))
        }
        fn search(&mut self, _input: ChooseInput) -> SearchAnswer {
            SearchAnswer::Unsupported
        }
    }

    impl VoiceRowQuestions for Questions {
        fn pick_provider(&mut self, request: ChooseRequest) -> Option<String> {
            self.asked_picker.push(request);
            self.picks.pop_front().flatten()
        }
        fn ask_confirm(&mut self, request: ConfirmRequest) -> bool {
            self.asked_confirms.push(request);
            self.confirms.pop_front().unwrap_or(false)
        }
    }

    /// The flow's live checks, scripted.
    struct Flow {
        existing: VoiceConfig,
        validate: KeyValidation,
        stored: Option<StoredCredential>,
    }

    impl Flow {
        fn new(existing: VoiceConfig) -> Self {
            Flow {
                existing,
                validate: KeyValidation::Ok,
                stored: None,
            }
        }
    }

    impl VoiceFlowDeps for Flow {
        fn existing(&self) -> Option<&VoiceConfig> {
            Some(&self.existing)
        }
        fn find_credential(
            &mut self,
            _provider: VoiceProvider,
            _base_url: Option<&str>,
        ) -> Option<StoredCredential> {
            self.stored.clone()
        }
        fn validate_key(
            &mut self,
            _provider: VoiceProvider,
            _key: &str,
            _base_url: Option<&str>,
        ) -> KeyValidation {
            self.validate.clone()
        }
        fn probe_models(
            &mut self,
            _key: &str,
            _base_url: &str,
            _modality: OpenAIAudioModality,
        ) -> Vec<OpenAIAudioModelOption> {
            Vec::new()
        }
        fn probe_voices(&mut self, _key: &str, _base_url: &str, _model: &str) -> Vec<String> {
            Vec::new()
        }
        fn check_voice(
            &mut self,
            _key: &str,
            _base_url: &str,
            _model: &str,
            _voice: &str,
        ) -> OpenAIVoiceCheck {
            OpenAIVoiceCheck::Ok
        }
    }

    /// The recording action deps: the voice write and the listener restart
    /// are logged.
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
            persona: &str,
            voice: &VoiceConfig,
            api_key: Option<&str>,
        ) -> Result<(), String> {
            self.calls.push(format!(
                "apply_voice_config:{persona}:{}:{}",
                voice.provider.as_str(),
                api_key.unwrap_or("-")
            ));
            self.write.clone()
        }
        fn apply_decision_model_config(
            &mut self,
            _config: &Config,
            _persona: &str,
            _update: &DecisionModelConfigUpdate,
        ) -> Result<(), String> {
            Ok(())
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

    fn config() -> Config {
        let mut config = test_config(
            Path::new("/tmp/personas").to_path_buf(),
            Path::new("/tmp/memory.sqlite").to_path_buf(),
        );
        config.default_persona = "lena".to_string();
        config
    }

    fn existing(provider: VoiceProvider) -> VoiceConfig {
        VoiceConfig {
            key_env: None,
            tts: None,
            stt: None,
            provider,
            elevenlabs: None,
            openai_compatible: None,
            azure_edge: None,
            stt_timeout_ms: None,
        }
    }

    fn active_service() -> FakeService {
        FakeService {
            active: true,
            ..Default::default()
        }
    }

    // --- the picker ---------------------------------------------------------

    #[test]
    fn the_picker_marks_the_current_provider_and_starts_there() {
        let mut q = Questions::new(vec![None], vec![], vec![], vec![]);
        let mut flow = Flow::new(existing(VoiceProvider::ElevenLabs));
        let mut deps = FakeDeps::default();
        let mut svc = active_service();
        let notice = change_voice("lena", &config(), &mut q, &mut flow, &mut deps, &mut svc);
        assert_eq!(notice.as_deref(), Some("voice unchanged"));
        let picker = &q.asked_picker[0];
        assert_eq!(picker.title, "Voice for lena");
        assert_eq!(picker.initial.as_deref(), Some("elevenlabs"));
        assert_eq!(
            picker
                .options
                .iter()
                .map(|o| (o.value.as_str(), o.label.as_str(), o.hint.as_deref()))
                .collect::<Vec<_>>(),
            vec![
                (
                    "elevenlabs",
                    "ElevenLabs",
                    Some("current · premium · paid (API key required)")
                ),
                (
                    "openai-compatible",
                    "OpenAI Compatible",
                    Some("paid (API key required)")
                ),
                ("none", "None — disable TTS/STT", Some("text only")),
            ]
        );
        assert!(q.asked_confirms.is_empty());
        assert!(deps.calls.is_empty());
        assert!(svc.calls.is_empty());
    }

    #[test]
    fn an_unparseable_pick_writes_nothing() {
        let mut q = Questions::new(vec![Some("azure_edge")], vec![], vec![], vec![]);
        let mut flow = Flow::new(existing(VoiceProvider::None));
        let mut deps = FakeDeps::default();
        let mut svc = active_service();
        // azure_edge is read-only: the flow rejects it before any write.
        let notice = change_voice("lena", &config(), &mut q, &mut flow, &mut deps, &mut svc);
        assert_eq!(
            notice.as_deref(),
            Some("voice unchanged — Azure Edge TTS was removed; choose another provider")
        );
        assert!(deps.calls.is_empty());
        assert!(svc.calls.is_empty());
    }

    // --- provider none: the short path --------------------------------------

    #[test]
    fn none_is_offered_confirmed_and_saved_then_offers_the_restart() {
        let mut q = Questions::new(vec![Some("none")], vec![], vec![], vec![true, true]);
        let mut flow = Flow::new(existing(VoiceProvider::ElevenLabs));
        let mut deps = FakeDeps::default();
        let mut svc = active_service();
        let notice = change_voice("lena", &config(), &mut q, &mut flow, &mut deps, &mut svc);

        // The write confirm speaks the consequence and comes before the write.
        let write = &q.asked_confirms[0];
        assert_eq!(write.title, "Set lena's voice to voice off?");
        assert_eq!(
            write.consequence.summary.as_deref(),
            Some("validates the key, then restarts the voice listener")
        );
        assert!(write.consequence.restarts);
        assert!(!write.consequence.long_running);
        assert!(!write.danger);

        assert_eq!(
            deps.calls,
            vec!["apply_voice_config:lena:none:-", "restart_service"]
        );

        // A save is followed by the restart question.
        let restart = &q.asked_confirms[1];
        assert_eq!(restart.title, RESTART_QUESTION);
        assert!(restart.consequence.restarts);
        assert!(restart.consequence.summary.is_none());
        assert!(restart.consequence.detail.is_none());
        assert!(!restart.danger);
        assert_eq!(svc.calls, vec!["rerender", "restart"]);
        assert_eq!(notice.as_deref(), Some("Restart: restarted"));
    }

    #[test]
    fn a_declined_restart_lands_the_skip_note() {
        let mut q = Questions::new(vec![Some("none")], vec![], vec![], vec![true, false]);
        let mut flow = Flow::new(existing(VoiceProvider::None));
        let mut deps = FakeDeps::default();
        let mut svc = active_service();
        let notice = change_voice("lena", &config(), &mut q, &mut flow, &mut deps, &mut svc);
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
        let mut q = Questions::new(vec![Some("none")], vec![], vec![], vec![true]);
        let mut flow = Flow::new(existing(VoiceProvider::None));
        let mut deps = FakeDeps::default();
        let mut svc = FakeService::default();
        let notice = change_voice("lena", &config(), &mut q, &mut flow, &mut deps, &mut svc);
        assert_eq!(notice.as_deref(), Some("voice saved: voice off"));
        assert_eq!(q.asked_confirms.len(), 1);
        // The unit upgrade always runs; a stopped daemon asks nothing.
        assert_eq!(svc.calls, vec!["rerender"]);
    }

    #[test]
    fn a_declined_write_confirm_writes_nothin_and_never_offers_a_restart() {
        let mut q = Questions::new(vec![Some("none")], vec![], vec![], vec![false]);
        let mut flow = Flow::new(existing(VoiceProvider::None));
        let mut deps = FakeDeps::default();
        let mut svc = active_service();
        let notice = change_voice("lena", &config(), &mut q, &mut flow, &mut deps, &mut svc);
        assert_eq!(notice, None);
        assert!(deps.calls.is_empty());
        assert_eq!(q.asked_confirms.len(), 1);
        assert!(svc.calls.is_empty());
    }

    // --- elevenlabs: the flow asked on screens -------------------------------

    #[test]
    fn elevenlabs_asks_the_key_and_voice_and_saves_the_block() {
        let mut q = Questions::new(
            vec![Some("elevenlabs")],
            vec![],
            vec![Some("el-key-1"), Some("abc123")],
            vec![true, true],
        );
        let mut flow = Flow::new(existing(VoiceProvider::None));
        let mut deps = FakeDeps::default();
        let mut svc = active_service();
        let notice = change_voice("lena", &config(), &mut q, &mut flow, &mut deps, &mut svc);

        let key_box = &q.asked_values[0];
        assert_eq!(key_box.title, "ElevenLabs API key for lena");
        assert!(key_box.masked, "the key must never be echoed on screen");
        let voice_box = &q.asked_values[1];
        assert_eq!(voice_box.title, "ElevenLabs voice ID for lena");
        assert!(!voice_box.masked);

        assert_eq!(
            q.asked_confirms[0].title,
            "Set lena's voice to elevenlabs · abc123?"
        );
        // The key is handed to the write path, never into the notice.
        assert_eq!(
            deps.calls,
            vec![
                "apply_voice_config:lena:elevenlabs:el-key-1",
                "restart_service"
            ]
        );
        assert!(!notice.as_deref().unwrap_or("").contains("el-key-1"));
        assert_eq!(notice.as_deref(), Some("Restart: restarted"));
    }

    #[test]
    fn a_rejected_elevenlabs_key_is_stated_and_never_written() {
        let mut q = Questions::new(
            vec![Some("elevenlabs")],
            vec![],
            vec![Some("bad-key")],
            vec![],
        );
        let mut flow = Flow::new(existing(VoiceProvider::None));
        flow.validate = KeyValidation::Err {
            error: "401 Unauthorized".to_string(),
        };
        let mut deps = FakeDeps::default();
        let mut svc = active_service();
        let notice = change_voice("lena", &config(), &mut q, &mut flow, &mut deps, &mut svc);
        assert_eq!(
            notice.as_deref(),
            Some("voice unchanged — 401 Unauthorized")
        );
        assert!(q.asked_confirms.is_empty());
        assert!(deps.calls.is_empty());
        assert!(svc.calls.is_empty());
    }

    #[test]
    fn backing_out_of_the_key_box_changes_nothing() {
        let mut q = Questions::new(vec![Some("elevenlabs")], vec![], vec![None], vec![]);
        let mut flow = Flow::new(existing(VoiceProvider::None));
        let mut deps = FakeDeps::default();
        let mut svc = active_service();
        let notice = change_voice("lena", &config(), &mut q, &mut flow, &mut deps, &mut svc);
        assert_eq!(notice.as_deref(), Some("voice unchanged"));
        assert!(q.asked_confirms.is_empty());
        assert!(deps.calls.is_empty());
    }

    #[test]
    fn a_stored_key_is_offered_back_instead_of_asked_again() {
        let mut q = Questions::new(
            vec![Some("elevenlabs")],
            vec![Some("keep")],
            vec![Some("abc123")],
            vec![true],
        );
        let mut flow = Flow::new(existing(VoiceProvider::ElevenLabs));
        flow.stored = Some(StoredCredential {
            name: "PHANTOMBOT_ELEVENLABS_API_KEY".to_string(),
            value: "stored-value".to_string(),
            needs_write: false,
        });
        let mut deps = FakeDeps::default();
        let mut svc = FakeService::default();
        let notice = change_voice("lena", &config(), &mut q, &mut flow, &mut deps, &mut svc);
        assert_eq!(notice.as_deref(), Some("voice saved: elevenlabs · abc123"));
        // Only the voice ID is typed; the kept key leaves the stored one alone.
        assert_eq!(q.asked_values.len(), 1);
        assert_eq!(
            deps.calls,
            vec!["apply_voice_config:lena:elevenlabs:-", "restart_service"]
        );
    }

    // --- the write fails ------------------------------------------------------

    #[test]
    fn a_failed_write_lands_its_error_and_never_offers_a_restart() {
        let mut q = Questions::new(vec![Some("none")], vec![], vec![], vec![true]);
        let mut flow = Flow::new(existing(VoiceProvider::None));
        let mut deps = FakeDeps {
            write: Err("could not write config.toml".to_string()),
            ..Default::default()
        };
        let mut svc = active_service();
        let notice = change_voice("lena", &config(), &mut q, &mut flow, &mut deps, &mut svc);
        assert_eq!(
            notice.as_deref(),
            Some("failed: could not write config.toml")
        );
        assert_eq!(
            q.asked_confirms.len(),
            1,
            "no restart prompt after a failed write"
        );
        assert!(svc.calls.is_empty());
    }

    // --- the row on its tui-flow thread ---------------------------------------

    #[test]
    fn run_change_voice_with_a_scripted_host_answers_through_the_bridge() {
        // A host answering the picker with "none" and both confirms with Yes.
        #[derive(Default)]
        struct Host {
            picks: VecDeque<Option<String>>,
            confirms: VecDeque<bool>,
        }
        impl crate::tui::app_questions::QuestionHost for Host {
            fn ask_confirm(&mut self, _request: ConfirmRequest) -> bool {
                self.confirms.pop_front().unwrap_or(false)
            }
            fn ask_value(&mut self, _request: AskRequest) -> Option<String> {
                None
            }
            fn ask_choice(&mut self, _request: ChooseRequest) -> Option<String> {
                self.picks.pop_front().flatten()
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
        let mut host = Host {
            picks: VecDeque::from(vec![Some("none".to_string())]),
            confirms: VecDeque::from(vec![false]),
        };
        let mut bridge = QuestionBridge::new(&mut host);
        let q: &mut dyn VoiceRowQuestions = &mut bridge;
        let mut flow = Flow::new(existing(VoiceProvider::None));
        let mut deps = FakeDeps::default();
        let mut svc = active_service();
        let notice = change_voice("lena", &config(), q, &mut flow, &mut deps, &mut svc);
        // The write confirm was answered No through the bridge.
        assert_eq!(notice, None);
        assert!(deps.calls.is_empty());
    }

    #[test]
    fn start_change_voice_parks_the_picker_and_lands_the_notice() {
        let mut shell = Shell::new(RouterOptions {
            start_persona: Some("lena".to_string()),
            default_persona: "lena".to_string(),
            ..Default::default()
        });
        let pump = start_change_voice(&mut shell, "lena".to_string(), || {}).expect("pump");
        assert!(shell.router.prompting(), "the latch goes up with the flow");
        let parked = pump.next_question().expect("the picker is asked");
        let ScreenQuestion::Choice(request) = &parked else {
            panic!("the provider picker is parked first, got {parked:?}");
        };
        assert_eq!(request.title, "Voice for lena");
        assert!(shell.park_question(parked));
        // Answer with esc: the flow ends "voice unchanged".
        assert!(pump.answer_command(&HostCommand::Choose(None)));
        let done = pump.next_question().expect("the flow ends");
        assert_eq!(
            done,
            ScreenQuestion::FlowDone("voice unchanged".to_string())
        );
    }
}
