//! The live Configure → Memory row (`changeMemory` in `src/tui/App.tsx`), R8b.
//!
//! Configure → Memory opens the embeddings walkthrough
//! ([`super::memory_flow::configure_memory`]) on the screen bridge — provider
//! picker, key or endpoint entry, the live one-token check — then asks the
//! confirm that spells out the consequence
//! ([`super::actions::describe_embedding_change`]) and writes the block
//! through the CLI's own path, re-embedding the index when the space changed
//! ([`super::actions::apply_embedding`]).
//!
//! The answers that stop before the write carry `changeMemory`'s own notices
//! from [`super::app_settings`]: `memory unchanged`, `memory unchanged —
//! rejected: <error>`, `memory unchanged — already set`.
//!
//! Nothing here touches the terminal: the questions go through
//! [`MemoryRowQuestions`] (the screen bridge in the app, canned answers in a
//! test) and the write through [`ActionDeps`] (the live CLI paths in the app,
//! a recording fake in a test).

use crate::config::Config;
use crate::embedding_cli::{embeddings_config_from, EmbeddingCliDeps, LiveEmbeddingDeps};

use super::actions::{self, ActionDeps, ApplyEmbeddingInput, EmbeddingChange, LiveActionDeps};
use super::app_flow::start_flow;
use super::app_questions::QuestionBridge;
use super::app_settings::{
    memory_applied_notice, memory_confirm, memory_failed, memory_gate, MemoryGate,
};
use super::app_shell::Shell;
use super::confirm::ConfirmRequest;
use super::memory_flow::{
    configure_memory, embedding_update_equals, EmbedResult, EmbeddingsConfig, MemoryFlowDeps,
    MemoryQuestions, OpenAiCompatibleConfigUpdate,
};
use super::question_queue::QuestionPump;
use super::reembed::ReembedState;

/// `changeMemory`'s questions: the flow's own ([`MemoryQuestions`]) plus the
/// confirm that guards the write — the row raises that one after the flow
/// returned, so it is not part of the flow's own questions.
pub trait MemoryRowQuestions: MemoryQuestions {
    /// `askConfirmValue` — yes/no; esc is the same answer as No.
    fn confirm(&mut self, request: ConfirmRequest) -> bool;
    /// `setReembed({ space, state })` before the write.
    fn reembed_opened(&mut self, space: &str, state: ReembedState);
    /// `onProgress` — `setReembed(prev => ...)`.
    fn reembed_progress(&mut self, state: ReembedState);
    /// `setReembed(undefined)` after the write returned.
    fn reembed_closed(&mut self);
}

impl MemoryRowQuestions for QuestionBridge<'_> {
    fn confirm(&mut self, request: ConfirmRequest) -> bool {
        self.ask_confirm(request)
    }

    fn reembed_opened(&mut self, space: &str, state: ReembedState) {
        QuestionBridge::reembed_opened(self, space, state)
    }

    fn reembed_progress(&mut self, state: ReembedState) {
        QuestionBridge::reembed_progress(self, state)
    }

    fn reembed_closed(&mut self) {
        QuestionBridge::reembed_closed(self)
    }
}

/// The host's embeddings checks behind [`MemoryFlowDeps`]: the live one-token
/// embed and the stored-credential lookup are the CLI's own
/// ([`LiveEmbeddingDeps`]), so a key that fails its check never reaches the
/// config.
struct LiveMemoryFlowDeps<'a> {
    config: &'a Config,
    persona: &'a str,
    existing: EmbeddingsConfig,
    cli: LiveEmbeddingDeps,
}

impl MemoryFlowDeps for LiveMemoryFlowDeps<'_> {
    fn existing(&self) -> &EmbeddingsConfig {
        &self.existing
    }

    fn validate_gemini(&mut self, api_key: &str) -> EmbedResult {
        self.cli.validate_gemini(api_key)
    }

    fn validate_openai(&mut self, settings: &OpenAiCompatibleConfigUpdate) -> EmbedResult {
        self.cli.validate_openai(settings)
    }

    fn find_openai_credential(&mut self, base_url: &str) -> Option<String> {
        self.cli
            .find_openai_credential(self.config, self.persona, base_url)
    }
}

