//! The persona-level routes of `PersonaDetail.tsx` and the Dashboard's remove
//! row (`src/tui/App.tsx`), R8b.
//!
//! Four `HostCommand`s land here — the handlers `App.tsx` passes to the
//! screens as `on*` props:
//!
//! - `Configure(EditIdentity)` — `editIdentity`: the identity file picker
//!   ([`super::app_settings::identity_prompt`]) whose pick opens the in-app
//!   editor on that file ([`edit_identity`]);
//! - `Configure(MakeDefault)` — `onMakeDefault`: the guard that says what the
//!   key would do on the phantom that already holds the host
//!   ([`make_default_guard_notice`]), else the danger confirm and
//!   `applyDefaultPersona` ([`change_default_persona`]);
//! - `Configure(ToggleRelease)` — `onToggleRelease`: confirm the release ring
//!   flip and `applyUpdateChannel` ([`change_release_channel`]);
//! - `RemovePersona(name)` — `onRemove`: the default guard
//!   ([`super::app_settings::remove_guard_notice`]), the typed-name danger
//!   confirm and `applyRemovePersona` ([`change_remove_persona`]).
//!
//! Like the rows, the write routes run on a `tui-flow` thread: the confirm is
//! a screen the loop draws and answers, and the write (a service restart on
//! the host) must not block the loop. The guards are the TS handlers' early
//! returns and land their notice BEFORE any thread starts.
//!
//! Nothing here touches the terminal: the questions go through
//! [`PersonaRouteQuestions`] (the screen bridge in the app, canned answers in
//! a test) and the writes through [`ActionDeps`] (the live CLI paths in the
//! app, a recording fake in a test).

use crate::config::Config;

use super::actions::{self, ActionDeps, LiveActionDeps};
use super::app_flow::start_flow;
use super::app_questions::{QuestionBridge, QuestionHost};
use super::app_settings::{
    identity_prompt, removal_notice, remove_confirm, remove_guard_notice, screen_consequence,
    IdentityFileRow,
};
use super::app_shell::Shell;
use super::choose::ChooseRequest;
use super::confirm::ConfirmRequest;
use super::question_queue::QuestionPump;
use super::snapshot::IdentityFile;

/// The persona routes' questions: the identity picker (`editIdentity`) and
/// the yes/no confirm every write row raises.
pub trait PersonaRouteQuestions {
    /// `askConfirmValue` — yes/no; esc is the same answer as No.
    fn confirm(&mut self, request: ConfirmRequest) -> bool;
    /// `askChoice` — the picked value; `None` when the user backed out.
    fn choose(&mut self, request: ChooseRequest) -> Option<String>;
}

impl PersonaRouteQuestions for QuestionBridge<'_> {
    fn confirm(&mut self, request: ConfirmRequest) -> bool {
        QuestionBridge::ask_confirm(self, request)
    }

    fn choose(&mut self, request: ChooseRequest) -> Option<String> {
        QuestionBridge::ask_choice(self, request)
    }
}

/// `target.identity.files` → the picker's rows (`identityPrompt`): a missing
/// file is offered too — opening it creates it.
pub fn identity_rows(files: &[IdentityFile]) -> Vec<IdentityFileRow> {
    files
        .iter()
        .map(|f| IdentityFileRow {
            name: f.name.clone(),
            path: f.path.clone(),
            present: f.present,
        })
        .collect()
}

/// `editIdentity(target)` — the identity picker: the picked file's path, or
/// `None` when the picker was dismissed (esc). The caller opens the editor on
/// it ([`open_identity_editor`]).
pub fn edit_identity(
    persona: &str,
    files: &[IdentityFileRow],
    q: &mut dyn PersonaRouteQuestions,
) -> Option<String> {
    q.choose(identity_prompt(persona, files))
}

/// `setEditorPath(path); go("editor")` — open the picked identity file in the
/// in-app editor. The editor's `useState` starts over when the screen mounts
/// ([`super::app_dispatch::ScreenStates::enter_view`]) and the file is read
/// now ([`super::app_shell::Shell::open_editor`]), so a previous file's
/// buffer can never show or save under the new path.
pub fn open_identity_editor(shell: &mut Shell, path: &str) {
    shell.open_editor(path);
}

