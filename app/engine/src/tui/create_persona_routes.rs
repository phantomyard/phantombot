//! The create-persona routes — the wizard's `onFinish` and the Create Persona
//! screen's `onCreate` (`src/tui/App.tsx`, `src/tui/index.tsx`'s
//! `createPhantomFromWizard`), R8b.
//!
//! Two `HostCommand`s land here:
//!
//! - `WizardFinish(answers)` — the first-run wizard's last step: create the
//!   persona (or resume the one an earlier attempt left behind), join the host's
//!   autostart list when it already uses one, sync the heartbeat instances,
//!   then land in Configure under the new name with the created/updated notice.
//! - `CreatePersonaFinish(answers)` — the three-question Create flow: create
//!   the persona (never the default) and land in Configure with the "finish
//!   setup in Configure" notice.
//!
//! Both run on a `tui-flow` thread over [`super::app_flow::start_flow`]: the
//! write reads and rewrites `config.toml` and the identity files, and the
//! loop must stay quittable while it runs. When the write succeeded the flow
//! asks the loop to LAND the new persona
//! ([`ScreenQuestion::CreatedPersona`](super::question_queue::ScreenQuestion::CreatedPersona)
//! → `setPersonaName(name); nav = []; setScreen("persona")`) before its
//! [`FlowDone`](super::question_queue::ScreenQuestion::FlowDone) notice; a
//! failure lands `could not create <name>: <message>` and stays on the screen.
//!
//! A freshly created persona continues into the wizard's brain steps
//! (`wizardBrain` in `App.tsx`: primary → Pi install → fallback → verify) and
//! lands in chat only on a verified brain, otherwise in Configure. A resumed
//! wizard skips them.

use std::path::PathBuf;

use crate::persona_cli::{run_persona_new, PersonaNewInput};
use crate::persona_template::PersonaTone;

use super::app_flow::start_flow;
use super::app_settings::{create_persona_error, persona_created_notice, wizard_created_notice};
use super::app_shell::Shell;
use super::create_persona::CreatePersonaAnswers;
use super::question_queue::{BrainLanding, QuestionPump};
use super::wizard::WizardAnswers;

/// What `createPhantomFromWizard` returns: whether this call CREATED the
/// persona directory (`false` = the persona already existed and was resumed),
/// and the persona directory it lives in (the notice names it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedPersona {
    pub created: bool,
    pub personas_dir: PathBuf,
}

/// `createPhantomFromWizard(answers)`: create the persona when it does not
/// exist yet, join the host's autostart list when the host already uses one,
/// and sync the heartbeat instances.
///
/// `Err(message)` is what the `could not create <name>: <message>` notice
/// carries.
pub fn create_phantom(
    name: &str,
    identity: &str,
    tone: &str,
    owner: Option<&str>,
    expertise: &[String],
    make_default: bool,
) -> Result<CreatedPersona, String> {
    // The target's effective layer, loaded before the directory exists: with
    // no persona file yet this is the host chain, and on a retry it keeps any
    // partial layer that did make it to disk.
    let mut config = crate::config::load_for_persona(name).map_err(|e| e.to_string())?;
    let created = !crate::persona_default::list_persona_dirs(&config)
        .iter()
        .any(|p| p == name);
    if created {
        let mut out: Vec<u8> = Vec::new();
        let mut err: Vec<u8> = Vec::new();
        let code = run_persona_new(
            PersonaNewInput {
                name,
                // Applied below for both new and resumed personas: keeping
                // this outside the creation branch preserves the side effects
                // on an incomplete existing persona without asking `persona
                // new` to overwrite it.
                autostart: false,
                make_default,
                identity: Some(identity),
                tone: Some(PersonaTone::parse(tone).unwrap_or(PersonaTone::Professional)),
                expertise: Some(expertise),
                owner,
                config: &mut config,
                state_path: &crate::state::state_path(),
            },
            &mut |_| Ok(()),
            &mut out,
            &mut err,
        );
        if code != 0 {
            let message = String::from_utf8_lossy(&err).trim().to_string();
            return Err(if message.is_empty() {
                format!("could not create persona '{name}'")
            } else {
                message
            });
        }
    }

    // Autostart is OFF unless the host already uses it: a host with an empty
    // `autostart_personas` (the "phantoms run when I open them" mode) does
    // not silently conscript every new persona into the daemon fleet.
    let existing = config.autostart_personas.clone().unwrap_or_default();
    let picked: Vec<String> = if existing.is_empty() {
        existing
    } else {
        let mut next = existing;
        if !next.iter().any(|p| p == name) {
            next.push(name.to_string());
        }
        next
    };
    let autostart = crate::persona_default::write_autostart_personas(&mut config, &picked)?;

    // Provision the new persona's heartbeat timer instance — best effort, the
    // next heartbeat heal reconciles the same state.
    let default_persona = if make_default {
        name.to_string()
    } else {
        config.default_persona.clone()
    };
    let served = crate::maintenance_heal::served_personas(&default_persona, &autostart);
    if let Err(error) = sync_heartbeat_instances(&served) {
        crate::log::warn(
            "could not provision wizard persona heartbeat instance",
            &[
                ("persona", serde_json::json!(name)),
                ("error", serde_json::json!(error)),
            ],
        );
    }

    Ok(CreatedPersona {
        created,
        personas_dir: config.personas_dir.clone(),
    })
}

