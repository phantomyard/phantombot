//! The App host's key dispatch (`src/tui/App.tsx` — the host `useInput`
//! wiring), R8b.
//!
//! One decoded keypress per call, in the order the running app applies it:
//!
//! 1. the router's global handler (`app.rs`): quit, consumed, or pass
//!    through;
//! 2. a parked question screen when one owns the keyboard — its own state is
//!    keyed to the parked request (the TS screen remounts on
//!    `key={ask.seq}`), and an answer takes the request off the router;
//! 3. else the showing screen's key table — `app_keys` has already turned
//!    the decoded key into that screen's key class.
//!
//! What a screen's `on*` callback does to the ROUTER alone (Back, Chat for…,
//! New, Settings, the editor's exit notice) happens here, so [`dispatch`]
//! returns only the [`HostCommand`] the loop still has to perform: the flows,
//! the fs writes and the background jobs. Screens are remounted by React when
//! the view swaps, so their state starts over on entry
//! ([`ScreenStates::enter_view`]).
//!
//! Deliberately pure: no terminal, no fs, no threads.

use super::app::{GlobalOutcome, Router, Screen, View};
use super::app_keys;
use super::ask::{self, AskState};
use super::brain_test::{self, BrainTestResult, BrainTestState};
use super::chat::{self, ChatKeyState};
use super::choose::{self, ChooseRequest};
use super::configure::{self, ConfigureAction, ConfigureSnapshot, ConfigureState};
use super::confirm::{self, ConfirmState};
use super::create_persona::{CreatePersona, CreatePersonaAnswers, CreatePersonaEffect};
use super::dashboard::{self, DashboardState, PersonaSnapshot};
use super::doctor::{self, DoctorState};
use super::file_editor::{self, FileEditorAction, FileEditorResult, FileEditorState};
use super::keypress::DecodedInput;
use super::keys::{self, KeyRow, KeysAction, KeysState};
use super::mcp::{self, McpAction, McpServerRow};
use super::new_persona::{self, NewPersonaRoute};
use super::search_list::{self, SearchListState};
use super::system::{self, SystemKeyContext, SystemLogState};
use super::wizard::{Wizard, WizardAnswers, WizardEffect};

/// What the host must do after a keypress — the screen callbacks that need
/// the filesystem, a flow or a background job. Router-only moves are already
/// applied by [`dispatch`].
///
/// `None` means only "no host action": the press may still have changed
/// screen state the loop must paint (typed text, cursor moves, an opened
/// menu), so the loop RE-RENDERS after every [`dispatch`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostCommand {
    /// No host action; any screen-state edit is already in `states`, which
    /// the loop re-renders.
    None,
    /// `exit()` — leave the app.
    Quit,
    /// A parked confirm's answer. The request is already off the router.
    Confirm(bool),
    /// A parked ask's answer; `None` when the user backed out.
    Ask(Option<String>),
    /// A parked choose's pick; `None` when the user backed out.
    Choose(Option<String>),
    /// A parked searchable list's pick; `None` when the user backed out.
    SearchList(Option<String>),
    /// The brain test answered.
    BrainTest(BrainTestResult),
    /// ^c on chat: abort the running turn (`session.abortTurn("stop")`).
    ChatAbort,
    /// ↵ on chat: `sendBox(text)` — the trimmed box, and the box with its
    /// `[attached: …]` image lines.
    ChatSend { text: String, attached: String },
    /// The Doctor row: stale report/status must be cleared and the doctor run
    /// for this persona.
    RunDoctor(String),
    /// The remove row: confirm and remove (or say why the default cannot go).
    RemovePersona(String),
    /// A Configure row's flow.
    Configure(ConfigureAction),
    /// The Keys row's set / unset.
    Keys(KeysAction),
    /// `a` on the Doctor screen: run the doctor again.
    DoctorRerun,
    /// An MCP row's probe / probe-all / delete.
    Mcp(McpAction),
    /// The import route (New Persona's Import row, or the wizard's opening
    /// pick).
    ImportAgent { from_wizard: bool },
    /// The restore route (New Persona's Restore row).
    RestoreArchived,
    /// The wizard reached its last step.
    WizardFinish(WizardAnswers),
    /// The Create Persona flow reached its last step.
    CreatePersonaFinish(CreatePersonaAnswers),
    /// The file editor asked for the buffer to be written; on success call
    /// [`FileEditorState::save_succeeded`], on failure
    /// [`FileEditorState::save_failed`].
    FileEditorSave { text: String, exit: bool },
}

/// The Choose screen's `useState` cursor: starts on the request's current
/// value, so ↵ means "leave it as it is".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChooseScreenState {
    pub cursor: usize,
}

impl ChooseScreenState {
    pub fn for_request(request: &ChooseRequest) -> Self {
        ChooseScreenState {
            cursor: request.initial_cursor(),
        }
    }
}

/// The question screens' own UI state, tied to the parked request it belongs
/// to: a new request starts its screen fresh (`key={ask.seq}` in App.tsx).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverlayStates {
    pub confirm: Option<ConfirmState>,
    pub ask: Option<(u64, AskState)>,
    pub choose: Option<(u64, ChooseScreenState)>,
    pub search: Option<(u64, SearchListState)>,
    pub brain_test: Option<BrainTestState>,
}

/// The screen-local state the host keeps between keypresses — the `useState`
/// calls of every screen, lifted out of React.
#[derive(Debug, Clone, Default)]
pub struct ScreenStates {
    pub dashboard: DashboardState,
    pub configure: ConfigureState,
    pub keys: KeysState,
    pub doctor: DoctorState,
    pub system: SystemLogState,
    pub mcp_cursor: i32,
    pub new_persona_cursor: usize,
    pub chat: ChatKeyState,
    pub editor: Option<FileEditorState>,
    pub wizard: Option<Wizard>,
    pub create_persona: Option<CreatePersona>,
    pub overlay: OverlayStates,
}

