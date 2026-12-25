//! The live Keys screen rows (`onSet` / `onUnset` in `src/tui/App.tsx`), R8b.
//!
//! The Keys screen lists what a phantom's vault holds. Two keys act on the
//! row under the cursor ([`super::app_dispatch::HostCommand::Keys`]):
//!
//! - `↵` — `onSet(name)`: ask the value on the masked Ask screen
//!   (`askValue`), store it through the same `setPersonaSecret` the CLI
//!   wizard calls ([`super::actions::set_secret`]) and land `saved <name>` (or
//!   `failed: <error>`). Esc on the box writes nothing and leaves the notice
//!   bar as it was.
//! - `x` — `onUnset(name)`: confirm on the danger screen — the consequence
//!   spelled out — then drop the name from the persona's vault
//!   ([`super::actions::unset_secret`]) and land `removed <name>` (or
//!   `failed: <error>`). No to the confirm writes nothing.
//!
//! Both rows run on the flow runner ([`super::app_flow::start_flow`]) like
//! the other settings rows: the prompting latch goes up, the question is
//! parked on its screen by the loop, and the notice lands with `FlowDone`. A
//! value is never echoed back: the Ask screen is masked and the notice names
//! the secret only.
//!
//! Nothing here touches the terminal: the questions go through
//! [`QuestionHost`] (the screen bridge in the running app, canned answers in
//! a test) and the write through [`ActionDeps`] (the live vault in the app, a
//! recording fake in a test).

use crate::config::Config;

use super::actions::{self, ActionDeps, ApplyOutcome, LiveActionDeps};
use super::app_flow::start_flow;
use super::app_questions::QuestionHost;
use super::app_shell::Shell;
use super::ask::AskRequest;
use super::confirm::{ConfirmRequest, Consequence};
use super::keys::KeysAction;
use super::question_queue::QuestionPump;

/// `onSet`'s value box: `Set <name> for <persona>`, masked.
pub fn set_prompt(persona: &str, name: &str) -> AskRequest {
    AskRequest {
        title: format!("Set {name} for {persona}"),
        description: None,
        hint: Some("written straight to the persona vault, never displayed again".to_string()),
        masked: true,
        initial: None,
        allow_empty: false,
    }
}

/// `onUnset`'s confirm: a danger screen, the vault copy being the only copy.
pub fn unset_confirm(persona: &str, name: &str) -> ConfirmRequest {
    ConfirmRequest {
        title: format!("Remove {name} from {persona}'s vault?"),
        consequence: Consequence {
            summary: Some("the feature using this credential stops working".to_string()),
            detail: Some(
                "Nothing else is deleted, and the secret can be set again — but the vault \
                 is the only copy, so the value itself is gone."
                    .to_string(),
            ),
            long_running: false,
            restarts: false,
        },
        danger: true,
        confirm_name: None,
    }
}

/// The `onSet` outcome: `saved <name>` or `failed: <error>`.
pub fn set_notice(name: &str, outcome: &ApplyOutcome) -> String {
    if outcome.ok {
        format!("saved {name}")
    } else {
        format!("failed: {}", outcome.error.as_deref().unwrap_or_default())
    }
}

/// The `onUnset` outcome: `removed <name>` or `failed: <error>`.
pub fn unset_notice(name: &str, outcome: &ApplyOutcome) -> String {
    if outcome.ok {
        format!("removed {name}")
    } else {
        format!("failed: {}", outcome.error.as_deref().unwrap_or_default())
    }
}

/// `onSet`: ask the value on the masked Ask screen, then store it in the
/// persona's vault.
///
/// Returns the notice the row lands, or `None` when the box was dismissed
/// (esc): the bar is left as it was and nothing is written.
pub fn change_key_set(
    persona: &str,
    name: &str,
    q: &mut dyn QuestionHost,
    load_config: &mut dyn FnMut(&str) -> Result<Config, String>,
    deps: &mut dyn ActionDeps,
) -> Option<String> {
    let value = q.ask_value(set_prompt(persona, name))?;
    // `onSet`'s `if (!value) return;`: an empty box is not a secret. The Ask
    // screen refuses an empty submit, so this is the belt to its braces.
    if value.is_empty() {
        return None;
    }
    let config = match load_config(persona) {
        Ok(config) => config,
        Err(error) => return Some(format!("failed: {error}")),
    };
    let outcome = actions::set_secret(&config, persona, name, &value, deps);
    Some(set_notice(name, &outcome))
}

