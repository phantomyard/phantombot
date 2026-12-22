//! Screen — the New Persona → Create flow (`src/tui/screens/CreatePersona.tsx`),
//! R8.
//!
//! Adding a phantom after first run needs no installer ceremony: identity is
//! authored in three answers — name → one-line identity → tone — followed by
//! the optional skills and owner questions. Everything operational (brain,
//! channels, memory, voice) lives in the Configure screen the flow lands on.
//!
//! The flow is a small state machine over [`super::ask`], [`super::choose`]
//! and [`super::multi_choose`]: each step builds its request, the key
//! handling delegates to that screen's `apply_key`, and the step transitions
//! mirror `CreatePersonaScreen`'s `onAnswer` handlers exactly — including the
//! name validation (invalid or existing → the hint becomes the error line and
//! the box resets to the last accepted name), the default identity, and
//! `esc` backing out one question at a time with esc on the name leaving the
//! flow (`onBack`).
//!
//! Unlike the first-run wizard there is no opening pick, no resume step, and
//! no `noBack`/`onQuit`: every screen is rendered with `esc Back` wired.
//!
//! The golden frame `app/tui-frames/wizard-name.txt` (100x40) is the contract
//! for the opening name question — the same Ask screen, request and footer.

use std::collections::HashSet;

use super::ask::{
    self, identity_description, name_description, owner_description, render_ask,
    skills_description, tone_description, AskAction, AskBlock, AskDescription, AskKey, AskRequest,
    AskState,
};
use super::canvas::Canvas;
use super::choose::{self, render_choose, ChooseAction, ChooseKey, ChooseOption, ChooseRequest};
use super::multi_choose::{
    self, render_multi_choose, MultiChooseAction, MultiChooseKey, MultiChooseRequest,
};

/// The generic identity pre-filled into the identity question
/// (`DEFAULT_IDENTITY` in `CreatePersona.tsx`): deliberately plain, editable.
pub const DEFAULT_IDENTITY: &str = "a helpful, no-nonsense assistant";

/// The five tones `personaTemplate.ts` understands (`TONE_CHOICES`).
pub fn tone_choices() -> Vec<ChooseOption> {
    vec![
        ChooseOption {
            value: "blunt".to_string(),
            label: "Blunt".to_string(),
            hint: Some("Concise, direct, no fluff".to_string()),
        },
        ChooseOption {
            value: "professional".to_string(),
            label: "Professional".to_string(),
            hint: Some("Measured, clear, and polished".to_string()),
        },
        ChooseOption {
            value: "casual".to_string(),
            label: "Casual".to_string(),
            hint: Some("Friendly, conversational".to_string()),
        },
        ChooseOption {
            value: "warm".to_string(),
            label: "Warm".to_string(),
            hint: Some("Supportive, empathetic".to_string()),
        },
        ChooseOption {
            value: "playful".to_string(),
            label: "Playful".to_string(),
            hint: Some("Witty, lively, and lighthearted".to_string()),
        },
    ]
}

/// `EXPERTISE_OPTIONS` (`src/cli/create-persona.ts`).
pub fn expertise_options() -> Vec<ChooseOption> {
    vec![
        ChooseOption {
            value: "Coding & software engineering".to_string(),
            label: "Coding / engineering".to_string(),
            hint: None,
        },
        ChooseOption {
            value: "Writing & editing".to_string(),
            label: "Writing / editing".to_string(),
            hint: None,
        },
        ChooseOption {
            value: "Linux sysadmin & ops".to_string(),
            label: "Sysadmin / ops".to_string(),
            hint: None,
        },
        ChooseOption {
            value: "Research & analysis".to_string(),
            label: "Research / analysis".to_string(),
            hint: None,
        },
        ChooseOption {
            value: "Household management".to_string(),
            label: "Household management".to_string(),
            hint: None,
        },
        ChooseOption {
            value: "Scheduling & calendars".to_string(),
            label: "Scheduling / calendars".to_string(),
            hint: None,
        },
        ChooseOption {
            value: "Customer support".to_string(),
            label: "Customer support".to_string(),
            hint: None,
        },
    ]
}