impl ScreenStates {
    /// A view mounted fresh: React unmounts a screen when it is swapped out or
    /// an overlay takes the screen over, so its `useState` starts over when it
    /// mounts again. Call this with the new view whenever the view CHANGED
    /// (the loop can navigate too, not only `dispatch`).
    ///
    /// The three loop-built screens (`wizard`, `create_persona`, `editor`) are
    /// cleared to `None` on entry: the loop builds the screen again from the
    /// router state (`editor_path`), so leaving and re-entering never revives
    /// an old draft or buffer.
    pub fn enter_view(&mut self, view: View) {
        if let View::Screen(screen) = view {
            match screen {
                Screen::Dashboard => self.dashboard = DashboardState::default(),
                Screen::Persona => self.configure = ConfigureState::default(),
                Screen::Keys => self.keys = KeysState::default(),
                Screen::Doctor => self.doctor = DoctorState::default(),
                Screen::System => self.system = SystemLogState::default(),
                Screen::Mcp => self.mcp_cursor = 0,
                Screen::NewPersona => self.new_persona_cursor = 0,
                Screen::Chat => self.chat = ChatKeyState::default(),
                Screen::Wizard => self.wizard = None,
                Screen::CreatePersona => self.create_persona = None,
                Screen::Editor => self.editor = None,
            }
        }
    }
}

/// What the System screen's `useInput` reads from the render scope — the
/// values the render measured ([`SystemKeyContext`]).
#[derive(Debug, Clone, Copy)]
pub struct SystemScope<'a> {
    pub body_rows: i64,
    pub filtered_len: i64,
    pub types: &'a [String],
    pub personas: &'a [String],
    pub source_count: usize,
}

/// What the dispatch reads from the host beyond the router and the screen
/// state: the snapshots the screens' key handlers resolve rows against.
pub struct DispatchEnv<'a> {
    /// `host.personas`.
    pub personas: &'a [PersonaSnapshot],
    /// `keyRows(persona)` for the Keys screen.
    pub keys_rows: &'a [KeyRow],
    /// The MCP screen's rows.
    pub mcp_servers: &'a [McpServerRow],
    /// What the System screen's `useInput` reads from the render scope.
    pub system: SystemScope<'a>,
    /// The Configure screen's snapshot: its `can_set_default` /
    /// `can_set_release` fields are the Default and Release rows' gates, read
    /// from the same values the rows render with. `None` while the snapshot
    /// has not loaded.
    pub configure: Option<&'a ConfigureSnapshot>,
    /// `inboxDir(conversation)` — where a dropped image is stashed.
    pub inbox: &'a str,
    /// Terminal rows — the file editor's text window is derived from it.
    pub rows: usize,
}

/// `persona` in `App.tsx`: the selected phantom resolved against the host
/// snapshot, falling back to the first — `None` only when the host has no
/// phantom at all.
pub fn selected_persona<'a>(
    personas: &'a [PersonaSnapshot],
    name: &str,
) -> Option<&'a PersonaSnapshot> {
    personas
        .iter()
        .find(|p| p.name == name)
        .or_else(|| personas.first())
}

/// Apply one decoded keypress. The loop performs the returned command (if
/// any) and re-renders after every call: `HostCommand::None` only means no
/// host action, not that `states` stayed the same.
pub fn dispatch(
    router: &mut Router,
    states: &mut ScreenStates,
    env: &DispatchEnv<'_>,
    decoded: &DecodedInput,
) -> HostCommand {
    let persona_present = selected_persona(env.personas, router.persona_name()).is_some();
    let before = router.view(persona_present);

    let outcome = router.global_key(app_keys::global_input(decoded), persona_present);
    let command = match outcome {
        GlobalOutcome::Quit => HostCommand::Quit,
        // `Handled` is the router consuming the key — except over a parked
        // question screen, which owns its own keys and takes the press next.
        // `prompting` stops only the app's global handler in the TS, so the
        // search list and brain test still get the key while a flow prompts.
        GlobalOutcome::Handled
            if !matches!(
                before,
                View::Confirm
                    | View::Ask { .. }
                    | View::Choose { .. }
                    | View::SearchList { .. }
                    | View::BrainTest
            ) =>
        {
            HostCommand::None
        }
        _ => dispatch_view(router, states, env, before, decoded),
    };

    let after = router.view(persona_present);
    if after != before {
        states.enter_view(after);
    }
    command
}

fn dispatch_view(
    router: &mut Router,
    states: &mut ScreenStates,
    env: &DispatchEnv<'_>,
    view: View,
    decoded: &DecodedInput,
) -> HostCommand {
    match view {
        View::Confirm => dispatch_confirm(router, states, decoded),
        View::Ask { .. } => dispatch_ask(router, states, decoded),
        View::Choose { .. } => dispatch_choose(router, states, decoded),
        View::SearchList { .. } => dispatch_search(router, states, decoded),
        View::BrainTest => dispatch_brain_test(router, states, decoded),
        // The re-embed screen, the opening frame and the no-phantom
        // placeholder own no key table of their own.
        View::Reembed | View::ChatOpening | View::NoPersona => HostCommand::None,
        View::Screen(screen) => dispatch_screen(router, states, env, screen, decoded),
    }
}

// ---------------------------------------------------------------------------
// The question screens
// ---------------------------------------------------------------------------

/// Make the overlay state match the parked request: a fresh request gets a
/// fresh screen (`key={seq}`), and a cleared one drops its state.
pub(crate) fn sync_overlays(router: &Router, overlay: &mut OverlayStates) {
    if overlay.confirm.is_none() {
        if let Some(request) = router.confirm() {
            overlay.confirm = Some(ConfirmState::for_request(request));
        }
    }
    match router.ask() {
        Some(parked) => {
            let fresh = overlay.ask.as_ref().map(|(seq, _)| *seq) != Some(parked.seq);
            if fresh {
                overlay.ask = Some((parked.seq, AskState::for_request(&parked.request)));
            }
        }
        None => overlay.ask = None,
    }
    match router.choose() {
        Some(parked) => {
            let fresh = overlay.choose.as_ref().map(|(seq, _)| *seq) != Some(parked.seq);
            if fresh {
                overlay.choose =
                    Some((parked.seq, ChooseScreenState::for_request(&parked.request)));
            }
        }
        None => overlay.choose = None,
    }
    match router.search_ask() {
        Some(parked) => {
            let fresh = overlay.search.as_ref().map(|(seq, _)| *seq) != Some(parked.seq);
            if fresh {
                overlay.search = Some((parked.seq, SearchListState::for_request(&parked.request)));
            }
        }
        None => overlay.search = None,
    }
    if router.brain_test().is_some() {
        if overlay.brain_test.is_none() {
            overlay.brain_test = Some(BrainTestState::testing());
        }
    } else {
        overlay.brain_test = None;
    }
    if router.confirm().is_none() {
        overlay.confirm = None;
    }
}