/// The platform heartbeat-instance sync (Linux systemd user units, macOS
/// launchd agents) — a no-op on any other platform.
fn sync_heartbeat_instances(personas: &[String]) -> Result<(), String> {
    if cfg!(target_os = "linux") {
        crate::services::systemd::default_sync_heartbeat_instances(personas).map(|_| ())
    } else if cfg!(target_os = "macos") {
        // The launchd sibling answers `None` instead of an error.
        let _ = crate::services::launchd::default_sync_launchd_heartbeat_instances(personas);
        Ok(())
    } else {
        Ok(())
    }
}

/// The wizard `onFinish` notice: a fresh creation names the created directory,
/// a resumed wizard updates the persona's config.
pub fn wizard_finish_notice(outcome: &CreatedPersona, name: &str) -> String {
    wizard_created_notice(
        &outcome.personas_dir.display().to_string(),
        name,
        outcome.created,
    )
}

/// The Create Persona `onCreate` notice.
pub fn create_persona_done_notice(outcome: &CreatedPersona, name: &str) -> String {
    persona_created_notice(&outcome.personas_dir.display().to_string(), name)
}

/// The work of the wizard's `onFinish`, with the notice it ends on and the
/// landing it asks for: `Some(notice)` on success, `Err(notice)` on failure
/// (which lands the error notice and does not land the persona).
pub fn finish_wizard(answers: &WizardAnswers) -> (Option<CreatedPersona>, String) {
    match create_phantom(
        &answers.name,
        &answers.identity,
        &answers.tone,
        answers.owner.as_deref(),
        &answers.expertise,
        answers.make_default,
    ) {
        Ok(outcome) => {
            let notice = wizard_finish_notice(&outcome, &answers.name);
            (Some(outcome), notice)
        }
        Err(error) => (None, create_persona_error(&answers.name, &error)),
    }
}

/// The work of the Create Persona screen's `onCreate`: never the default.
pub fn finish_create_persona(answers: &CreatePersonaAnswers) -> (Option<String>, String) {
    match create_phantom(
        &answers.name,
        &answers.identity,
        &answers.tone,
        answers.owner.as_deref(),
        &answers.expertise,
        false,
    ) {
        Ok(outcome) => (
            Some(answers.name.clone()),
            create_persona_done_notice(&outcome, &answers.name),
        ),
        Err(error) => (None, create_persona_error(&answers.name, &error)),
    }
}

/// `HostCommand::WizardFinish(answers)` — the create/update and the landing
/// (`CreatedPersona` → `persona_created`) on the flow's own `tui-flow` thread.
pub fn start_wizard_finish(
    shell: &mut Shell,
    answers: WizardAnswers,
    wake: impl Fn() + Send + 'static,
) -> Option<QuestionPump> {
    start_flow(shell, "wizard", wake, move |questions| {
        let (outcome, notice) = finish_wizard(&answers);
        let Some(outcome) = outcome else {
            return notice;
        };
        questions.created_persona(&answers.name);
        if !outcome.created {
            // A resumed wizard keeps whatever brain the persona already has.
            return notice;
        }
        let landing = BrainLanding::Wizard {
            persona: answers.name.clone(),
        };
        super::brain_row::wizard_brain(&answers.name, landing, &notice, questions)
    })
}

