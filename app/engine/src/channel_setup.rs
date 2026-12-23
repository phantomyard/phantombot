//! What `phantombot telegram` and `phantombot phantomchat` share: which
//! persona to configure, and the flow's questions through a [`Prompter`]
//! ([`crate::cli_prompt`]). The questions themselves are
//! [`crate::tui::channels_flow`].
//!
//! TypeScript asks in an Ink screen on a terminal and with clack otherwise.
//! Both ask for the same settings, so both collapse onto the terminal flow
//! here, as plain lines.

use std::path::Path;

use crate::cli_prompt::{ChoosePrompt, ConfirmPrompt, PromptOption, Prompter, ValuePrompt};
use crate::config::Config;
use crate::persona_default::list_persona_dirs;
use crate::tui::channels_flow::{ChannelsQuestions, ChooseInput, ConfirmInput, ValueInput};

pub const NO_PERSONAS: &str =
    "No personas found. Create one with `phantombot create-persona` first.";

/// The persona to configure, or the message the wizard ends on.
pub enum PersonaPick {
    Persona(String),
    Stop(String),
}

/// An explicit persona wins; otherwise ask, with the default preselected. The
/// default is read from the state file, not the loaded config: a persona step
/// may just have changed it.
pub fn pick_persona(
    explicit: Option<&str>,
    label: &str,
    config: &Config,
    state_path: &Path,
    prompter: &mut dyn Prompter,
) -> Result<PersonaPick, String> {
    if let Some(persona) = explicit.filter(|p| !p.is_empty()) {
        return Ok(PersonaPick::Persona(persona.to_string()));
    }
    let personas = list_persona_dirs(config);
    let Some(first) = personas.first() else {
        return Ok(PersonaPick::Stop(NO_PERSONAS.to_string()));
    };
    let default = crate::state::load_state_in(state_path)?
        .default_persona
        .unwrap_or_else(|| config.default_persona.clone());
    let initial = if personas.contains(&default) {
        &default
    } else {
        first
    };
    let picked = prompter.choose(&ChoosePrompt {
        title: format!("{label} setup"),
        description: Some(format!("Select which persona to configure {label} for:")),
        initial: Some(initial.clone()),
        options: personas
            .iter()
            .map(|p| PromptOption {
                value: p.clone(),
                label: p.clone(),
                hint: (*p == default).then(|| "default".to_string()),
            })
            .collect(),
    });
    Ok(match picked.filter(|p| !p.is_empty()) {
        Some(persona) => PersonaPick::Persona(persona),
        None => PersonaPick::Stop(format!("{} unchanged", label.to_lowercase())),
    })
}

/// The flow's questions answered through a [`Prompter`].
pub struct PrompterQuestions<'a> {
    pub prompter: &'a mut dyn Prompter,
}