/// `onUnset`: confirm on the danger screen, then drop the name from the
/// persona's vault.
///
/// Returns the notice the row lands, or `None` when the confirm was declined
/// (No or esc): nothing is written and the bar is left as it was.
pub fn change_key_unset(
    persona: &str,
    name: &str,
    q: &mut dyn QuestionHost,
    load_config: &mut dyn FnMut(&str) -> Result<Config, String>,
    deps: &mut dyn ActionDeps,
) -> Option<String> {
    if !q.ask_confirm(unset_confirm(persona, name)) {
        return None;
    }
    let config = match load_config(persona) {
        Ok(config) => config,
        Err(error) => return Some(format!("failed: {error}")),
    };
    let outcome = actions::unset_secret(&config, persona, name, deps);
    Some(unset_notice(name, &outcome))
}

/// [`change_key_set`] against the live config loader and the live vault.
pub fn run_change_key_set(persona: &str, name: &str, q: &mut dyn QuestionHost) -> Option<String> {
    change_key_set(
        persona,
        name,
        q,
        &mut |p| crate::config::load_for_persona(p).map_err(|e| e.to_string()),
        &mut LiveActionDeps,
    )
}

/// [`change_key_unset`] against the live config loader and the live vault.
pub fn run_change_key_unset(persona: &str, name: &str, q: &mut dyn QuestionHost) -> Option<String> {
    change_key_unset(
        persona,
        name,
        q,
        &mut |p| crate::config::load_for_persona(p).map_err(|e| e.to_string()),
        &mut LiveActionDeps,
    )
}

