//! Screen — the New Persona create flow (`src/tui/screens/CreatePersona.tsx`),
//! R8.
//!
//! The three-answer identity authoring flow adding a phantom later takes:
//! `name → identity → tone → skills → owner`. Unlike the first-run wizard
//! there is no opening Start pick and no import route; `esc` backs out one
//! question at a time and `esc` on the name leaves the flow. A persona created
//! here writes no harness overrides — brain, channels, memory and voice all
//! live in the Configure screen the flow lands on.
//!
//! Reuses the screen chrome and the shared question helpers the wizard already
//! ports (`ask.rs`, `choose.rs`, `multi_choose.rs`, `wizard.rs`).

use std::collections::HashSet;

use super::ask::{
    self, identity_description, name_description, owner_description, render_ask,
    skills_description, tone_description, AskAction, AskKey, AskRequest, AskState,
};
use super::canvas::Canvas;
use super::choose::{self, render_choose, ChooseAction, ChooseKey, ChooseRequest};
use super::multi_choose::{
    self, render_multi_choose, MultiChooseAction, MultiChooseKey, MultiChooseRequest,
};
use super::wizard::{expertise_options, tone_choices, valid_persona_name, DEFAULT_IDENTITY};

/// The answers `CreatePersonaScreen` hands `onCreate`.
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

/// What a keypress asks the caller to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreatePersonaEffect {
    None,
    Edited,
    /// `esc` on the name question: leaves the flow (`onBack`).
    Back,
    /// Reached the end: `onCreate(answers)`.
    Finish(CreatePersonaAnswers),
}

/// The flow state: the step, the answers so far and each screen's own state.
#[derive(Debug, Clone)]
pub struct CreatePersona {
    existing_names: Vec<String>,
    step: CreatePersonaStep,
    name: String,
    identity: String,
    owner: String,
    tone: String,
    expertise: Vec<String>,
    error: Option<String>,
    /// Bumped on a rejected name so the name AskScreen remounts (`attempt`).
    attempt: u32,
    tone_cursor: usize,
    skills_cursor: usize,
    skills_checked: HashSet<String>,
    name_input: AskState,
    identity_input: AskState,
    owner_input: AskState,
}

impl CreatePersona {
    pub fn new(existing_names: Vec<String>) -> Self {
        let mut flow = CreatePersona {
            existing_names,
            step: CreatePersonaStep::Name,
            name: String::new(),
            identity: String::new(),
            owner: String::new(),
            tone: "professional".to_string(),
            expertise: Vec::new(),
            error: None,
            attempt: 0,
            tone_cursor: 0,
            skills_cursor: 0,
            skills_checked: HashSet::new(),
            name_input: AskState::default(),
            identity_input: AskState::default(),
            owner_input: AskState::default(),
        };
        flow.enter_current();
        flow
    }