impl ChannelsQuestions for PrompterQuestions<'_> {
    fn choose(&mut self, input: ChooseInput) -> Option<String> {
        self.prompter.choose(&ChoosePrompt {
            title: input.title,
            description: input.description,
            initial: input.initial,
            options: input
                .options
                .into_iter()
                .map(|o| PromptOption {
                    value: o.value,
                    label: o.label,
                    hint: o.hint,
                })
                .collect(),
        })
    }

    fn value(&mut self, input: ValueInput) -> Option<String> {
        self.prompter.value(&ValuePrompt {
            title: input.title,
            hint: input.hint,
            masked: input.masked,
            initial: input.initial,
            allow_empty: input.allow_empty,
        })
    }

    fn confirm(&mut self, input: ConfirmInput) -> bool {
        let c = input.consequence;
        let detail = [c.summary, c.detail]
            .into_iter()
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        self.prompter
            .confirm(&ConfirmPrompt {
                title: input.title,
                detail: Some(detail).filter(|d| !d.is_empty()),
                initial: Some(!input.danger),
            })
            .unwrap_or(false)
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::collections::VecDeque;

    /// Scripted answers in question order; running out is "backed out".
    #[derive(Default)]
    pub(crate) struct FakePrompter {
        pub answers: VecDeque<String>,
        pub chosen: Vec<ChoosePrompt>,
        pub values: Vec<ValuePrompt>,
        pub confirms: Vec<ConfirmPrompt>,
        pub outros: Vec<String>,
        pub notes: Vec<(String, String)>,
    }

    impl FakePrompter {
        pub(crate) fn new(answers: &[&str]) -> Self {
            FakePrompter {
                answers: answers.iter().map(|a| a.to_string()).collect(),
                ..Default::default()
            }
        }
    }

    impl Prompter for FakePrompter {
        fn intro(&mut self, _t: &str) {}
        fn outro(&mut self, m: &str) {
            self.outros.push(m.to_string());
        }
        fn note(&mut self, t: &str, b: &str) {
            self.notes.push((t.to_string(), b.to_string()));
        }
        fn choose(&mut self, i: &ChoosePrompt) -> Option<String> {
            self.chosen.push(i.clone());
            self.answers.pop_front()
        }
        fn value(&mut self, i: &ValuePrompt) -> Option<String> {
            self.values.push(i.clone());
            self.answers.pop_front()
        }
        fn confirm(&mut self, i: &ConfirmPrompt) -> Option<bool> {
            self.confirms.push(i.clone());
            self.answers.pop_front().map(|a| a == "yes")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::FakePrompter;
    use super::*;
    use crate::embedding_cli::tests::cfg;
    use serde_json::Value;

    fn pick(c: &Config, state: &Path, p: &mut FakePrompter) -> Result<String, String> {
        match pick_persona(None, "Telegram", c, state, p)? {
            PersonaPick::Persona(name) => Ok(name),
            PersonaPick::Stop(message) => Err(message),
        }
    }

    #[test]
    fn the_state_default_is_marked_and_preselected() {
        let t = tempfile::tempdir().unwrap();
        let c = cfg(t.path(), Value::Null);
        std::fs::create_dir(t.path().join("kai")).unwrap();
        let state = t.path().join("state.json");
        let mut p = FakePrompter::new(&["kai"]);
        assert_eq!(pick(&c, &state, &mut p), Ok("kai".into()));
        assert_eq!(p.chosen[0].initial.as_deref(), Some("nova"));
        std::fs::write(&state, r#"{"default_persona":"kai"}"#).unwrap();
        let mut p = FakePrompter::new(&["nova"]);
        assert_eq!(pick(&c, &state, &mut p), Ok("nova".into()));
        assert_eq!(p.chosen[0].initial.as_deref(), Some("kai"));
        assert_eq!(p.chosen[0].options[0].hint.as_deref(), Some("default"));
        assert_eq!(p.chosen[0].options[1].hint, None);
        // A default that is gone from disk: the first persona is preselected.
        std::fs::write(&state, r#"{"default_persona":"gone"}"#).unwrap();
        let mut p = FakePrompter::new(&[]);
        assert_eq!(pick(&c, &state, &mut p), Err("telegram unchanged".into()));
        assert_eq!(p.chosen[0].initial.as_deref(), Some("kai"));
    }

    #[test]
    fn no_personas_stops_without_asking_and_a_torn_state_file_is_an_error() {
        let t = tempfile::tempdir().unwrap();
        let mut c = cfg(t.path(), Value::Null);
        let state = t.path().join("state.json");
        std::fs::write(&state, "{ torn").unwrap();
        let mut p = FakePrompter::new(&[]);
        assert!(pick_persona(None, "Telegram", &c, &state, &mut p).is_err());
        c.personas_dir = t.path().join("none");
        assert_eq!(pick(&c, &state, &mut p), Err(NO_PERSONAS.into()));
        assert!(p.chosen.is_empty());
    }
}
