//! The router (`src/tui/App.tsx`), R8b.
//!
//! One persistent app, many screens, no nested processes. Chat is HOME
//! ([`Screen::Chat`]): `^s` opens the dashboard and `esc` comes straight back
//! to the same conversation at the same point — the chat session is held
//! above the screen switch, so leaving settings never loses a thread or
//! re-reads history.
//!
//! This module is the router half of `App.tsx`: the screen state machine,
//! the navigation history, the parked question screens (confirm / ask /
//! choose / searchable list / brain test / re-embed) with their precedence,
//! and the global key routing. Effects — loading the host snapshot, opening
//! the chat session, the settings flows — stay with the caller, which reads
//! the state and values defined here and whose decisions end in one of these
//! transitions.

use super::ask::AskRequest;
use super::brain_test::BrainTestRequest;
use super::canvas::Canvas;
use super::choose::ChooseRequest;
use super::confirm::ConfirmRequest;
use super::frame::{draw_frame, FooterKey, FrameSpec};
use super::layout::truncate;
use super::reembed::ReembedState;
use super::search_list::SearchListRequest;
use super::theme::warn_style;
use crate::persona_complete::WizardStep;

/// Screens the app can show (`type Screen` in `App.tsx`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Chat,
    Dashboard,
    Persona,
    Keys,
    Doctor,
    Mcp,
    System,
    NewPersona,
    CreatePersona,
    Wizard,
    Editor,
}

/// Where a persona boot lands: chat, or its Configure screen
/// (`startScreen` in the props).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartScreen {
    Chat,
    Configure,
}

/// How deep the navigation history may grow before the oldest entry is
/// dropped: a long wander must not grow the stack without limit.
pub const NAV_MAX: usize = 32;

/// The router's opening state — the slice of `AppProps` the router reads.
#[derive(Debug, Clone, Default)]
pub struct RouterOptions {
    /// The persona to open chat with. None means "run the wizard first".
    pub start_persona: Option<String>,
    /// Where `start_persona` lands: chat (default) or configure.
    pub start_screen: Option<StartScreen>,
    /// Where the wizard resumes, when it is the opening screen.
    pub wizard_start_at: Option<WizardStep>,
    /// `phantombot --prompt`: handed to the launch persona's chat once.
    pub seed_prompt: Option<String>,
    /// A notice shown on the opening screen.
    pub start_notice: Option<String>,
    /// The host's default persona — the name when `start_persona` is absent.
    pub default_persona: String,
}

/// A parked typed question and the id its overlay is keyed on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parked<T> {
    pub request: T,
    pub seq: u64,
}

/// The re-embed job currently on screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reembed {
    pub space: String,
    pub state: ReembedState,
}

/// Which overlay a view is showing (`confirm` / `ask` / `choose` /
/// `searchAsk` / `brainTest` / `reembed`, under one name).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overlay {
    Confirm,
    Ask { seq: u64 },
    Choose { seq: u64 },
    SearchList { seq: u64 },
    BrainTest,
    Reembed,
}

/// What the app is showing right now — an overlay, one of the app-owned
/// shell states, or a screen whose renderer lives in its own module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Confirm,
    Ask {
        seq: u64,
    },
    Choose {
        seq: u64,
    },
    SearchList {
        seq: u64,
    },
    BrainTest,
    Reembed,
    /// Chat before its session has opened: the `starting` frame.
    ChatOpening,
    /// A per-phantom screen with no phantom to show.
    NoPersona,
    Screen(Screen),
}

/// What the global key handler decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobalOutcome {
    /// `^q` (or `esc`/`^c` on a session-less chat): leave the app.
    Quit,
    /// The router consumed the key.
    Handled,
    /// Let the screen's own key table see it.
    PassThrough,
}

/// One input as Ink's `useInput` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputKey<'a> {
    /// The typed character (`char` in Ink's callback).
    pub ch: &'a str,
    pub ctrl: bool,
    pub escape: bool,
}

impl<'a> InputKey<'a> {
    pub fn plain(ch: &'a str) -> Self {
        InputKey {
            ch,
            ctrl: false,
            escape: false,
        }
    }

    pub fn ctrl(ch: &'a str) -> Self {
        InputKey {
            ch,
            ctrl: true,
            escape: false,
        }
    }

    pub fn escape() -> Self {
        InputKey {
            ch: "",
            ctrl: false,
            escape: true,
        }
    }
}

/// The router: screen, navigation history, persona selection, session latch,
/// notice, parked question screens.
#[derive(Debug, Clone)]
pub struct Router {
    screen: Screen,
    nav: Vec<Screen>,
    persona_name: String,
    start_persona: Option<String>,
    chat_armed: bool,
    session_persona: Option<String>,
    seed_prompt: Option<String>,
    notice: Option<String>,
    prompting: bool,
    editor_path: Option<String>,
    seq: u64,
    confirm: Option<ConfirmRequest>,
    ask: Option<Parked<AskRequest>>,
    choose: Option<Parked<ChooseRequest>>,
    search_ask: Option<Parked<SearchListRequest>>,
    brain_test: Option<BrainTestRequest>,
    reembed: Option<Reembed>,
    /// A command asked to leave the app (`/quit` on chat: `props.onQuit()`
    /// from the command path). The loop ends on its next step.
    quit_requested: bool,
    /// Where the wizard resumes (`props.wizardStartAt`): the wizard opens on
    /// the identity step again for a persona that has no identity yet.
    wizard_start_at: Option<WizardStep>,
}