// ---------------------------------------------------------------------------
// Make default
// ---------------------------------------------------------------------------

/// The notice when ↵ lands on Default on the phantom that already holds the
/// host (`onMakeDefault`): the default is exclusive — exactly one phantom owns
/// `/update` and `/restart` — so an inert row reads as broken. Say what the
/// key would do instead.
pub fn make_default_guard_notice(
    name: &str,
    is_default: bool,
    persona_count: usize,
) -> Option<String> {
    if !is_default {
        return None;
    }
    Some(if persona_count > 1 {
        format!(
            "{name} is already the default — open another phantom and press ↵ on Default to hand it over"
        )
    } else {
        format!("{name} is the only phantom on this host, so it is the default")
    })
}

/// The Make-default confirm: danger, and the consequence spells out that the
/// host-level slash commands move with it.
pub fn make_default_confirm(name: &str, from: &str) -> ConfirmRequest {
    ConfirmRequest {
        title: format!("Make {name} the default persona?"),
        consequence: screen_consequence(&actions::describe_default_persona_change(from, name)),
        danger: true,
        confirm_name: None,
    }
}

/// `onMakeDefault`'s write: the confirm, then `applyDefaultPersona`.
///
/// Returns the notice the bar ends on, or `None` when the confirm was
/// declined (No or esc): `state.json` is untouched and the bar keeps its
/// notice.
pub fn change_default_persona(
    name: &str,
    from: &str,
    config: &mut Config,
    q: &mut dyn PersonaRouteQuestions,
    deps: &mut dyn ActionDeps,
) -> Option<String> {
    if !q.confirm(make_default_confirm(name, from)) {
        return None;
    }
    let outcome = actions::apply_default_persona(config, name, deps);
    Some(if outcome.ok {
        format!("default_persona: {from} → {name}")
    } else {
        format!("failed: {}", outcome.error.as_deref().unwrap_or(""))
    })
}

/// [`change_default_persona`] against the live config loader
/// (`loadConfigForPersona`, as `onMakeDefault` loads it) and the live write
/// path. A config that cannot be read lands `failed: <error>`.
pub fn run_change_default_persona(
    persona: &str,
    host_default: &str,
    q: &mut dyn PersonaRouteQuestions,
) -> Option<String> {
    let mut config = match crate::config::load_for_persona(persona) {
        Ok(config) => config,
        Err(error) => return Some(format!("failed: {error}")),
    };
    change_default_persona(persona, host_default, &mut config, q, &mut LiveActionDeps)
}

// ---------------------------------------------------------------------------
// Toggle release
// ---------------------------------------------------------------------------

/// `onToggleRelease`'s next ring: the host follows stable unless it is on
/// preview (`host.updateChannel === "preview" ? "stable" : "preview"`).
pub fn next_release_channel(current: &str) -> &'static str {
    if current == "preview" {
        "stable"
    } else {
        "preview"
    }
}

/// The release-ring confirm: no danger, the consequence names the ring and
/// what moving to it means.
pub fn release_confirm(next: &str) -> ConfirmRequest {
    ConfirmRequest {
        title: format!("Follow the {next} release channel?"),
        consequence: screen_consequence(&actions::describe_update_channel_change(next)),
        danger: false,
        confirm_name: None,
    }
}

/// `onToggleRelease`'s write: the confirm, then `applyUpdateChannel`.
///
/// Returns the notice the bar ends on, or `None` when the confirm was
/// declined (No or esc): the host's ring is untouched.
pub fn change_release_channel(
    current: &str,
    config: &mut Config,
    q: &mut dyn PersonaRouteQuestions,
    deps: &mut dyn ActionDeps,
) -> Option<String> {
    let next = next_release_channel(current);
    if !q.confirm(release_confirm(next)) {
        return None;
    }
    let outcome = actions::apply_update_channel(config, next, deps);
    Some(if outcome.ok {
        format!("release channel: {current} → {next}")
    } else {
        format!("failed: {}", outcome.error.as_deref().unwrap_or(""))
    })
}

/// [`change_release_channel`] against the live config loader
/// (`loadConfigForPersona`, as `onToggleRelease` loads it) and the live write
/// path. A config that cannot be read lands `failed: <error>`.
pub fn run_change_release_channel(
    persona: &str,
    current: &str,
    q: &mut dyn PersonaRouteQuestions,
) -> Option<String> {
    let mut config = match crate::config::load_for_persona(persona) {
        Ok(config) => config,
        Err(error) => return Some(format!("failed: {error}")),
    };
    change_release_channel(current, &mut config, q, &mut LiveActionDeps)
}