/// `validPersonaName()` (`src/cli/persona-new.ts`): a persona directory name.
pub fn valid_persona_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// What the create flow collects (`CreatePersonaAnswers`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CreatePersonaAnswers {
    pub name: String,
    pub identity: String,
    pub tone: String,
    /// What the phantom calls its principal — `None` when skipped.
    pub owner: Option<String>,
    /// Expertise rows picked from the multi-select; empty when skipped.
    pub expertise: Vec<String>,
}

/// The step currently on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreatePersonaStep {
    Name,
    Identity,
    Tone,
    Skills,
    Owner,
}

/// The key class the flow reacts to — the union of the three screens'.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreatePersonaKey {
    Escape,
    Return,
    Backspace,
    Delete,
    UpArrow,
    DownArrow,
    Space,
    CtrlQ,
    /// A printable chunk carrying no ctrl/meta modifier.
    Char(String),
    Other,
}

/// What a keypress asks the caller to do. `Edited` means the screen changed
/// (the caller re-renders); the rest are the flow's `onBack` / `onCreate`
/// callbacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreatePersonaEffect {
    None,
    Edited,
    Back,
    Finish(CreatePersonaAnswers),
}

/// The create-flow state: the step, the answers so far and each screen's own
/// state.
#[derive(Debug, Clone)]
pub struct CreatePersona {
    existing_names: Vec<String>,
    step: CreatePersonaStep,
    name: String,
    identity: String,
    tone: String,
    owner: String,
    expertise: Vec<String>,
    error: Option<String>,
    tone_cursor: usize,
    skills_cursor: usize,
    skills_checked: HashSet<String>,
    name_input: AskState,
    identity_input: AskState,
    owner_input: AskState,
}

impl CreatePersona {
    pub fn new(existing_names: Vec<String>) -> Self {
        let mut persona = CreatePersona {
            existing_names,
            step: CreatePersonaStep::Name,
            name: String::new(),
            identity: String::new(),
            tone: "professional".to_string(),
            owner: String::new(),
            expertise: Vec::new(),
            error: None,
            tone_cursor: 0,
            skills_cursor: 0,
            skills_checked: HashSet::new(),
            name_input: AskState::default(),
            identity_input: AskState::default(),
            owner_input: AskState::default(),
        };
        persona.enter_current();
        persona
    }