impl Router {
    /// Initial state: the opening screen, the armed latch and the persona.
    pub fn new(opts: RouterOptions) -> Self {
        // An INCOMPLETE persona arrives with both a name and a resume point,
        // so the wizard must win over chat here; a persona booting to
        // Configure arrives as start_persona + start_screen=Configure.
        let screen = if opts.wizard_start_at.is_some() {
            Screen::Wizard
        } else if opts.start_persona.is_some() {
            match opts.start_screen {
                Some(StartScreen::Configure) => Screen::Persona,
                _ => Screen::Chat,
            }
        } else {
            Screen::Wizard
        };
        let chat_armed = opts.start_persona.is_some() && opts.wizard_start_at.is_none();
        let persona_name = opts.start_persona.clone().unwrap_or(opts.default_persona);
        Router {
            screen,
            nav: Vec::new(),
            persona_name,
            start_persona: opts.start_persona,
            chat_armed,
            session_persona: None,
            seed_prompt: opts.seed_prompt,
            notice: opts.start_notice,
            prompting: false,
            editor_path: None,
            seq: 0,
            confirm: None,
            ask: None,
            choose: None,
            search_ask: None,
            brain_test: None,
            reembed: None,
            quit_requested: false,
            wizard_start_at: opts.wizard_start_at,
        }
    }

    pub fn screen(&self) -> Screen {
        self.screen
    }

    pub fn persona_name(&self) -> &str {
        &self.persona_name
    }

    pub fn set_persona(&mut self, name: impl Into<String>) {
        self.persona_name = name.into();
    }

    /// A command asked to leave the app (`/quit` on chat — `props.onQuit()`
    /// from the command path). The driver ends the loop on its next step.
    pub fn request_quit(&mut self) {
        self.quit_requested = true;
    }

    /// Whether a quit was asked for, clearing the request: the driver asks
    /// once, after the command ran.
    pub fn take_quit_request(&mut self) -> bool {
        std::mem::take(&mut self.quit_requested)
    }

    /// The persona the launch named, when there was one.
    pub fn start_persona(&self) -> Option<&str> {
        self.start_persona.as_deref()
    }

    /// How many entries the navigation history holds.
    pub fn nav_depth(&self) -> usize {
        self.nav.len()
    }

    /// `navRef.current.length > 0` — whether `back` has somewhere to go.
    /// The wizard asks this to decide between a Back key and Quit.
    pub fn can_go_back(&self) -> bool {
        !self.nav.is_empty()
    }

    /// `props.wizardStartAt === "identity"`: resume a persona missing its
    /// identity (`WizardScreen`'s `resumed`).
    pub fn wizard_resume_identity(&self) -> bool {
        self.wizard_start_at == Some(WizardStep::Identity)
    }

    /// `go(next)`: record the route as it is walked, bounded at [`NAV_MAX`].
    /// Stepping to the screen already showing records nothing.
    pub fn go(&mut self, next: Screen) {
        if self.screen != next {
            self.nav.push(self.screen);
            if self.nav.len() > NAV_MAX {
                self.nav.remove(0);
            }
        }
        self.screen = next;
    }

    /// `back()`: replay the walk in reverse; chat is the floor.
    pub fn back(&mut self) {
        self.screen = self.nav.pop().unwrap_or(Screen::Chat);
    }

    /// `navRef.current = []` — the screen you just landed on is not a place
    /// to go back to.
    pub fn clear_nav(&mut self) {
        self.nav.clear();
    }

    /// The dashboard's chat row: chat is the FLOOR, not somewhere you push
    /// onto, so arriving here clears the stack and switches the persona.
    pub fn open_chat_for(&mut self, persona: &str) {
        self.persona_name = persona.to_string();
        self.nav.clear();
        self.screen = Screen::Chat;
    }

    /// The dashboard's configure row: switch persona and go one level in.
    pub fn open_configure_for(&mut self, persona: &str) {
        self.persona_name = persona.to_string();
        self.go(Screen::Persona);
    }

    /// The doctor row: switch persona and open the Doctor screen. The caller
    /// clears the stale report/status and runs the doctor.
    pub fn open_doctor_for(&mut self, persona: &str) {
        self.persona_name = persona.to_string();
        self.go(Screen::Doctor);
    }

    /// The MCP row: the caller clears the previous persona's server rows and
    /// starts reading the registry.
    pub fn open_mcp(&mut self) {
        self.go(Screen::Mcp);
    }

    /// Open the in-app file editor on one identity file.
    pub fn open_editor(&mut self, path: impl Into<String>) {
        self.editor_path = Some(path.into());
        self.go(Screen::Editor);
    }

    /// The editor's `onBack`: clear the path, then pop a level.
    pub fn close_editor(&mut self) {
        self.editor_path = None;
        self.back();
    }

    pub fn editor_path(&self) -> Option<&str> {
        self.editor_path.as_deref()
    }

    /// The wizard's `onFinish` landing: a finished wizard is not a place to
    /// go back to (stack cleared); a verified brain lands in chat, anything
    /// else in Configure.
    pub fn wizard_finished(&mut self, persona: &str, landing_is_chat: bool) {
        self.persona_name = persona.to_string();
        self.nav.clear();
        self.screen = if landing_is_chat {
            Screen::Chat
        } else {
            Screen::Persona
        };
    }

    /// The Create Persona screen's `onCreate`: land in Configure with a
    /// cleared stack, the same landing as the wizard's non-chat exit.
    pub fn persona_created(&mut self, persona: &str) {
        self.persona_name = persona.to_string();
        self.nav.clear();
        self.screen = Screen::Persona;
    }

    /// An imported (or restored) persona: switch to it, clear the stack and
    /// land where the flow decided — chat only after the wizard's brain
    /// steps verified one.
    pub fn persona_imported(&mut self, persona: &str, landing_is_chat: bool) {
        self.persona_name = persona.to_string();
        self.nav.clear();
        self.screen = if landing_is_chat {
            Screen::Chat
        } else {
            Screen::Persona
        };
    }

    /// `changeBrain`'s landing: a verified brain earns chat, anything else
    /// leaves the screen where it is.
    pub fn change_brain_landing(&mut self, landing_is_chat: bool) {
        if landing_is_chat {
            self.screen = Screen::Chat;
        }
    }

    /// `chatArmed` — latched the first time chat is reached.
    pub fn chat_armed(&self) -> bool {
        self.chat_armed
    }

    /// The `useEffect([screen])` latch: reaching chat arms the session open.
    pub fn arm_chat_on_screen(&mut self) {
        if self.screen == Screen::Chat {
            self.chat_armed = true;
        }
    }