    pub fn step(&self) -> CreatePersonaStep {
        self.step
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// The remount counter of the name AskScreen (`attempt`).
    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    /// Reset the current screen's own state — the React screens mount fresh on
    /// every step change, so the cursor, the checked set and the input box
    /// start over from the saved answers.
    fn enter_current(&mut self) {
        match self.step {
            CreatePersonaStep::Name => {
                let state = AskState::for_request(&self.name_request());
                self.name_input = state;
            }
            CreatePersonaStep::Identity => {
                let state = AskState::for_request(&self.identity_request());
                self.identity_input = state;
            }
            CreatePersonaStep::Tone => {
                let cursor = self.tone_request().initial_cursor();
                self.tone_cursor = cursor;
            }
            CreatePersonaStep::Skills => {
                let request = self.skills_request();
                self.skills_cursor = 0;
                self.skills_checked = request.initial_checked();
            }
            CreatePersonaStep::Owner => {
                let state = AskState::for_request(&self.owner_request());
                self.owner_input = state;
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
        AskRequest {
            title: "One-Line Identity".to_string(),
            description: Some(identity_description(&self.name)),
            hint: Some(format!("You are {}, ___", self.name)),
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
            description: Some(tone_description(&self.name, &self.identity)),
            initial: None,
            options: tone_choices(),
        }
    }

    pub fn skills_request(&self) -> MultiChooseRequest {
        MultiChooseRequest {
            title: "Skills & Disciplines".to_string(),
            description: Some(skills_description(&self.name)),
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
            self.attempt += 1;
            self.name_input = AskState::for_request(&self.name_request());
            return CreatePersonaEffect::Edited;
        }
        if self.existing_names.iter().any(|name| name == value) {
            self.error = Some(format!(
                "'{value}' already exists — please pick another name."
            ));
            self.attempt += 1;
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

    const VERSION: &str = "0.1.0-dev";

    fn type_text(flow: &mut CreatePersona, text: &str) -> CreatePersonaEffect {
        flow.apply_key(CreatePersonaKey::Char(text.to_string()))
    }

    fn answer_name(flow: &mut CreatePersona, name: &str) -> CreatePersonaEffect {
        type_text(flow, name);
        flow.apply_key(CreatePersonaKey::Return)
    }

    fn to_tone(flow: &mut CreatePersona) {
        answer_name(flow, "alex");
        flow.apply_key(CreatePersonaKey::Return);
    }

    fn to_skills(flow: &mut CreatePersona) {
        to_tone(flow);
        flow.apply_key(CreatePersonaKey::Return);
    }

    fn to_owner(flow: &mut CreatePersona) {
        to_skills(flow);
        flow.apply_key(CreatePersonaKey::Return);
    }

    #[test]
    fn opens_on_the_name_question() {
        let flow = CreatePersona::new(vec![]);
        assert_eq!(flow.step(), CreatePersonaStep::Name);
        let request = flow.name_request();
        assert_eq!(request.title, "Persona Name");
        assert!(!request.allow_empty);
        assert_eq!(request.initial.as_deref(), Some(""));
        assert!(request
            .hint
            .as_deref()
            .unwrap()
            .starts_with("Lowercase letters"));
    }

    #[test]
    fn esc_on_the_name_leaves_the_flow() {
        let mut flow = CreatePersona::new(vec![]);
        assert_eq!(
            flow.apply_key(CreatePersonaKey::Escape),
            CreatePersonaEffect::Back
        );
    }

    #[test]
    fn an_invalid_name_keeps_the_question_and_sets_the_error() {
        let mut flow = CreatePersona::new(vec![]);
        type_text(&mut flow, "Bad Name");
        assert_eq!(
            flow.apply_key(CreatePersonaKey::Return),
            CreatePersonaEffect::Edited
        );
        assert_eq!(flow.step(), CreatePersonaStep::Name);
        assert_eq!(
            flow.error(),
            Some("Invalid name — please use lowercase letters, digits, hyphens (-), or underscores (_), starting with a letter or digit.")
        );
        assert_eq!(flow.attempt(), 1);
        assert!(flow
            .name_request()
            .hint
            .as_deref()
            .unwrap()
            .starts_with("Invalid name"));
    }

    #[test]
    fn a_taken_name_is_rejected_with_the_users_error() {
        let mut flow = CreatePersona::new(vec!["alex".to_string()]);
        type_text(&mut flow, "alex");
        assert_eq!(
            flow.apply_key(CreatePersonaKey::Return),
            CreatePersonaEffect::Edited
        );
        assert_eq!(flow.step(), CreatePersonaStep::Name);
        assert_eq!(
            flow.error(),
            Some("'alex' already exists — please pick another name.")
        );
        assert_eq!(flow.attempt(), 1);
    }

    #[test]
    fn a_valid_name_moves_to_identity_and_clears_the_error() {
        let mut flow = CreatePersona::new(vec![]);
        answer_name(&mut flow, "bad name");
        assert!(flow.error().is_some());
        type_text(&mut flow, "alex");
        assert_eq!(
            flow.apply_key(CreatePersonaKey::Return),
            CreatePersonaEffect::Edited
        );
        assert_eq!(flow.step(), CreatePersonaStep::Identity);
        assert_eq!(flow.error(), None);
    }

    #[test]
    fn a_valid_first_answer_keeps_the_attempt_counter_at_zero() {
        let mut flow = CreatePersona::new(vec![]);
        answer_name(&mut flow, "alex");
        assert_eq!(flow.step(), CreatePersonaStep::Identity);
        assert_eq!(flow.attempt(), 0);
    }

    #[test]
    fn identity_prefills_the_default_and_esc_goes_back_to_name() {
        let mut flow = CreatePersona::new(vec![]);
        answer_name(&mut flow, "alex");
        let request = flow.identity_request();
        assert_eq!(request.title, "One-Line Identity");
        assert_eq!(request.initial.as_deref(), Some(DEFAULT_IDENTITY));
        assert_eq!(request.hint.as_deref(), Some("You are alex, ___"));
        assert_eq!(
            flow.apply_key(CreatePersonaKey::Escape),
            CreatePersonaEffect::Edited
        );
        assert_eq!(flow.step(), CreatePersonaStep::Name);
    }

    #[test]
    fn identity_answer_moves_to_tone_with_the_shared_choices() {
        let mut flow = CreatePersona::new(vec![]);
        answer_name(&mut flow, "alex");
        assert_eq!(
            flow.apply_key(CreatePersonaKey::Return),
            CreatePersonaEffect::Edited
        );
        assert_eq!(flow.step(), CreatePersonaStep::Tone);
        let request = flow.tone_request();
        assert_eq!(request.title, "Default Tone");
        assert_eq!(request.options.len(), 5);
        assert_eq!(request.initial, None);
        assert!(request
            .description
            .as_ref()
            .unwrap()
            .plain_text()
            .contains("alex"));
    }

    #[test]
    fn tone_navigates_and_esc_returns_to_identity_with_the_answer() {
        let mut flow = CreatePersona::new(vec![]);
        answer_name(&mut flow, "alex");
        flow.apply_key(CreatePersonaKey::Return);
        // Cursor opens on the first row (blunt); ↓ lands professional.
        assert_eq!(
            flow.apply_key(CreatePersonaKey::DownArrow),
            CreatePersonaEffect::Edited
        );
        assert_eq!(
            flow.apply_key(CreatePersonaKey::Return),
            CreatePersonaEffect::Edited
        );
        assert_eq!(flow.step(), CreatePersonaStep::Skills);
        // Back to Tone: ChooseScreen remounts at the first row.
        assert_eq!(
            flow.apply_key(CreatePersonaKey::Escape),
            CreatePersonaEffect::Edited
        );
        assert_eq!(flow.step(), CreatePersonaStep::Tone);
        assert_eq!(
            flow.apply_key(CreatePersonaKey::Escape),
            CreatePersonaEffect::Edited
        );
        assert_eq!(flow.step(), CreatePersonaStep::Identity);
        assert_eq!(
            flow.identity_request().initial.as_deref(),
            Some(DEFAULT_IDENTITY)
        );
    }

    #[test]
    fn skills_toggle_space_and_back_returns_to_tone() {
        let mut flow = CreatePersona::new(vec![]);
        to_skills(&mut flow);
        let request = flow.skills_request();
        assert_eq!(request.title, "Skills & Disciplines");
        assert_eq!(request.options.len(), 7);
        assert!(request.initial.is_empty());
        // Space toggles the first row without moving on.
        assert_eq!(
            flow.apply_key(CreatePersonaKey::Space),
            CreatePersonaEffect::Edited
        );
        assert_eq!(flow.step(), CreatePersonaStep::Skills);
        assert_eq!(
            flow.apply_key(CreatePersonaKey::Escape),
            CreatePersonaEffect::Edited
        );
        assert_eq!(flow.step(), CreatePersonaStep::Tone);
    }

    #[test]
    fn skills_answer_carries_the_selected_rows_to_owner() {
        let mut flow = CreatePersona::new(vec![]);
        to_skills(&mut flow);
        flow.apply_key(CreatePersonaKey::Space);
        flow.apply_key(CreatePersonaKey::DownArrow);
        flow.apply_key(CreatePersonaKey::Space);
        assert_eq!(
            flow.apply_key(CreatePersonaKey::Return),
            CreatePersonaEffect::Edited
        );
        assert_eq!(flow.step(), CreatePersonaStep::Owner);
        let request = flow.owner_request();
        assert_eq!(request.title, "Your Name");
        assert!(request.allow_empty);
        assert_eq!(
            request.hint.as_deref(),
            Some("What alex calls you (press ↵ to skip)")
        );
        // Back to Skills restores the checked set.
        assert_eq!(
            flow.apply_key(CreatePersonaKey::Escape),
            CreatePersonaEffect::Edited
        );
        assert_eq!(flow.step(), CreatePersonaStep::Skills);
        // Confirming the restored set carries the same two values onward.
        flow.apply_key(CreatePersonaKey::Return);
        assert_eq!(flow.step(), CreatePersonaStep::Owner);
        let effect = flow.apply_key(CreatePersonaKey::Return);
        match effect {
            CreatePersonaEffect::Finish(answers) => {
                assert_eq!(
                    answers.expertise,
                    vec![
                        "Coding & software engineering".to_string(),
                        "Writing & editing".to_string()
                    ]
                );
            }
            other => panic!("expected Finish, got {other:?}"),
        }
    }

    #[test]
    fn owner_empty_answer_finishes_without_an_owner() {
        let mut flow = CreatePersona::new(vec![]);
        to_owner(&mut flow);
        let effect = flow.apply_key(CreatePersonaKey::Return);
        match effect {
            CreatePersonaEffect::Finish(answers) => {
                assert_eq!(answers.name, "alex");
                assert_eq!(answers.identity, DEFAULT_IDENTITY);
                assert_eq!(answers.tone, "blunt");
                assert_eq!(answers.owner, None);
                assert!(answers.expertise.is_empty());
            }
            other => panic!("expected Finish, got {other:?}"),
        }
    }

    #[test]
    fn owner_answer_sets_the_principal_name() {
        let mut flow = CreatePersona::new(vec![]);
        to_owner(&mut flow);
        type_text(&mut flow, "Andrew");
        let effect = flow.apply_key(CreatePersonaKey::Return);
        match effect {
            CreatePersonaEffect::Finish(answers) => {
                assert_eq!(answers.owner.as_deref(), Some("Andrew"));
            }
            other => panic!("expected Finish, got {other:?}"),
        }
    }

    #[test]
    fn owner_esc_returns_to_skills_preserving_the_selection() {
        let mut flow = CreatePersona::new(vec![]);
        to_skills(&mut flow);
        flow.apply_key(CreatePersonaKey::Space);
        flow.apply_key(CreatePersonaKey::Return);
        assert_eq!(flow.step(), CreatePersonaStep::Owner);
        assert_eq!(
            flow.apply_key(CreatePersonaKey::Escape),
            CreatePersonaEffect::Edited
        );
        assert_eq!(flow.step(), CreatePersonaStep::Skills);
        // Space on the first row removes it (the screen remounted at the top).
        assert_eq!(
            flow.apply_key(CreatePersonaKey::Space),
            CreatePersonaEffect::Edited
        );
        flow.apply_key(CreatePersonaKey::Return);
        let effect = flow.apply_key(CreatePersonaKey::Return);
        match effect {
            CreatePersonaEffect::Finish(answers) => assert!(answers.expertise.is_empty()),
            other => panic!("expected Finish, got {other:?}"),
        }
    }

    #[test]
    fn every_step_renders_a_canvas() {
        let mut flow = CreatePersona::new(vec![]);
        // Name → Identity → Tone → Skills → Owner each draw without panicking.
        let canvas = flow.render(VERSION, 100, 40);
        assert!(canvas.line(0).contains(VERSION));
        answer_name(&mut flow, "alex");
        flow.render(VERSION, 100, 40);
        flow.apply_key(CreatePersonaKey::Return);
        flow.render(VERSION, 100, 40);
        flow.apply_key(CreatePersonaKey::Return);
        // Skills → Owner: this Return lands on the last question.
        flow.apply_key(CreatePersonaKey::Return);
        let owner = flow.render(VERSION, 100, 40);
        assert!(owner.line(0).contains(VERSION));
    }

    #[test]
    fn the_tone_and_skills_screens_style_the_guidance_prose() {
        // The tone and skills guidance are styled blocks, not a dim string:
        // the persona name is accent-bold, the identity italic and the
        // footnote dim, matching `toneDescription` / `skillsDescription`.
        let mut flow = CreatePersona::new(vec![]);
        answer_name(&mut flow, "carol");
        flow.apply_key(CreatePersonaKey::Return); // identity -> tone
        let tone = flow.tone_request();
        let canvas = render_choose(&tone, 0, false, false, VERSION, 100, 40);
        let ansi = canvas.ansi_screen();
        let tone_row = ansi
            .lines()
            .find(|l| crate::tui::canvas::strip_ansi(l).contains("You are configuring"))
            .expect("the tone guidance paragraph is drawn");
        assert!(
            tone_row.contains("You are configuring \x1b[0;1;36mcarol\x1b[0m (")
                && tone_row.contains(&format!("\x1b[0;3m{DEFAULT_IDENTITY}\x1b[0m")),
            "accent-bold name and italic identity in the tone question: {tone_row}"
        );
        assert!(
            ansi.contains("\x1b[0;90mYou can change the communication tone anytime in Configure."),
            "the tone footnote is dim: {ansi}"
        );
        flow.apply_key(CreatePersonaKey::Return); // tone -> skills
        let skills = flow.skills_request();
        let canvas = render_multi_choose(&skills, 0, &HashSet::new(), VERSION, 100, 40);
        let ansi = canvas.ansi_screen();
        let skills_row = ansi
            .lines()
            .find(|l| crate::tui::canvas::strip_ansi(l).contains("What should"))
            .expect("the skills guidance paragraph is drawn");
        assert!(
            skills_row.contains("What should \x1b[0;1;36mcarol\x1b[0m be good at?"),
            "accent-bold name in the skills question: {skills_row}"
        );
        assert!(
            ansi.contains(
                "\x1b[0;90mOptional — press space to toggle, ↵ to confirm. Editable anytime in IDENTITY.md."
            ),
            "the skills footnote is dim: {ansi}"
        );
    }
}