/// `HostCommand::Keys(Set | Unset)` — the row on its own `tui-flow` thread,
/// its question parked on the app's screen by the loop ([`start_flow`]).
///
/// The persona is the phantom the app has selected (`selected_persona` over
/// the loaded snapshot, then `target.name` in `App.tsx`): the caller resolves
/// it and passes it in, so a router still holding a renamed phantom's name
/// never writes to a `personas/<oldname>` vault the live phantom cannot see.
/// `KeysAction::Back` never reaches the host: the dispatch pops the router
/// itself.
pub fn start_keys_row(
    shell: &mut Shell,
    persona: String,
    action: KeysAction,
    wake: impl Fn() + Send + 'static,
) -> Option<QuestionPump> {
    match action {
        KeysAction::Set(name) => start_flow(shell, "keys", wake, move |questions| {
            run_change_key_set(&persona, &name, questions).unwrap_or_default()
        }),
        KeysAction::Unset(name) => start_flow(shell, "keys", wake, move |questions| {
            run_change_key_unset(&persona, &name, questions).unwrap_or_default()
        }),
        KeysAction::Back => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decision_model_cli::SetSecretResult;
    use crate::engine_scope::{run_in_engine_scope, EngineScope};
    use crate::memory::embed_job::EmbedProgress;
    use crate::services::lifecycle::ServiceControlResult;
    use crate::state::State;
    use crate::tui::app::RouterOptions;
    use crate::tui::app_dispatch::HostCommand;
    use crate::tui::app_questions::ProbeAnswer;
    use crate::tui::brain_test::{BrainTestRequest, BrainTestResult};
    use crate::tui::chat_session::testing::test_config;
    use crate::tui::choose::ChooseRequest;
    use crate::tui::decision_model_flow::DecisionModelConfigUpdate;
    use crate::tui::keys::KeysAction;
    use crate::tui::memory_flow::EmbeddingConfigUpdate;
    use crate::tui::question_queue::ScreenQuestion;
    use crate::tui::search_list::SearchListRequest;
    use crate::voice::VoiceConfig;
    use std::collections::VecDeque;
    use std::io::Write;
    use std::path::Path;

    /// The vault row the live tests write, named so the mirror into the
    /// process environment cannot collide with an ambient secret.
    const TOKEN: &str = "PHANTOMBOT_KEYS_ROW_TEST_TOKEN";

    /// A question host with canned answers that records what it was asked.
    #[derive(Default)]
    struct Questions {
        values: VecDeque<Option<String>>,
        confirms: VecDeque<bool>,
        asked_values: Vec<AskRequest>,
        asked_confirms: Vec<ConfirmRequest>,
    }

    impl Questions {
        fn new(values: Vec<Option<&str>>, confirms: Vec<bool>) -> Self {
            Questions {
                values: values.into_iter().map(|v| v.map(str::to_string)).collect(),
                confirms: confirms.into(),
                ..Default::default()
            }
        }
    }

    impl QuestionHost for Questions {
        fn ask_confirm(&mut self, request: ConfirmRequest) -> bool {
            self.asked_confirms.push(request);
            self.confirms.pop_front().unwrap_or(false)
        }
        fn ask_value(&mut self, request: AskRequest) -> Option<String> {
            self.asked_values.push(request);
            self.values.pop_front().flatten()
        }
        fn ask_choice(&mut self, _request: ChooseRequest) -> Option<String> {
            None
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

    /// The recording action deps: every secret write is logged and answers
    /// with the scripted outcome.
    #[derive(Default)]
    struct FakeDeps {
        calls: Vec<String>,
        set: Option<SetSecretResult>,
        unset: Option<SetSecretResult>,
    }

    fn secret_ok() -> SetSecretResult {
        SetSecretResult {
            ok: true,
            persona: None,
            error: None,
        }
    }

    fn secret_failed(error: &str) -> SetSecretResult {
        SetSecretResult {
            ok: false,
            persona: None,
            error: Some(error.to_string()),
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
            name: &str,
            value: &str,
            persona: &str,
        ) -> SetSecretResult {
            self.calls
                .push(format!("set_secret:{persona}:{name}:{value}"));
            self.set.clone().unwrap_or_else(secret_ok)
        }
        fn unset_secret(&mut self, _config: &Config, name: &str, persona: &str) -> SetSecretResult {
            self.calls.push(format!("unset_secret:{persona}:{name}"));
            self.unset.clone().unwrap_or_else(secret_ok)
        }
        fn restart_service(&mut self) -> ServiceControlResult {
            ServiceControlResult {
                ok: true,
                stderr: None,
            }
        }
    }

    /// The config the loader hands back: the pure tests never read a file.
    fn loader() -> impl FnMut(&str) -> Result<Config, String> {
        |_persona: &str| {
            Ok(test_config(
                Path::new("/tmp/personas").to_path_buf(),
                Path::new("/tmp/memory.sqlite").to_path_buf(),
            ))
        }
    }

    fn shell() -> Shell {
        Shell::new(RouterOptions {
            start_persona: Some("lena".to_string()),
            default_persona: "lena".to_string(),
            ..Default::default()
        })
    }

    // --- the rows --------------------------------------------------------

    #[test]
    fn set_asks_masked_and_stores_the_value_under_the_row_name() {
        let mut q = Questions::new(vec![Some("sk-secret-1")], vec![]);
        let mut deps = FakeDeps::default();
        let mut load = loader();
        let notice = change_key_set("lena", TOKEN, &mut q, &mut load, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("saved PHANTOMBOT_KEYS_ROW_TEST_TOKEN")
        );
        let prompt = &q.asked_values[0];
        assert_eq!(prompt.title, "Set PHANTOMBOT_KEYS_ROW_TEST_TOKEN for lena");
        assert_eq!(
            prompt.hint.as_deref(),
            Some("written straight to the persona vault, never displayed again")
        );
        assert!(prompt.masked, "the value must never be echoed on screen");
        assert!(!prompt.allow_empty);
        assert_eq!(
            deps.calls,
            vec!["set_secret:lena:PHANTOMBOT_KEYS_ROW_TEST_TOKEN:sk-secret-1"]
        );
        assert!(
            !notice.unwrap().contains("sk-secret-1"),
            "the notice names the secret only"
        );
    }

    #[test]
    fn esc_on_the_set_box_writes_nothing_and_lands_no_notice() {
        let mut q = Questions::new(vec![None], vec![]);
        let mut deps = FakeDeps::default();
        let mut load = loader();
        assert_eq!(
            change_key_set("lena", TOKEN, &mut q, &mut load, &mut deps),
            None
        );
        assert!(deps.calls.is_empty());
        assert_eq!(q.asked_values.len(), 1);
    }

    #[test]
    fn an_empty_set_value_is_not_a_secret() {
        let mut q = Questions::new(vec![Some("")], vec![]);
        let mut deps = FakeDeps::default();
        let mut load = loader();
        assert_eq!(
            change_key_set("lena", TOKEN, &mut q, &mut load, &mut deps),
            None
        );
        assert!(deps.calls.is_empty());
    }

    #[test]
    fn a_failed_set_lands_the_vault_error() {
        let mut q = Questions::new(vec![Some("sk-secret-1")], vec![]);
        let mut deps = FakeDeps {
            set: Some(secret_failed("vault locked")),
            ..Default::default()
        };
        let mut load = loader();
        assert_eq!(
            change_key_set("lena", TOKEN, &mut q, &mut load, &mut deps).as_deref(),
            Some("failed: vault locked")
        );
    }

    #[test]
    fn unset_confirms_danger_first_then_removes_the_name() {
        let mut q = Questions::new(vec![], vec![true]);
        let mut deps = FakeDeps::default();
        let mut load = loader();
        let notice = change_key_unset("lena", TOKEN, &mut q, &mut load, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("removed PHANTOMBOT_KEYS_ROW_TEST_TOKEN")
        );
        let request = &q.asked_confirms[0];
        assert_eq!(
            request.title,
            "Remove PHANTOMBOT_KEYS_ROW_TEST_TOKEN from lena's vault?"
        );
        assert!(
            request.danger,
            "starts on No and marks the header irreversible"
        );
        assert_eq!(
            request.consequence.summary.as_deref(),
            Some("the feature using this credential stops working")
        );
        assert_eq!(
            request.consequence.detail.as_deref(),
            Some(
                "Nothing else is deleted, and the secret can be set again — but the vault \
                 is the only copy, so the value itself is gone."
            )
        );
        assert!(!request.consequence.long_running);
        assert!(!request.consequence.restarts);
        assert_eq!(
            deps.calls,
            vec!["unset_secret:lena:PHANTOMBOT_KEYS_ROW_TEST_TOKEN"]
        );
    }

    #[test]
    fn no_to_the_unset_confirm_writes_nothing_and_lands_no_notice() {
        let mut q = Questions::new(vec![], vec![false]);
        let mut deps = FakeDeps::default();
        let mut load = loader();
        assert_eq!(
            change_key_unset("lena", TOKEN, &mut q, &mut load, &mut deps),
            None
        );
        assert!(deps.calls.is_empty());
        assert_eq!(q.asked_confirms.len(), 1);
    }

    #[test]
    fn a_failed_unset_lands_the_vault_error() {
        let mut q = Questions::new(vec![], vec![true]);
        let mut deps = FakeDeps {
            unset: Some(secret_failed("no vault")),
            ..Default::default()
        };
        let mut load = loader();
        assert_eq!(
            change_key_unset("lena", TOKEN, &mut q, &mut load, &mut deps).as_deref(),
            Some("failed: no vault")
        );
    }

    #[test]
    fn a_config_that_cannot_load_fails_the_row_without_writing() {
        let mut q = Questions::new(vec![Some("sk-1")], vec![true]);
        let mut deps = FakeDeps::default();
        let mut bad = |_p: &str| Err("config.toml: bad line".to_string());
        assert_eq!(
            change_key_set("lena", TOKEN, &mut q, &mut bad, &mut deps).as_deref(),
            Some("failed: config.toml: bad line")
        );
        let mut q = Questions::new(vec![], vec![true]);
        let mut bad = |_p: &str| Err("config.toml: bad line".to_string());
        assert_eq!(
            change_key_unset("lena", TOKEN, &mut q, &mut bad, &mut deps).as_deref(),
            Some("failed: config.toml: bad line")
        );
        assert!(deps.calls.is_empty());
    }

    // --- the flow runner -------------------------------------------------

    #[test]
    fn start_keys_row_parks_the_masked_box_and_an_esc_leaves_the_bar_alone() {
        let mut sh = shell();
        sh.router.set_notice("kept");
        let pump = start_keys_row(
            &mut sh,
            "lena".to_string(),
            KeysAction::Set(TOKEN.to_string()),
            || {},
        )
        .expect("the row starts");
        assert!(sh.router.prompting(), "the latch is up while the row runs");

        let question = pump.next_question().expect("the box is asked");
        let ScreenQuestion::Value(request) = &question else {
            panic!("expected an Ask screen, got {question:?}");
        };
        assert_eq!(request.title, "Set PHANTOMBOT_KEYS_ROW_TEST_TOKEN for lena");
        assert!(request.masked);
        assert!(sh.park_question(question));

        // esc: the row ends with no notice, so the bar keeps the old one.
        assert!(pump.answer_command(&HostCommand::Ask(None)));
        let done = pump.next_question().expect("the row ends");
        assert_eq!(done, ScreenQuestion::FlowDone(String::new()));
        assert!(sh.park_question(done));
        assert_eq!(sh.router.notice(), Some("kept"));
        assert!(!sh.router.prompting());
        assert_eq!(sh.effects.detail_nonce(), 1);
    }

    #[test]
    fn start_keys_row_unset_parks_a_danger_confirm_and_no_leaves_the_bar_alone() {
        let mut sh = shell();
        sh.router.set_notice("kept");
        let pump = start_keys_row(
            &mut sh,
            "lena".to_string(),
            KeysAction::Unset(TOKEN.to_string()),
            || {},
        )
        .expect("the row starts");

        let question = pump.next_question().expect("the confirm is asked");
        let ScreenQuestion::Confirm(request) = &question else {
            panic!("expected a Confirm screen, got {question:?}");
        };
        assert_eq!(
            request.title,
            "Remove PHANTOMBOT_KEYS_ROW_TEST_TOKEN from lena's vault?"
        );
        assert!(request.danger);
        assert!(sh.park_question(question));

        assert!(pump.answer_command(&HostCommand::Confirm(false)));
        let done = pump.next_question().expect("the row ends");
        assert_eq!(done, ScreenQuestion::FlowDone(String::new()));
        assert!(sh.park_question(done));
        assert_eq!(sh.router.notice(), Some("kept"));
        assert!(!sh.router.prompting());
    }

    #[test]
    fn keys_back_is_not_a_host_command() {
        let mut sh = shell();
        assert!(start_keys_row(&mut sh, "lena".to_string(), KeysAction::Back, || {}).is_none());
        assert!(!sh.router.prompting());
    }

    #[test]
    fn start_keys_row_uses_the_phantom_it_is_given_not_the_router_name() {
        // The router still names a phantom that was renamed away: the row
        // must write to the phantom the screen is showing.
        let mut sh = Shell::new(RouterOptions {
            start_persona: Some("stale".to_string()),
            default_persona: "stale".to_string(),
            ..Default::default()
        });
        let pump = start_keys_row(
            &mut sh,
            "lena".to_string(),
            KeysAction::Set(TOKEN.to_string()),
            || {},
        )
        .expect("the row starts");
        let question = pump.next_question().expect("the box is asked");
        let ScreenQuestion::Value(request) = &question else {
            panic!("expected an Ask screen, got {question:?}");
        };
        assert_eq!(request.title, "Set PHANTOMBOT_KEYS_ROW_TEST_TOKEN for lena");
        assert!(sh.park_question(question));
        assert!(pump.answer_command(&HostCommand::Ask(None)));
        let done = pump.next_question().expect("the row ends");
        assert!(sh.park_question(done));
    }

    // --- the live vault --------------------------------------------------

    /// The host the live tests run on: a scratch config home, data home and
    /// persona directory, inside an engine scope so no real host is touched.
    fn on_a_host(body: impl FnOnce(&Path)) {
        let _env = crate::paths::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // The vault writer mirrors the name into the process environment.
        let previous = std::env::var(TOKEN).ok();
        std::env::remove_var(TOKEN);
        let dir = tempfile::tempdir().unwrap();
        let at = |d: &str| dir.path().join(d);
        let config_home = at("config");
        let data_home = at("data");
        let state_home = at("state");
        let config_path = config_home.join("phantombot").join("config.toml");
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        std::fs::write(&config_path, "default_persona = \"lena\"\n").unwrap();
        let persona_dir = data_home.join("phantombot").join("personas").join("lena");
        std::fs::create_dir_all(&persona_dir).unwrap();
        let scope = EngineScope {
            config_home: config_home.display().to_string(),
            data_home: data_home.display().to_string(),
            state_home: state_home.display().to_string(),
            ..Default::default()
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_in_engine_scope(scope, || body(&persona_dir))
        }));
        match previous {
            Some(value) => std::env::set_var(TOKEN, value),
            None => std::env::remove_var(TOKEN),
        }
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }

    #[test]
    fn the_live_rows_write_and_remove_the_persona_vault_secret() {
        on_a_host(|persona_dir| {
            let mut q = Questions::new(vec![Some("sk-live-1")], vec![true]);
            assert_eq!(
                run_change_key_set("lena", TOKEN, &mut q).as_deref(),
                Some("saved PHANTOMBOT_KEYS_ROW_TEST_TOKEN")
            );
            let vault = crate::vault::resolve::open(persona_dir)
                .expect("the vault was created by the write");
            assert_eq!(vault.get(TOKEN).unwrap().unwrap().unwrap(), "sk-live-1");
            drop(vault);

            assert_eq!(
                run_change_key_unset("lena", TOKEN, &mut q).as_deref(),
                Some("removed PHANTOMBOT_KEYS_ROW_TEST_TOKEN")
            );
            let vault = crate::vault::resolve::open(persona_dir).expect("the vault still opens");
            assert!(vault.get(TOKEN).unwrap().is_none());
        });
    }
}