/// `changeMemory(target)` over injected deps: the flow, the gate, the confirm
/// and the write ([`super::actions::apply_embedding`]).
///
/// Returns the notice the bar ends on, or `None` when the confirm was
/// declined (No or esc): nothing is written and the bar keeps its notice.
pub fn change_memory(
    persona: &str,
    config: &Config,
    fingerprint: Option<&str>,
    indexed_total: Option<u64>,
    q: &mut dyn MemoryRowQuestions,
    flow_deps: &mut dyn MemoryFlowDeps,
    deps: &mut dyn ActionDeps,
) -> Option<String> {
    let chosen = configure_memory(persona, q, flow_deps);
    let existing = flow_deps.existing().clone();
    let gate = memory_gate(chosen.as_ref(), |update| {
        embedding_update_equals(&existing, update)
    });
    let (update, summary) = match gate {
        MemoryGate::Proceed { update, summary } => (update.clone(), summary.to_string()),
        other => return other.notice(),
    };
    let change = EmbeddingChange {
        next: update,
        indexed_chunks: indexed_total,
    };
    let consequence = actions::describe_embedding_change(config, &change);
    if !q.confirm(memory_confirm(persona, &summary, &consequence)) {
        return None;
    }
    // The panel opens before the write (`setReembed({ space, state })`), the
    // job's progress facts move it (`setReembed(prev => ...)`), and the write
    // returning closes it (`setReembed(undefined)`) — the TS callback's
    // order, whether or not the space changed.
    let (space, start) = super::app_settings::memory_reembed_start(fingerprint, indexed_total);
    q.reembed_opened(&space, start.clone());
    let mut state = start;
    let mut out: Vec<u8> = Vec::new();
    let mut err: Vec<u8> = Vec::new();
    let result = {
        let mut on_progress = |progress: &crate::memory::embed_job::EmbedProgress| {
            state.done = progress.done.max(0) as u64;
            state.total = progress.total.max(0) as u64;
            state.path = progress.path.clone();
            q.reembed_progress(state.clone());
        };
        actions::apply_embedding(
            ApplyEmbeddingInput {
                config,
                persona,
                change: &change,
                on_progress: Some(&mut on_progress),
                out: &mut out,
                err: &mut err,
            },
            deps,
        )
    };
    q.reembed_closed();
    Some(memory_applied_notice(&result))
}

/// [`change_memory`] against the live config loader, the live embedding
/// checks and the live write path.
///
/// A config that cannot be read lands as `memory failed: <error>` — TS catches
/// the throw around the whole row handler. The re-embed's progress panel
/// (`setReembed` / `onProgress`) is the loop's, not the row's.
pub fn run_change_memory(
    persona: &str,
    fingerprint: Option<&str>,
    indexed_total: Option<u64>,
    q: &mut dyn MemoryRowQuestions,
) -> Option<String> {
    let config = match crate::config::load_for_persona(persona) {
        Ok(config) => config,
        Err(error) => return Some(memory_failed(&error.to_string())),
    };
    let mut flow_deps = LiveMemoryFlowDeps {
        config: &config,
        persona,
        existing: embeddings_config_from(&config.embeddings),
        cli: LiveEmbeddingDeps,
    };
    change_memory(
        persona,
        &config,
        fingerprint,
        indexed_total,
        q,
        &mut flow_deps,
        &mut LiveActionDeps,
    )
}

