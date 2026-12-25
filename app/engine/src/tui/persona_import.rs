//! The OpenClaw import and archive-restore routes (`importOpenClawAgent` and
//! `restoreArchivedPersona` in `src/tui/App.tsx`), R8b.
//!
//! Two `HostCommand`s land here, one per door:
//!
//! - `ImportAgent { from_wizard }` — the wizard's opening Import pick and
//!   Configure → New persona's Import row. The source box (pre-filled with
//!   OpenClaw's default workspace only when it is really there), the persona
//!   name (the folder's basename as the suggestion, never the literal
//!   `workspace`), the overwrite confirm when the name is taken, then the
//!   write through the CLI's own `runImportPersona` with an explicit source:
//!   the TUI and `phantombot import-persona` cannot import differently shaped
//!   personas. From the wizard the import continues into the Brain steps
//!   (`wizard_brain` with [`BrainLanding::Imported`]) exactly as the wizard's
//!   Create does; from Configure it lands in Configure with the "finish its
//!   settings" notice.
//! - `RestoreArchived` — New persona's Restore row: the archive picker from
//!   `list_archives` (empty → `no archived personas to restore`), the name box
//!   prefilled with the archived persona's name (blank keeps it), the overwrite
//!   confirm when the name is taken, then `apply_restore` (archiving the
//!   existing directory first, as the CLI does) and `ensure_persona_scaffold`.
//!
//! Both run on a `tui-flow` thread over [`super::app_flow::start_flow`], ask
//! through the app's question bridge, land the persona with
//! [`ScreenQuestion::CreatedPersona`](super::question_queue::ScreenQuestion::CreatedPersona)
//! before their [`FlowDone`](super::question_queue::ScreenQuestion::FlowDone)
//! notice, and end with `offerRestart` (`maybe_prompt_restart`) because the
//! import can write host telegram/voice config read only on the next spawn.
//! `setPrompting(false)` and `refresh` are the flow runner's own end.

use std::path::Path;

use crate::cli_prompt::{ChoosePrompt, ConfirmPrompt, LinePrompter, Prompter, ValuePrompt};
use crate::cli_restart::maybe_prompt_restart;
use crate::persona::archive::list_archives;
use crate::persona::scaffold::ensure_persona_scaffold;
use crate::persona_cli::{apply_restore, run_import_persona, RunImportPersonaInput};
use crate::services::lifecycle::ServiceControl;

use super::app_flow::start_flow;
use super::app_questions::{QuestionBridge, QuestionHost};
use super::app_settings::{
    import_configure_notice, import_error_notice, import_failure_notice, import_name_prompt,
    import_source_missing, import_source_prompt, import_success_notice, import_suggested_name,
    import_target, overwrite_confirm, restore_error_notice, restore_name_prompt, restore_prompt,
    restore_success_notice, restore_target, ArchiveRow, IMPORT_CANCELLED, IMPORT_INVALID_NAME,
    RESTORE_CANCELLED, RESTORE_INVALID_NAME, RESTORE_NONE,
};
use super::app_shell::Shell;
use super::ask::AskRequest;
use super::choose::ChooseRequest;
use super::confirm::{ConfirmRequest, Consequence as ScreenConsequence};
use super::gate::valid_persona_name;
use super::question_queue::{BrainLanding, FlowQuestions, QuestionPump};

/// The two routes' questions: the source and name boxes, the archive picker
/// and the overwrite confirm.
pub trait PersonaImportQuestions {
    /// `askValue` — the typed value; `None` when the user backed out (esc).
    fn ask_value(&mut self, request: AskRequest) -> Option<String>;
    /// `askChoice` — the picked value; `None` when the user backed out.
    fn ask_choice(&mut self, request: ChooseRequest) -> Option<String>;
    /// `askConfirmValue` — yes/no; esc is the same answer as No.
    fn ask_confirm(&mut self, request: ConfirmRequest) -> bool;
}

impl PersonaImportQuestions for QuestionBridge<'_> {
    fn ask_value(&mut self, request: AskRequest) -> Option<String> {
        QuestionBridge::ask_value(self, request)
    }

    fn ask_choice(&mut self, request: ChooseRequest) -> Option<String> {
        QuestionBridge::ask_choice(self, request)
    }

    fn ask_confirm(&mut self, request: ConfirmRequest) -> bool {
        QuestionBridge::ask_confirm(self, request)
    }
}

