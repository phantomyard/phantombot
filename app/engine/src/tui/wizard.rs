//! Screen — the first-run installer wizard (`src/tui/screens/Wizard.tsx`), R8.
//!
//! Three questions, identical to the New Persona → Create flow: name →
//! one-line identity → tone, then the optional skills and owner questions.
//! Nothing operational is asked: the persona writes no brain/channel/memory/
//! voice overrides, so it inherits the host chain and lands in CONFIGURE.
//!
//! The wizard is a small state machine over the screens [`super::ask`],
//! [`super::choose`] and [`super::multi_choose`]: each step builds its
//! request, the key handling delegates to that screen's `apply_key`, and the
//! step transition mirrors `WizardScreen`'s `onAnswer` handlers exactly —
//! including the name validation (invalid → the hint becomes the error line
//! and the box resets to the last good name), the existing-name refusal, the
//! resume path (`start_at_identity`, where esc does nothing and ctrl+q quits)
//! and the Create / Import opening pick (only when `on_import` is wired).
//!
//! The golden frames `app/tui-frames/first-run-choose.txt`,
//! `wizard-name.txt` and `wizard-identity.txt` (100x40) are the contract for
//! the first three steps; the tone/skills/owner steps compose the remaining
//! guidance blocks from `personaQuestions.tsx`.
//!
//! Note on the composed description slots: [`super::choose::ChooseRequest`]
//! and [`super::multi_choose::MultiChooseRequest`] take a plain string, so the
//! tone and skills guidance arrive there as flattened text (the bold name
//! spans and the dim footnote have no styling in the Rust screens yet). The
//! text itself matches `toneDescription` / `skillsDescription`.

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

/// `START_CHOICES`: the first-run opening pick.
pub fn start_choices() -> Vec<ChooseOption> {
    vec![
        ChooseOption {
            value: "create".to_string(),
            label: "Create a new persona".to_string(),
            hint: None,
        },
        ChooseOption {
            value: "import".to_string(),
            label: "Import from OpenClaw".to_string(),
            hint: Some("an existing OpenClaw agent directory".to_string()),
        },
    ]
}

/// The generic identity pre-filled into the identity question
/// (`DEFAULT_IDENTITY` in `CreatePersona.tsx`).
pub const DEFAULT_IDENTITY: &str = "a helpful, no-nonsense assistant";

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

/// What the wizard collects. Brain/channel/memory/voice stay unset: the
/// installer asks only these questions and Configure finishes the setup.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WizardAnswers {
    pub name: String,
    pub identity: String,
    pub tone: String,
    /// What the phantom calls its principal — `None` when skipped.
    pub owner: Option<String>,
    /// Expertise rows picked from the multi-select; empty when skipped.
    pub expertise: Vec<String>,
    /// Always false from this screen; `applyPersona` adopts the first phantom.
    pub make_default: bool,
}

/// The screen props that shape the flow (`WizardScreen` props).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WizardProps {
    /// `startAt === "identity"`: resuming a persona that has no identity yet.
    pub start_at_identity: bool,
    /// Pre-filled name — carries the persona name on a resume.
    pub initial_name: Option<String>,
    /// Existing directory names, for inline validation before any write.
    pub existing_names: Vec<String>,
    /// Where esc goes from the FIRST step — absent on genuine first run.
    pub on_back: bool,
    /// Quit the app — wired when there is no screen behind the wizard.
    pub on_quit: bool,
    /// Import an existing OpenClaw agent — also turns on the Create/Import
    /// opening pick for a fresh (non-resumed) wizard.
    pub on_import: bool,
}

/// The step currently on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WizardStep {
    Start,
    Name,
    Identity,
    Tone,
    Skills,
    Owner,
}

/// The key class the wizard reacts to — the union of the three screens'.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WizardKey {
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
/// (the caller re-renders); the rest are the screen's `onBack` / `onQuit` /
/// `onImport` / `onFinish` callbacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WizardEffect {
    None,
    Edited,
    Back,
    Quit,
    Import,
    Finish(WizardAnswers),
}

/// The wizard state: the step, the answers so far and each screen's own state.
#[derive(Debug, Clone)]
pub struct Wizard {
    props: WizardProps,
    step: WizardStep,
    name: String,
    identity: String,
    tone: String,
    owner: String,
    expertise: Vec<String>,
    error: Option<String>,
    start_cursor: usize,
    tone_cursor: usize,
    skills_cursor: usize,
    skills_checked: HashSet<String>,
    name_input: AskState,
    identity_input: AskState,
    owner_input: AskState,
}