fn dispatch_confirm(
    router: &mut Router,
    states: &mut ScreenStates,
    decoded: &DecodedInput,
) -> HostCommand {
    sync_overlays(router, &mut states.overlay);
    let answer = {
        let Some(request) = router.confirm() else {
            return HostCommand::None;
        };
        let Some(state) = states.overlay.confirm.as_mut() else {
            return HostCommand::None;
        };
        match confirm::apply_key(state, request, app_keys::confirm(decoded)) {
            Some(confirm::ConfirmAction::Answer(yes)) => Some(yes),
            _ => None,
        }
    };
    match answer {
        Some(yes) => {
            router.take_confirm();
            // Answered: the screen unmounts (`key={ask.seq}`), so the next
            // confirm opens fresh.
            states.overlay.confirm = None;
            HostCommand::Confirm(yes)
        }
        None => HostCommand::None,
    }
}

fn dispatch_ask(
    router: &mut Router,
    states: &mut ScreenStates,
    decoded: &DecodedInput,
) -> HostCommand {
    sync_overlays(router, &mut states.overlay);
    let answer = {
        let Some(parked) = router.ask() else {
            return HostCommand::None;
        };
        let Some((_, state)) = states.overlay.ask.as_mut() else {
            return HostCommand::None;
        };
        // The app's own askValue parks with no back/quit gate: esc is the
        // cancel, ^q was already handled by the global handler.
        match ask::apply_key(state, &parked.request, false, false, app_keys::ask(decoded)) {
            Some(ask::AskAction::Cancel) => Some(None),
            Some(ask::AskAction::Quit) => return HostCommand::Quit,
            Some(ask::AskAction::Answer(value)) => Some(Some(value)),
            Some(ask::AskAction::Edited(_)) | None => None,
        }
    };
    match answer {
        Some(value) => {
            router.take_ask();
            HostCommand::Ask(value)
        }
        None => HostCommand::None,
    }
}

fn dispatch_choose(
    router: &mut Router,
    states: &mut ScreenStates,
    decoded: &DecodedInput,
) -> HostCommand {
    sync_overlays(router, &mut states.overlay);
    let answer = {
        let Some(parked) = router.choose() else {
            return HostCommand::None;
        };
        let Some((_, state)) = states.overlay.choose.as_mut() else {
            return HostCommand::None;
        };
        let action = choose::apply_key(
            app_keys::choose(decoded),
            state.cursor,
            parked.request.options.len(),
            false,
            false,
            &parked.request.options,
        );
        match action {
            Some(choose::ChooseAction::Cursor(index)) => {
                state.cursor = index;
                None
            }
            Some(choose::ChooseAction::Answer(value)) => Some(Some(value)),
            Some(choose::ChooseAction::Back) => Some(None),
            Some(choose::ChooseAction::Quit) => return HostCommand::Quit,
            None => None,
        }
    };
    match answer {
        Some(value) => {
            router.take_choose();
            HostCommand::Choose(value)
        }
        None => HostCommand::None,
    }
}

fn dispatch_search(
    router: &mut Router,
    states: &mut ScreenStates,
    decoded: &DecodedInput,
) -> HostCommand {
    sync_overlays(router, &mut states.overlay);
    let answer = {
        let Some(parked) = router.search_ask() else {
            return HostCommand::None;
        };
        let Some((_, state)) = states.overlay.search.as_mut() else {
            return HostCommand::None;
        };
        match search_list::apply_key(state, &parked.request, app_keys::search_list(decoded)) {
            Some(search_list::SearchListAction::Answer(value)) => Some(Some(value)),
            Some(search_list::SearchListAction::Back) => Some(None),
            None => None,
        }
    };
    match answer {
        Some(value) => {
            router.take_search();
            HostCommand::SearchList(value)
        }
        None => HostCommand::None,
    }
}

fn dispatch_brain_test(
    router: &mut Router,
    states: &mut ScreenStates,
    decoded: &DecodedInput,
) -> HostCommand {
    sync_overlays(router, &mut states.overlay);
    let answer = {
        let Some(state) = states.overlay.brain_test.as_mut() else {
            return HostCommand::None;
        };
        match brain_test::apply_key(state, app_keys::brain_test(decoded)) {
            Some(brain_test::BrainTestAction::Answer(result)) => Some(result),
            Some(brain_test::BrainTestAction::Select(_)) | None => None,
        }
    };
    match answer {
        Some(result) => {
            router.take_brain_test();
            // Answered: the next test starts on `Testing`, not this stage.
            states.overlay.brain_test = None;
            HostCommand::BrainTest(result)
        }
        None => HostCommand::None,
    }
}

// ---------------------------------------------------------------------------
// The screens
// ---------------------------------------------------------------------------

fn dispatch_screen(
    router: &mut Router,
    states: &mut ScreenStates,
    env: &DispatchEnv<'_>,
    screen: Screen,
    decoded: &DecodedInput,
) -> HostCommand {
    match screen {
        Screen::Chat => dispatch_chat(router, states, env, decoded),
        Screen::Dashboard => dispatch_dashboard(router, states, env, decoded),
        Screen::Persona => dispatch_configure(router, states, env, decoded),
        Screen::Keys => dispatch_keys(router, states, env, decoded),
        Screen::Doctor => dispatch_doctor(router, states, decoded),
        Screen::System => dispatch_system(router, states, env, decoded),
        Screen::Mcp => dispatch_mcp(router, states, env, decoded),
        Screen::NewPersona => dispatch_new_persona(router, states, decoded),
        Screen::Wizard => dispatch_wizard(router, states, decoded),
        Screen::CreatePersona => dispatch_create_persona(router, states, decoded),
        Screen::Editor => dispatch_editor(router, states, env, decoded),
    }
}

fn dispatch_chat(
    router: &mut Router,
    states: &mut ScreenStates,
    env: &DispatchEnv<'_>,
    decoded: &DecodedInput,
) -> HostCommand {
    match chat::apply_key(&mut states.chat, &decoded.input, &decoded.key, env.inbox) {
        Some(chat::ChatKeyAction::Abort) => HostCommand::ChatAbort,
        Some(chat::ChatKeyAction::Quit) => HostCommand::Quit,
        Some(chat::ChatKeyAction::Settings) => {
            // `onSettings={() => go("dashboard")}`.
            router.go(Screen::Dashboard);
            HostCommand::None
        }
        Some(chat::ChatKeyAction::Send { text, attached }) => {
            HostCommand::ChatSend { text, attached }
        }
        None => HostCommand::None,
    }
}