/// What `importOpenClawAgent` decided: the notice alone when it did not
/// import (cancelled, refused, failed), or the persona it imported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportOutcome {
    /// Nothing was imported; the notice the bar lands.
    NotImported(String),
    /// The persona was imported; `notice` is the line the flow ends on (the
    /// Configure notice from that door, the `imported <target> from OpenClaw`
    /// line from the wizard until the Brain steps replace it).
    Imported { target: String, notice: String },
}

/// What `restoreArchivedPersona` decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreOutcome {
    /// Nothing was restored; the notice the bar lands.
    NotRestored(String),
    /// The persona was restored from the archive; the notice names both.
    Restored { target: String, notice: String },
}

/// `importOpenClawAgent`: the questions, the overwrite confirm and the write
/// through `runImportPersona` with an explicit source.
///
/// `openclaw_default` is the path the source box is prefilled with (OpenClaw's
/// default workspace, only when it is really there). `existing` is the host's
/// persona names, for the overwrite confirm. The Brain steps and the restart
/// offer belong to the caller: they run on the flow's own screens after the
/// landing.
pub fn import_openclaw_agent(
    from_wizard: bool,
    openclaw_default: Option<&str>,
    existing: &[String],
    q: &mut dyn PersonaImportQuestions,
    service: &mut dyn ServiceControl,
) -> ImportOutcome {
    let Some(source) = q.ask_value(import_source_prompt(openclaw_default)) else {
        return ImportOutcome::NotImported(IMPORT_CANCELLED.to_string());
    };
    if source.is_empty() {
        return ImportOutcome::NotImported(IMPORT_CANCELLED.to_string());
    }
    if !Path::new(&source).exists() {
        return ImportOutcome::NotImported(import_source_missing(&source));
    }

    let suggested = import_suggested_name(&source);
    let Some(name) = q.ask_value(import_name_prompt(suggested.as_deref())) else {
        return ImportOutcome::NotImported(IMPORT_CANCELLED.to_string());
    };
    let target = import_target(&name, suggested.as_deref());
    // A typed name is validated like every other name box: the importer's own
    // check is looser, and a persona the rest of the app refuses to address
    // is not an import that worked.
    if !valid_persona_name(&target) {
        return ImportOutcome::NotImported(IMPORT_INVALID_NAME.to_string());
    }
    if existing.iter().any(|p| p == &target) && !q.ask_confirm(overwrite_confirm(&target)) {
        return ImportOutcome::NotImported(IMPORT_CANCELLED.to_string());
    }

    let config = match crate::config::load(None) {
        Ok(config) => config,
        Err(error) => {
            return ImportOutcome::NotImported(import_error_notice(&error.to_string()));
        }
    };
    // The importer writes the CLI's own output; only its first line survives
    // on a failure. Both streams go to one buffer, as `output += chunk` does.
    let mut out: Vec<u8> = Vec::new();
    let mut err: Vec<u8> = Vec::new();
    // The direct-source path never asks: the flow's own screens asked already.
    let mut prompter = LinePrompter::new(std::io::empty(), std::io::sink());
    let state_path = crate::state::state_path();
    let code = run_import_persona(
        RunImportPersonaInput {
            source: Some(source.as_str()),
            as_name: Some(target.as_str()),
            overwrite: true,
            no_telegram: false,
            personas_dir: None,
            config: &config,
            state_path: &state_path,
            openclaw_config_path: None,
            prompter: &mut prompter,
            service,
        },
        &mut out,
        &mut err,
    );
    if code != 0 {
        let output = format!(
            "{}{}",
            String::from_utf8_lossy(&out),
            String::from_utf8_lossy(&err)
        );
        return ImportOutcome::NotImported(import_failure_notice(&output, &target));
    }

    let notice = if from_wizard {
        import_success_notice(&target)
    } else {
        import_configure_notice(&target)
    };
    ImportOutcome::Imported { target, notice }
}