impl Wizard {
    pub fn new(props: WizardProps) -> Self {
        let resumed = props.start_at_identity;
        let has_start = !resumed && props.on_import;
        let step = if resumed {
            WizardStep::Identity
        } else if has_start {
            WizardStep::Start
        } else {
            WizardStep::Name
        };
        let name = props.initial_name.clone().unwrap_or_default();
        let mut wizard = Wizard {
            props,
            step,
            name,
            identity: String::new(),
            tone: "professional".to_string(),
            owner: String::new(),
            expertise: Vec::new(),
            error: None,
            start_cursor: 0,
            tone_cursor: 0,
            skills_cursor: 0,
            skills_checked: HashSet::new(),
            name_input: AskState::default(),
            identity_input: AskState::default(),
            owner_input: AskState::default(),
        };
        wizard.enter_current();
        wizard
    }

    pub fn step(&self) -> WizardStep {
        self.step
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    fn resumed(&self) -> bool {
        self.props.start_at_identity
    }

    fn has_start(&self) -> bool {
        !self.resumed() && self.props.on_import
    }

    /// The `noBack` prop of the current screen.
    fn no_back(&self) -> bool {
        match self.step {
            WizardStep::Start => !self.props.on_back,
            WizardStep::Name => !self.props.on_back && !self.has_start(),
            WizardStep::Identity => self.resumed(),
            WizardStep::Tone | WizardStep::Skills | WizardStep::Owner => false,
        }
    }

    /// The `onQuit` prop of the current screen.
    fn on_quit(&self) -> bool {
        match self.step {
            WizardStep::Start => !self.props.on_back && self.props.on_quit,
            WizardStep::Name => !(self.props.on_back || self.has_start()) && self.props.on_quit,
            WizardStep::Identity => self.resumed() && self.props.on_quit,
            WizardStep::Tone | WizardStep::Skills | WizardStep::Owner => false,
        }
    }

    /// Reset the current screen's own state — the React screens mount fresh on
    /// every step change, so the cursor, the checked set and the input box
    /// start over from the saved answers.
    fn enter_current(&mut self) {
        match self.step {
            WizardStep::Start => {
                let cursor = self.start_request().initial_cursor();
                self.start_cursor = cursor;
            }
            WizardStep::Name => {
                let state = AskState::for_request(&self.name_request());
                self.name_input = state;
            }
            WizardStep::Identity => {
                let state = AskState::for_request(&self.identity_request());
                self.identity_input = state;
            }
            WizardStep::Tone => {
                let cursor = self.tone_request().initial_cursor();
                self.tone_cursor = cursor;
            }
            WizardStep::Skills => {
                let request = self.skills_request();
                self.skills_cursor = 0;
                self.skills_checked = request.initial_checked();
            }
            WizardStep::Owner => {
                let state = AskState::for_request(&self.owner_request());
                self.owner_input = state;
            }
        }
    }

    pub fn start_request(&self) -> ChooseRequest {
        ChooseRequest {
            title: "New Persona".to_string(),
            description: Some(
                "Start a fresh phantom, or bring an existing OpenClaw agent across — its persona files, memory and knowledge base."
                    .to_string(),
            ),
            initial: Some("create".to_string()),
            options: start_choices(),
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
            WizardStep::Start => render_choose(
                &self.start_request(),
                self.start_cursor,
                self.no_back(),
                self.on_quit(),
                version,
                cols,
                rows,
            ),
            WizardStep::Name => render_ask(
                &self.name_request(),
                &self.name_input,
                self.no_back(),
                self.on_quit(),
                version,
                cols,
                rows,
            ),
            WizardStep::Identity => render_ask(
                &self.identity_request(),
                &self.identity_input,
                self.no_back(),
                self.on_quit(),
                version,
                cols,
                rows,
            ),
            WizardStep::Tone => render_choose(
                &self.tone_request(),
                self.tone_cursor,
                false,
                false,
                version,
                cols,
                rows,
            ),
            WizardStep::Skills => render_multi_choose(
                &self.skills_request(),
                self.skills_cursor,
                &self.skills_checked,
                version,
                cols,
                rows,
            ),
            WizardStep::Owner => render_ask(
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
    /// handlers and the wizard's `onAnswer` callbacks do.
    pub fn apply_key(&mut self, key: WizardKey) -> WizardEffect {
        match self.step {
            WizardStep::Start => self.apply_start(key),
            WizardStep::Name => self.apply_name(key),
            WizardStep::Identity => self.apply_identity(key),
            WizardStep::Tone => self.apply_tone(key),
            WizardStep::Skills => self.apply_skills(key),
            WizardStep::Owner => self.apply_owner(key),
        }
    }

    fn apply_start(&mut self, key: WizardKey) -> WizardEffect {
        let request = self.start_request();
        let action = choose::apply_key(
            as_choose_key(&key),
            self.start_cursor,
            request.options.len(),
            self.no_back(),
            self.on_quit(),
            &request.options,
        );
        match action {
            Some(ChooseAction::Back) => {
                if self.props.on_back {
                    WizardEffect::Back
                } else {
                    WizardEffect::None
                }
            }
            Some(ChooseAction::Quit) => WizardEffect::Quit,
            Some(ChooseAction::Cursor(index)) => {
                self.start_cursor = index;
                WizardEffect::Edited
            }
            Some(ChooseAction::Answer(value)) => {
                if value == "import" {
                    if self.props.on_import {
                        WizardEffect::Import
                    } else {
                        WizardEffect::None
                    }
                } else {
                    self.step = WizardStep::Name;
                    self.enter_current();
                    WizardEffect::Edited
                }
            }
            None => WizardEffect::None,
        }
    }

    fn apply_name(&mut self, key: WizardKey) -> WizardEffect {
        let request = self.name_request();
        let no_back = self.no_back();
        let on_quit = self.on_quit();
        let action = ask::apply_key(
            &mut self.name_input,
            &request,
            no_back,
            on_quit,
            as_ask_key(&key),
        );
        match action {
            Some(AskAction::Quit) => WizardEffect::Quit,
            Some(AskAction::Edited(_)) => WizardEffect::Edited,
            Some(AskAction::Cancel) => {
                if self.has_start() {
                    self.step = WizardStep::Start;
                    self.enter_current();
                    WizardEffect::Edited
                } else if self.props.on_back {
                    WizardEffect::Back
                } else {
                    WizardEffect::None
                }
            }
            Some(AskAction::Answer(value)) => self.submit_name(&value),
            None => WizardEffect::None,
        }
    }

    fn submit_name(&mut self, value: &str) -> WizardEffect {
        if !valid_persona_name(value) {
            self.error = Some(
                "Invalid name — please use lowercase letters, digits, hyphens (-), or underscores (_), starting with a letter or digit."
                    .to_string(),
            );
            self.name_input = AskState::for_request(&self.name_request());
            return WizardEffect::Edited;
        }
        // A resume may keep the name it already has: it is not a collision
        // with the directory itself.
        let unchanged = self
            .props
            .initial_name
            .as_deref()
            .is_some_and(|initial| initial.trim() == value);
        if !unchanged && self.props.existing_names.iter().any(|name| name == value) {
            self.error = Some(format!(
                "'{value}' already exists — please pick another name."
            ));
            self.name_input = AskState::for_request(&self.name_request());
            return WizardEffect::Edited;
        }
        self.name = value.to_string();
        self.error = None;
        self.step = WizardStep::Identity;
        self.enter_current();
        WizardEffect::Edited
    }

    fn apply_identity(&mut self, key: WizardKey) -> WizardEffect {
        let request = self.identity_request();
        let no_back = self.no_back();
        let on_quit = self.on_quit();
        let action = ask::apply_key(
            &mut self.identity_input,
            &request,
            no_back,
            on_quit,
            as_ask_key(&key),
        );
        match action {
            Some(AskAction::Quit) => WizardEffect::Quit,
            Some(AskAction::Edited(_)) => WizardEffect::Edited,
            Some(AskAction::Cancel) => {
                // A resume has no name question behind it — the persona
                // already exists, and renaming it would make a different one.
                if self.resumed() || self.name.is_empty() {
                    WizardEffect::None
                } else {
                    self.step = WizardStep::Name;
                    self.enter_current();
                    WizardEffect::Edited
                }
            }
            Some(AskAction::Answer(value)) => {
                self.identity = value;
                self.step = WizardStep::Tone;
                self.enter_current();
                WizardEffect::Edited
            }
            None => WizardEffect::None,
        }
    }

    fn apply_tone(&mut self, key: WizardKey) -> WizardEffect {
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
                self.step = WizardStep::Identity;
                self.enter_current();
                WizardEffect::Edited
            }
            Some(ChooseAction::Cursor(index)) => {
                self.tone_cursor = index;
                WizardEffect::Edited
            }
            Some(ChooseAction::Answer(value)) => {
                self.tone = value;
                self.step = WizardStep::Skills;
                self.enter_current();
                WizardEffect::Edited
            }
            Some(ChooseAction::Quit) | None => WizardEffect::None,
        }
    }

    fn apply_skills(&mut self, key: WizardKey) -> WizardEffect {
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
                self.step = WizardStep::Tone;
                self.enter_current();
                WizardEffect::Edited
            }
            Some(MultiChooseAction::Cursor(index)) => {
                self.skills_cursor = index;
                WizardEffect::Edited
            }
            Some(MultiChooseAction::Answer(values)) => {
                self.expertise = values;
                self.step = WizardStep::Owner;
                self.enter_current();
                WizardEffect::Edited
            }
            None if key == WizardKey::Space => WizardEffect::Edited,
            None => WizardEffect::None,
        }
    }