// ---------------------------------------------------------------------------
// Remove persona (the Dashboard's remove row)
// ---------------------------------------------------------------------------

/// `onRemove(name)`'s write: the default guard, the confirm that demands the
/// exact name typed by hand, then `applyRemovePersona`.
///
/// Returns the notice the bar ends on, or `None` when the confirm was
/// declined (No or esc): the persona directory is untouched.
///
/// `config` is the HOST layer — the autostart entry lives there, and the
/// persona's own layer is about to stop existing (`loadConfigForPersona(name)`
/// `.host` in the TS).
pub fn change_remove_persona(
    name: &str,
    autostarted: bool,
    host_default: &str,
    persona_count: usize,
    config: &mut Config,
    q: &mut dyn PersonaRouteQuestions,
    deps: &mut dyn ActionDeps,
) -> Option<String> {
    if let Some(notice) = remove_guard_notice(host_default, persona_count, name) {
        return Some(notice);
    }
    if !q.confirm(remove_confirm(name, autostarted)) {
        return None;
    }
    let result = actions::apply_remove_persona(config, name, deps);
    Some(removal_notice(name, &result))
}

/// [`change_remove_persona`] against the live HOST config (`loadConfig(None)`
/// — the TS takes the host layer of `loadConfigForPersona(name)`).
pub fn run_remove_persona(
    name: &str,
    autostarted: bool,
    host_default: &str,
    persona_count: usize,
    q: &mut dyn PersonaRouteQuestions,
) -> Option<String> {
    if let Some(notice) = remove_guard_notice(host_default, persona_count, name) {
        return Some(notice);
    }
    let mut config = match crate::config::load(None) {
        Ok(config) => config,
        Err(error) => return Some(format!("failed: {error}")),
    };
    change_remove_persona(
        name,
        autostarted,
        host_default,
        persona_count,
        &mut config,
        q,
        &mut LiveActionDeps,
    )
}

// ---------------------------------------------------------------------------
// The routes on the loop
// ---------------------------------------------------------------------------

/// `HostCommand::Configure(ConfigureAction::EditIdentity)` — the identity
/// picker on its own `tui-flow` thread; the pick opens the editor through
/// [`super::question_queue::ScreenQuestion::OpenEditor`].
pub fn start_edit_identity(
    shell: &mut Shell,
    persona: String,
    files: Vec<IdentityFileRow>,
    wake: impl Fn() + Send + 'static,
) -> Option<QuestionPump> {
    start_flow(shell, "identity", wake, move |questions| {
        if let Some(path) = questions.ask_choice(identity_prompt(&persona, &files)) {
            questions.open_editor(&path);
        }
        String::new()
    })
}

/// `HostCommand::Configure(ConfigureAction::MakeDefault)` — the default guard
/// lands its notice in place (`onMakeDefault`'s early return); otherwise the
/// confirm and the write run on their own `tui-flow` thread.
pub fn start_change_default_persona(
    shell: &mut Shell,
    persona: String,
    is_default: bool,
    persona_count: usize,
    host_default: String,
    wake: impl Fn() + Send + 'static,
) -> Option<QuestionPump> {
    if let Some(notice) = make_default_guard_notice(&persona, is_default, persona_count) {
        shell.router.set_notice(&notice);
        return None;
    }
    start_flow(shell, "default-persona", wake, move |questions| {
        let mut bridge = QuestionBridge::new(questions);
        run_change_default_persona(&persona, &host_default, &mut bridge).unwrap_or_default()
    })
}

/// `HostCommand::Configure(ConfigureAction::ToggleRelease)` — the confirm and
/// the ring write on their own `tui-flow` thread.
pub fn start_change_release_channel(
    shell: &mut Shell,
    persona: String,
    current: String,
    wake: impl Fn() + Send + 'static,
) -> Option<QuestionPump> {
    start_flow(shell, "release-channel", wake, move |questions| {
        let mut bridge = QuestionBridge::new(questions);
        run_change_release_channel(&persona, &current, &mut bridge).unwrap_or_default()
    })
}