    pub fn step(&self) -> CreatePersonaStep {
        self.step
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Reset the current screen's own state — the React screens mount fresh on
    /// every step change, so the cursor, the checked set and the input box
    /// start over from the saved answers.
    fn enter_current(&mut self) {
        match self.step {
            CreatePersonaStep::Name => {
                self.name_input = AskState::for_request(&self.name_request());
            }
            CreatePersonaStep::Identity => {
                self.identity_input = AskState::for_request(&self.identity_request());
            }
            CreatePersonaStep::Tone => {
                self.tone_cursor = 0;
            }
            CreatePersonaStep::Skills => {
                let request = self.skills_request();
                self.skills_cursor = 0;
                self.skills_checked = request.initial_checked();
            }
            CreatePersonaStep::Owner => {
                self.owner_input = AskState::for_request(&self.owner_request());
            }
        }
    }

    pub fn name_request(&self) -> AskRequest {
        AskRequest {
            title: "Persona Name".to_string(),
            description: Some(name_description()),
            hint: Some(self.error.clone().unwrap_or_else(|| {
                "Lowercase letters, digits, hyphens (-), or underscores (_), starting with a letter or digit."
                    .to_string()
            })),
            masked: false,
            initial: Some(self.name.clone()),
            allow_empty: false,
        }
    }

    pub fn identity_request(&self) -> AskRequest {
        let who = if self.name.is_empty() {
            "…"
        } else {
            self.name.as_str()
        };
        AskRequest {
            title: "One-Line Identity".to_string(),
            description: Some(identity_description(&self.name)),
            hint: Some(format!("You are {who}, ___")),
            masked: false,
            initial: Some(if self.identity.is_empty() {
                DEFAULT_IDENTITY.to_string()
            } else {
                self.identity.clone()
            }),
            allow_empty: false,
        }
    }

    pub fn tone_request(&self) -> ChooseRequest {
        ChooseRequest {
            title: "Default Tone".to_string(),
            description: Some(describe(&tone_description(&self.name, &self.identity))),
            initial: None,
            options: tone_choices(),
        }
    }

    pub fn skills_request(&self) -> MultiChooseRequest {
        MultiChooseRequest {
            title: "Skills & Disciplines".to_string(),
            description: Some(describe(&skills_description(&self.name))),
            initial: self.expertise.clone(),
            options: expertise_options(),
        }
    }

    pub fn owner_request(&self) -> AskRequest {
        AskRequest {
            title: "Your Name".to_string(),
            description: Some(owner_description(&self.name)),
            hint: Some(format!("What {} calls you (press ↵ to skip)", self.name)),
            masked: false,
            initial: Some(self.owner.clone()),
            allow_empty: true,
        }
    }

    /// Draw the current step into a fresh `cols` x `rows` canvas.
    pub fn render(&self, version: &str, cols: usize, rows: usize) -> Canvas {
        match self.step {
            CreatePersonaStep::Name => render_ask(
                &self.name_request(),
                &self.name_input,
                false,
                false,
                version,
                cols,
                rows,
            ),
            CreatePersonaStep::Identity => render_ask(
                &self.identity_request(),
                &self.identity_input,
                false,
                false,
                version,
                cols,
                rows,
            ),
            CreatePersonaStep::Tone => render_choose(
                &self.tone_request(),
                self.tone_cursor,
                false,
                false,
                version,
                cols,
                rows,
            ),
            CreatePersonaStep::Skills => render_multi_choose(
                &self.skills_request(),
                self.skills_cursor,
                &self.skills_checked,
                version,
                cols,
                rows,
            ),
            CreatePersonaStep::Owner => render_ask(
                &self.owner_request(),
                &self.owner_input,
                false,
                false,
                version,
                cols,
                rows,
            ),
        }
    }

    /// Apply one keypress, exactly as the three screens' `useStableInput`
    /// handlers and the flow's `onAnswer` callbacks do.
    pub fn apply_key(&mut self, key: CreatePersonaKey) -> CreatePersonaEffect {
        match self.step {
            CreatePersonaStep::Name => self.apply_name(key),
            CreatePersonaStep::Identity => self.apply_identity(key),
            CreatePersonaStep::Tone => self.apply_tone(key),
            CreatePersonaStep::Skills => self.apply_skills(key),
            CreatePersonaStep::Owner => self.apply_owner(key),
        }
    }

    fn apply_name(&mut self, key: CreatePersonaKey) -> CreatePersonaEffect {
        let request = self.name_request();
        let action = ask::apply_key(
            &mut self.name_input,
            &request,
            false,
            false,
            as_ask_key(&key),
        );
        match action {
            Some(AskAction::Edited(_)) => CreatePersonaEffect::Edited,
            Some(AskAction::Cancel) => CreatePersonaEffect::Back,
            Some(AskAction::Answer(value)) => self.submit_name(&value),
            Some(AskAction::Quit) | None => CreatePersonaEffect::None,
        }
    }

    fn submit_name(&mut self, value: &str) -> CreatePersonaEffect {
        if !valid_persona_name(value) {
            self.error = Some(
                "Invalid name — please use lowercase letters, digits, hyphens (-), or underscores (_), starting with a letter or digit."
                    .to_string(),
            );
            // The screen remounts on `attempt`: the box resets to the last
            // accepted name and the error takes the hint slot.
            self.name_input = AskState::for_request(&self.name_request());
            return CreatePersonaEffect::Edited;
        }
        if self.existing_names.iter().any(|name| name == value) {
            self.error = Some(format!(
                "'{value}' already exists — please pick another name."
            ));
            self.name_input = AskState::for_request(&self.name_request());
            return CreatePersonaEffect::Edited;
        }
        self.name = value.to_string();
        self.error = None;
        self.step = CreatePersonaStep::Identity;
        self.enter_current();
        CreatePersonaEffect::Edited
    }

    fn apply_identity(&mut self, key: CreatePersonaKey) -> CreatePersonaEffect {
        let request = self.identity_request();
        let action = ask::apply_key(
            &mut self.identity_input,
            &request,
            false,
            false,
            as_ask_key(&key),
        );
        match action {
            Some(AskAction::Edited(_)) => CreatePersonaEffect::Edited,
            Some(AskAction::Cancel) => {
                self.step = CreatePersonaStep::Name;
                self.enter_current();
                CreatePersonaEffect::Edited
            }
            Some(AskAction::Answer(value)) => {
                self.identity = value;
                self.step = CreatePersonaStep::Tone;
                self.enter_current();
                CreatePersonaEffect::Edited
            }
            Some(AskAction::Quit) | None => CreatePersonaEffect::None,
        }
    }

    fn apply_tone(&mut self, key: CreatePersonaKey) -> CreatePersonaEffect {
        let request = self.tone_request();
        let action = choose::apply_key(
            as_choose_key(&key),
            self.tone_cursor,
            request.options.len(),
            false,
            false,
            &request.options,
        );
        match action {
            Some(ChooseAction::Back) => {
                self.step = CreatePersonaStep::Identity;
                self.enter_current();
                CreatePersonaEffect::Edited
            }
            Some(ChooseAction::Cursor(index)) => {
                self.tone_cursor = index;
                CreatePersonaEffect::Edited
            }
            Some(ChooseAction::Answer(value)) => {
                self.tone = value;
                self.step = CreatePersonaStep::Skills;
                self.enter_current();
                CreatePersonaEffect::Edited
            }
            Some(ChooseAction::Quit) | None => CreatePersonaEffect::None,
        }
    }

    fn apply_skills(&mut self, key: CreatePersonaKey) -> CreatePersonaEffect {
        let request = self.skills_request();
        let mut checked = std::mem::take(&mut self.skills_checked);
        let action = multi_choose::apply_key(
            as_multi_key(&key),
            self.skills_cursor,
            &request.options,
            &mut checked,
        );
        self.skills_checked = checked;
        match action {
            Some(MultiChooseAction::Back) => {
                self.step = CreatePersonaStep::Tone;
                self.enter_current();
                CreatePersonaEffect::Edited
            }
            Some(MultiChooseAction::Cursor(index)) => {
                self.skills_cursor = index;
                CreatePersonaEffect::Edited
            }
            Some(MultiChooseAction::Answer(values)) => {
                self.expertise = values;
                self.step = CreatePersonaStep::Owner;
                self.enter_current();
                CreatePersonaEffect::Edited
            }
            None if key == CreatePersonaKey::Space => CreatePersonaEffect::Edited,
            None => CreatePersonaEffect::None,
        }
    }

    fn apply_owner(&mut self, key: CreatePersonaKey) -> CreatePersonaEffect {
        let request = self.owner_request();
        let action = ask::apply_key(
            &mut self.owner_input,
            &request,
            false,
            false,
            as_ask_key(&key),
        );
        match action {
            Some(AskAction::Edited(_)) => CreatePersonaEffect::Edited,
            Some(AskAction::Cancel) => {
                self.step = CreatePersonaStep::Skills;
                self.enter_current();
                CreatePersonaEffect::Edited
            }
            Some(AskAction::Answer(value)) => {
                self.owner = value;
                CreatePersonaEffect::Finish(CreatePersonaAnswers {
                    name: self.name.clone(),
                    identity: self.identity.clone(),
                    tone: self.tone.clone(),
                    owner: if self.owner.is_empty() {
                        None
                    } else {
                        Some(self.owner.clone())
                    },
                    expertise: self.expertise.clone(),
                })
            }
            Some(AskAction::Quit) | None => CreatePersonaEffect::None,
        }
    }
}

/// Flatten composed guidance to plain text for the Choose / MultiChoose
/// description slot (a single string in those screens).
fn describe(description: &AskDescription) -> String {
    match description {
        AskDescription::Plain(text) => text.clone(),
        AskDescription::Blocks(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                AskBlock::Para(text) | AskBlock::Dim(text) => Some(text.as_str()),
                AskBlock::Example { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n"),
    }
}

fn as_choose_key(key: &CreatePersonaKey) -> ChooseKey {
    match key {
        CreatePersonaKey::Escape => ChooseKey::Escape,
        CreatePersonaKey::UpArrow => ChooseKey::UpArrow,
        CreatePersonaKey::DownArrow => ChooseKey::DownArrow,
        CreatePersonaKey::Return => ChooseKey::Return,
        CreatePersonaKey::CtrlQ => ChooseKey::CtrlQ,
        _ => ChooseKey::Other,
    }
}

fn as_multi_key(key: &CreatePersonaKey) -> MultiChooseKey {
    match key {
        CreatePersonaKey::Escape => MultiChooseKey::Escape,
        CreatePersonaKey::UpArrow => MultiChooseKey::UpArrow,
        CreatePersonaKey::DownArrow => MultiChooseKey::DownArrow,
        CreatePersonaKey::Return => MultiChooseKey::Return,
        CreatePersonaKey::Space => MultiChooseKey::Space,
        _ => MultiChooseKey::Other,
    }
}

fn as_ask_key(key: &CreatePersonaKey) -> AskKey {
    match key {
        CreatePersonaKey::Escape => AskKey::Escape,
        CreatePersonaKey::Return => AskKey::Return,
        CreatePersonaKey::Backspace => AskKey::Backspace,
        CreatePersonaKey::Delete => AskKey::Delete,
        CreatePersonaKey::CtrlQ => AskKey::CtrlQ,
        CreatePersonaKey::Space => AskKey::Char(" ".to_string()),
        CreatePersonaKey::Char(chunk) => AskKey::Char(chunk.clone()),
        _ => AskKey::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const VERSION: &str = "0.1.0-dev";

    fn golden(name: &str) -> Vec<String> {
        let path: PathBuf = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../app/tui-frames")
            .join(format!("{name}.txt"));
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        text.split('\n').map(|s| s.to_string()).collect()
    }

    fn assert_frame(canvas: &Canvas, frame: &str) {
        let want: Vec<String> = golden(frame)
            .into_iter()
            .map(|line| line.replace("<VERSION>", VERSION))
            .collect();
        for y in 0..40 {
            assert_eq!(
                canvas.line(y),
                want.get(y).cloned().unwrap_or_default(),
                "row {y} differs from the recorded frame {frame}"
            );
        }
    }

    fn type_text(persona: &mut CreatePersona, text: &str) {
        persona.apply_key(CreatePersonaKey::Char(text.to_string()));
    }

    /// Name → default identity → Professional → two skills.
    fn walk_to_owner(persona: &mut CreatePersona) {
        type_text(persona, "carol");
        persona.apply_key(CreatePersonaKey::Return);
        // Accept the default identity.
        persona.apply_key(CreatePersonaKey::Return);
        // Pick Professional (row 1; the tone picker opens on row 0).
        persona.apply_key(CreatePersonaKey::DownArrow);
        persona.apply_key(CreatePersonaKey::Return);
        persona.apply_key(CreatePersonaKey::Space);
        persona.apply_key(CreatePersonaKey::DownArrow);
        persona.apply_key(CreatePersonaKey::Space);
        persona.apply_key(CreatePersonaKey::Return);
    }

    #[test]
    fn the_flow_opens_on_the_name_question_matching_the_recorded_ask_frame() {
        let persona = CreatePersona::new(vec!["alice".to_string()]);
        assert_eq!(persona.step(), CreatePersonaStep::Name);
        // Same Ask screen, request and footer as the recorded wizard name frame.
        assert_frame(&persona.render(VERSION, 100, 40), "wizard-name");
    }

    #[test]
    fn invalid_names_show_the_error_hint_and_reset_the_box() {
        let mut persona = CreatePersona::new(vec![]);
        type_text(&mut persona, "Bad Name");
        assert_eq!(
            persona.apply_key(CreatePersonaKey::Return),
            CreatePersonaEffect::Edited
        );
        assert_eq!(persona.step(), CreatePersonaStep::Name);
        assert_eq!(
            persona.error(),
            Some(
                "Invalid name — please use lowercase letters, digits, hyphens (-), or underscores (_), starting with a letter or digit."
            )
        );
        assert_eq!(persona.name_input.value, "");
        let screen = persona.render(VERSION, 100, 40).screen();
        assert!(screen.contains("Invalid name — please use lowercase letters"));
        // A valid name clears the error and moves on.
        type_text(&mut persona, "carol");
        assert_eq!(
            persona.apply_key(CreatePersonaKey::Return),
            CreatePersonaEffect::Edited
        );
        assert_eq!(persona.error(), None);
        assert_eq!(persona.step(), CreatePersonaStep::Identity);
    }

    #[test]
    fn an_existing_name_is_refused_and_the_typed_text_is_dropped() {
        let mut persona = CreatePersona::new(vec!["alice".to_string(), "bob".to_string()]);
        type_text(&mut persona, "alice");
        assert_eq!(
            persona.apply_key(CreatePersonaKey::Return),
            CreatePersonaEffect::Edited
        );
        assert_eq!(persona.step(), CreatePersonaStep::Name);
        assert_eq!(
            persona.error(),
            Some("'alice' already exists — please pick another name.")
        );
        // The box resets to the last good name (empty) so the user retypes.
        assert_eq!(persona.name_input.value, "");
        let screen = persona.render(VERSION, 100, 40).screen();
        assert!(screen.contains("'alice' already exists — please pick another name."));
        type_text(&mut persona, "bob");
        persona.apply_key(CreatePersonaKey::Return);
        assert_eq!(
            persona.error(),
            Some("'bob' already exists — please pick another name.")
        );
        type_text(&mut persona, "carol");
        persona.apply_key(CreatePersonaKey::Return);
        assert_eq!(persona.step(), CreatePersonaStep::Identity);
    }

    #[test]
    fn a_full_walkthrough_finishes_with_the_answers() {
        let mut persona = CreatePersona::new(vec![]);
        walk_to_owner(&mut persona);
        assert_eq!(persona.step(), CreatePersonaStep::Owner);
        type_text(&mut persona, "Andrew");
        let effect = persona.apply_key(CreatePersonaKey::Return);
        assert_eq!(
            effect,
            CreatePersonaEffect::Finish(CreatePersonaAnswers {
                name: "carol".to_string(),
                identity: DEFAULT_IDENTITY.to_string(),
                tone: "professional".to_string(),
                owner: Some("Andrew".to_string()),
                expertise: vec![
                    "Coding & software engineering".to_string(),
                    "Writing & editing".to_string(),
                ],
            })
        );
    }

    #[test]
    fn the_owner_answer_is_optional() {
        let mut persona = CreatePersona::new(vec![]);
        walk_to_owner(&mut persona);
        assert_eq!(persona.step(), CreatePersonaStep::Owner);
        match persona.apply_key(CreatePersonaKey::Return) {
            CreatePersonaEffect::Finish(answers) => {
                assert_eq!(answers.owner, None);
                assert_eq!(answers.expertise.len(), 2);
            }
            other => panic!("expected a finish, got {other:?}"),
        }
    }

    #[test]
    fn the_tone_picker_has_no_current_marker_and_opens_on_blunt() {
        let mut persona = CreatePersona::new(vec![]);
        type_text(&mut persona, "carol");
        persona.apply_key(CreatePersonaKey::Return);
        persona.apply_key(CreatePersonaKey::Return);
        assert_eq!(persona.step(), CreatePersonaStep::Tone);
        let screen = persona.render(VERSION, 100, 40).screen();
        assert!(screen.contains("Default Tone"));
        assert!(screen.contains("Blunt (Concise, direct, no fluff)"));
        assert!(!screen.contains("(current)"));
        // Return on the opening row answers blunt, not the state default.
        persona.apply_key(CreatePersonaKey::Return);
        assert_eq!(persona.step(), CreatePersonaStep::Skills);
        assert_eq!(persona.tone, "blunt");
    }

    #[test]
    fn escape_walks_back_one_question_at_a_time_and_leaves_from_the_name() {
        let mut persona = CreatePersona::new(vec![]);
        walk_to_owner(&mut persona);
        persona.apply_key(CreatePersonaKey::Escape);
        assert_eq!(persona.step(), CreatePersonaStep::Skills);
        persona.apply_key(CreatePersonaKey::Escape);
        assert_eq!(persona.step(), CreatePersonaStep::Tone);
        persona.apply_key(CreatePersonaKey::Escape);
        assert_eq!(persona.step(), CreatePersonaStep::Identity);
        persona.apply_key(CreatePersonaKey::Escape);
        assert_eq!(persona.step(), CreatePersonaStep::Name);
        // The name box comes back carrying the name already accepted.
        assert_eq!(persona.name_input.value, "carol");
        // esc on the name leaves the flow.
        assert_eq!(
            persona.apply_key(CreatePersonaKey::Escape),
            CreatePersonaEffect::Back
        );
        assert_eq!(persona.step(), CreatePersonaStep::Name);
    }

    #[test]
    fn the_identity_step_prefills_the_default_identity_and_names_the_persona() {
        let mut persona = CreatePersona::new(vec![]);
        type_text(&mut persona, "carol");
        persona.apply_key(CreatePersonaKey::Return);
        assert_eq!(persona.step(), CreatePersonaStep::Identity);
        assert_eq!(persona.identity_input.value, DEFAULT_IDENTITY);
        let screen = persona.render(VERSION, 100, 40).screen();
        assert!(screen.contains("You are carol, ___"));
        assert!(screen.contains("One-Line Identity"));
    }

    #[test]
    fn the_skills_step_keeps_option_order_and_restores_checks_when_reentered() {
        let mut persona = CreatePersona::new(vec![]);
        walk_to_owner(&mut persona);
        assert_eq!(persona.step(), CreatePersonaStep::Owner);
        persona.apply_key(CreatePersonaKey::Escape);
        assert_eq!(persona.step(), CreatePersonaStep::Skills);
        // Re-entering the multi-select checks the saved answers again.
        assert!(persona
            .skills_checked
            .contains("Coding & software engineering"));
        assert!(persona.skills_checked.contains("Writing & editing"));
        let screen = persona.render(VERSION, 100, 40).screen();
        assert!(screen.contains("[✓] Coding / engineering"));
        assert!(screen.contains("[ ] Sysadmin / ops"));
    }

    #[test]
    fn ctrl_q_is_not_wired_in_the_create_flow() {
        let mut persona = CreatePersona::new(vec![]);
        assert_eq!(
            persona.apply_key(CreatePersonaKey::CtrlQ),
            CreatePersonaEffect::None
        );
        assert_eq!(persona.step(), CreatePersonaStep::Name);
        let screen = persona.render(VERSION, 100, 40).screen();
        assert!(screen.contains("esc Back"));
        assert!(!screen.contains("Quit"));
    }
}