    /// The session the open effect is gated on: armed AND a persona named.
    pub fn should_open_session(&self) -> bool {
        self.chat_armed && !self.persona_name.is_empty()
    }

    /// The opened session's persona; None while no session is open.
    pub fn session_persona(&self) -> Option<&str> {
        self.session_persona.as_deref()
    }

    /// Record the session a successful open landed for.
    pub fn set_session(&mut self, persona: &str) {
        self.session_persona = Some(persona.to_string());
    }

    /// The effect's cleanup (screen switch away from chat unmounts, the
    /// effect closes what it opened).
    pub fn clear_session(&mut self) {
        self.session_persona = None;
    }

    /// A session that cannot open must SAY so and stay quittable: the notice
    /// the catch sets (`could not open <persona>: <message>`).
    pub fn session_open_failed(&mut self, persona: &str, message: &str) {
        self.notice = Some(format!("could not open {persona}: {message}"));
    }

    /// The `--prompt` seed: only the persona the launch named gets it — a
    /// user who reached settings before the session opened and switched
    /// phantom must not have it delivered to someone else.
    pub fn seed_prompt_for_session(&self) -> Option<&str> {
        let session = self.session_persona.as_deref()?;
        let start = self.start_persona.as_deref()?;
        if session == start {
            self.seed_prompt.as_deref()
        } else {
            None
        }
    }