/// `restoreArchivedPersona`: the archive picker, the name box, the overwrite
/// confirm and the restore itself.
///
/// `personas_dir` is the host's personas root (the archives live in
/// `personas-archive/` under it); `existing` is the host's persona names, for
/// the overwrite confirm.
pub fn restore_archived_persona(
    personas_dir: &str,
    existing: &[String],
    q: &mut dyn PersonaImportQuestions,
) -> RestoreOutcome {
    let archives = match list_archives(Path::new(personas_dir)) {
        Ok(archives) => archives,
        Err(error) => {
            return RestoreOutcome::NotRestored(restore_error_notice(&error.to_string()));
        }
    };
    if archives.is_empty() {
        return RestoreOutcome::NotRestored(RESTORE_NONE.to_string());
    }
    let rows: Vec<ArchiveRow> = archives
        .iter()
        .map(|a| ArchiveRow {
            archive_name: a.archive_name.clone(),
            name: a.name.clone(),
            dir: a.dir.display().to_string(),
        })
        .collect();
    let Some(picked) = q.ask_choice(restore_prompt(&rows)) else {
        return RestoreOutcome::NotRestored(RESTORE_CANCELLED.to_string());
    };
    let Some(chosen) = archives.iter().find(|a| a.archive_name == picked) else {
        return RestoreOutcome::NotRestored(RESTORE_CANCELLED.to_string());
    };

    let Some(name) = q.ask_value(restore_name_prompt(&chosen.name)) else {
        return RestoreOutcome::NotRestored(RESTORE_CANCELLED.to_string());
    };
    let target = restore_target(&name, &chosen.name);
    if !valid_persona_name(&target) {
        return RestoreOutcome::NotRestored(RESTORE_INVALID_NAME.to_string());
    }
    if existing.iter().any(|p| p == &target) && !q.ask_confirm(overwrite_confirm(&target)) {
        return RestoreOutcome::NotRestored(RESTORE_CANCELLED.to_string());
    }

    let config = match crate::config::load(None) {
        Ok(config) => config,
        Err(error) => {
            return RestoreOutcome::NotRestored(restore_error_notice(&error.to_string()));
        }
    };
    let result = match apply_restore(&config, chosen, &target) {
        Ok(result) => result,
        Err(error) => return RestoreOutcome::NotRestored(restore_error_notice(&error)),
    };
    if let Err(error) = ensure_persona_scaffold(&result.dir) {
        return RestoreOutcome::NotRestored(restore_error_notice(&error.to_string()));
    }
    RestoreOutcome::Restored {
        target: target.clone(),
        notice: restore_success_notice(
            &target,
            &chosen.archive_name,
            result.also_archived.is_some(),
        ),
    }
}