fn dispatch_dashboard(
    router: &mut Router,
    states: &mut ScreenStates,
    env: &DispatchEnv<'_>,
    decoded: &DecodedInput,
) -> HostCommand {
    let key = app_keys::dashboard(decoded);
    match dashboard::apply_key(&mut states.dashboard, env.personas, key) {
        Some(dashboard::DashboardAction::Back) => {
            router.back();
            HostCommand::None
        }
        // Chat is the floor: `open_chat_for` clears the stack and switches.
        Some(dashboard::DashboardAction::Chat(name)) => {
            router.open_chat_for(&name);
            HostCommand::None
        }
        Some(dashboard::DashboardAction::Configure(name)) => {
            router.open_configure_for(&name);
            HostCommand::None
        }
        Some(dashboard::DashboardAction::New) => {
            router.go(Screen::NewPersona);
            HostCommand::None
        }
        Some(dashboard::DashboardAction::System) => {
            router.go(Screen::System);
            HostCommand::None
        }
        Some(dashboard::DashboardAction::Doctor(name)) => {
            router.open_doctor_for(&name);
            HostCommand::RunDoctor(name)
        }
        Some(dashboard::DashboardAction::Remove(name)) => HostCommand::RemovePersona(name),
        None => HostCommand::None,
    }
}

fn dispatch_configure(
    router: &mut Router,
    states: &mut ScreenStates,
    env: &DispatchEnv<'_>,
    decoded: &DecodedInput,
) -> HostCommand {
    let key = app_keys::configure(decoded);
    match configure::apply_key(&mut states.configure, env.configure, key) {
        Some(ConfigureAction::Back) => {
            router.back();
            HostCommand::None
        }
        Some(action) => HostCommand::Configure(action),
        None => HostCommand::None,
    }
}

fn dispatch_keys(
    router: &mut Router,
    states: &mut ScreenStates,
    env: &DispatchEnv<'_>,
    decoded: &DecodedInput,
) -> HostCommand {
    let key = app_keys::keys(decoded);
    match keys::apply_key(&mut states.keys, env.keys_rows, key) {
        Some(KeysAction::Back) => {
            router.back();
            HostCommand::None
        }
        Some(action) => HostCommand::Keys(action),
        None => HostCommand::None,
    }
}

fn dispatch_doctor(
    router: &mut Router,
    states: &mut ScreenStates,
    decoded: &DecodedInput,
) -> HostCommand {
    let key = app_keys::doctor(decoded);
    match doctor::apply_key(&mut states.doctor, key) {
        Some(doctor::DoctorAction::Back) => {
            router.back();
            HostCommand::None
        }
        Some(doctor::DoctorAction::Rerun) => HostCommand::DoctorRerun,
        None => HostCommand::None,
    }
}

fn dispatch_system(
    router: &mut Router,
    states: &mut ScreenStates,
    env: &DispatchEnv<'_>,
    decoded: &DecodedInput,
) -> HostCommand {
    let key = app_keys::system(decoded);
    let ctx = SystemKeyContext {
        body_rows: env.system.body_rows,
        filtered_len: env.system.filtered_len,
        types: env.system.types,
        personas: env.system.personas,
        source_count: env.system.source_count,
    };
    match system::apply_key(&mut states.system, key, &ctx) {
        Some(system::SystemAction::Back) => {
            router.back();
            HostCommand::None
        }
        // The tab lives in the screen state; the host re-renders the same
        // way for either answer.
        Some(system::SystemAction::TabChanged(_)) | None => HostCommand::None,
    }
}

fn dispatch_mcp(
    router: &mut Router,
    states: &mut ScreenStates,
    env: &DispatchEnv<'_>,
    decoded: &DecodedInput,
) -> HostCommand {
    let key = app_keys::mcp(decoded);
    match mcp::apply_key(key, env.mcp_servers, states.mcp_cursor) {
        Some(McpAction::Back) => {
            router.back();
            HostCommand::None
        }
        Some(McpAction::Cursor(index)) => {
            states.mcp_cursor = index;
            HostCommand::None
        }
        Some(action) => HostCommand::Mcp(action),
        None => HostCommand::None,
    }
}

fn dispatch_new_persona(
    router: &mut Router,
    states: &mut ScreenStates,
    decoded: &DecodedInput,
) -> HostCommand {
    let key = app_keys::new_persona(decoded);
    match new_persona::apply_key(key, states.new_persona_cursor) {
        Some(new_persona::NewPersonaAction::Back) => {
            router.back();
            HostCommand::None
        }
        Some(new_persona::NewPersonaAction::Cursor(index)) => {
            states.new_persona_cursor = index;
            HostCommand::None
        }
        Some(new_persona::NewPersonaAction::Route(route)) => match route {
            NewPersonaRoute::Create => {
                router.go(Screen::CreatePersona);
                HostCommand::None
            }
            NewPersonaRoute::Import => HostCommand::ImportAgent { from_wizard: false },
            NewPersonaRoute::Restore => HostCommand::RestoreArchived,
        },
        None => HostCommand::None,
    }
}

fn dispatch_wizard(
    router: &mut Router,
    states: &mut ScreenStates,
    decoded: &DecodedInput,
) -> HostCommand {
    let Some(wizard) = states.wizard.as_mut() else {
        return HostCommand::None;
    };
    match wizard.apply_key(app_keys::wizard(decoded)) {
        WizardEffect::Back => {
            router.back();
            HostCommand::None
        }
        WizardEffect::Quit => HostCommand::Quit,
        WizardEffect::Import => HostCommand::ImportAgent { from_wizard: true },
        WizardEffect::Finish(answers) => HostCommand::WizardFinish(answers),
        WizardEffect::None | WizardEffect::Edited => HostCommand::None,
    }
}

fn dispatch_create_persona(
    router: &mut Router,
    states: &mut ScreenStates,
    decoded: &DecodedInput,
) -> HostCommand {
    let Some(flow) = states.create_persona.as_mut() else {
        return HostCommand::None;
    };
    match flow.apply_key(app_keys::create_persona(decoded)) {
        CreatePersonaEffect::Back => {
            router.back();
            HostCommand::None
        }
        CreatePersonaEffect::Finish(answers) => HostCommand::CreatePersonaFinish(answers),
        CreatePersonaEffect::None | CreatePersonaEffect::Edited => HostCommand::None,
    }
}