/// `HostCommand::CreatePersonaFinish(answers)` — the three-question create
/// flow's write and its Configure landing, on the flow runner.
pub fn start_create_persona(
    shell: &mut Shell,
    answers: CreatePersonaAnswers,
    wake: impl Fn() + Send + 'static,
) -> Option<QuestionPump> {
    start_flow(shell, "create-persona", wake, move |questions| {
        let (land, notice) = finish_create_persona(&answers);
        if let Some(persona) = land {
            questions.created_persona(&persona);
        }
        notice
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::RouterOptions;
    use crate::tui::app::Screen;
    use crate::tui::app_dispatch::HostCommand;
    use crate::tui::question_queue::ScreenQuestion;

    fn shell() -> Shell {
        Shell::new(RouterOptions {
            start_persona: Some("lena".to_string()),
            default_persona: "lena".to_string(),
            ..Default::default()
        })
    }

    fn wizard_answers(name: &str) -> WizardAnswers {
        WizardAnswers {
            name: name.to_string(),
            identity: format!("a phantom called {name}"),
            tone: "warm".to_string(),
            owner: Some("Andrew".to_string()),
            expertise: vec!["Research & analysis".to_string()],
            make_default: false,
        }
    }

    fn create_answers(name: &str) -> CreatePersonaAnswers {
        CreatePersonaAnswers {
            name: name.to_string(),
            identity: format!("a phantom called {name}"),
            tone: "casual".to_string(),
            owner: None,
            expertise: Vec::new(),
        }
    }

    /// The host the tests run on: a scratch config home, data home and
    /// persona directories, inside an engine scope so no real host is touched.
    /// The ambient bot tokens must not leak into the scratch config.
    fn on_a_host(autostart: Option<&str>, body: impl FnOnce()) {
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
        let mut config_toml = String::from("default_persona = \"lena\"\n");
        if let Some(list) = autostart {
            config_toml.push_str(&format!("autostart_personas = [\"{list}\"]\n"));
        }
        std::fs::write(&config_path, config_toml).unwrap();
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

    fn persona_dir(name: &str) -> PathBuf {
        let scope = crate::engine_scope::current_engine_scope().expect("inside a scope");
        PathBuf::from(scope.data_home)
            .join("phantombot")
            .join("personas")
            .join(name)
    }

    #[test]
    fn a_wizard_finish_creates_the_persona_and_continues_into_the_brain_steps() {
        on_a_host(None, || {
            let mut sh = shell();
            let pump = start_wizard_finish(&mut sh, wizard_answers("atlas"), || {})
                .expect("the route starts");
            assert!(sh.router.prompting(), "the latch is up while the flow runs");
            let landed = pump.next_question().expect("the landing is asked first");
            assert_eq!(landed, ScreenQuestion::CreatedPersona("atlas".to_string()));
            assert!(sh.park_question(landed));
            assert_eq!(sh.router.screen(), Screen::Persona);
            assert_eq!(sh.router.persona_name(), "atlas");

            let question = pump.next_question().expect("the brain steps follow");
            let ScreenQuestion::Choice(request) = &question else {
                panic!("expected the primary brain picker, got {question:?}");
            };
            assert_eq!(request.title, "Primary brain for atlas");
            assert!(sh.park_question(question));
            assert!(pump.answer_command(&HostCommand::Choose(None)));
            let landed = pump.next_question().expect("the brain steps land");
            assert_eq!(
                landed,
                ScreenQuestion::BrainLanded {
                    landing: BrainLanding::Wizard {
                        persona: "atlas".to_string(),
                    },
                    landing_is_chat: false,
                }
            );
            assert!(sh.park_question(landed));
            let done = pump.next_question().expect("the notice follows");
            assert_eq!(
                done,
                ScreenQuestion::FlowDone(
                    "no brain yet — Configure's Brain row (marked required) finishes setup"
                        .to_string()
                )
            );
            assert!(sh.park_question(done));
            assert_eq!(sh.router.screen(), Screen::Persona);
            assert_eq!(sh.router.persona_name(), "atlas");
            assert!(!sh.router.prompting());

            let dir = persona_dir("atlas");
            assert!(dir.join("IDENTITY.md").exists());
            assert!(dir.join("SOUL.md").exists());
            assert!(dir.join("MEMORY.md").exists());
            let identity = std::fs::read_to_string(dir.join("IDENTITY.md")).unwrap();
            assert!(identity.contains("Andrew"), "the owner seeds IDENTITY.md");
            assert!(identity.contains("warm"));
        });
    }

    #[test]
    fn a_wizard_finish_on_an_existing_phantom_updates_and_writes_nothing() {
        on_a_host(None, || {
            let mut sh = shell();
            let pump = start_wizard_finish(&mut sh, wizard_answers("robbie"), || {})
                .expect("the route starts");
            let landed = pump.next_question().expect("the landing is asked");
            assert_eq!(landed, ScreenQuestion::CreatedPersona("robbie".to_string()));
            assert!(sh.park_question(landed));
            let done = pump.next_question().expect("the notice follows");
            assert_eq!(
                done,
                ScreenQuestion::FlowDone("updated robbie · config.toml".to_string())
            );
            assert!(sh.park_question(done));
            assert_eq!(sh.router.screen(), Screen::Persona);
            assert_eq!(sh.router.persona_name(), "robbie");
            // The resumed directory keeps whatever it already held.
            assert!(!persona_dir("robbie").join("IDENTITY.md").exists());
        });
    }

    #[test]
    fn the_create_persona_route_lands_on_configure_with_its_notice() {
        on_a_host(None, || {
            let mut sh = shell();
            let pump = start_create_persona(&mut sh, create_answers("atlas"), || {})
                .expect("the route starts");
            let landed = pump.next_question().expect("the landing is asked");
            assert_eq!(landed, ScreenQuestion::CreatedPersona("atlas".to_string()));
            assert!(sh.park_question(landed));
            let done = pump.next_question().expect("the notice follows");
            let ScreenQuestion::FlowDone(notice) = &done else {
                panic!("expected FlowDone, got {done:?}");
            };
            assert!(
                notice.starts_with("created ")
                    && notice.ends_with("/atlas — finish setup in Configure"),
                "unexpected notice: {notice}"
            );
            assert!(sh.park_question(done));
            assert_eq!(sh.router.screen(), Screen::Persona);
            assert_eq!(sh.router.persona_name(), "atlas");
            assert!(persona_dir("atlas").join("IDENTITY.md").exists());
        });
    }

    #[test]
    fn an_invalid_name_lands_the_error_notice_and_stays_on_the_screen() {
        on_a_host(None, || {
            let mut sh = shell();
            let pump = start_create_persona(&mut sh, create_answers("Bad Name"), || {})
                .expect("the route starts");
            let done = pump.next_question().expect("the error notice follows");
            let ScreenQuestion::FlowDone(notice) = &done else {
                panic!("expected FlowDone, got {done:?}");
            };
            assert!(
                notice.starts_with("could not create Bad Name: "),
                "unexpected notice: {notice}"
            );
            assert!(notice.contains("name must be lowercase"));
            assert!(sh.park_question(done));
            assert_eq!(sh.router.screen(), Screen::Chat, "the landing did not run");
            assert_eq!(sh.router.persona_name(), "lena");
            assert!(!sh.router.prompting());
        });
    }

    #[test]
    fn a_new_persona_joins_an_autostart_host() {
        on_a_host(Some("lena"), || {
            let outcome =
                create_phantom("atlas", "a phantom called atlas", "warm", None, &[], false)
                    .expect("the persona is created");
            assert!(outcome.created);
            let config = crate::config::load(None).unwrap();
            assert_eq!(
                config.autostart_personas,
                Some(vec!["lena".to_string(), "atlas".to_string()])
            );
        });
    }

    #[test]
    fn a_new_persona_does_not_conscript_a_non_autostart_host() {
        on_a_host(None, || {
            create_phantom("atlas", "a phantom called atlas", "warm", None, &[], false)
                .expect("the persona is created");
            let config = crate::config::load(None).unwrap();
            assert_eq!(config.autostart_personas, None);
        });
    }

    #[test]
    fn a_phantom_already_in_autostart_is_not_added_twice() {
        on_a_host(Some("robbie"), || {
            create_phantom(
                "robbie",
                "a phantom called robbie",
                "warm",
                None,
                &[],
                false,
            )
            .expect("the resume succeeds");
            let config = crate::config::load(None).unwrap();
            assert_eq!(config.autostart_personas, Some(vec!["robbie".to_string()]));
        });
    }
}