/// `HostCommand::RemovePersona(name)` — the default guard lands its notice in
/// place (`onRemove`'s early return); otherwise the typed-name confirm and
/// the archive run on their own `tui-flow` thread.
pub fn start_remove_persona(
    shell: &mut Shell,
    name: String,
    autostarted: bool,
    host_default: String,
    persona_count: usize,
    wake: impl Fn() + Send + 'static,
) -> Option<QuestionPump> {
    if let Some(notice) = remove_guard_notice(&host_default, persona_count, &name) {
        shell.router.set_notice(&notice);
        return None;
    }
    start_flow(shell, "remove-persona", wake, move |questions| {
        let mut bridge = QuestionBridge::new(questions);
        run_remove_persona(
            &name,
            autostarted,
            &host_default,
            persona_count,
            &mut bridge,
        )
        .unwrap_or_default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decision_model_cli::SetSecretResult;
    use crate::memory::embed_job::EmbedProgress;
    use crate::services::lifecycle::ServiceControlResult;
    use crate::state::State;
    use crate::tui::app::RouterOptions;
    use crate::tui::app_dispatch::HostCommand;
    use crate::tui::question_queue::ScreenQuestion;
    use crate::tui::snapshot::IdentityFile;
    use crate::voice::VoiceConfig;
    use std::collections::VecDeque;
    use std::io::Write;
    use std::path::Path;

    /// A canned-answer [`QuestionBridge`] host that records what it was asked.
    #[derive(Default)]
    struct Questions {
        confirms: VecDeque<bool>,
        choices: VecDeque<Option<String>>,
        asked_confirms: Vec<ConfirmRequest>,
        asked_choices: Vec<ChooseRequest>,
    }

    impl Questions {
        fn new(confirms: Vec<bool>, choices: Vec<Option<&str>>) -> Self {
            Questions {
                confirms: confirms.into(),
                choices: choices.into_iter().map(|c| c.map(str::to_string)).collect(),
                asked_confirms: Vec::new(),
                asked_choices: Vec::new(),
            }
        }
    }

    impl PersonaRouteQuestions for Questions {
        fn confirm(&mut self, request: ConfirmRequest) -> bool {
            self.asked_confirms.push(request);
            self.confirms.pop_front().unwrap_or(false)
        }

        fn choose(&mut self, request: ChooseRequest) -> Option<String> {
            self.asked_choices.push(request);
            self.choices.pop_front().flatten()
        }
    }

    /// The recording action deps: every host write is logged in order.
    #[derive(Default)]
    struct FakeDeps {
        calls: Vec<String>,
        saved_state: Option<State>,
        autostart_personas: Vec<String>,
        archive: String,
    }

    impl ActionDeps for FakeDeps {
        fn agent_persona(&mut self) -> Option<String> {
            None
        }
        fn apply_embedding_config(
            &mut self,
            _config: &Config,
            _persona: &str,
            _update: &crate::tui::memory_flow::EmbeddingConfigUpdate,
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
            _update: &crate::tui::decision_model_flow::DecisionModelConfigUpdate,
        ) -> Result<(), String> {
            Ok(())
        }
        fn write_autostart_personas(
            &mut self,
            _config: &mut Config,
            picked: &[String],
        ) -> Result<Vec<String>, String> {
            self.calls
                .push(format!("write_autostart_personas:{}", picked.join(",")));
            self.autostart_personas = picked.to_vec();
            Ok(picked.to_vec())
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
            channel: &str,
        ) -> Result<(), String> {
            self.calls.push(format!("write_update_channel:{channel}"));
            Ok(())
        }
        fn archive_persona(&mut self, _dir: &Path, persona: &str) -> Result<String, String> {
            self.calls.push(format!("archive_persona:{persona}"));
            Ok(self.archive.clone())
        }
        fn remove_native_agent_dir(&mut self, persona: &str) -> Result<(), String> {
            self.calls
                .push(format!("remove_native_agent_dir:{persona}"));
            Ok(())
        }
        fn load_state(&mut self) -> Result<State, String> {
            self.calls.push("load_state".to_string());
            Ok(self.saved_state.clone().unwrap_or_default())
        }
        fn save_state(&mut self, state: &State) -> Result<(), String> {
            self.calls.push("save_state".to_string());
            self.saved_state = Some(state.clone());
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

    /// A minimal host config: the host layer the writes read.
    fn host_config(default_persona: &str) -> Config {
        let mut config = crate::tui::chat_session::testing::test_config(
            Path::new("/tmp/personas").to_path_buf(),
            Path::new("/tmp/memory.sqlite").to_path_buf(),
        );
        config.default_persona = default_persona.to_string();
        config.autostart_personas = None;
        config.autostart_modes = None;
        config
    }

    fn identities() -> Vec<IdentityFile> {
        vec![
            IdentityFile {
                name: "SOUL.md".to_string(),
                path: "/p/robbie/SOUL.md".to_string(),
                present: true,
            },
            IdentityFile {
                name: "IDENTITY.md".to_string(),
                path: "/p/robbie/IDENTITY.md".to_string(),
                present: false,
            },
        ]
    }

    fn shell() -> Shell {
        Shell::new(RouterOptions {
            start_persona: Some("robbie".to_string()),
            default_persona: "lena".to_string(),
            ..Default::default()
        })
    }

    // --- the guards ---------------------------------------------------------

    #[test]
    fn the_default_guard_says_what_the_key_would_do() {
        assert_eq!(make_default_guard_notice("robbie", false, 3), None);
        assert_eq!(
            make_default_guard_notice("robbie", true, 3).as_deref(),
            Some(
                "robbie is already the default — open another phantom and press ↵ on Default to hand it over"
            )
        );
        assert_eq!(
            make_default_guard_notice("robbie", true, 1).as_deref(),
            Some("robbie is the only phantom on this host, so it is the default")
        );
    }

    // --- make default -------------------------------------------------------

    #[test]
    fn a_declined_make_default_writes_nothing_and_keeps_the_bar() {
        let mut config = host_config("lena");
        let mut q = Questions::new(vec![false], vec![]);
        let mut deps = FakeDeps::default();
        let notice = change_default_persona("robbie", "lena", &mut config, &mut q, &mut deps);
        assert_eq!(notice, None);
        assert_eq!(
            q.asked_confirms[0].title,
            "Make robbie the default persona?"
        );
        assert!(q.asked_confirms[0].danger);
        assert_eq!(
            q.asked_confirms[0].consequence.summary.as_deref(),
            Some("robbie takes over /update and /restart from lena")
        );
        assert!(deps.calls.is_empty(), "nothing was written");
    }

    #[test]
    fn making_a_phantom_default_saves_the_state_and_says_so() {
        let mut config = host_config("lena");
        let mut q = Questions::new(vec![true], vec![]);
        let mut deps = FakeDeps::default();
        let notice = change_default_persona("robbie", "lena", &mut config, &mut q, &mut deps);
        assert_eq!(notice.as_deref(), Some("default_persona: lena → robbie"));
        assert_eq!(
            deps.saved_state
                .as_ref()
                .and_then(|s| s.default_persona.as_deref()),
            Some("robbie")
        );
        assert_eq!(
            deps.calls,
            vec!["load_state", "save_state", "restart_service"]
        );
        assert_eq!(config.default_persona, "robbie");
    }

    // --- release channel ----------------------------------------------------

    #[test]
    fn the_release_ring_flips_between_stable_and_preview() {
        assert_eq!(next_release_channel("preview"), "stable");
        assert_eq!(next_release_channel("stable"), "preview");
        assert_eq!(next_release_channel(""), "preview");
    }

    #[test]
    fn toggling_the_release_ring_confirms_then_writes() {
        let mut config = host_config("lena");
        let mut q = Questions::new(vec![true], vec![]);
        let mut deps = FakeDeps::default();
        let notice = change_release_channel("stable", &mut config, &mut q, &mut deps);
        assert_eq!(notice.as_deref(), Some("release channel: stable → preview"));
        assert_eq!(
            q.asked_confirms[0].title,
            "Follow the preview release channel?"
        );
        assert!(!q.asked_confirms[0].danger);
        assert_eq!(deps.calls, vec!["write_update_channel:preview"]);
    }

    #[test]
    fn a_declined_release_flip_writes_nothing() {
        let mut config = host_config("lena");
        let mut q = Questions::new(vec![false], vec![]);
        let mut deps = FakeDeps::default();
        let notice = change_release_channel("preview", &mut config, &mut q, &mut deps);
        assert_eq!(notice, None);
        assert!(deps.calls.is_empty());
    }

    // --- remove -------------------------------------------------------------

    #[test]
    fn the_default_cannot_be_removed_and_the_guard_says_why() {
        let mut config = host_config("lena");
        let mut q = Questions::new(vec![], vec![]);
        let mut deps = FakeDeps::default();
        let notice = change_remove_persona("lena", true, "lena", 3, &mut config, &mut q, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("lena is the default — make another phantom the default before removing it")
        );
        assert!(
            q.asked_confirms.is_empty(),
            "the guard comes before the confirm"
        );
        assert!(deps.calls.is_empty());
    }

    #[test]
    fn a_removal_confirm_demands_the_typed_name_and_archives() {
        let mut config = host_config("lena");
        config.autostart_personas = Some(vec!["robbie".to_string()]);
        let mut q = Questions::new(vec![true], vec![]);
        let mut deps = FakeDeps {
            archive: "/archive/robbie-20261225".to_string(),
            ..Default::default()
        };
        let notice =
            change_remove_persona("robbie", true, "lena", 2, &mut config, &mut q, &mut deps);
        assert_eq!(
            notice.as_deref(),
            Some("removed robbie — archived as /archive/robbie-20261225")
        );
        let confirm = &q.asked_confirms[0];
        assert_eq!(confirm.title, "Remove robbie from this host?");
        assert!(confirm.danger);
        assert_eq!(confirm.confirm_name.as_deref(), Some("robbie"));
        assert_eq!(
            q.asked_confirms[0].consequence.summary.as_deref(),
            Some("robbie's directory moves to personas-archive/; its engine auth is cleared")
        );
        assert_eq!(
            deps.calls,
            vec![
                "write_autostart_personas:",
                "archive_persona:robbie",
                "remove_native_agent_dir:robbie",
                "restart_service"
            ]
        );
        assert!(
            deps.autostart_personas.is_empty(),
            "the removed phantom's autostart entry is dropped"
        );
    }

    #[test]
    fn a_declined_removal_moves_nothing() {
        let mut config = host_config("lena");
        let mut q = Questions::new(vec![false], vec![]);
        let mut deps = FakeDeps::default();
        let notice =
            change_remove_persona("robbie", false, "lena", 2, &mut config, &mut q, &mut deps);
        assert_eq!(notice, None);
        assert!(deps.calls.is_empty());
    }

    // --- edit identity ------------------------------------------------------

    #[test]
    fn the_identity_picker_offers_every_file_and_returns_the_pick() {
        let rows = identity_rows(&identities());
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].name, "IDENTITY.md");
        assert!(!rows[1].present);
        let mut q = Questions::new(vec![], vec![Some("/p/robbie/IDENTITY.md")]);
        let picked = edit_identity("robbie", &rows, &mut q);
        assert_eq!(picked.as_deref(), Some("/p/robbie/IDENTITY.md"));
        let request = &q.asked_choices[0];
        assert_eq!(request.title, "Which file for robbie?");
        assert_eq!(
            request.options[1].hint.as_deref(),
            Some("does not exist yet")
        );
        assert_eq!(request.options[0].hint, None);
    }

    #[test]
    fn dismissing_the_identity_picker_opens_nothing() {
        let rows = identity_rows(&identities());
        let mut q = Questions::new(vec![], vec![None]);
        assert_eq!(edit_identity("robbie", &rows, &mut q), None);
        assert_eq!(q.asked_choices.len(), 1);
    }

    #[test]
    fn opening_the_editor_mounts_the_screen_and_reads_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("IDENTITY.md");
        std::fs::write(&path, "you are robbie\n").unwrap();
        let path = path.to_string_lossy().into_owned();
        let mut sh = shell();
        // A draft left by a previous file must never survive the mount.
        sh.states.editor = Some(crate::tui::file_editor::FileEditorState::loaded("stale"));
        open_identity_editor(&mut sh, &path);
        assert_eq!(sh.router.editor_path(), Some(path.as_str()));
        assert_eq!(sh.router.screen(), crate::tui::app::Screen::Editor);
        let editor = sh.states.editor.as_mut().expect("the editor is mounted");
        assert_eq!(editor.load_error, None);
        assert!(!editor.is_dirty(), "the buffer is the file's text");
        assert_eq!(
            editor.apply_key(crate::tui::file_editor::FileEditorKey::CtrlS, 35),
            crate::tui::file_editor::FileEditorAction::Save {
                text: "you are robbie\n".to_string(),
                exit: false,
            }
        );
    }

    #[test]
    fn the_identity_pick_opens_the_file_and_editing_it_esc_leaves_clean() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("SOUL.md");
        std::fs::write(&path, "be brief\n").unwrap();
        let path = path.to_string_lossy().into_owned();
        let rows = vec![IdentityFileRow {
            name: "SOUL.md".to_string(),
            path: path.clone(),
            present: true,
        }];
        let mut sh = shell();
        let pump = start_edit_identity(&mut sh, "robbie".to_string(), rows, || {})
            .expect("the picker starts");
        let question = pump.next_question().expect("the picker asks");
        assert!(sh.park_question(question));
        assert!(pump.answer_command(&HostCommand::Choose(Some(path.clone()))));
        let opened = pump.next_question().expect("the editor opens");
        assert_eq!(opened, ScreenQuestion::OpenEditor(path.clone()));
        assert!(sh.park_question(opened));
        assert!(sh.park_question(pump.next_question().expect("the route ends")));

        let editor = sh.states.editor.as_mut().expect("the editor is mounted");
        assert_eq!(
            editor.apply_key(
                crate::tui::file_editor::FileEditorKey::Char("x".to_string()),
                35
            ),
            crate::tui::file_editor::FileEditorAction::Handled,
            "typing edits the file's buffer"
        );
        assert!(editor.is_dirty());
    }

    // --- the routes on the loop ---------------------------------------------

    /// The host the loop tests run on: a scratch config home, data home and
    /// persona directories, inside an engine scope so no real host is touched.
    /// The ambient bot tokens must not leak into the scratch config.
    fn on_a_host(body: impl FnOnce()) {
        let _env = crate::paths::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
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
        std::fs::write(&config_path, "default_persona = \"lena\"\n").unwrap();
        for name in ["lena", "robbie"] {
            let persona_dir = data_home.join("phantombot").join("personas").join(name);
            std::fs::create_dir_all(&persona_dir).unwrap();
        }
        let scope = crate::engine_scope::EngineScope {
            config_home: config_home.display().to_string(),
            data_home: data_home.display().to_string(),
            state_home: state_home.display().to_string(),
            ..Default::default()
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::engine_scope::run_in_engine_scope(scope, body)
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

    #[test]
    fn start_change_default_persona_lands_the_guard_without_a_thread() {
        let mut sh = shell();
        let pump = start_change_default_persona(
            &mut sh,
            "robbie".to_string(),
            true,
            3,
            "robbie".to_string(),
            || {},
        );
        assert!(pump.is_none(), "the guard needs no flow");
        assert_eq!(
            sh.router.notice(),
            Some(
                "robbie is already the default — open another phantom and press ↵ on Default to hand it over"
            )
        );
        assert!(!sh.router.prompting(), "no latch was raised");
    }

    #[test]
    fn start_change_default_persona_asks_its_confirm_and_keeps_the_bar_on_no() {
        on_a_host(|| {
            let mut sh = shell();
            sh.router.set_notice("kept");
            let pump = start_change_default_persona(
                &mut sh,
                "robbie".to_string(),
                false,
                3,
                "lena".to_string(),
                || {},
            )
            .expect("the route starts");
            assert!(sh.router.prompting(), "the latch is up while the flow runs");
            let question = pump.next_question().expect("the confirm is asked");
            let ScreenQuestion::Confirm(request) = &question else {
                panic!("expected a Confirm screen, got {question:?}");
            };
            assert_eq!(request.title, "Make robbie the default persona?");
            assert!(request.danger);
            assert_eq!(
                request.consequence.summary.as_deref(),
                Some("robbie takes over /update and /restart from lena")
            );
            assert!(sh.park_question(question));
            assert!(pump.answer_command(&HostCommand::Confirm(false)));
            let done = pump.next_question().expect("the route ends");
            assert_eq!(done, ScreenQuestion::FlowDone(String::new()));
            assert!(sh.park_question(done));
            assert_eq!(sh.router.notice(), Some("kept"), "No writes nothing");
            assert!(!sh.router.prompting(), "the latch ends with the flow");
        });
    }

    #[test]
    fn start_change_release_channel_asks_its_confirm_and_keeps_the_bar_on_no() {
        on_a_host(|| {
            let mut sh = shell();
            sh.router.set_notice("kept");
            let pump = start_change_release_channel(
                &mut sh,
                "robbie".to_string(),
                "stable".to_string(),
                || {},
            )
            .expect("the route starts");
            let question = pump.next_question().expect("the confirm is asked");
            let ScreenQuestion::Confirm(request) = &question else {
                panic!("expected a Confirm screen, got {question:?}");
            };
            assert_eq!(request.title, "Follow the preview release channel?");
            assert!(!request.danger);
            assert!(sh.park_question(question));
            assert!(pump.answer_command(&HostCommand::Confirm(false)));
            let done = pump.next_question().expect("the route ends");
            assert_eq!(done, ScreenQuestion::FlowDone(String::new()));
            assert!(sh.park_question(done));
            assert_eq!(sh.router.notice(), Some("kept"));
            assert!(!sh.router.prompting());
        });
    }

    #[test]
    fn start_remove_persona_lands_the_guard_without_a_thread() {
        let mut sh = shell();
        let pump = start_remove_persona(
            &mut sh,
            "lena".to_string(),
            true,
            "lena".to_string(),
            1,
            || {},
        );
        assert!(pump.is_none());
        assert_eq!(
            sh.router.notice(),
            Some(
                "lena is the only phantom on this host and the default — nothing to hand the host to"
            )
        );
        assert!(!sh.router.prompting());
    }

    #[test]
    fn start_remove_persona_asks_the_typed_name_and_moves_nothing_on_no() {
        on_a_host(|| {
            let mut sh = shell();
            sh.router.set_notice("kept");
            let pump = start_remove_persona(
                &mut sh,
                "robbie".to_string(),
                true,
                "lena".to_string(),
                2,
                || {},
            )
            .expect("the route starts");
            let question = pump.next_question().expect("the confirm is asked");
            let ScreenQuestion::Confirm(request) = &question else {
                panic!("expected a Confirm screen, got {question:?}");
            };
            assert_eq!(request.title, "Remove robbie from this host?");
            assert!(request.danger);
            assert_eq!(request.confirm_name.as_deref(), Some("robbie"));
            assert!(sh.park_question(question));
            assert!(pump.answer_command(&HostCommand::Confirm(false)));
            let done = pump.next_question().expect("the route ends");
            assert_eq!(done, ScreenQuestion::FlowDone(String::new()));
            assert!(sh.park_question(done));
            assert_eq!(sh.router.notice(), Some("kept"));
            assert!(!sh.router.prompting());
        });
    }

    #[test]
    fn start_edit_identity_opens_the_editor_on_the_pick() {
        let mut sh = shell();
        let rows = identity_rows(&identities());
        let pump = start_edit_identity(&mut sh, "robbie".to_string(), rows, || {})
            .expect("the picker starts");
        let question = pump.next_question().expect("the picker is asked");
        let ScreenQuestion::Choice(request) = &question else {
            panic!("expected a Choose screen, got {question:?}");
        };
        assert_eq!(request.title, "Which file for robbie?");
        assert!(sh.park_question(question));
        assert!(pump.answer_command(&HostCommand::Choose(Some("/p/robbie/SOUL.md".to_string()))));
        let opened = pump.next_question().expect("the editor is opened");
        assert_eq!(
            opened,
            ScreenQuestion::OpenEditor("/p/robbie/SOUL.md".to_string())
        );
        assert!(sh.park_question(opened));
        assert_eq!(sh.router.editor_path(), Some("/p/robbie/SOUL.md"));
        assert_eq!(sh.router.screen(), crate::tui::app::Screen::Editor);
        let done = pump.next_question().expect("the route ends");
        assert_eq!(done, ScreenQuestion::FlowDone(String::new()));
        assert!(sh.park_question(done));
        assert_eq!(
            sh.router.notice(),
            None,
            "opening the editor sets no notice"
        );
        assert!(!sh.router.prompting());
    }
}