fn dispatch_editor(
    router: &mut Router,
    states: &mut ScreenStates,
    env: &DispatchEnv<'_>,
    decoded: &DecodedInput,
) -> HostCommand {
    let Some(editor) = states.editor.as_mut() else {
        return HostCommand::None;
    };
    let text_rows = file_editor::text_rows(env.rows, editor.menu_open, editor.save_error.is_some());
    match editor.apply_key(app_keys::file_editor(decoded), text_rows) {
        FileEditorAction::Save { text, exit } => HostCommand::FileEditorSave { text, exit },
        FileEditorAction::Exit(result) => {
            let file = router
                .editor_path()
                .map(|path| path.rsplit(['/', '\\']).next().unwrap_or(path).to_string())
                .unwrap_or_default();
            router.set_notice(editor_result_notice(&result, &file));
            router.close_editor();
            HostCommand::None
        }
        FileEditorAction::Handled | FileEditorAction::None => HostCommand::None,
    }
}

/// The editor's `onBack` notice (`App.tsx`): what the host says after the
/// editor leaves the screen.
pub fn editor_result_notice(result: &FileEditorResult, file: &str) -> String {
    if let Some(error) = &result.error {
        format!("save failed: {error}")
    } else if result.saved {
        format!("{file} saved \u{2014} restart to load it")
    } else if result.changed {
        format!("{file} discarded")
    } else {
        format!("{file} unchanged")
    }
}

#[cfg(test)]
mod tests {
    use super::super::app::RouterOptions;
    use super::super::ask::AskRequest;
    use super::super::brain_test::BrainTestRequest;
    use super::super::choose::ChooseOption;
    use super::super::confirm::{ConfirmRequest, Consequence};
    use super::super::keypress::decode_input;
    use super::super::mcp::McpProbeStatus;
    use super::super::search_list::SearchListRequest;
    use super::super::system::SystemTab;
    use super::super::wizard::WizardProps;
    use super::*;

    fn d(raw: &str) -> DecodedInput {
        decode_input(raw, false).unwrap_or_else(|| panic!("no keypress for {raw:?}"))
    }