    /// `onSeedSent`: the prompt is consumed, never sent twice.
    pub fn seed_sent(&mut self) {
        self.seed_prompt = None;
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub fn set_notice(&mut self, notice: impl Into<String>) {
        self.notice = Some(notice.into());
    }

    pub fn clear_notice(&mut self) {
        self.notice = None;
    }

    /// True while a line-mode prompt owns the terminal: no key acts on a
    /// screen the user cannot currently see.
    pub fn prompting(&self) -> bool {
        self.prompting
    }

    pub fn set_prompting(&mut self, on: bool) {
        self.prompting = on;
    }

    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    // --- Parked question screens -------------------------------------------

    /// Park a confirmation; the answer arrives on a later keystroke and
    /// `take_confirm` hands it back.
    pub fn park_confirm(&mut self, request: ConfirmRequest) {
        self.confirm = Some(request);
    }

    pub fn confirm(&self) -> Option<&ConfirmRequest> {
        self.confirm.as_ref()
    }

    /// The confirm screen answered: clear the slot and return the request.
    pub fn take_confirm(&mut self) -> Option<ConfirmRequest> {
        self.confirm.take()
    }

    /// Park a typed-value question, keyed by a fresh id.
    pub fn park_ask(&mut self, request: AskRequest) -> u64 {
        let seq = self.next_seq();
        self.ask = Some(Parked { request, seq });
        seq
    }

    pub fn ask(&self) -> Option<&Parked<AskRequest>> {
        self.ask.as_ref()
    }

    pub fn take_ask(&mut self) -> Option<Parked<AskRequest>> {
        self.ask.take()
    }

    /// Park a list question, keyed by a fresh id.
    pub fn park_choose(&mut self, request: ChooseRequest) -> u64 {
        let seq = self.next_seq();
        self.choose = Some(Parked { request, seq });
        seq
    }

    pub fn choose(&self) -> Option<&Parked<ChooseRequest>> {
        self.choose.as_ref()
    }

    pub fn take_choose(&mut self) -> Option<Parked<ChooseRequest>> {
        self.choose.take()
    }

    /// Park a searchable-list question, keyed by a fresh id.
    pub fn park_search(&mut self, request: SearchListRequest) -> u64 {
        let seq = self.next_seq();
        self.search_ask = Some(Parked { request, seq });
        seq
    }

    pub fn search_ask(&self) -> Option<&Parked<SearchListRequest>> {
        self.search_ask.as_ref()
    }

    pub fn take_search(&mut self) -> Option<Parked<SearchListRequest>> {
        self.search_ask.take()
    }

    /// Park the live brain-test screen.
    pub fn park_brain_test(&mut self, request: BrainTestRequest) {
        self.brain_test = Some(request);
    }

    pub fn brain_test(&self) -> Option<&BrainTestRequest> {
        self.brain_test.as_ref()
    }

    pub fn take_brain_test(&mut self) -> Option<BrainTestRequest> {
        self.brain_test.take()
    }

    /// Show the re-embed job for an embedding space.
    pub fn start_reembed(&mut self, space: impl Into<String>, state: ReembedState) {
        self.reembed = Some(Reembed {
            space: space.into(),
            state,
        });
    }

    /// A progress event for the job on screen.
    pub fn update_reembed(&mut self, state: ReembedState) {
        if let Some(job) = self.reembed.as_mut() {
            job.state = state;
        }
    }

    pub fn reembed(&self) -> Option<&Reembed> {
        self.reembed.as_ref()
    }

    pub fn clear_reembed(&mut self) {
        self.reembed = None;
    }

    // --- Precedence and the view -------------------------------------------

    /// Which overlay is on screen. A running job takes over the screen; the
    /// screen underneath keeps its state. The order is fixed by `App.tsx`'s
    /// early returns: confirm, ask, choose, searchable list, brain test,
    /// re-embed.
    pub fn overlay(&self) -> Option<Overlay> {
        if self.confirm.is_some() {
            return Some(Overlay::Confirm);
        }
        if let Some(parked) = &self.ask {
            return Some(Overlay::Ask { seq: parked.seq });
        }
        if let Some(parked) = &self.choose {
            return Some(Overlay::Choose { seq: parked.seq });
        }
        if let Some(parked) = &self.search_ask {
            return Some(Overlay::SearchList { seq: parked.seq });
        }
        if self.brain_test.is_some() {
            return Some(Overlay::BrainTest);
        }
        if self.reembed.is_some() {
            return Some(Overlay::Reembed);
        }
        None
    }

    /// What the app shows: an overlay if one is parked, otherwise the body
    /// of the screen switch (`body` in `App.tsx`).
    ///
    /// `persona_present` is whether the selected name resolved to a persona
    /// in the host snapshot — `persona` in `App.tsx`.
    pub fn view(&self, persona_present: bool) -> View {
        if let Some(overlay) = self.overlay() {
            return match overlay {
                Overlay::Confirm => View::Confirm,
                Overlay::Ask { seq } => View::Ask { seq },
                Overlay::Choose { seq } => View::Choose { seq },
                Overlay::SearchList { seq } => View::SearchList { seq },
                Overlay::BrainTest => View::BrainTest,
                Overlay::Reembed => View::Reembed,
            };
        }
        match self.screen {
            Screen::Wizard => return View::Screen(Screen::Wizard),
            Screen::NewPersona => return View::Screen(Screen::NewPersona),
            Screen::CreatePersona => return View::Screen(Screen::CreatePersona),
            Screen::Editor if self.editor_path.is_some() => return View::Screen(Screen::Editor),
            Screen::Chat => {
                return if self.session_persona.is_some() {
                    View::Screen(Screen::Chat)
                } else {
                    View::ChatOpening
                }
            }
            Screen::Dashboard => return View::Screen(Screen::Dashboard),
            _ => {}
        }
        if !persona_present {
            return View::NoPersona;
        }
        match self.screen {
            Screen::Persona => View::Screen(Screen::Persona),
            Screen::Keys => View::Screen(Screen::Keys),
            Screen::System => View::Screen(Screen::System),
            Screen::Doctor => View::Screen(Screen::Doctor),
            // The TS switch ends in the MCP screen's render: every remaining
            // reachable screen falls through to it.
            _ => View::Screen(Screen::Mcp),
        }
    }

    // --- Global key routing ------------------------------------------------

    /// `useInput`'s global handler, in the order `App.tsx` checks its rules:
    ///
    /// 1. while a line-mode prompt owns the terminal, nothing acts;
    /// 2. `^q` quits from anywhere — including while a question screen owns
    ///    the rest of the keyboard;
    /// 3. a parked confirm owns its keys;
    /// 4. a parked ask or choose owns theirs;
    /// 5. `^l` toggles the log pane from anywhere (from System it goes back);
    /// 6. a per-phantom screen with no persona to show has no screen
    ///    component of its own, so `esc` is the safety net that pops it;
    /// 7. chat before its session opened has no screen component either,
    ///    so `esc` / `^c` must still quit;
    /// 8. anything else goes to the screen.
    pub fn global_key(&mut self, key: InputKey<'_>, persona_present: bool) -> GlobalOutcome {
        if self.prompting {
            return GlobalOutcome::Handled;
        }
        if key.ctrl && key.ch == "q" {
            return GlobalOutcome::Quit;
        }
        if self.confirm.is_some() {
            return GlobalOutcome::Handled;
        }
        if self.ask.is_some() || self.choose.is_some() {
            return GlobalOutcome::Handled;
        }
        if key.ctrl && key.ch == "l" {
            if self.screen == Screen::System {
                self.back();
            } else {
                self.go(Screen::System);
            }
            return GlobalOutcome::Handled;
        }
        if key.escape
            && !persona_present
            && self.screen != Screen::Chat
            && self.screen != Screen::Wizard
            && self.screen != Screen::Dashboard
        {
            self.back();
            return GlobalOutcome::Handled;
        }
        if self.screen == Screen::Chat
            && self.session_persona.is_none()
            && ((key.ctrl && key.ch == "c") || key.escape)
        {
            return GlobalOutcome::Quit;
        }
        GlobalOutcome::PassThrough
    }
}

/// The footer of the opening frame: `^q` is the one way out while the
/// session is still starting.
const OPENING_FOOTER: [FooterKey; 1] = [FooterKey {
    icon: None,
    key: "ctrl+q",
    label: "Quit",
}];

/// Chat before its session has opened: the `starting` frame with
/// `opening <persona>…` in the body — never a bare Text, because a state
/// without a Frame is a state without a footer and without a key that leaves
/// it.
pub fn render_chat_opening(persona: &str, version: &str, cols: usize, rows: usize) -> Canvas {
    let mut canvas = Canvas::new(cols, rows);
    let spec = FrameSpec {
        title: &["phantombot", persona],
        status: Some("starting".to_string()),
        status_color: None,
        footer: &OPENING_FOOTER,
    };
    let body = draw_frame(&mut canvas, rows, &spec, version);
    canvas.put(body.left, body.top, &format!("opening {persona}…"));
    canvas
}

/// A per-phantom screen with no phantom to show: the warn line, and the
/// fallback notice slot the framed screens get from the frame.
pub fn render_no_persona(notice: Option<&str>, cols: usize, rows: usize) -> Canvas {
    let mut canvas = Canvas::new(cols, rows);
    canvas.put(0, 0, "no phantom selected");
    if let Some(notice) = notice {
        canvas.put(2, 1, notice);
    }
    canvas
}

/// Paint the notice into the frame's RESERVED slot — the row above the
/// footer bar, always drawn blank when empty — the way `Frame` consumes
/// `NoticeContext`.
///
/// The slot is exactly one row: embedded newlines collapse first (a
/// multiline notice must never spill into a second row and push the footer
/// out of the fixed chrome), then the width truncates.
pub fn paint_notice(canvas: &mut Canvas, rows: usize, notice: Option<&str>) {
    let root_rows = rows.saturating_sub(1).max(1);
    let y = root_rows.saturating_sub(2);
    let width = canvas.cols().saturating_sub(2);
    if let Some(text) = notice {
        let one_line = collapse_newlines(text);
        canvas.put_styled(1, y, &truncate(&one_line, width), warn_style());
    }
}

/// `notice.replace(/[\r\n\u2028\u2029]+/g, " ⏎ ")`.
fn collapse_newlines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_break = false;
    for ch in text.chars() {
        let is_break = matches!(ch, '\r' | '\n' | '\u{2028}' | '\u{2029}');
        if is_break {
            if !in_break {
                out.push_str(" ⏎ ");
            }
            in_break = true;
        } else {
            in_break = false;
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::ask::AskRequest;
    use crate::tui::choose::{ChooseOption, ChooseRequest};
    use crate::tui::confirm::Consequence;
    use crate::tui::reembed::ReembedState;
    use crate::tui::search_list::SearchListRequest;

    const VERSION: &str = "0.1.0-dev";

    fn opts_with_persona() -> RouterOptions {
        RouterOptions {
            start_persona: Some("robbie".to_string()),
            default_persona: "phantom".to_string(),
            ..Default::default()
        }
    }

    fn confirm_req(title: &str) -> ConfirmRequest {
        ConfirmRequest {
            title: title.to_string(),
            consequence: Consequence::default(),
            danger: false,
            confirm_name: None,
        }
    }

    fn choose_req(title: &str) -> ChooseRequest {
        ChooseRequest {
            title: title.to_string(),
            options: vec![ChooseOption {
                value: "a".to_string(),
                label: "A".to_string(),
                hint: None,
            }],
            initial: None,
            description: None,
        }
    }

    fn search_req(title: &str) -> SearchListRequest {
        SearchListRequest {
            title: title.to_string(),
            banner: None,
            description: None,
            options: vec![ChooseOption {
                value: "a".to_string(),
                label: "A".to_string(),
                hint: None,
            }],
            initial: None,
        }
    }

    fn reembed_state() -> ReembedState {
        ReembedState {
            done: 0,
            total: 0,
            path: String::new(),
            errors: 0,
            finished: false,
            error: None,
        }
    }

    // --- Opening state ------------------------------------------------------

    #[test]
    fn no_persona_opens_the_wizard() {
        let r = Router::new(RouterOptions::default());
        assert_eq!(r.screen(), Screen::Wizard);
        assert!(!r.chat_armed());
        assert_eq!(r.nav_depth(), 0);
    }

    #[test]
    fn a_persona_opens_chat_and_arms_it() {
        let r = Router::new(opts_with_persona());
        assert_eq!(r.screen(), Screen::Chat);
        assert_eq!(r.persona_name(), "robbie");
        assert!(r.chat_armed());
    }

    #[test]
    fn configure_start_screen_lands_on_the_persona_screen() {
        let r = Router::new(RouterOptions {
            start_screen: Some(StartScreen::Configure),
            ..opts_with_persona()
        });
        assert_eq!(r.screen(), Screen::Persona);
        assert_eq!(r.persona_name(), "robbie");
    }

    #[test]
    fn the_wizard_resume_point_beats_a_start_persona() {
        // A persona booting with a resume point is INCOMPLETE: chat would be
        // wired to a brain that does not exist.
        let r = Router::new(RouterOptions {
            wizard_start_at: Some(WizardStep::Tone),
            ..opts_with_persona()
        });
        assert_eq!(r.screen(), Screen::Wizard);
        assert!(!r.chat_armed());
    }

    #[test]
    fn without_a_start_persona_the_name_falls_back_to_the_default() {
        let r = Router::new(RouterOptions {
            default_persona: "phantom".to_string(),
            ..Default::default()
        });
        assert_eq!(r.persona_name(), "phantom");
    }

    #[test]
    fn the_opening_notice_and_seed_ride_the_router() {
        let r = Router::new(RouterOptions {
            start_notice: Some("your --prompt was not sent".to_string()),
            seed_prompt: Some("hello".to_string()),
            ..opts_with_persona()
        });
        assert_eq!(r.notice(), Some("your --prompt was not sent"));
        assert_eq!(r.seed_prompt, Some("hello".to_string()));
    }

    // --- Navigation ---------------------------------------------------------

    #[test]
    fn go_records_the_walk_and_back_replays_it() {
        let mut r = Router::new(opts_with_persona());
        r.go(Screen::Dashboard);
        r.go(Screen::Persona);
        assert_eq!(r.screen(), Screen::Persona);
        assert_eq!(r.nav_depth(), 2);
        r.back();
        assert_eq!(r.screen(), Screen::Dashboard);
        r.back();
        assert_eq!(r.screen(), Screen::Chat);
    }

    #[test]
    fn chat_is_the_floor() {
        let mut r = Router::new(opts_with_persona());
        assert!(!r.can_go_back());
        r.back();
        assert_eq!(r.screen(), Screen::Chat);
        r.go(Screen::Dashboard);
        r.back();
        assert_eq!(r.screen(), Screen::Chat);
    }

    #[test]
    fn stepping_to_the_same_screen_records_nothing() {
        let mut r = Router::new(opts_with_persona());
        r.go(Screen::Chat);
        assert_eq!(r.nav_depth(), 0);
        r.go(Screen::Dashboard);
        r.go(Screen::Dashboard);
        assert_eq!(r.nav_depth(), 1);
    }

    #[test]
    fn the_history_is_bounded_at_32() {
        let mut r = Router::new(opts_with_persona());
        // Walk chat -> dashboard -> persona -> dashboard ... 40 steps: the
        // oldest entry drops, so the stack never grows past NAV_MAX.
        for i in 0..40 {
            r.go(if i % 2 == 0 {
                Screen::Dashboard
            } else {
                Screen::Persona
            });
        }
        assert_eq!(r.nav_depth(), NAV_MAX);
        // Popping 32 times lands on the oldest kept entry (push #9 of 40,
        // a Persona step), never on chat.
        for _ in 0..NAV_MAX {
            r.back();
        }
        assert_eq!(r.screen(), Screen::Persona);
    }

    #[test]
    fn the_dashboard_chat_row_clears_the_stack() {
        let mut r = Router::new(opts_with_persona());
        r.go(Screen::Dashboard);
        r.go(Screen::Persona);
        r.open_chat_for("axel");
        assert_eq!(r.screen(), Screen::Chat);
        assert_eq!(r.persona_name(), "axel");
        assert_eq!(r.nav_depth(), 0);
        r.back();
        assert_eq!(r.screen(), Screen::Chat);
    }

    #[test]
    fn configure_and_doctor_switch_persona_then_push() {
        let mut r = Router::new(opts_with_persona());
        r.go(Screen::Dashboard);
        r.open_configure_for("axel");
        assert_eq!(r.screen(), Screen::Persona);
        assert_eq!(r.persona_name(), "axel");
        r.back();
        assert_eq!(r.screen(), Screen::Dashboard);
        r.open_doctor_for("robbie");
        assert_eq!(r.screen(), Screen::Doctor);
        assert_eq!(r.persona_name(), "robbie");
        r.back();
        assert_eq!(r.screen(), Screen::Dashboard);
    }

    #[test]
    fn wizard_finish_clears_the_stack_and_lands_by_brain_verdict() {
        let mut r = Router::new(opts_with_persona());
        r.go(Screen::Dashboard);
        r.wizard_finished("alice", true);
        assert_eq!(r.screen(), Screen::Chat);
        assert_eq!(r.persona_name(), "alice");
        assert_eq!(r.nav_depth(), 0);
        r.wizard_finished("alice", false);
        assert_eq!(r.screen(), Screen::Persona);
        assert_eq!(r.nav_depth(), 0);
    }

    #[test]
    fn create_and_import_land_in_configure_with_a_cleared_stack() {
        let mut r = Router::new(opts_with_persona());
        r.go(Screen::NewPersona);
        r.go(Screen::CreatePersona);
        r.persona_created("alice");
        assert_eq!(r.screen(), Screen::Persona);
        assert_eq!(r.persona_name(), "alice");
        assert_eq!(r.nav_depth(), 0);

        let mut r = Router::new(opts_with_persona());
        r.go(Screen::Wizard);
        r.persona_imported("bob", false);
        assert_eq!(r.screen(), Screen::Persona);
        assert_eq!(r.persona_name(), "bob");
        assert_eq!(r.nav_depth(), 0);
        r.persona_imported("bob", true);
        assert_eq!(r.screen(), Screen::Chat);
    }

    #[test]
    fn change_brain_only_moves_on_a_verified_chat_landing() {
        let mut r = Router::new(RouterOptions {
            start_screen: Some(StartScreen::Configure),
            ..opts_with_persona()
        });
        r.change_brain_landing(false);
        assert_eq!(r.screen(), Screen::Persona);
        r.change_brain_landing(true);
        assert_eq!(r.screen(), Screen::Chat);
    }

    #[test]
    fn the_editor_opens_on_its_path_and_closes_back() {
        let mut r = Router::new(opts_with_persona());
        r.go(Screen::Persona);
        r.open_editor("/home/x/personas/robbie/IDENTITY.md");
        assert_eq!(r.screen(), Screen::Editor);
        assert_eq!(r.editor_path(), Some("/home/x/personas/robbie/IDENTITY.md"));
        r.close_editor();
        assert_eq!(r.screen(), Screen::Persona);
        assert_eq!(r.editor_path(), None);
    }

    // --- Session latch, seed and open failure ------------------------------

    #[test]
    fn the_chat_arm_latch_survives_a_screen_switch() {
        // Armed once, never un-armed: a session that closed on ^s and
        // reopened on esc would re-read history and lose the thread.
        let mut r = Router::new(opts_with_persona());
        assert!(r.chat_armed());
        r.go(Screen::Dashboard);
        r.arm_chat_on_screen();
        assert!(r.chat_armed());
        // From the wizard, arriving at chat arms it.
        let mut r = Router::new(RouterOptions::default());
        assert!(!r.chat_armed());
        r.go(Screen::Chat);
        r.arm_chat_on_screen();
        assert!(r.chat_armed());
    }

    #[test]
    fn the_session_opens_only_armed_with_a_persona() {
        let mut r = Router::new(RouterOptions::default());
        assert!(!r.should_open_session());
        r.go(Screen::Chat);
        r.arm_chat_on_screen();
        r.set_persona("robbie");
        assert!(r.should_open_session());
    }

    #[test]
    fn the_launch_prompt_goes_only_to_the_launch_persona_and_once() {
        let mut r = Router::new(RouterOptions {
            seed_prompt: Some("hello".to_string()),
            ..opts_with_persona()
        });
        r.set_session("robbie");
        assert_eq!(r.seed_prompt_for_session(), Some("hello"));
        r.seed_sent();
        assert_eq!(r.seed_prompt_for_session(), None);

        // Switched phantom before the session opened: never delivered.
        let mut r = Router::new(RouterOptions {
            seed_prompt: Some("hello".to_string()),
            ..opts_with_persona()
        });
        r.set_session("axel");
        assert_eq!(r.seed_prompt_for_session(), None);
        // ... and the persona that was named still gets it if it opens.
        r.set_session("robbie");
        assert_eq!(r.seed_prompt_for_session(), Some("hello"));
    }

    #[test]
    fn a_session_that_cannot_open_says_so() {
        let mut r = Router::new(opts_with_persona());
        r.session_open_failed("robbie", "no harness");
        assert_eq!(r.notice(), Some("could not open robbie: no harness"));
    }

    // --- Parked question screens -------------------------------------------

    #[test]
    fn the_request_ids_start_at_one_and_increment_across_screens() {
        let mut r = Router::new(opts_with_persona());
        assert_eq!(r.park_ask(AskRequest::default()), 1);
        assert_eq!(r.park_choose(choose_req("pick one")), 2);
        assert_eq!(r.park_search(search_req("search")), 3);
        // A back-to-back question never reuses the previous screen's id, so
        // the overlay remounts instead of inheriting the old state.
        assert_eq!(r.take_ask().map(|p| p.seq), Some(1));
        assert_eq!(r.park_ask(AskRequest::default()), 4);
    }

    #[test]
    fn taking_a_parked_question_clears_its_slot() {
        let mut r = Router::new(opts_with_persona());
        r.park_confirm(confirm_req("Sure?"));
        assert_eq!(r.overlay(), Some(Overlay::Confirm));
        let req = r.take_confirm().expect("parked");
        assert_eq!(req.title, "Sure?");
        assert_eq!(r.overlay(), None);
        assert!(r.take_confirm().is_none());

        r.park_brain_test(BrainTestRequest::new("robbie", "pi"));
        assert_eq!(r.overlay(), Some(Overlay::BrainTest));
        assert!(r.take_brain_test().is_some());
        assert_eq!(r.overlay(), None);
    }

    #[test]
    fn overlay_precedence_follows_the_early_returns() {
        let mut r = Router::new(opts_with_persona());
        r.start_reembed("text-embedding-3-small", reembed_state());
        assert_eq!(r.overlay(), Some(Overlay::Reembed));
        r.park_brain_test(BrainTestRequest::new("robbie", "pi"));
        assert_eq!(r.overlay(), Some(Overlay::BrainTest));
        r.park_search(search_req("search"));
        assert_eq!(r.overlay(), Some(Overlay::SearchList { seq: 1 }));
        r.park_choose(choose_req("pick"));
        assert_eq!(r.overlay(), Some(Overlay::Choose { seq: 2 }));
        r.park_ask(AskRequest::default());
        assert_eq!(r.overlay(), Some(Overlay::Ask { seq: 3 }));
        r.park_confirm(confirm_req("Sure?"));
        assert_eq!(r.overlay(), Some(Overlay::Confirm));

        // Clearing the top peels to the next in the same order.
        r.take_confirm();
        assert_eq!(r.overlay(), Some(Overlay::Ask { seq: 3 }));
        r.take_ask();
        assert_eq!(r.overlay(), Some(Overlay::Choose { seq: 2 }));
        r.take_choose();
        assert_eq!(r.overlay(), Some(Overlay::SearchList { seq: 1 }));
        r.take_search();
        let _ = r.take_brain_test();
        assert_eq!(r.overlay(), Some(Overlay::Reembed));
        r.clear_reembed();
        assert_eq!(r.overlay(), None);
    }

    #[test]
    fn a_reembed_job_tracks_its_progress_events() {
        let mut r = Router::new(opts_with_persona());
        r.start_reembed("old-space", reembed_state());
        let mut next = reembed_state();
        next.done = 4;
        next.total = 10;
        r.update_reembed(next.clone());
        let job = r.reembed().expect("job");
        assert_eq!(job.space, "old-space");
        assert_eq!(job.state.done, 4);
        assert_eq!(job.state.total, 10);
    }

    // --- The view ----------------------------------------------------------

    #[test]
    fn chat_without_a_session_renders_the_opening_frame() {
        let mut r = Router::new(opts_with_persona());
        assert_eq!(r.view(true), View::ChatOpening);
        r.set_session("robbie");
        assert_eq!(r.view(true), View::Screen(Screen::Chat));
    }

    #[test]
    fn the_wizard_screens_render_without_any_persona() {
        let r = Router::new(RouterOptions::default());
        assert_eq!(r.view(false), View::Screen(Screen::Wizard));
        for screen in [Screen::NewPersona, Screen::CreatePersona] {
            let mut r = Router::new(RouterOptions::default());
            r.go(screen);
            assert_eq!(r.view(false), View::Screen(screen));
        }
    }

    #[test]
    fn a_per_phantom_screen_with_no_persona_is_the_placeholder() {
        let mut r = Router::new(opts_with_persona());
        for screen in [
            Screen::Persona,
            Screen::Keys,
            Screen::Doctor,
            Screen::Mcp,
            Screen::System,
        ] {
            r.go(screen);
            assert_eq!(r.view(false), View::NoPersona, "{screen:?}");
            assert_eq!(r.view(true), View::Screen(screen), "{screen:?}");
        }
    }

    #[test]
    fn the_editor_needs_a_path_and_falls_through_like_the_ts() {
        let mut r = Router::new(opts_with_persona());
        r.go(Screen::Editor);
        // No path: the TS editor branch does not match and the switch falls
        // through — persona present lands on the final MCP render.
        assert_eq!(r.view(true), View::Screen(Screen::Mcp));
        assert_eq!(r.view(false), View::NoPersona);
        r.open_editor("/tmp/IDENTITY.md");
        assert_eq!(r.view(false), View::Screen(Screen::Editor));
    }

    #[test]
    fn an_overlay_wins_over_whatever_screen_is_under_it() {
        let mut r = Router::new(opts_with_persona());
        r.go(Screen::Persona);
        r.park_confirm(confirm_req("Sure?"));
        assert_eq!(r.view(true), View::Confirm);
        r.take_confirm();
        assert_eq!(r.view(true), View::Screen(Screen::Persona));
    }

    // --- Global key routing -------------------------------------------------

    #[test]
    fn a_line_mode_prompt_swallows_every_key_including_quit() {
        let mut r = Router::new(opts_with_persona());
        r.set_prompting(true);
        assert_eq!(
            r.global_key(InputKey::ctrl("q"), true),
            GlobalOutcome::Handled
        );
        assert_eq!(r.screen(), Screen::Chat);
        r.set_prompting(false);
    }

    #[test]
    fn ctrl_q_quits_from_anywhere_including_over_a_question() {
        let mut r = Router::new(opts_with_persona());
        assert_eq!(r.global_key(InputKey::ctrl("q"), true), GlobalOutcome::Quit);
        r.park_confirm(confirm_req("Sure?"));
        assert_eq!(r.global_key(InputKey::ctrl("q"), true), GlobalOutcome::Quit);
    }

    #[test]
    fn a_parked_question_swallows_the_globals_behind_it() {
        let mut r = Router::new(opts_with_persona());
        r.go(Screen::Dashboard);
        r.park_confirm(confirm_req("Sure?"));
        // ^l must not toggle the log pane out from under a confirm.
        assert_eq!(
            r.global_key(InputKey::ctrl("l"), true),
            GlobalOutcome::Handled
        );
        assert_eq!(r.screen(), Screen::Dashboard);
        r.take_confirm();

        r.park_ask(AskRequest::default());
        assert_eq!(
            r.global_key(InputKey::ctrl("l"), true),
            GlobalOutcome::Handled
        );
        assert_eq!(r.screen(), Screen::Dashboard);
        r.take_ask();
        r.park_choose(choose_req("pick"));
        assert_eq!(
            r.global_key(InputKey::ctrl("l"), true),
            GlobalOutcome::Handled
        );
        r.take_choose();
        // A searchable list and the brain test are NOT in that early return:
        // the TS handler lets ^l through.
        r.park_search(search_req("search"));
        assert_eq!(
            r.global_key(InputKey::ctrl("l"), true),
            GlobalOutcome::Handled
        );
        assert_eq!(r.screen(), Screen::System);
    }

    #[test]
    fn ctrl_l_toggles_the_log_pane_from_anywhere() {
        let mut r = Router::new(opts_with_persona());
        assert_eq!(
            r.global_key(InputKey::ctrl("l"), true),
            GlobalOutcome::Handled
        );
        assert_eq!(r.screen(), Screen::System);
        assert_eq!(
            r.global_key(InputKey::ctrl("l"), true),
            GlobalOutcome::Handled
        );
        assert_eq!(r.screen(), Screen::Chat);
    }

    #[test]
    fn ctrl_l_from_system_goes_back_to_where_you_came_from() {
        let mut r = Router::new(opts_with_persona());
        r.go(Screen::Dashboard);
        r.go(Screen::Persona);
        r.go(Screen::System);
        r.global_key(InputKey::ctrl("l"), true);
        assert_eq!(r.screen(), Screen::Persona);
    }

    #[test]
    fn escape_pops_a_screen_with_no_persona_to_show() {
        let mut r = Router::new(opts_with_persona());
        r.go(Screen::Dashboard);
        r.go(Screen::Persona);
        assert_eq!(
            r.global_key(InputKey::escape(), false),
            GlobalOutcome::Handled
        );
        assert_eq!(r.screen(), Screen::Dashboard);
        // Dashboard, chat and the wizard own their own keyboard: the net
        // must not pop a second entry.
        assert_eq!(
            r.global_key(InputKey::escape(), false),
            GlobalOutcome::PassThrough
        );
        assert_eq!(r.screen(), Screen::Dashboard);
        // With a persona present the net stays out of it too.
        let mut r = Router::new(opts_with_persona());
        r.go(Screen::Persona);
        assert_eq!(
            r.global_key(InputKey::escape(), true),
            GlobalOutcome::PassThrough
        );
        assert_eq!(r.screen(), Screen::Persona);
    }

    #[test]
    fn a_sessionless_chat_can_still_quit_on_escape_or_ctrl_c() {
        let mut r = Router::new(opts_with_persona());
        assert_eq!(r.global_key(InputKey::escape(), true), GlobalOutcome::Quit);
        assert_eq!(r.global_key(InputKey::ctrl("c"), true), GlobalOutcome::Quit);
        // Once the session is open, the chat screen owns esc.
        r.set_session("robbie");
        assert_eq!(
            r.global_key(InputKey::escape(), true),
            GlobalOutcome::PassThrough
        );
        assert_eq!(
            r.global_key(InputKey::ctrl("c"), true),
            GlobalOutcome::PassThrough
        );
    }

    #[test]
    fn other_keys_pass_through_to_the_screen() {
        let mut r = Router::new(opts_with_persona());
        r.set_session("robbie");
        assert_eq!(
            r.global_key(InputKey::plain("a"), true),
            GlobalOutcome::PassThrough
        );
        assert_eq!(
            r.global_key(InputKey::ctrl("s"), true),
            GlobalOutcome::PassThrough
        );
    }

    // --- Shell renders ------------------------------------------------------

    #[test]
    fn the_opening_frame_says_starting_with_a_quit_footer() {
        let canvas = render_chat_opening("robbie", VERSION, 100, 40);
        let header = canvas.line(0);
        assert!(
            header.starts_with(&format!(" phantombot v{VERSION} ▸ robbie")),
            "header: {header:?}"
        );
        assert!(header.ends_with(" starting"), "header: {header:?}");
        assert_eq!(canvas.line(1), "");
        assert_eq!(canvas.line(2).trim_start(), "opening robbie…");
        // Footer on root_rows - 1 = the frame's last painted row.
        assert_eq!(canvas.line(38), " ctrl+q Quit");
        // One window row stays unpainted.
        assert_eq!(canvas.line(39), "");
    }

    #[test]
    fn the_no_persona_placeholder_is_the_warn_line_and_fallback_notice() {
        let canvas = render_no_persona(None, 60, 10);
        assert_eq!(canvas.line(0), "no phantom selected");
        assert_eq!(canvas.line(1), "");
        let canvas = render_no_persona(Some("no phantom selected here"), 60, 10);
        assert_eq!(canvas.line(1), "  no phantom selected here");
    }

    #[test]
    fn the_notice_paints_in_the_reserved_row_above_the_footer() {
        let mut canvas = Canvas::new(60, 10);
        paint_notice(&mut canvas, 10, Some("saved GITHUB_TOKEN"));
        // root_rows = 9 -> notice row = 7, footer row would be 8.
        assert_eq!(canvas.line(7), " saved GITHUB_TOKEN");
        assert_eq!(canvas.line(8), "");
        paint_notice(&mut canvas, 10, None);
        assert_eq!(canvas.line(7), " saved GITHUB_TOKEN");
    }

    #[test]
    fn a_multiline_notice_collapses_onto_the_one_reserved_row() {
        let mut canvas = Canvas::new(60, 10);
        paint_notice(&mut canvas, 10, Some("first line\nsecond line\r\nthird"));
        assert_eq!(canvas.line(7), " first line ⏎ second line ⏎ third");
        assert_eq!(canvas.line(8), "");
    }

    #[test]
    fn a_long_notice_truncates_at_the_body_width() {
        let mut canvas = Canvas::new(20, 6);
        paint_notice(&mut canvas, 6, Some("0123456789abcdefghijklmnop"));
        // content width = 20 - 2 = 18, drawn from column 1.
        assert_eq!(canvas.line(3), " 0123456789abcdefgh");
    }
}