/// `offerRestart()` inside a flow: `maybe_prompt_restart` on the flow's own
/// screens. Returns the note the bar ends on when the restart step set one
/// (`note(title ? \`${title}: ${body.split("\\n")[0]}\` : body)`), else `None`
/// and the flow's own notice stands.
fn offer_restart(
    questions: &mut FlowQuestions,
    service: &mut dyn ServiceControl,
) -> Option<String> {
    struct RestartPrompter<'a> {
        questions: &'a mut FlowQuestions,
        notice: Option<String>,
    }

    impl Prompter for RestartPrompter<'_> {
        fn intro(&mut self, _title: &str) {}
        fn outro(&mut self, _message: &str) {}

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
        /// longRunning: false, restarts: true } })`: a confirm is never a
        /// cancel, so backing out counts as "no".
        fn confirm(&mut self, input: &ConfirmPrompt) -> Option<bool> {
            Some(self.questions.ask_confirm(ConfirmRequest {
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

    let mut prompter = RestartPrompter {
        questions,
        notice: None,
    };
    maybe_prompt_restart(service, &mut prompter);
    prompter.notice
}

/// `importOpenClawAgent(fromWizard)` on the flow's own question channel: the
/// questions, the write, the landing, the wizard's Brain steps when it came
/// from the wizard, and the restart offer. Returns the notice the bar ends on.
pub fn run_import_flow(
    from_wizard: bool,
    openclaw_default: Option<&str>,
    existing: &[String],
    questions: &mut FlowQuestions,
    service: &mut dyn ServiceControl,
) -> String {
    let outcome = {
        let mut bridge = QuestionBridge::new(questions);
        import_openclaw_agent(
            from_wizard,
            openclaw_default,
            existing,
            &mut bridge,
            service,
        )
    };
    let (target, mut notice) = match outcome {
        ImportOutcome::NotImported(notice) => return notice,
        ImportOutcome::Imported { target, notice } => (target, notice),
    };
    // `setPersonaName(target); navRef.current = []`: an imported persona is
    // not a place to go back to, from either door.
    questions.created_persona(&target);
    if from_wizard {
        // The same Brain steps the wizard's Create continues into: OpenClaw's
        // brain config does not come across, so an imported phantom is as
        // brainless as a created one and chat is earned by a verified brain.
        let landing = BrainLanding::Imported {
            persona: target.clone(),
        };
        notice = super::brain_row::wizard_brain(&target, landing, &notice, questions);
    }
    if let Some(note) = offer_restart(questions, service) {
        notice = note;
    }
    notice
}

/// `restoreArchivedPersona()` on the flow's own question channel: the
/// questions, the restore, the landing and the restart offer. Returns the
/// notice the bar ends on.
pub fn run_restore_flow(
    personas_dir: &str,
    existing: &[String],
    questions: &mut FlowQuestions,
    service: &mut dyn ServiceControl,
) -> String {
    let outcome = {
        let mut bridge = QuestionBridge::new(questions);
        restore_archived_persona(personas_dir, existing, &mut bridge)
    };
    let (target, mut notice) = match outcome {
        RestoreOutcome::NotRestored(notice) => return notice,
        RestoreOutcome::Restored { target, notice } => (target, notice),
    };
    questions.created_persona(&target);
    if let Some(note) = offer_restart(questions, service) {
        notice = note;
    }
    notice
}

/// `HostCommand::ImportAgent { from_wizard }` — the import on its own
/// `tui-flow` thread.
pub fn start_import_agent(
    shell: &mut Shell,
    from_wizard: bool,
    existing: Vec<String>,
    openclaw_default: Option<String>,
    wake: impl Fn() + Send + 'static,
) -> Option<QuestionPump> {
    start_flow(shell, "import", wake, move |questions| {
        let mut service = crate::services::platform::default_service_control();
        run_import_flow(
            from_wizard,
            openclaw_default.as_deref(),
            &existing,
            questions,
            &mut *service,
        )
    })
}

/// `HostCommand::RestoreArchived` — the restore on its own `tui-flow` thread.
pub fn start_restore_archived(
    shell: &mut Shell,
    personas_dir: String,
    existing: Vec<String>,
    wake: impl Fn() + Send + 'static,
) -> Option<QuestionPump> {
    start_flow(shell, "restore", wake, move |questions| {
        let mut service = crate::services::platform::default_service_control();
        run_restore_flow(&personas_dir, &existing, questions, &mut *service)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli_restart::testing::FakeService;
    use crate::engine_scope::{run_in_engine_scope, EngineScope};
    use crate::tui::app::RouterOptions;
    use crate::tui::app_dispatch::HostCommand;
    use crate::tui::question_queue::ScreenQuestion;

    /// The host the threaded tests run on: a scratch config home, data home
    /// and personas root inside an engine scope so no real host is touched.
    /// The ambient bot tokens must not leak into the scratch config.
    fn on_a_host(body: impl FnOnce(&std::path::Path)) {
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
        let personas = data_home.join("phantombot").join("personas");
        std::fs::create_dir_all(personas.join("lena")).unwrap();
        let scope = EngineScope {
            config_home: config_home.display().to_string(),
            data_home: data_home.display().to_string(),
            state_home: state_home.display().to_string(),
            ..Default::default()
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_in_engine_scope(scope, || body(&personas))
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

    fn restore_pump(sh: &mut Shell, personas_dir: &str, existing: Vec<String>) -> QuestionPump {
        let dir = personas_dir.to_string();
        start_flow(
            sh,
            "restore",
            || {},
            move |questions| {
                let mut service = FakeService::default();
                run_restore_flow(&dir, &existing, questions, &mut service)
            },
        )
        .expect("the flow starts")
    }

    fn import_pump(
        sh: &mut Shell,
        from_wizard: bool,
        existing: Vec<String>,
        openclaw_default: Option<String>,
    ) -> QuestionPump {
        start_flow(
            sh,
            "import",
            || {},
            move |questions| {
                let mut service = FakeService::default();
                run_import_flow(
                    from_wizard,
                    openclaw_default.as_deref(),
                    &existing,
                    questions,
                    &mut service,
                )
            },
        )
        .expect("the flow starts")
    }

    fn answer_value(pump: &QuestionPump, value: Option<&str>) -> ScreenQuestion {
        assert!(pump.answer_command(&HostCommand::Ask(value.map(str::to_string))));
        pump.next_question().expect("the flow asks again")
    }

    /// An archive directory named the way `archive_persona` names one, with an
    /// IDENTITY.md inside.
    fn archive(personas: &Path, name: &str) -> String {
        let archive_name = format!("{name}-2026-12-01T10-00-00-000Z");
        let dir = personas
            .parent()
            .unwrap()
            .join("personas-archive")
            .join(&archive_name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("IDENTITY.md"), format!("archived {name}")).unwrap();
        archive_name
    }

    #[test]
    fn a_restore_walks_the_picker_name_and_lands_the_persona() {
        on_a_host(|personas| {
            let archive_name = archive(personas, "atlas");
            let mut sh = shell();
            let pump = restore_pump(
                &mut sh,
                &personas.display().to_string(),
                vec!["lena".into()],
            );
            assert!(sh.router.prompting(), "the latch is up while the flow runs");

            let picker = pump.next_question().expect("the archive picker is asked");
            let ScreenQuestion::Choice(request) = &picker else {
                panic!("expected the picker, got {picker:?}");
            };
            assert_eq!(request.title, "Restore an archived persona");
            assert_eq!(request.options.len(), 1);
            assert_eq!(request.options[0].value, archive_name);
            assert_eq!(request.options[0].label, "atlas");
            assert!(request.options[0]
                .hint
                .as_deref()
                .unwrap()
                .ends_with(&archive_name));
            assert!(sh.park_question(picker));
            assert!(pump.answer_command(&HostCommand::Choose(Some(archive_name.clone()))));

            let name_box = pump.next_question().expect("the name box is asked");
            let ScreenQuestion::Value(request) = &name_box else {
                panic!("expected the name box, got {name_box:?}");
            };
            assert_eq!(request.title, "Persona name");
            assert_eq!(request.hint.as_deref(), Some("blank keeps 'atlas'"));
            assert_eq!(request.initial.as_deref(), Some("atlas"));
            assert!(request.allow_empty);
            assert!(sh.park_question(name_box));
            // A blank box keeps the archived persona's name.
            let landed = answer_value(&pump, Some(""));
            assert_eq!(landed, ScreenQuestion::CreatedPersona("atlas".to_string()));
            assert!(sh.park_question(landed));
            let done = pump.next_question().expect("the notice follows");
            assert_eq!(
                done,
                ScreenQuestion::FlowDone(format!("restored atlas from {archive_name}"))
            );
            assert!(sh.park_question(done));
            assert_eq!(sh.router.persona_name(), "atlas");
            assert_eq!(sh.router.screen(), crate::tui::app::Screen::Persona);
            assert!(!sh.router.prompting());
            assert!(personas.join("atlas").join("IDENTITY.md").exists());
        });
    }

    #[test]
    fn a_restore_over_an_existing_name_asks_first_and_archives_it() {
        on_a_host(|personas| {
            let archive_name = archive(personas, "atlas");
            std::fs::create_dir_all(personas.join("bob")).unwrap();
            let mut sh = shell();
            let pump = restore_pump(
                &mut sh,
                &personas.display().to_string(),
                vec!["lena".into(), "bob".into()],
            );
            assert!(sh.park_question(pump.next_question().unwrap()));
            assert!(pump.answer_command(&HostCommand::Choose(Some(archive_name.clone()))));
            assert!(sh.park_question(pump.next_question().unwrap()));
            let confirm = answer_value(&pump, Some("bob"));
            let ScreenQuestion::Confirm(request) = &confirm else {
                panic!("expected the overwrite confirm, got {confirm:?}");
            };
            assert_eq!(
                request.title,
                "Persona 'bob' already exists — overwrite it?"
            );
            assert!(request.danger);
            assert_eq!(
                request.consequence.summary.as_deref(),
                Some("the current directory is archived to personas-archive/ first")
            );
            assert!(sh.park_question(confirm));
            assert!(pump.answer_command(&HostCommand::Confirm(true)));
            let landed = pump.next_question().expect("the landing follows");
            assert_eq!(landed, ScreenQuestion::CreatedPersona("bob".to_string()));
            assert!(sh.park_question(landed));
            let ScreenQuestion::FlowDone(notice) = pump.next_question().unwrap() else {
                panic!("expected FlowDone");
            };
            assert_eq!(
                notice,
                format!("restored bob from {archive_name} — previous bob archived")
            );
        });
    }

    #[test]
    fn a_restore_declined_or_invalid_lands_its_notice_and_lands_no_persona() {
        on_a_host(|personas| {
            let archive_name = archive(personas, "atlas");
            let dir = personas.display().to_string();

            let mut sh = shell();
            let pump = restore_pump(&mut sh, &dir, vec!["bob".into()]);
            assert!(sh.park_question(pump.next_question().unwrap()));
            assert!(pump.answer_command(&HostCommand::Choose(Some(archive_name.clone()))));
            assert!(sh.park_question(pump.next_question().unwrap()));
            let confirm = answer_value(&pump, Some("bob"));
            assert!(sh.park_question(confirm));
            assert!(pump.answer_command(&HostCommand::Confirm(false)));
            let done = pump.next_question().unwrap();
            assert_eq!(done, ScreenQuestion::FlowDone("restore cancelled".into()));
            assert!(sh.park_question(done));
            assert_eq!(sh.router.persona_name(), "lena");

            let mut sh = shell();
            let pump = restore_pump(&mut sh, &dir, vec![]);
            assert!(sh.park_question(pump.next_question().unwrap()));
            assert!(pump.answer_command(&HostCommand::Choose(Some(archive_name))));
            assert!(sh.park_question(pump.next_question().unwrap()));
            let done = answer_value(&pump, Some("Bad Name"));
            assert_eq!(
                done,
                ScreenQuestion::FlowDone(
                    "restore failed: use lowercase letters, digits, '-' or '_'".into()
                )
            );
        });
    }

    #[test]
    fn a_restore_with_no_archives_says_so_without_asking() {
        on_a_host(|personas| {
            let mut sh = shell();
            let pump = restore_pump(&mut sh, &personas.display().to_string(), vec![]);
            let done = pump.next_question().expect("the notice lands at once");
            assert_eq!(
                done,
                ScreenQuestion::FlowDone("no archived personas to restore".into())
            );
            assert!(sh.park_question(done));
            assert!(!sh.router.prompting());
        });
    }

    #[test]
    fn an_import_from_configure_lands_in_configure_with_its_notice() {
        on_a_host(|_personas| {
            let src = tempfile::tempdir().unwrap();
            let source = src.path().join("atlas");
            std::fs::create_dir_all(&source).unwrap();
            std::fs::write(source.join("SOUL.md"), "an atlas from OpenClaw").unwrap();
            let mut sh = shell();
            let pump = import_pump(&mut sh, false, vec!["lena".into()], None);

            let boxed = pump.next_question().expect("the source box is asked");
            let ScreenQuestion::Value(request) = &boxed else {
                panic!("expected the source box, got {boxed:?}");
            };
            assert_eq!(request.title, "Import from OpenClaw");
            assert_eq!(request.initial, None, "no default, no prefilled path");
            assert!(!request.allow_empty);
            assert!(sh.park_question(boxed));

            let name_box = answer_value(&pump, Some(source.to_str().unwrap()));
            let ScreenQuestion::Value(request) = &name_box else {
                panic!("expected the name box, got {name_box:?}");
            };
            assert_eq!(request.hint.as_deref(), Some("blank keeps 'atlas'"));
            assert_eq!(request.initial.as_deref(), Some("atlas"));
            assert!(sh.park_question(name_box));

            let landed = answer_value(&pump, Some(""));
            assert_eq!(landed, ScreenQuestion::CreatedPersona("atlas".to_string()));
            assert!(sh.park_question(landed));
            let done = pump.next_question().expect("the notice follows");
            assert_eq!(
                done,
                ScreenQuestion::FlowDone(
                    "imported atlas from OpenClaw — finish its settings below".into()
                )
            );
            assert!(sh.park_question(done));
            assert_eq!(sh.router.persona_name(), "atlas");
            assert_eq!(sh.router.screen(), crate::tui::app::Screen::Persona);
            assert!(!sh.router.prompting());
        });
    }

    #[test]
    fn an_import_with_no_such_directory_lands_the_missing_notice() {
        on_a_host(|_personas| {
            let mut sh = shell();
            let pump = import_pump(&mut sh, false, vec![], None);
            assert!(sh.park_question(pump.next_question().unwrap()));
            let done = answer_value(&pump, Some("/nowhere/openclaw-agent"));
            assert_eq!(
                done,
                ScreenQuestion::FlowDone(
                    "import failed: no such directory: /nowhere/openclaw-agent".into()
                )
            );
        });
    }

    #[test]
    fn a_workspace_source_offers_no_name_and_a_blank_box_is_refused() {
        on_a_host(|_personas| {
            let src = tempfile::tempdir().unwrap();
            let source = src.path().join("workspace");
            std::fs::create_dir_all(&source).unwrap();
            let mut sh = shell();
            let pump = import_pump(&mut sh, false, vec![], None);
            let boxed = pump.next_question().unwrap();
            assert!(sh.park_question(boxed));
            let name_box = answer_value(&pump, Some(source.to_str().unwrap()));
            let ScreenQuestion::Value(request) = &name_box else {
                panic!("expected the name box, got {name_box:?}");
            };
            assert_eq!(request.initial, None);
            assert_eq!(
                request.hint.as_deref(),
                Some("lowercase letters, digits, '-' or '_', starting with a letter or digit")
            );
            assert!(sh.park_question(name_box));
            let done = answer_value(&pump, Some(""));
            assert_eq!(
                done,
                ScreenQuestion::FlowDone(
                    "import failed: use lowercase letters, digits, '-' or '_', starting with a letter or digit"
                        .into()
                )
            );
        });
    }

    #[test]
    fn an_import_over_an_existing_name_asks_before_it_writes() {
        on_a_host(|_personas| {
            let src = tempfile::tempdir().unwrap();
            let source = src.path().join("atlas");
            std::fs::create_dir_all(&source).unwrap();
            let mut sh = shell();
            let pump = import_pump(&mut sh, false, vec!["lena".into(), "atlas".into()], None);
            assert!(sh.park_question(pump.next_question().unwrap()));
            assert!(sh.park_question(answer_value(&pump, Some(source.to_str().unwrap()))));
            let confirm = answer_value(&pump, Some("atlas"));
            let ScreenQuestion::Confirm(request) = &confirm else {
                panic!("expected the overwrite confirm, got {confirm:?}");
            };
            assert_eq!(
                request.title,
                "Persona 'atlas' already exists — overwrite it?"
            );
            assert!(sh.park_question(confirm));
            assert!(pump.answer_command(&HostCommand::Confirm(false)));
            let done = pump.next_question().unwrap();
            assert_eq!(done, ScreenQuestion::FlowDone("import cancelled".into()));
        });
    }

    #[test]
    fn an_import_from_the_wizard_continues_into_the_brain_steps() {
        on_a_host(|_personas| {
            let src = tempfile::tempdir().unwrap();
            let source = src.path().join("atlas");
            std::fs::create_dir_all(&source).unwrap();
            std::fs::write(source.join("IDENTITY.md"), "an atlas from OpenClaw").unwrap();
            let mut sh = shell();
            let pump = import_pump(&mut sh, true, vec!["lena".into()], None);
            assert!(sh.park_question(pump.next_question().unwrap()));
            assert!(sh.park_question(answer_value(&pump, Some(source.to_str().unwrap()))));
            let landed = answer_value(&pump, Some(""));
            assert_eq!(landed, ScreenQuestion::CreatedPersona("atlas".to_string()));
            assert!(sh.park_question(landed));

            // The wizard's Brain steps: the primary picker, esc = skip.
            let picker = pump.next_question().expect("the brain picker is asked");
            let ScreenQuestion::Choice(request) = &picker else {
                panic!("expected the brain picker, got {picker:?}");
            };
            assert_eq!(request.title, "Primary brain for atlas");
            assert!(sh.park_question(picker));
            assert!(pump.answer_command(&HostCommand::Choose(None)));

            let brain_landed = pump.next_question().expect("the brain landing follows");
            assert_eq!(
                brain_landed,
                ScreenQuestion::BrainLanded {
                    landing: BrainLanding::Imported {
                        persona: "atlas".to_string()
                    },
                    landing_is_chat: false,
                }
            );
            assert!(sh.park_question(brain_landed));
            let done = pump.next_question().expect("the notice follows");
            let ScreenQuestion::FlowDone(notice) = &done else {
                panic!("expected FlowDone, got {done:?}");
            };
            assert_eq!(
                notice,
                "no brain yet — Configure's Brain row (marked required) finishes setup"
            );
            assert!(sh.park_question(done));
            assert_eq!(sh.router.screen(), crate::tui::app::Screen::Persona);
            assert_eq!(sh.router.persona_name(), "atlas");
        });
    }
}