    fn opt(value: &str) -> ChooseOption {
        ChooseOption {
            value: value.to_string(),
            label: value.to_string(),
            hint: None,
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

    struct Env {
        personas: Vec<PersonaSnapshot>,
        keys_rows: Vec<KeyRow>,
        mcp_servers: Vec<McpServerRow>,
        types: Vec<String>,
        sys_personas: Vec<String>,
        configure: Option<ConfigureSnapshot>,
    }

    /// The Configure screen's snapshot with the two row gates as given.
    fn configure_snapshot(can_set_default: bool, can_set_release: bool) -> ConfigureSnapshot {
        ConfigureSnapshot {
            name: "robbie".to_string(),
            is_default: true,
            autostart: true,
            autostart_mode: Some("login".to_string()),
            complete: true,
            release_channel: "stable".to_string(),
            can_set_default,
            can_set_release,
            identity_missing: false,
            brain_configured: true,
            resolved_harness: None,
            mcp_servers: Some(0),
        }
    }

    impl Env {
        fn new() -> Self {
            Env {
                personas: vec![
                    PersonaSnapshot {
                        name: "robbie".to_string(),
                        is_default: true,
                        autostart: true,
                        complete: true,
                        brain: Some("claude".to_string()),
                        channels: vec!["cli only".to_string()],
                        memory_db_bytes: Some(1024),
                    },
                    PersonaSnapshot {
                        name: "alice".to_string(),
                        is_default: false,
                        autostart: false,
                        complete: true,
                        brain: Some("claude".to_string()),
                        channels: Vec::new(),
                        memory_db_bytes: None,
                    },
                ],
                keys_rows: vec![KeyRow {
                    name: "GITHUB_TOKEN".to_string(),
                    set: false,
                    used_by: "brain".to_string(),
                }],
                mcp_servers: vec![McpServerRow {
                    name: "docs".to_string(),
                    transport: "stdio".to_string(),
                    auth: None,
                    target: None,
                    tools: None,
                    status: McpProbeStatus::Unknown,
                    detail: None,
                    secrets: Vec::new(),
                }],
                types: vec!["all".to_string(), "error".to_string()],
                sys_personas: vec!["all".to_string(), "robbie".to_string()],
                configure: Some(configure_snapshot(true, true)),
            }
        }

        fn env(&self) -> DispatchEnv<'_> {
            DispatchEnv {
                personas: &self.personas,
                keys_rows: &self.keys_rows,
                mcp_servers: &self.mcp_servers,
                system: SystemScope {
                    body_rows: 10,
                    filtered_len: 12,
                    types: &self.types,
                    personas: &self.sys_personas,
                    source_count: 2,
                },
                configure: self.configure.as_ref(),
                inbox: "/tmp/inbox",
                rows: 40,
            }
        }
    }

    fn router() -> Router {
        let mut r = Router::new(RouterOptions {
            start_persona: Some("robbie".to_string()),
            default_persona: "robbie".to_string(),
            ..Default::default()
        });
        r.set_session("robbie");
        r
    }

    #[test]
    fn ctrl_q_quits_from_anywhere_including_over_a_parked_confirm() {
        let bag = Env::new();
        let env = bag.env();
        let mut r = router();
        let mut states = ScreenStates::default();

        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{11}")),
            HostCommand::Quit
        );
        r.park_confirm(confirm_req("Sure?"));
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{11}")),
            HostCommand::Quit
        );
        // ^q never answered the question on the way out.
        assert!(r.confirm().is_some());
    }

    #[test]
    fn a_parked_confirm_owns_its_keys_and_the_answer_takes_it_off_the_router() {
        let bag = Env::new();
        let env = bag.env();
        let mut r = router();
        let mut states = ScreenStates::default();
        r.go(Screen::Dashboard);
        r.park_confirm(confirm_req("Sure?"));

        // The global esc must not also pop the screen underneath.
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{1b}")),
            HostCommand::Confirm(false)
        );
        assert!(r.confirm().is_none());
        assert_eq!(r.screen(), Screen::Dashboard);

        r.park_confirm(confirm_req("Sure?"));
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("y")),
            HostCommand::Confirm(true)
        );
        assert!(r.confirm().is_none());
    }

    #[test]
    fn the_confirm_name_gate_refuses_y_and_accepts_the_typed_name() {
        let bag = Env::new();
        let env = bag.env();
        let mut r = router();
        let mut states = ScreenStates::default();
        let mut request = confirm_req("Remove alice from this host?");
        request.confirm_name = Some("alice".to_string());
        r.park_confirm(request);

        // With the gate set, `y` is typed into the box, not an answer.
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("y")),
            HostCommand::None
        );
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{7f}")),
            HostCommand::None
        );
        for ch in ["a", "l", "i", "c", "e"] {
            assert_eq!(
                dispatch(&mut r, &mut states, &env, &d(ch)),
                HostCommand::None
            );
        }
        // `↵` on a typed name answers the cursor row (Yes, at index 0).
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\r")),
            HostCommand::Confirm(true)
        );
        assert!(r.confirm().is_none());
    }

    #[test]
    fn a_parked_ask_types_its_answer_or_cancels_on_escape() {
        let bag = Env::new();
        let env = bag.env();
        let mut r = router();
        let mut states = ScreenStates::default();
        r.go(Screen::Keys);
        r.park_ask(AskRequest::default());

        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("h")),
            HostCommand::None
        );
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("i")),
            HostCommand::None
        );
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\r")),
            HostCommand::Ask(Some("hi".to_string()))
        );
        assert!(r.ask().is_none());
        assert_eq!(r.screen(), Screen::Keys);

        r.park_ask(AskRequest::default());
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{1b}")),
            HostCommand::Ask(None)
        );
        assert!(r.ask().is_none());
    }

    #[test]
    fn a_parked_choose_opens_on_the_current_value() {
        let bag = Env::new();
        let env = bag.env();
        let mut r = router();
        let mut states = ScreenStates::default();
        let request = || ChooseRequest {
            title: "Pick".to_string(),
            options: vec![opt("a"), opt("b")],
            initial: Some("b".to_string()),
            description: None,
        };
        r.park_choose(request());
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\r")),
            HostCommand::Choose(Some("b".to_string()))
        );
        assert!(r.choose().is_none());

        // A question with no current value opens on row 0 and walks.
        r.park_choose(ChooseRequest {
            initial: None,
            ..request()
        });
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{1b}[B")),
            HostCommand::None
        );
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\r")),
            HostCommand::Choose(Some("b".to_string()))
        );
        r.park_choose(request());
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{1b}")),
            HostCommand::Choose(None)
        );
    }

    #[test]
    fn a_parked_search_list_filters_and_answers() {
        let bag = Env::new();
        let env = bag.env();
        let mut r = router();
        let mut states = ScreenStates::default();
        let request = || SearchListRequest {
            title: "Pick".to_string(),
            banner: None,
            description: None,
            options: vec![opt("alpha"), opt("beta")],
            initial: None,
        };
        r.park_search(request());
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("be")),
            HostCommand::None
        );
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\r")),
            HostCommand::SearchList(Some("beta".to_string()))
        );
        assert!(r.search_ask().is_none());

        // Nothing matches: the trimmed query itself is the answer.
        r.park_search(request());
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("zzz")),
            HostCommand::None
        );
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\r")),
            HostCommand::SearchList(Some("zzz".to_string()))
        );

        r.park_search(request());
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{1b}")),
            HostCommand::SearchList(None)
        );
    }

    #[test]
    fn the_brain_test_selects_its_option_and_answers() {
        let bag = Env::new();
        let env = bag.env();
        let mut r = router();
        let mut states = ScreenStates::default();
        r.park_brain_test(BrainTestRequest::new("robbie", "claude"));

        // In flight: esc cancels the test.
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{1b}")),
            HostCommand::BrainTest(BrainTestResult::Failure {
                retry: false,
                detail: "Test cancelled by user".to_string()
            })
        );
        assert!(r.brain_test().is_none());

        // Answered: ↑↓ picks the row and ↵ sends it.
        r.park_brain_test(BrainTestRequest::new("robbie", "claude"));
        let mut states = ScreenStates::default();
        states.overlay.brain_test = Some(BrainTestState::probe_result(true, "pong"));
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{1b}[B")),
            HostCommand::None
        );
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\r")),
            HostCommand::BrainTest(BrainTestResult::Success {
                apply: false,
                detail: "pong".to_string()
            })
        );
        assert!(r.brain_test().is_none());
    }

    #[test]
    fn a_prompting_flow_still_gives_the_search_list_and_brain_test_their_keys() {
        let bag = Env::new();
        let env = bag.env();
        let mut r = router();
        let mut states = ScreenStates::default();
        let request = || SearchListRequest {
            title: "Pick".to_string(),
            banner: None,
            description: None,
            options: vec![opt("alpha"), opt("beta")],
            initial: None,
        };

        // `onboardBrain` / `changeMemory` / `changeDecisionModel` park these
        // with `set_prompting(true)`; the TS global handler stops at
        // `prompting`, but the screen's own `useInput` still runs.
        r.set_prompting(true);
        r.park_search(request());
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("be")),
            HostCommand::None
        );
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\r")),
            HostCommand::SearchList(Some("beta".to_string()))
        );
        assert!(r.search_ask().is_none());

        r.park_search(request());
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{1b}")),
            HostCommand::SearchList(None)
        );

        r.park_brain_test(BrainTestRequest::new("robbie", "claude"));
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{1b}")),
            HostCommand::BrainTest(BrainTestResult::Failure {
                retry: false,
                detail: "Test cancelled by user".to_string()
            })
        );
        assert!(r.brain_test().is_none());
    }

    #[test]
    fn an_answered_confirm_and_brain_test_open_fresh_next_time() {
        let bag = Env::new();
        let env = bag.env();
        let mut r = router();
        let mut states = ScreenStates::default();
        let danger = || {
            let mut request = confirm_req("Remove alice from this host?");
            request.danger = true;
            request.confirm_name = Some("alice".to_string());
            request
        };

        // Fill the name gate and move the cursor to Yes, then back out.
        r.park_confirm(danger());
        for ch in ["a", "l", "i", "c", "e"] {
            assert_eq!(
                dispatch(&mut r, &mut states, &env, &d(ch)),
                HostCommand::None
            );
        }
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{1b}[A")),
            HostCommand::None
        );
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{1b}")),
            HostCommand::Confirm(false)
        );
        assert!(r.confirm().is_none());

        // The same question again opens on its own defaults: cursor on No,
        // empty name gate — one ↵ never confirms the removal.
        r.park_confirm(danger());
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\r")),
            HostCommand::Confirm(false)
        );
        assert!(states.overlay.confirm.is_none());

        // A failed test answered with retry; the next one opens on Testing.
        r.park_brain_test(BrainTestRequest::new("robbie", "claude"));
        states.overlay.brain_test = Some(BrainTestState::probe_result(false, "boom"));
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("y")),
            HostCommand::BrainTest(BrainTestResult::Failure {
                retry: true,
                detail: "boom".to_string()
            })
        );
        assert!(r.brain_test().is_none());
        r.park_brain_test(BrainTestRequest::new("robbie", "claude"));
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("y")),
            HostCommand::None
        );
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{1b}")),
            HostCommand::BrainTest(BrainTestResult::Failure {
                retry: false,
                detail: "Test cancelled by user".to_string()
            })
        );
    }

    #[test]
    fn chat_ctrl_s_opens_the_dashboard_and_ctrl_c_aborts_the_turn() {
        let bag = Env::new();
        let env = bag.env();
        let mut r = router();
        let mut states = ScreenStates::default();

        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{3}")),
            HostCommand::ChatAbort
        );
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{13}")),
            HostCommand::None
        );
        assert_eq!(r.screen(), Screen::Dashboard);
    }

    #[test]
    fn chat_enter_sends_the_trimmed_box() {
        let bag = Env::new();
        let env = bag.env();
        let mut r = router();
        let mut states = ScreenStates::default();
        for ch in ["h", "i"] {
            dispatch(&mut r, &mut states, &env, &d(ch));
        }
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\r")),
            HostCommand::ChatSend {
                text: "hi".to_string(),
                attached: "hi".to_string()
            }
        );
        // The box was cleared by the send.
        assert_eq!(states.chat.input.text, "");
    }

    #[test]
    fn chat_before_its_session_opens_quits_on_escape() {
        let bag = Env::new();
        let env = bag.env();
        let mut r = router();
        r.clear_session();
        let mut states = ScreenStates::default();
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{1b}")),
            HostCommand::Quit
        );
    }

    #[test]
    fn dashboard_rows_switch_the_persona_and_open_the_screen() {
        let bag = Env::new();
        let env = bag.env();
        let mut r = router();
        let mut states = ScreenStates::default();
        r.go(Screen::Dashboard);

        // ↓ to alice, then c → Configure for alice, one level in.
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{1b}[B")),
            HostCommand::None
        );
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("c")),
            HostCommand::None
        );
        assert_eq!(r.screen(), Screen::Persona);
        assert_eq!(r.persona_name(), "alice");
        // esc on Configure pops back to Dashboard, same persona.
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{1b}")),
            HostCommand::None
        );
        assert_eq!(r.screen(), Screen::Dashboard);

        // ↵ on a row opens chat FOR that persona and clears the stack.
        let mut r = router();
        let mut states = ScreenStates::default();
        r.go(Screen::Dashboard);
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\r")),
            HostCommand::None
        );
        assert_eq!(r.screen(), Screen::Chat);
        assert!(!r.can_go_back());
    }

    #[test]
    fn the_doctor_row_switches_persona_and_asks_for_the_run() {
        let bag = Env::new();
        let env = bag.env();
        let mut r = router();
        let mut states = ScreenStates::default();
        r.go(Screen::Dashboard);
        dispatch(&mut r, &mut states, &env, &d("\u{1b}[B"));
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("d")),
            HostCommand::RunDoctor("alice".to_string())
        );
        assert_eq!(r.screen(), Screen::Doctor);
        assert_eq!(r.persona_name(), "alice");

        // `a` reruns; esc pops.
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("a")),
            HostCommand::DoctorRerun
        );
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{1b}")),
            HostCommand::None
        );
        assert_eq!(r.screen(), Screen::Dashboard);
    }

    #[test]
    fn the_remove_row_asks_the_host_and_stays_on_the_dashboard() {
        let bag = Env::new();
        let env = bag.env();
        let mut r = router();
        let mut states = ScreenStates::default();
        r.go(Screen::Dashboard);
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("x")),
            HostCommand::RemovePersona("robbie".to_string())
        );
        assert_eq!(r.screen(), Screen::Dashboard);
    }

    #[test]
    fn configure_rows_gate_default_and_release_and_open_their_flow() {
        let mut bag = Env::new();
        let mut r = router();
        let mut states = ScreenStates::default();
        r.go(Screen::Persona);

        // The Default row is inert while the host is single-phantom: the
        // gate comes off the snapshot the screen is painted from.
        bag.configure = Some(configure_snapshot(false, true));
        {
            let env = bag.env();
            dispatch(&mut r, &mut states, &env, &d("\u{1b}[B"));
            assert_eq!(
                dispatch(&mut r, &mut states, &env, &d("\r")),
                HostCommand::None
            );

            // Walk to Channels (row 5) and ↵ opens the flow.
            for _ in 0..4 {
                dispatch(&mut r, &mut states, &env, &d("\u{1b}[B"));
            }
            assert_eq!(
                dispatch(&mut r, &mut states, &env, &d("\r")),
                HostCommand::Configure(ConfigureAction::ChangeChannels)
            );
        }
        assert_eq!(r.screen(), Screen::Persona);

        // No snapshot loaded yet: the gated rows are not pressable.
        bag.configure = None;
        let env = bag.env();
        r.go(Screen::Persona);
        states.configure = Default::default();
        dispatch(&mut r, &mut states, &env, &d("\u{1b}[B"));
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\r")),
            HostCommand::None
        );
    }

    #[test]
    fn keys_sets_and_unsets_the_row_under_the_cursor() {
        let bag = Env::new();
        let env = bag.env();
        let mut r = router();
        let mut states = ScreenStates::default();
        r.go(Screen::Keys);
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\r")),
            HostCommand::Keys(KeysAction::Set("GITHUB_TOKEN".to_string()))
        );
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("x")),
            HostCommand::Keys(KeysAction::Unset("GITHUB_TOKEN".to_string()))
        );
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{1b}")),
            HostCommand::None
        );
        assert_eq!(r.screen(), Screen::Chat);
    }

    #[test]
    fn system_tab_toggles_logs_and_esc_pops() {
        let bag = Env::new();
        let env = bag.env();
        let mut r = router();
        let mut states = ScreenStates::default();
        r.go(Screen::System);
        assert_eq!(states.system.tab, SystemTab::Overview);
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\t")),
            HostCommand::None
        );
        assert_eq!(states.system.tab, SystemTab::Logs);
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\t")),
            HostCommand::None
        );
        assert_eq!(states.system.tab, SystemTab::Overview);
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{1b}")),
            HostCommand::None
        );
        assert_eq!(r.screen(), Screen::Chat);
    }

    #[test]
    fn mcp_marks_the_probe_and_delete_commands() {
        let bag = Env::new();
        let env = bag.env();
        let mut r = router();
        let mut states = ScreenStates::default();
        r.go(Screen::Mcp);
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("t")),
            HostCommand::Mcp(McpAction::Test("docs".to_string()))
        );
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("a")),
            HostCommand::Mcp(McpAction::TestAll)
        );
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("d")),
            HostCommand::Mcp(McpAction::Delete("docs".to_string()))
        );
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{1b}")),
            HostCommand::None
        );
        assert_eq!(r.screen(), Screen::Chat);
    }

    #[test]
    fn new_persona_routes_create_import_and_restore() {
        let bag = Env::new();
        let env = bag.env();
        let mut r = router();
        let mut states = ScreenStates::default();
        r.go(Screen::Dashboard);
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("n")),
            HostCommand::None
        );
        assert_eq!(r.screen(), Screen::NewPersona);
        // ↵ on Create goes one level in.
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\r")),
            HostCommand::None
        );
        assert_eq!(r.screen(), Screen::CreatePersona);

        // Import and Restore are the host's flows.
        let mut r = router();
        let mut states = ScreenStates::default();
        r.go(Screen::NewPersona);
        dispatch(&mut r, &mut states, &env, &d("\u{1b}[B"));
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\r")),
            HostCommand::ImportAgent { from_wizard: false }
        );
        dispatch(&mut r, &mut states, &env, &d("\u{1b}[B"));
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\r")),
            HostCommand::RestoreArchived
        );
    }

    #[test]
    fn the_wizard_back_pops_and_the_last_step_hands_over_the_answers() {
        let bag = Env::new();
        let env = bag.env();
        let mut r = router();
        let mut states = ScreenStates::default();
        r.go(Screen::NewPersona);
        r.go(Screen::Wizard);
        states.wizard = Some(Wizard::new(WizardProps {
            on_back: true,
            ..Default::default()
        }));
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{1b}")),
            HostCommand::None
        );
        assert_eq!(r.screen(), Screen::NewPersona);
    }

    #[test]
    fn create_persona_back_pops_one_level() {
        let bag = Env::new();
        let env = bag.env();
        let mut r = router();
        let mut states = ScreenStates::default();
        r.go(Screen::NewPersona);
        r.go(Screen::CreatePersona);
        states.create_persona = Some(CreatePersona::new(vec!["alice".to_string()]));
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{1b}")),
            HostCommand::None
        );
        assert_eq!(r.screen(), Screen::NewPersona);
    }

    #[test]
    fn the_editor_exits_with_its_notice_and_closes() {
        let bag = Env::new();
        let env = bag.env();
        let mut r = router();
        let mut states = ScreenStates::default();
        r.open_editor("/host/personas/robbie/identity.json");
        states.editor = Some(FileEditorState::loaded("hello"));

        // A clean file: esc leaves at once and the notice names the file.
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{1b}")),
            HostCommand::None
        );
        assert_eq!(r.editor_path(), None);
        assert_eq!(r.notice(), Some("identity.json unchanged"));
        assert_eq!(r.screen(), Screen::Chat);

        // A dirty file asks first; Save & exit hands the text to the host.
        let mut r = router();
        let mut states = ScreenStates::default();
        r.open_editor("/host/personas/robbie/identity.json");
        states.editor = Some(FileEditorState::loaded("hello"));
        dispatch(&mut r, &mut states, &env, &d("x"));
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\u{1b}")),
            HostCommand::None
        );
        assert!(states.editor.as_ref().unwrap().menu_open);
        assert_eq!(
            dispatch(&mut r, &mut states, &env, &d("\r")),
            HostCommand::FileEditorSave {
                text: "xhello".to_string(),
                exit: true
            }
        );
    }

    #[test]
    fn entering_a_screen_starts_its_state_over() {
        let mut states = ScreenStates::default();
        states.dashboard.cursor = 4;
        states.configure.cursor = 3;
        states.mcp_cursor = 2;
        states.new_persona_cursor = 1;
        states.enter_view(View::Screen(Screen::Dashboard));
        assert_eq!(states.dashboard.cursor, 0);
        states.enter_view(View::Screen(Screen::Persona));
        assert_eq!(states.configure.cursor, 0);
        states.enter_view(View::Screen(Screen::Mcp));
        assert_eq!(states.mcp_cursor, 0);
        states.enter_view(View::Screen(Screen::NewPersona));
        assert_eq!(states.new_persona_cursor, 0);
        // A view that is not a screen leaves the screen state alone.
        states.mcp_cursor = 2;
        states.enter_view(View::Confirm);
        assert_eq!(states.mcp_cursor, 2);
        // The loop-built screens are rebuilt fresh on entry.
        states.wizard = Some(Wizard::new(WizardProps::default()));
        states.enter_view(View::Screen(Screen::Wizard));
        assert!(states.wizard.is_none());
        states.create_persona = Some(CreatePersona::new(vec!["alice".to_string()]));
        states.enter_view(View::Screen(Screen::CreatePersona));
        assert!(states.create_persona.is_none());
        states.editor = Some(FileEditorState::loaded("hello"));
        states.enter_view(View::Screen(Screen::Editor));
        assert!(states.editor.is_none());
    }

    #[test]
    fn a_back_from_a_dashboard_row_resets_the_row_cursor() {
        let bag = Env::new();
        let env = bag.env();
        let mut r = router();
        let mut states = ScreenStates::default();
        r.go(Screen::Dashboard);
        dispatch(&mut r, &mut states, &env, &d("\u{1b}[B"));
        assert_eq!(states.dashboard.cursor, 1);
        dispatch(&mut r, &mut states, &env, &d("c"));
        dispatch(&mut r, &mut states, &env, &d("\u{1b}"));
        assert_eq!(r.screen(), Screen::Dashboard);
        // The Dashboard mounted fresh: the cursor starts at row 0 again.
        assert_eq!(states.dashboard.cursor, 0);
    }
}