/// `HostCommand::Configure(ConfigureAction::Open(ConfigureTarget::Memory))` —
/// the row on its own `tui-flow` thread, its questions parked on their screens
/// by the loop through the app's question bridge ([`QuestionBridge`]).
///
/// The persona is the one the app has selected (`target.name` in `App.tsx`);
/// `indexed_total` is the persona's snapshot count for the confirm's estimate.
pub fn start_change_memory(
    shell: &mut Shell,
    persona: String,
    fingerprint: Option<String>,
    indexed_total: Option<u64>,
    wake: impl Fn() + Send + 'static,
) -> Option<QuestionPump> {
    start_flow(shell, "memory", wake, move |questions| {
        let mut bridge = QuestionBridge::new(questions);
        run_change_memory(&persona, fingerprint.as_deref(), indexed_total, &mut bridge)
            .unwrap_or_default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine_scope::{run_in_engine_scope, EngineScope};
    use crate::memory::embed_job::EmbedProgress;
    use crate::services::lifecycle::ServiceControlResult;
    use crate::state::State;
    use crate::tui::app::RouterOptions;
    use crate::tui::app_questions::QuestionHost;
    use crate::tui::ask::AskRequest;
    use crate::tui::brain_test::{BrainTestRequest, BrainTestResult};
    use crate::tui::chat_session::testing::test_config;
    use crate::tui::choose::ChooseRequest;
    use crate::tui::confirm::ConfirmRequest;
    use crate::tui::decision_model_flow::DecisionModelConfigUpdate;
    use crate::tui::memory_flow::{
        ChooseInput, EmbeddingConfigUpdate, SearchAnswer, ValueInput, GEMINI_DIMS, GEMINI_MODEL,
    };
    use crate::tui::search_list::SearchListRequest;
    use crate::voice::VoiceConfig;
    use serde_json::json;
    use std::collections::VecDeque;
    use std::io::Write;
    use std::path::Path;

    /// The flow's deps, with the network checks scripted.
    struct Flow {
        existing: EmbeddingsConfig,
        gemini: EmbedResult,
    }

    impl Flow {
        fn new(existing: EmbeddingsConfig) -> Self {
            Flow {
                existing,
                gemini: EmbedResult::Ok { dims: GEMINI_DIMS },
            }
        }
    }

    impl MemoryFlowDeps for Flow {
        fn existing(&self) -> &EmbeddingsConfig {
            &self.existing
        }
        fn validate_gemini(&mut self, _api_key: &str) -> EmbedResult {
            self.gemini.clone()
        }
        fn validate_openai(&mut self, _settings: &OpenAiCompatibleConfigUpdate) -> EmbedResult {
            EmbedResult::Ok { dims: 1536 }
        }
    }

    /// A question host with canned answers that records what it was asked.
    #[derive(Default)]
    struct Questions {
        choices: VecDeque<Option<String>>,
        values: VecDeque<Option<String>>,
        confirms: VecDeque<bool>,
        asked_choices: Vec<ChooseInput>,
        asked_values: Vec<ValueInput>,
        asked_confirms: Vec<ConfirmRequest>,
        reembed_events: Vec<String>,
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

    impl MemoryQuestions for Questions {
        fn choose(&mut self, input: ChooseInput) -> Option<String> {
            self.asked_choices.push(input);
            self.choices.pop_front().flatten()
        }
        fn value(&mut self, input: ValueInput) -> Option<String> {
            self.asked_values.push(input);
            self.values.pop_front().flatten()
        }
        fn search(&mut self, _input: ChooseInput) -> SearchAnswer {
            SearchAnswer::Unsupported
        }
    }

    impl MemoryRowQuestions for Questions {
        fn confirm(&mut self, request: ConfirmRequest) -> bool {
            self.asked_confirms.push(request);
            self.confirms.pop_front().unwrap_or(false)
        }
        fn reembed_opened(&mut self, space: &str, state: ReembedState) {
            self.reembed_events
                .push(format!("open {space} {} {}", state.done, state.total));
        }
        fn reembed_progress(&mut self, state: ReembedState) {
            self.reembed_events.push(format!(
                "progress {} {} {}",
                state.done, state.total, state.path
            ));
        }
        fn reembed_closed(&mut self) {
            self.reembed_events.push("close".to_string());
        }
    }

    /// The recording action deps: the config write and the re-embed are logged.
    struct FakeDeps {
        calls: Vec<String>,
        write: Result<(), String>,
        reembed_code: i32,
        progress: Vec<(i64, i64, String)>,
    }

    impl Default for FakeDeps {
        fn default() -> Self {
            FakeDeps {
                calls: Vec::new(),
                write: Ok(()),
                reembed_code: 0,
                progress: Vec::new(),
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
            persona: &str,
            update: &EmbeddingConfigUpdate,
        ) -> Result<(), String> {
            self.calls.push(format!(
                "apply_embedding_config:{persona}:{}",
                update.provider().as_str()
            ));
            self.write.clone()
        }
        fn run_reembed(
            &mut self,
            persona: &str,
            on_progress: Option<&mut dyn FnMut(&EmbedProgress)>,
            _out: &mut dyn Write,
            _err: &mut dyn Write,
        ) -> i32 {
            self.calls.push(format!("run_reembed:{persona}"));
            if let Some(on_progress) = on_progress {
                for (done, total, path) in &self.progress {
                    on_progress(&EmbedProgress {
                        done: *done,
                        total: *total,
                        path: path.clone(),
                    });
                }
            }
            self.reembed_code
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
        ) -> crate::decision_model_cli::SetSecretResult {
            crate::decision_model_cli::SetSecretResult {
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
        ) -> crate::decision_model_cli::SetSecretResult {
            crate::decision_model_cli::SetSecretResult {
                ok: true,
                persona: None,
                error: None,
            }
        }
        fn restart_service(&mut self) -> ServiceControlResult {
            ServiceControlResult {
                ok: true,
                stderr: None,
            }
        }
    }

    fn config_with(embeddings: serde_json::Value) -> Config {
        let mut config = test_config(
            Path::new("/tmp/personas").to_path_buf(),
            Path::new("/tmp/memory.sqlite").to_path_buf(),
        );
        config.default_persona = "lena".to_string();
        config.embeddings = embeddings;
        config
    }

    fn empty_config() -> Config {
        config_with(json!({"provider": "none"}))
    }

    fn gemini_config(key: &str) -> Config {
        config_with(json!({
            "provider": "gemini",
            "gemini": {"apiKey": key, "model": GEMINI_MODEL, "dims": GEMINI_DIMS}
        }))
    }

    #[test]
    fn a_cancelled_flow_leaves_memory_unchanged() {
        let config = empty_config();
        let mut q = Questions::new(vec![None], vec![], vec![]);
        let mut flow = Flow::new(embeddings_config_from(&config.embeddings));
        let mut deps = FakeDeps::default();
        let notice = change_memory("lena", &config, None, None, &mut q, &mut flow, &mut deps);
        assert_eq!(notice.as_deref(), Some("memory unchanged"));
        assert_eq!(q.asked_choices.len(), 1);
        assert_eq!(q.asked_choices[0].title, "Embeddings for lena");
        assert!(q.asked_confirms.is_empty(), "no confirm after a cancel");
        assert!(deps.calls.is_empty(), "nothing is written after a cancel");
    }

    #[test]
    fn a_rejected_key_lands_the_rejected_notice_and_writes_nothing() {
        let config = empty_config();
        let mut q = Questions::new(vec![Some("gemini")], vec![Some("bad-key")], vec![]);
        let mut flow = Flow::new(embeddings_config_from(&config.embeddings));
        flow.gemini = EmbedResult::Err {
            error: "API key not valid".to_string(),
        };
        let mut deps = FakeDeps::default();
        let notice = change_memory("lena", &config, None, None, &mut q, &mut flow, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("memory unchanged — rejected: API key not valid")
        );
        assert!(q.asked_confirms.is_empty(), "no confirm after a rejection");
        assert!(
            deps.calls.is_empty(),
            "nothing is written after a rejection"
        );
        // The key box is masked and never echoed back.
        assert!(q.asked_values[0].masked);
        assert_eq!(q.asked_values[0].title, "Gemini API key for lena");
    }

    #[test]
    fn keeping_the_stored_key_is_already_set() {
        let config = gemini_config("stored-key");
        let mut q = Questions::new(vec![Some("gemini"), Some("keep")], vec![], vec![]);
        let mut flow = Flow::new(embeddings_config_from(&config.embeddings));
        let mut deps = FakeDeps::default();
        let notice = change_memory("lena", &config, None, None, &mut q, &mut flow, &mut deps);
        assert_eq!(notice.as_deref(), Some("memory unchanged — already set"));
        assert!(
            q.asked_confirms.is_empty(),
            "no confirm when nothing changes"
        );
        assert!(deps.calls.is_empty(), "no write when nothing changes");
    }

    #[test]
    fn the_confirm_states_the_consequence_and_no_writes_nothing() {
        let config = gemini_config("old-key");
        let mut q = Questions::new(
            vec![Some("gemini"), Some("replace")],
            vec![Some("new-key")],
            vec![false],
        );
        let mut flow = Flow::new(embeddings_config_from(&config.embeddings));
        let mut deps = FakeDeps::default();
        let notice = change_memory(
            "lena",
            &config,
            None,
            Some(12_000),
            &mut q,
            &mut flow,
            &mut deps,
        );
        assert_eq!(notice, None, "a declined confirm leaves the bar alone");
        assert!(
            deps.calls.is_empty(),
            "no write when the confirm is declined"
        );
        assert!(
            q.reembed_events.is_empty(),
            "no panel when the confirm is declined"
        );
        let confirm = &q.asked_confirms[0];
        assert_eq!(
            confirm.title,
            "Change lena's embeddings to gemini · gemini-embedding-001 · 1536 dims?"
        );
        // Same provider/model/dims: only the key changes, so the space holds.
        assert_eq!(
            confirm.consequence.summary.as_deref(),
            Some("writes the setting; no re-embed needed")
        );
        assert!(!confirm.consequence.long_running);
        assert!(!confirm.danger);
    }

    #[test]
    fn a_same_space_write_skips_the_reembed() {
        let config = gemini_config("old-key");
        let mut q = Questions::new(
            vec![Some("gemini"), Some("replace")],
            vec![Some("new-key")],
            vec![true],
        );
        let mut flow = Flow::new(embeddings_config_from(&config.embeddings));
        let mut deps = FakeDeps::default();
        let notice = change_memory(
            "lena",
            &config,
            None,
            Some(12_000),
            &mut q,
            &mut flow,
            &mut deps,
        );
        assert_eq!(
            notice.as_deref(),
            Some("embedding settings saved; no re-embed was needed")
        );
        assert_eq!(deps.calls, vec!["apply_embedding_config:lena:gemini"]);
    }

    #[test]
    fn a_changed_space_reembeds_the_index() {
        let config = empty_config();
        let mut q = Questions::new(vec![Some("gemini")], vec![Some("fresh-key")], vec![true]);
        let mut flow = Flow::new(embeddings_config_from(&config.embeddings));
        let mut deps = FakeDeps::default();
        let notice = change_memory("lena", &config, None, None, &mut q, &mut flow, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("embeddings changed and the index is back in sync")
        );
        assert_eq!(
            deps.calls,
            vec!["apply_embedding_config:lena:gemini", "run_reembed:lena"]
        );
        let confirm = &q.asked_confirms[0];
        assert_eq!(
            confirm.consequence.summary.as_deref(),
            Some("re-embeds the whole index")
        );
        assert!(confirm.consequence.long_running);
    }

    #[test]
    fn the_reembed_panel_opens_with_the_old_fingerprint_follows_the_progress_and_closes() {
        let config = empty_config();
        let mut q = Questions::new(vec![Some("gemini")], vec![Some("fresh-key")], vec![true]);
        let mut flow = Flow::new(embeddings_config_from(&config.embeddings));
        let mut deps = FakeDeps {
            progress: vec![
                (3, 10, "notes/one.md".to_string()),
                (10, 10, "turns".to_string()),
            ],
            ..Default::default()
        };
        let notice = change_memory(
            "lena",
            &config,
            Some("v1:old"),
            Some(20),
            &mut q,
            &mut flow,
            &mut deps,
        );
        assert_eq!(
            notice.as_deref(),
            Some("embeddings changed and the index is back in sync")
        );
        assert_eq!(
            q.reembed_events,
            vec![
                "open v1:old 0 20",
                "progress 3 10 notes/one.md",
                "progress 10 10 turns",
                "close",
            ]
        );
    }

    #[test]
    fn a_same_space_write_opens_and_closes_the_panel_with_no_progress() {
        let config = gemini_config("old-key");
        let mut q = Questions::new(
            vec![Some("gemini"), Some("replace")],
            vec![Some("new-key")],
            vec![true],
        );
        let mut flow = Flow::new(embeddings_config_from(&config.embeddings));
        let mut deps = FakeDeps::default();
        let notice = change_memory(
            "lena",
            &config,
            None,
            Some(12_000),
            &mut q,
            &mut flow,
            &mut deps,
        );
        assert_eq!(
            notice.as_deref(),
            Some("embedding settings saved; no re-embed was needed")
        );
        assert_eq!(q.reembed_events, vec!["open new space 0 12000", "close"]);
    }

    #[test]
    fn a_reembed_failure_lands_the_exit_code() {
        let config = empty_config();
        let mut q = Questions::new(vec![Some("gemini")], vec![Some("fresh-key")], vec![true]);
        let mut flow = Flow::new(embeddings_config_from(&config.embeddings));
        let mut deps = FakeDeps {
            reembed_code: 2,
            ..Default::default()
        };
        let notice = change_memory("lena", &config, None, None, &mut q, &mut flow, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("failed: re-embed exited 2; recall is still on lexical")
        );
    }

    #[test]
    fn a_failed_write_lands_the_error() {
        let config = empty_config();
        let mut q = Questions::new(vec![Some("gemini")], vec![Some("fresh-key")], vec![true]);
        let mut flow = Flow::new(embeddings_config_from(&config.embeddings));
        let mut deps = FakeDeps {
            write: Err("config.toml is read-only".to_string()),
            ..Default::default()
        };
        let notice = change_memory("lena", &config, None, None, &mut q, &mut flow, &mut deps);
        assert_eq!(notice.as_deref(), Some("failed: config.toml is read-only"));
        assert_eq!(deps.calls, vec!["apply_embedding_config:lena:gemini"]);
    }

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
            _probe: &mut dyn FnMut() -> crate::tui::app_questions::ProbeAnswer,
        ) -> BrainTestResult {
            BrainTestResult::Failure {
                retry: false,
                detail: String::new(),
            }
        }
        fn note(&mut self, _title: &str, _body: &str) {}
    }

    #[test]
    fn the_question_bridge_answers_the_flows_choices_and_the_rows_confirm() {
        let config = empty_config();
        let mut host = ScreenHost {
            choices: [Some("none".to_string())].into_iter().collect(),
            confirms: VecDeque::new(),
            ..Default::default()
        };
        let mut bridge = QuestionBridge::new(&mut host);
        let mut flow = Flow::new(embeddings_config_from(&config.embeddings));
        let mut deps = FakeDeps::default();
        // The host's current block is already embeddings-off, so picking
        // "none" is the idempotent answer: "already set", no confirm.
        let notice = change_memory(
            "lena",
            &config,
            None,
            None,
            &mut bridge,
            &mut flow,
            &mut deps,
        );
        assert_eq!(notice.as_deref(), Some("memory unchanged — already set"));
        assert_eq!(host.asked_choices.len(), 1);
        let options: Vec<String> = host.asked_choices[0]
            .options
            .iter()
            .map(|o| o.value.clone())
            .collect();
        assert_eq!(options, vec!["gemini", "openai-compatible", "none"]);
        assert!(host.asked_confirms.is_empty());
    }

    #[test]
    fn the_question_bridge_raises_the_write_confirm() {
        let config = empty_config();
        let mut host = ScreenHost {
            choices: [Some("gemini".to_string())].into_iter().collect(),
            confirms: [true].into_iter().collect(),
            ..Default::default()
        };
        let mut bridge = QuestionBridge::new(&mut host);
        let mut flow = Flow::new(embeddings_config_from(&config.embeddings));
        let mut deps = FakeDeps::default();
        // The bridge's value box answers None (the host's scripted ask_value),
        // so the flow cancels at the key: no confirm, no write.
        let notice = change_memory(
            "lena",
            &config,
            None,
            None,
            &mut bridge,
            &mut flow,
            &mut deps,
        );
        assert_eq!(notice.as_deref(), Some("memory unchanged"));
        assert!(host.asked_confirms.is_empty());
        assert!(deps.calls.is_empty());
    }

    // --- the row on the loop ------------------------------------------------

    /// The host the threaded tests run on: a scratch config home, data home
    /// and persona directory, inside an engine scope so no real host is
    /// touched.
    fn on_a_host(embeddings_toml: &str, body: impl FnOnce()) {
        let _env = crate::paths::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // The host's ambient bot token must not leak into the scratch config.
        let cleared: Vec<(&str, Option<String>)> =
            ["TELEGRAM_BOT_TOKEN", "TELEGRAM_BOT_TOKEN_LENA"]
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
        std::fs::write(
            &config_path,
            format!("default_persona = \"lena\"\n{embeddings_toml}"),
        )
        .unwrap();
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
    fn start_change_memory_asks_the_provider_and_an_esc_lands_unchanged() {
        on_a_host("[embeddings]\nprovider = \"none\"\n", || {
            use crate::tui::app_dispatch::HostCommand;
            use crate::tui::question_queue::ScreenQuestion;
            let mut sh = shell();
            let pump = start_change_memory(&mut sh, "lena".to_string(), None, None, || {})
                .expect("the row starts");
            assert!(sh.router.prompting(), "the latch is up while the row runs");
            let question = pump.next_question().expect("the picker is asked");
            let ScreenQuestion::Choice(request) = &question else {
                panic!("expected a Choose screen, got {question:?}");
            };
            assert_eq!(request.title, "Embeddings for lena");
            assert!(sh.park_question(question));
            // esc on the picker: nothing to change.
            assert!(pump.answer_command(&HostCommand::Choose(None)));
            let done = pump.next_question().expect("the row ends");
            assert_eq!(
                done,
                ScreenQuestion::FlowDone("memory unchanged".to_string())
            );
            assert!(sh.park_question(done));
            assert_eq!(sh.router.notice(), Some("memory unchanged"));
            assert!(!sh.router.prompting());
        });
    }

    #[test]
    fn start_change_memory_turns_embeddings_off_after_the_confirm() {
        on_a_host(
            "[embeddings]\nprovider = \"gemini\"\n[embeddings.gemini]\nmodel = \"gemini-embedding-001\"\ndims = 1536\n",
            || {
                use crate::tui::app_dispatch::HostCommand;
                use crate::tui::question_queue::ScreenQuestion;
                let mut sh = shell();
                let pump = start_change_memory(&mut sh, "lena".to_string(), None, Some(20), || {})
                    .expect("the row starts");
                let question = pump.next_question().expect("the picker is asked");
                let ScreenQuestion::Choice(_) = &question else {
                    panic!("expected a Choose screen, got {question:?}");
                };
                assert!(sh.park_question(question));
                assert!(pump.answer_command(&HostCommand::Choose(Some(
                    "none".to_string()
                ))));

                let question = pump.next_question().expect("the confirm is asked");
                let ScreenQuestion::Confirm(request) = &question else {
                    panic!("expected a Confirm screen, got {question:?}");
                };
                assert_eq!(
                    request.title,
                    "Change lena's embeddings to lexical only (embeddings off)?"
                );
                assert_eq!(
                    request.consequence.summary.as_deref(),
                    Some("turns embeddings off; vectors are kept, not deleted")
                );
                assert!(sh.park_question(question));
                assert!(pump.answer_command(&HostCommand::Confirm(true)));

                let opened = pump.next_question().expect("the panel opens");
                let ScreenQuestion::ReembedOpened { space, state } = &opened else {
                    panic!("expected the re-embed panel to open, got {opened:?}");
                };
                assert_eq!(space, "new space");
                assert_eq!((state.done, state.total), (0, 20));
                assert!(sh.park_question(opened));
                assert_eq!(
                    sh.router.reembed().map(|r| (r.space.as_str(), r.state.total)),
                    Some(("new space", 20))
                );
                let closed = pump.next_question().expect("the panel closes");
                assert_eq!(closed, ScreenQuestion::ReembedClosed);
                assert!(sh.park_question(closed));
                assert!(sh.router.reembed().is_none());

                let done = pump.next_question().expect("the row ends");
                assert_eq!(
                    done,
                    ScreenQuestion::FlowDone(
                        "embedding settings saved; no re-embed was needed".to_string()
                    )
                );
                assert!(sh.park_question(done));
                assert_eq!(
                    sh.router.notice(),
                    Some("embedding settings saved; no re-embed was needed")
                );
                assert!(!sh.router.prompting());
            },
        );
    }

    #[test]
    fn start_change_memory_keeps_the_bar_when_the_confirm_is_declined() {
        on_a_host(
            "[embeddings]\nprovider = \"gemini\"\n[embeddings.gemini]\nmodel = \"gemini-embedding-001\"\ndims = 1536\n",
            || {
                use crate::tui::app_dispatch::HostCommand;
                use crate::tui::question_queue::ScreenQuestion;
                let mut sh = shell();
                sh.router.set_notice("kept");
                let pump = start_change_memory(&mut sh, "lena".to_string(), None, None, || {})
                    .expect("the row starts");
                let question = pump.next_question().expect("the picker is asked");
                assert!(sh.park_question(question));
                assert!(pump.answer_command(&HostCommand::Choose(Some(
                    "none".to_string()
                ))));
                let question = pump.next_question().expect("the confirm is asked");
                assert!(sh.park_question(question));
                // No: nothing is written, and the bar keeps its notice.
                assert!(pump.answer_command(&HostCommand::Confirm(false)));
                let done = pump.next_question().expect("the row ends");
                assert_eq!(done, ScreenQuestion::FlowDone(String::new()));
                assert!(sh.park_question(done));
                assert_eq!(sh.router.notice(), Some("kept"));
                assert!(!sh.router.prompting());
            },
        );
    }
}