    fn apply_owner(&mut self, key: WizardKey) -> WizardEffect {
        let request = self.owner_request();
        let action = ask::apply_key(
            &mut self.owner_input,
            &request,
            false,
            false,
            as_ask_key(&key),
        );
        match action {
            Some(AskAction::Edited(_)) => WizardEffect::Edited,
            Some(AskAction::Cancel) => {
                self.step = WizardStep::Skills;
                self.enter_current();
                WizardEffect::Edited
            }
            Some(AskAction::Answer(value)) => {
                self.owner = value;
                WizardEffect::Finish(WizardAnswers {
                    name: self.name.clone(),
                    identity: self.identity.clone(),
                    tone: self.tone.clone(),
                    owner: if self.owner.is_empty() {
                        None
                    } else {
                        Some(self.owner.clone())
                    },
                    expertise: self.expertise.clone(),
                    make_default: false,
                })
            }
            Some(AskAction::Quit) | None => WizardEffect::None,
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
            .join("\n"),
    }
}

fn as_choose_key(key: &WizardKey) -> ChooseKey {
    match key {
        WizardKey::Escape => ChooseKey::Escape,
        WizardKey::UpArrow => ChooseKey::UpArrow,
        WizardKey::DownArrow => ChooseKey::DownArrow,
        WizardKey::Return => ChooseKey::Return,
        WizardKey::CtrlQ => ChooseKey::CtrlQ,
        _ => ChooseKey::Other,
    }
}

fn as_multi_key(key: &WizardKey) -> MultiChooseKey {
    match key {
        WizardKey::Escape => MultiChooseKey::Escape,
        WizardKey::UpArrow => MultiChooseKey::UpArrow,
        WizardKey::DownArrow => MultiChooseKey::DownArrow,
        WizardKey::Return => MultiChooseKey::Return,
        WizardKey::Space => MultiChooseKey::Space,
        _ => MultiChooseKey::Other,
    }
}

fn as_ask_key(key: &WizardKey) -> AskKey {
    match key {
        WizardKey::Escape => AskKey::Escape,
        WizardKey::Return => AskKey::Return,
        WizardKey::Backspace => AskKey::Backspace,
        WizardKey::Delete => AskKey::Delete,
        WizardKey::CtrlQ => AskKey::CtrlQ,
        WizardKey::Space => AskKey::Char(" ".to_string()),
        WizardKey::Char(chunk) => AskKey::Char(chunk.clone()),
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

    fn type_text(wizard: &mut Wizard, text: &str) {
        wizard.apply_key(WizardKey::Char(text.to_string()));
    }

    fn walk_to_owner(wizard: &mut Wizard) {
        type_text(wizard, "carol");
        wizard.apply_key(WizardKey::Return);
        // Accept the default identity.
        wizard.apply_key(WizardKey::Return);
        // Pick Professional (row 1; the tone picker opens on row 0).
        wizard.apply_key(WizardKey::DownArrow);
        wizard.apply_key(WizardKey::Return);
        wizard.apply_key(WizardKey::Space);
        wizard.apply_key(WizardKey::DownArrow);
        wizard.apply_key(WizardKey::Space);
        wizard.apply_key(WizardKey::Return);
    }

    #[test]
    fn valid_persona_name_matches_the_cli_rule() {
        for good in ["a", "lena", "study-buddy", "ops_bot", "a1", "0test", "x_-9"] {
            assert!(valid_persona_name(good), "{good} should be valid");
        }
        for bad in [
            "",
            "-lead",
            "_lead",
            "Upper",
            "with space",
            "trailing\n",
            "dot.ted",
            "slash/es",
            "é",
        ] {
            assert!(!valid_persona_name(bad), "{bad:?} should be invalid");
        }
    }

    #[test]
    fn a_fresh_install_opens_on_the_create_import_pick_matching_the_golden() {
        let wizard = Wizard::new(WizardProps {
            on_import: true,
            on_quit: true,
            ..WizardProps::default()
        });
        assert_eq!(wizard.step(), WizardStep::Start);
        assert_frame(&wizard.render(VERSION, 100, 40), "first-run-choose");
    }

    #[test]
    fn opening_with_back_wired_starts_on_name_and_matches_the_golden() {
        let wizard = Wizard::new(WizardProps {
            on_back: true,
            ..WizardProps::default()
        });
        assert_eq!(wizard.step(), WizardStep::Name);
        assert_frame(&wizard.render(VERSION, 100, 40), "wizard-name");
    }

    #[test]
    fn submitting_the_name_opens_identity_matching_the_golden() {
        let mut wizard = Wizard::new(WizardProps {
            on_back: true,
            ..WizardProps::default()
        });
        type_text(&mut wizard, "carol");
        assert_eq!(wizard.apply_key(WizardKey::Return), WizardEffect::Edited);
        assert_eq!(wizard.step(), WizardStep::Identity);
        assert_frame(&wizard.render(VERSION, 100, 40), "wizard-identity");
    }

    #[test]
    fn invalid_names_show_the_error_hint_and_reset_the_box() {
        let mut wizard = Wizard::new(WizardProps {
            on_back: true,
            ..WizardProps::default()
        });
        type_text(&mut wizard, "Bad Name");
        assert_eq!(wizard.apply_key(WizardKey::Return), WizardEffect::Edited);
        assert_eq!(wizard.step(), WizardStep::Name);
        assert_eq!(
            wizard.error(),
            Some(
                "Invalid name — please use lowercase letters, digits, hyphens (-), or underscores (_), starting with a letter or digit."
            )
        );
        // The screen remounts with the last good name (empty) and the error
        // in place of the format hint.
        assert_eq!(wizard.name_input.value, "");
        let screen = wizard.render(VERSION, 100, 40).screen();
        assert!(screen.contains("Invalid name — please use lowercase letters"));
        // A valid name clears the error.
        type_text(&mut wizard, "carol");
        assert_eq!(wizard.apply_key(WizardKey::Return), WizardEffect::Edited);
        assert_eq!(wizard.error(), None);
        assert_eq!(wizard.step(), WizardStep::Identity);
    }

    #[test]
    fn an_existing_name_is_refused_unless_it_is_the_resume_name() {
        let props = WizardProps {
            on_back: true,
            existing_names: vec!["alice".to_string(), "bob".to_string()],
            ..WizardProps::default()
        };
        let mut wizard = Wizard::new(props.clone());
        type_text(&mut wizard, "alice");
        wizard.apply_key(WizardKey::Return);
        assert_eq!(wizard.step(), WizardStep::Name);
        assert_eq!(
            wizard.error(),
            Some("'alice' already exists — please pick another name.")
        );

        // On a resume the persona's own name is not a collision.
        let mut resumed = Wizard::new(WizardProps {
            start_at_identity: true,
            initial_name: Some("alice".to_string()),
            existing_names: vec!["alice".to_string(), "bob".to_string()],
            on_quit: true,
            ..WizardProps::default()
        });
        assert_eq!(resumed.step(), WizardStep::Identity);
        assert_eq!(resumed.apply_key(WizardKey::Return), WizardEffect::Edited);
        assert_eq!(resumed.step(), WizardStep::Tone);
        assert_eq!(resumed.name, "alice");
    }

    #[test]
    fn a_full_walkthrough_finishes_with_the_answers() {
        let mut wizard = Wizard::new(WizardProps {
            on_back: true,
            ..WizardProps::default()
        });
        walk_to_owner(&mut wizard);
        assert_eq!(wizard.step(), WizardStep::Owner);
        type_text(&mut wizard, "Andrew");
        let effect = wizard.apply_key(WizardKey::Return);
        assert_eq!(
            effect,
            WizardEffect::Finish(WizardAnswers {
                name: "carol".to_string(),
                identity: DEFAULT_IDENTITY.to_string(),
                tone: "professional".to_string(),
                owner: Some("Andrew".to_string()),
                expertise: vec![
                    "Coding & software engineering".to_string(),
                    "Writing & editing".to_string(),
                ],
                make_default: false,
            })
        );
    }

    #[test]
    fn the_owner_answer_is_optional() {
        let mut wizard = Wizard::new(WizardProps {
            on_back: true,
            ..WizardProps::default()
        });
        walk_to_owner(&mut wizard);
        assert_eq!(wizard.step(), WizardStep::Owner);
        match wizard.apply_key(WizardKey::Return) {
            WizardEffect::Finish(answers) => {
                assert_eq!(answers.owner, None);
                assert_eq!(answers.expertise.len(), 2);
            }
            other => panic!("expected a finish, got {other:?}"),
        }
    }

    #[test]
    fn the_tone_picker_opens_on_blunt_when_no_initial_is_set() {
        let mut wizard = Wizard::new(WizardProps {
            start_at_identity: true,
            initial_name: Some("alice".to_string()),
            on_quit: true,
            ..WizardProps::default()
        });
        wizard.apply_key(WizardKey::Return);
        assert_eq!(wizard.step(), WizardStep::Tone);
        wizard.apply_key(WizardKey::Return);
        assert_eq!(wizard.step(), WizardStep::Skills);
        assert_eq!(wizard.tone, "blunt");
    }

    #[test]
    fn escape_walks_back_one_question_at_a_time() {
        let mut wizard = Wizard::new(WizardProps {
            on_back: true,
            ..WizardProps::default()
        });
        walk_to_owner(&mut wizard);
        wizard.apply_key(WizardKey::Escape);
        assert_eq!(wizard.step(), WizardStep::Skills);
        wizard.apply_key(WizardKey::Escape);
        assert_eq!(wizard.step(), WizardStep::Tone);
        wizard.apply_key(WizardKey::Escape);
        assert_eq!(wizard.step(), WizardStep::Identity);
        wizard.apply_key(WizardKey::Escape);
        assert_eq!(wizard.step(), WizardStep::Name);
        // With onBack wired, esc on the name leaves the wizard.
        assert_eq!(wizard.apply_key(WizardKey::Escape), WizardEffect::Back);
        assert_eq!(wizard.step(), WizardStep::Name);
    }

    #[test]
    fn esc_on_the_name_returns_to_the_start_pick_when_there_is_one() {
        let mut wizard = Wizard::new(WizardProps {
            on_import: true,
            on_quit: true,
            ..WizardProps::default()
        });
        wizard.apply_key(WizardKey::Return);
        assert_eq!(wizard.step(), WizardStep::Name);
        assert_eq!(wizard.apply_key(WizardKey::Escape), WizardEffect::Edited);
        assert_eq!(wizard.step(), WizardStep::Start);
    }

    #[test]
    fn the_import_choice_routes_to_the_import_handler() {
        let mut wizard = Wizard::new(WizardProps {
            on_import: true,
            on_quit: true,
            ..WizardProps::default()
        });
        wizard.apply_key(WizardKey::DownArrow);
        assert_eq!(wizard.apply_key(WizardKey::Return), WizardEffect::Import);
        assert_eq!(wizard.step(), WizardStep::Start);
    }

    #[test]
    fn a_genuine_first_run_has_no_back_and_quits_on_ctrl_q() {
        let mut wizard = Wizard::new(WizardProps {
            on_quit: true,
            ..WizardProps::default()
        });
        assert_eq!(wizard.step(), WizardStep::Name);
        // esc has nothing behind it and noBack drops the Back entry.
        assert_eq!(wizard.apply_key(WizardKey::Escape), WizardEffect::None);
        let screen = wizard.render(VERSION, 100, 40).screen();
        assert!(screen.contains("ctrl+q Quit"));
        assert!(!screen.contains("esc Back"));
        assert_eq!(wizard.apply_key(WizardKey::CtrlQ), WizardEffect::Quit);
    }

    #[test]
    fn a_resume_opens_on_identity_where_esc_is_inert_and_ctrl_q_quits() {
        let mut wizard = Wizard::new(WizardProps {
            start_at_identity: true,
            initial_name: Some("alice".to_string()),
            on_quit: true,
            ..WizardProps::default()
        });
        assert_eq!(wizard.step(), WizardStep::Identity);
        assert_eq!(wizard.apply_key(WizardKey::Escape), WizardEffect::None);
        assert_eq!(wizard.step(), WizardStep::Identity);
        let screen = wizard.render(VERSION, 100, 40).screen();
        assert!(screen.contains("ctrl+q Quit"));
        assert!(screen.contains("You are alice, ___"));
        assert_eq!(wizard.apply_key(WizardKey::CtrlQ), WizardEffect::Quit);
    }

    #[test]
    fn the_tone_step_guidance_names_the_persona_and_identity() {
        let mut wizard = Wizard::new(WizardProps {
            on_back: true,
            ..WizardProps::default()
        });
        type_text(&mut wizard, "carol");
        wizard.apply_key(WizardKey::Return);
        wizard.apply_key(WizardKey::Return);
        assert_eq!(wizard.step(), WizardStep::Tone);
        let screen = wizard.render(VERSION, 100, 40).screen();
        assert!(screen.contains("Default Tone"));
        assert!(screen.contains("You are configuring carol (a helpful, no-nonsense assistant)."));
        assert!(screen.contains("Blunt (Concise, direct, no fluff)"));
        assert!(screen.contains("Playful (Witty, lively, and lighthearted)"));
    }

    #[test]
    fn the_skills_step_lists_the_expertise_rows_and_keeps_toggle_order_as_option_order() {
        let mut wizard = Wizard::new(WizardProps {
            start_at_identity: true,
            initial_name: Some("alice".to_string()),
            on_quit: true,
            ..WizardProps::default()
        });
        wizard.apply_key(WizardKey::Return);
        wizard.apply_key(WizardKey::Return);
        assert_eq!(wizard.step(), WizardStep::Skills);
        let screen = wizard.render(VERSION, 100, 40).screen();
        assert!(screen.contains("Skills & Disciplines"));
        assert!(screen.contains("Coding / engineering"));
        // Toggle the third row first, then the first: the answer follows the
        // option order, not the toggle order.
        wizard.apply_key(WizardKey::DownArrow);
        wizard.apply_key(WizardKey::DownArrow);
        wizard.apply_key(WizardKey::Space);
        wizard.apply_key(WizardKey::UpArrow);
        wizard.apply_key(WizardKey::UpArrow);
        wizard.apply_key(WizardKey::Space);
        wizard.apply_key(WizardKey::Return);
        assert_eq!(wizard.step(), WizardStep::Owner);
        assert_eq!(
            wizard.expertise,
            vec![
                "Coding & software engineering".to_string(),
                "Linux sysadmin & ops".to_string(),
            ]
        );
    }

    #[test]
    fn picker_guidance_puts_each_block_on_its_own_row() {
        let mut wizard = Wizard::new(WizardProps {
            on_back: true,
            ..WizardProps::default()
        });
        type_text(&mut wizard, "carol");
        wizard.apply_key(WizardKey::Return);
        wizard.apply_key(WizardKey::Return);
        let tone = wizard.render(VERSION, 100, 40);
        assert_eq!(
            tone.line(4),
            " You can change the communication tone anytime in Configure."
        );
        assert_eq!(tone.line(6), " ▸ Blunt (Concise, direct, no fluff)");
        wizard.apply_key(WizardKey::Return);
        let skills = wizard.render(VERSION, 100, 40);
        assert_eq!(skills.line(4), "  phantom draws upon when answering.");
        assert_eq!(
            skills.line(5),
            " Optional — press space to toggle, ↵ to confirm. Editable anytime in IDENTITY.md."
        );
        assert_eq!(skills.line(7), " ▸ [ ] Coding / engineering");
    }
}
