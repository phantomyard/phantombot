//! The App host live loop (`src/tui/App.tsx` — the hooks around the screen
//! switch), R8b.
//!
//! The R8b app layer is a set of pure decision modules: the router
//! ([`super::app`]), the key dispatch ([`super::app_dispatch`]), the render
//! switch (`super::app_render`), the background effects
//! ([`super::app_effects`]). This module is the one that makes them BEAT: a
//! terminal app is an event loop, and the loop owns the mutable app state —
//! the router, the screens' [`ScreenStates`], the effects — and turns each
//! event into the [`Step`]s the driver performs.
//!
//! What the loop does that is NOT dispatch:
//!
//! 1. **Chunking.** A stdin read is not a keystroke: [`InputParser`] holds an
//!    incomplete escape sequence back and an event becomes one
//!    [`DecodedInput`](super::keypress::DecodedInput) each, in the order Ink's
//!    `useInput` delivers them. A lone `ESC` is flushed on the NEXT
//!    MACROTASK (Ink's `setImmediate`), which is why it is a timer here: due
//!    at once, and the driver fires timers before it reads input (step 2).
//! 2. **The drop-run settle window** (`Chat.tsx` #729): a run of typed text is
//!    judged as a dropped-image path list only once the input has been quiet
//!    for [`DROP_SETTLE_MS`]. Every plain-text chunk restarts the window, and
//!    a screen change drops it (`useEffect` cleanup). Like `Chat.tsx`'s
//!    `typeText`, which wraps `settleDropRun` in `setImmediate`, the settle is
//!    DEFERRED one loop turn: the tick that first sees the window due only
//!    arms it, so a chunk already waiting to be read joins the run instead of
//!    being split.
//! 3. **The UI clocks** (`Spinner.tsx`): the 80 ms spinner frame and the
//!    250 ms elapsed-seconds tick, ticking only while something is actually
//!    running (a chat turn, a brain-test probe) and on the screen showing it.
//! 4. **The chat viewport's ref writes.** `pageRef`/`promptWidthRef` are
//!    written during render and read by the key handler, and `view.offset` is
//!    written back after every render (the clamp that keeps PgDn moving from
//!    the row the user is looking at after Home pinned the scroll to
//!    `MAX_SAFE_INTEGER`). Both are [`Shell::after_render`].
//!
//! The driver owns the I/O — stdin, the terminal, the clock, the jobs — and
//! walks the loop in this order, every iteration:
//!
//! 1. `now = clock()`;
//! 2. `shell.tick(env, now, turn.busy_since)` — timers run BEFORE input, as
//!    Node runs its timers phase ahead of poll — and
//!    `session.runner_mut().flush_timers(now)` (the held tool steps); the
//!    drop-run settle is exempt by one tick (see 2 above), so the poll that
//!    follows still catches a chunk that landed on the deadline;
//! 3. if stdin has a chunk, `shell.feed(env, chunk, now, turn.busy_since)`;
//! 4. perform the returned [`Step`]s in order, then paint the frame from
//!    `super::app_render::render` and hand the metrics to
//!    [`Shell::after_render`];
//! 5. otherwise block on stdin until input or `shell.next_deadline()`.
//!
//! Deliberately pure: no terminal, no fs, no threads, no clock — `now_ms` is
//! passed in, so every rule is pinned by a test without a terminal.

use super::app::{Router, RouterOptions, Screen, View};
use super::app_dispatch::{self, DispatchEnv, HostCommand, ScreenStates};
use super::app_effects::{AppEffects, Job};
use super::brain_test::{self, BrainTestStage, BrainTestState};
use super::chat;
use super::create_persona::CreatePersona;
use super::image_drop::DROP_SETTLE_MS;
use super::keypress::{self, InputParser};
use super::question_queue::{self, ScreenQuestion};
use super::slash;
use super::wizard::{Wizard, WizardProps};

/// The spinner frame cadence (`SPINNER_INTERVAL_MS` in `Spinner.tsx`).
pub const SPINNER_INTERVAL_MS: u64 = 80;
/// The elapsed-seconds cadence (`useElapsedSeconds` in `Spinner.tsx`).
pub const ELAPSED_INTERVAL_MS: u64 = 250;

/// One thing the driver performs, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// A screen callback that needs the host: the flows, the fs writes and
    /// the background jobs (`HostCommand` in [`super::app_dispatch`]).
    Host(HostCommand),
    /// Repaint the frame. The loop paints after every event that may have
    /// changed what is on screen — whether or not a host command came out of
    /// it (typing, a cursor move, a timer that advanced a clock).
    Render,
    /// Leave the loop (`^q`, or a `Quit` answer on a question screen).
    Quit,
}

/// What a chat Send (or the `--prompt` seed) becomes: a command-shaped line
/// goes to the slash dispatcher, anything else to a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Send {
    /// `runCommand(text)` — phantombot itself answers (the session's
    /// `command`), never the model.
    Command(String),
    /// `submit(text)` — a turn, with the box's `[attached: …]` lines.
    Prompt(String),
}

/// `commandName(text) !== undefined` in `Chat.tsx`'s `sendBox`: a
/// command-shaped line is answered here, anything else (including a path or
/// a regex — see [`super::slash::command_name`]) reaches the phantom.
pub fn route_send(text: &str, attached: String) -> Send {
    match slash::command_name(text) {
        Some(_) => Send::Command(text.to_string()),
        None => Send::Prompt(attached),
    }
}

/// What a render produced, handed back into the key state before the next
/// key: `pageRef`/`promptWidthRef` are written DURING render in the TS, and
/// `view.offset` is written back after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderSync {
    /// `pageRef` — the transcript rows the frame drew.
    pub page: i64,
    /// `promptWidthRef` — the width the prompt box wrapped to.
    pub prompt_width: usize,
    /// `view.offset` — the transcript window's clamped offset, when the chat
    /// screen is what was painted.
    pub chat_offset: Option<i64>,
}

/// The App's live state: the router, the screens' own state, the background
/// effects, and the timers the loop keeps.
#[derive(Debug)]
pub struct Shell {
    pub router: Router,
    pub states: ScreenStates,
    pub effects: AppEffects,
    /// The MCP screen's loaded rows (`mcpServers` state in `App.tsx`):
    /// `None` until the registry was read, the registry read on opening
    /// Configure → MCP (`mcp_row::load_mcp_servers`), each probe's verdict
    /// patched in by name and a deleted server's row dropped. The scene
    /// copies it on every sync.
    pub mcp_servers: Option<Vec<super::mcp::McpServerRow>>,
    parser: InputParser,
    /// When the pending escape sequence is flushed (Ink's next macrotask:
    /// due the moment it was scheduled).
    escape_at: Option<u64>,
    /// When the open drop run's quiet window ends.
    drop_settle_at: Option<u64>,
    /// A due settle already saw one tick: the next one judges the run
    /// (`setImmediate` in `Chat.tsx`'s `typeText`).
    drop_settle_deferred: bool,
    /// The run's text as of the last check, so a new chunk restarts the
    /// quiet window and an unchanged run keeps it.
    drop_run_text: Option<String>,
    /// The next spinner frame / elapsed-seconds tick.
    spinner_at: Option<u64>,
    elapsed_at: Option<u64>,
    spinner_tick: usize,
    /// The last `busy_since` / session the viewport was synced to: a new
    /// turn or a switched session snaps the chat back to the live end.
    last_turn_since: Option<u64>,
    last_session: Option<String>,
}

impl Shell {
    /// The loop starts where the router starts (`Router::new(opts)`).
    pub fn new(options: RouterOptions) -> Self {
        Shell {
            router: Router::new(options),
            states: ScreenStates::default(),
            effects: AppEffects::new(),
            mcp_servers: None,
            parser: InputParser::new(),
            escape_at: None,
            drop_settle_at: None,
            drop_settle_deferred: false,
            drop_run_text: None,
            spinner_at: None,
            elapsed_at: None,
            spinner_tick: 0,
            last_turn_since: None,
            last_session: None,
        }
    }

    /// `setEditorPath(path); go("editor")` — mount the Editor screen on
    /// `path` and read the file now ([`super::file_editor::FileEditorState::open`]):
    /// the screen's `useState` starts over when it mounts
    /// ([`ScreenStates::enter_view`]), so the buffer is always built from the
    /// file as it is on disk, never from a previous file's draft.
    pub fn open_editor(&mut self, path: &str) {
        self.router.open_editor(path);
        self.states.enter_view(self.router.view(true));
        self.states.editor = Some(super::file_editor::FileEditorState::open(path));
    }

    /// Park one question a flow asked on the app (`question_queue`'s worker
    /// thread end): the screen the question owns (`askConfirmValue`,
    /// `askValue`, `askChoice`, `askSearch`, `askBrainTest`), the brain
    /// test's probe outcome, or the notice bar.
    ///
    /// Returns whether what is on screen may have changed. An outcome for a
    /// test that is no longer parked (the user pressed `esc` during the
    /// probe) is ignored: there is no screen left to draw it on.
    pub fn park_question(&mut self, question: ScreenQuestion) -> bool {
        match question {
            ScreenQuestion::Confirm(request) => {
                self.router.park_confirm(request);
                true
            }
            ScreenQuestion::Value(request) => {
                self.router.park_ask(request);
                true
            }
            ScreenQuestion::Choice(request) => {
                self.router.park_choose(request);
                true
            }
            ScreenQuestion::Search(request) => {
                self.router.park_search(request);
                true
            }
            ScreenQuestion::BrainTest(request) => {
                self.router.park_brain_test(request);
                true
            }
            ScreenQuestion::BrainTestProbed(answer) => {
                if self.router.brain_test().is_none() {
                    return false;
                }
                // Drawn on the parked screen: the state is written here
                // rather than waiting for `sync_overlays`, which arms it as
                // `Testing` only when nothing is there yet.
                self.states.overlay.brain_test =
                    Some(BrainTestState::probe_result(answer.ok, &answer.detail));
                true
            }
            ScreenQuestion::Note { title, body } => {
                self.router
                    .set_notice(question_queue::notice_text(&title, &body));
                true
            }
            // The re-embed panel: `setReembed({ space, state })` before the
            // write. Like the React setter, opening replaces any panel parked
            // before it.
            ScreenQuestion::ReembedOpened { space, state } => {
                self.router.start_reembed(space, state);
                true
            }
            // `setReembed(prev => ...)`: the open job's counts advance; a
            // panel already closed stays closed (`update_reembed` is a no-op).
            ScreenQuestion::ReembedProgress(state) => {
                self.router.update_reembed(state);
                true
            }
            // `setReembed(undefined)` after the write returned.
            ScreenQuestion::ReembedClosed => {
                self.router.clear_reembed();
                true
            }
            // The identity picker's pick: `setEditorPath(choice); go("editor")`.
            // The editor's `useState` starts over when the screen mounts.
            ScreenQuestion::OpenEditor(path) => {
                self.open_editor(&path);
                true
            }
            // The MCP row's delete went through: the row leaves the screen's
            // list (`setMcpServers(rows => rows?.filter(r => r.name !== name))`).
            ScreenQuestion::McpRowRemoved(name) => {
                if let Some(rows) = self.mcp_servers.as_mut() {
                    rows.retain(|row| row.name != name);
                }
                true
            }
            // The flow returned: land its result notice, end the prompting
            // latch and refresh the snapshot — the TS handler's
            // `finally { setPrompting(false); await refresh(); }`.
            //
            // A flow that ended leaves NO question screen behind: the
            // screens belong to the flow that asked them, and a flow that
            // died on its probe (or was dismissed mid-question) must not
            // leave its screen parked over the app — a brain test whose
            // probe panicked would otherwise sit on `Testing` forever, with
            // esc going to a screen whose flow is gone.
            //
            // An EMPTY notice lands nothing: a row that was dismissed before
            // it changed anything (Keys → Set cancelled at the prompt) never
            // called `setNotice`, so the bar keeps what it showed.
            ScreenQuestion::FlowDone(notice) => {
                let _ = self.router.take_confirm();
                let _ = self.router.take_ask();
                let _ = self.router.take_choose();
                let _ = self.router.take_search();
                let _ = self.router.take_brain_test();
                // A job panel opened by the flow closes with it: the write
                // either returned and closed it itself (`ReembedClosed`) or
                // the flow died mid-write, and a panel with no job behind it
                // must not stay up.
                self.router.clear_reembed();
                // The screens' own state goes with their requests: a parked
                // confirm's cursor and typed name-gate must not carry into
                // the next flow's confirm (`sync_overlays` only builds a
                // confirm state when none is there), and the seq-keyed
                // screens must not linger either.
                self.states.overlay.confirm = None;
                self.states.overlay.ask = None;
                self.states.overlay.choose = None;
                self.states.overlay.search = None;
                self.states.overlay.brain_test = None;
                if !notice.is_empty() {
                    self.router.set_notice(&notice);
                }
                self.router.set_prompting(false);
                self.effects.refresh();
                true
            }
            // The created persona lands in Configure: `setPersonaName(name);
            // nav = []; setScreen("persona")` — the screen mounts fresh.
            ScreenQuestion::CreatedPersona(persona) => {
                self.router.persona_created(&persona);
                self.states.enter_view(self.router.view(true));
                true
            }
            // The Brain setup returned: chat is earned by a verified brain —
            // the wizard (and the import from it) lands there or in Configure,
            // Configure's own Brain row only moves on a verified brain.
            ScreenQuestion::BrainLanded {
                landing,
                landing_is_chat,
            } => {
                match landing {
                    question_queue::BrainLanding::Wizard { persona } => {
                        self.router.wizard_finished(&persona, landing_is_chat)
                    }
                    question_queue::BrainLanding::Imported { persona } => {
                        self.router.persona_imported(&persona, landing_is_chat)
                    }
                    question_queue::BrainLanding::Configure => {
                        self.router.change_brain_landing(landing_is_chat)
                    }
                }
                self.states.enter_view(self.router.view(true));
                true
            }
        }
    }

    /// Feed one raw stdin chunk: every input event it produced is dispatched
    /// in order, and the loop answers with the steps the driver performs.
    ///
    /// `turn_since` is the session's `TurnState::busy_since` (`None` while
    /// no turn is running) — the clock the spinner and the viewport reset
    /// read.
    pub fn feed(
        &mut self,
        env: &DispatchEnv<'_>,
        chunk: &str,
        now_ms: u64,
        turn_since: Option<u64>,
    ) -> Vec<Step> {
        let events = self.parser.push(chunk);
        let mut steps = Vec::new();
        let mut applied = false;
        for event in &events {
            applied |= self.apply_event(env, event, &mut steps);
            if matches!(steps.last(), Some(Step::Quit)) {
                return steps;
            }
        }
        if applied {
            push_render(&mut steps);
        }
        // Ink flushes a pending escape on the next macrotask: due at once,
        // but only once whatever input is already waiting has been read.
        self.escape_at = self.parser.has_pending_escape().then_some(now_ms);
        self.sync_state(env, now_ms, turn_since, &mut steps);
        steps
    }

    /// Fire every timer that is due at `now_ms`. Called BEFORE input (the
    /// timers phase runs ahead of poll), and again whenever the driver wakes
    /// on `next_deadline`.
    pub fn tick(
        &mut self,
        env: &DispatchEnv<'_>,
        now_ms: u64,
        turn_since: Option<u64>,
    ) -> Vec<Step> {
        let mut steps = Vec::new();

        // 1. Ink's pending escape flush: a lone ESC becomes the escape key.
        if self.escape_at.is_some_and(|at| at <= now_ms) {
            self.escape_at = None;
            if let Some(event) = self.parser.flush_pending_escape() {
                if self.apply_event(env, &event, &mut steps)
                    && !matches!(steps.last(), Some(Step::Quit))
                {
                    push_render(&mut steps);
                }
            }
        }

        // 2. `DROP_SETTLE_MS` of quiet: judge the typed run as a dropped
        //    image path list (`settleDropRun` in `Chat.tsx`). The settle is
        //    wrapped in `setImmediate` there, so the tick that first sees the
        //    window due only arms it — the next tick judges, and a chunk fed
        //    in between restarted the window already.
        if self.drop_settle_at.is_some_and(|at| at <= now_ms) {
            if !self.drop_settle_deferred {
                self.drop_settle_deferred = true;
            } else {
                self.drop_settle_at = None;
                self.drop_settle_deferred = false;
                if chat::settle_drop_run(&mut self.states.chat, env.inbox) {
                    push_render(&mut steps);
                }
                self.drop_run_text = None;
            }
        }

        // 3. The spinner frame (80 ms) and the elapsed-seconds tick (250 ms).
        if self.spinner_at.is_some_and(|at| at <= now_ms) {
            self.spinner_tick += 1;
            self.spinner_at = Some(now_ms + SPINNER_INTERVAL_MS);
            push_render(&mut steps);
        }
        if self.elapsed_at.is_some_and(|at| at <= now_ms) {
            self.elapsed_at = Some(now_ms + ELAPSED_INTERVAL_MS);
            push_render(&mut steps);
        }

        self.sync_state(env, now_ms, turn_since, &mut steps);
        steps
    }

    /// Re-read what the host knows without any input — call it after a job
    /// result, a session open, or a turn starting/ending, so the clocks arm
    /// (or stop) and a new turn snaps the viewport back.
    pub fn sync(
        &mut self,
        env: &DispatchEnv<'_>,
        now_ms: u64,
        turn_since: Option<u64>,
    ) -> Vec<Step> {
        let mut steps = Vec::new();
        self.sync_state(env, now_ms, turn_since, &mut steps);
        steps
    }

    /// The earliest moment the loop has something to do of its own. The
    /// driver blocks on stdin until either input arrives or this passes.
    pub fn next_deadline(&self) -> Option<u64> {
        [
            self.escape_at,
            self.drop_settle_at,
            self.spinner_at,
            self.elapsed_at,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// The spinner glyph for the frame just painted (`useSpinnerFrame`).
    pub fn spinner_frame(&self) -> &'static str {
        brain_test::spinner_frame(self.spinner_tick)
    }

    /// Write a render's ref values back into the key state, before the next
    /// key: `pageRef`/`promptWidthRef` on every render, and `view.offset` when
    /// it is not what `scroll` holds — the clamp that a following PgDn
    /// depends on. Returns a `Render` step when the offset moved, as
    /// `setScroll` re-renders in React.
    pub fn after_render(&mut self, sync: RenderSync) -> Vec<Step> {
        self.states.chat.page = sync.page;
        self.states.chat.prompt_width = sync.prompt_width;
        if let Some(offset) = sync.chat_offset {
            if offset != self.states.chat.scroll {
                self.states.chat.scroll = offset;
                return vec![Step::Render];
            }
        }
        Vec::new()
    }

    /// `runCommand`'s first line: a command snaps the viewport back to the
    /// live end before its answer lands.
    pub fn command_started(&mut self) -> Vec<Step> {
        if self.states.chat.scroll == 0 {
            return Vec::new();
        }
        self.states.chat.scroll = 0;
        self.states.chat.goal = None;
        vec![Step::Render]
    }

    /// The screens the loop itself builds (`App.tsx`'s render branches): the
    /// wizard and the Create Persona flow are mounted when the router lands on
    /// them, the way React mounts the component with its props. `enter_view`
    /// clears them to `None` on every entry, so each landing starts fresh;
    /// this puts the screen back before the first frame and before any key
    /// reaches it. Idempotent: a screen already built is left alone.
    pub fn ensure_screens(&mut self, env: &DispatchEnv<'_>) {
        let names = |env: &DispatchEnv<'_>| -> Vec<String> {
            env.personas.iter().map(|p| p.name.clone()).collect()
        };
        match self.router.screen() {
            Screen::Wizard if self.states.wizard.is_none() => {
                let can_go_back = self.router.can_go_back();
                self.states.wizard = Some(Wizard::new(WizardProps {
                    start_at_identity: self.router.wizard_resume_identity(),
                    // `initial={{ name: props.startPersona ?? "" }}`: a fresh
                    // install starts empty (the router's persona name falls
                    // back to the default phantom); a resumed persona gets its
                    // own name.
                    initial_name: self.router.start_persona().map(str::to_string),
                    existing_names: names(env),
                    // `onBack={nav.length > 0 ? back : undefined}` and
                    // `onQuit={nav.length > 0 ? undefined : exit}`: with no
                    // screen behind the wizard, quit is the way out.
                    on_back: can_go_back,
                    on_quit: !can_go_back,
                    // `onImport={() => void importOpenClawAgent(true)}`: the
                    // wizard's Create / Import pick is always wired.
                    on_import: true,
                }));
            }
            Screen::CreatePersona if self.states.create_persona.is_none() => {
                self.states.create_persona = Some(CreatePersona::new(names(env)));
            }
            _ => {}
        }
    }

    /// `effects.sync(...)`: the background jobs whose dependencies moved.
    /// The driver starts them; unchanged inputs return no jobs.
    ///
    /// `useEffect([screen])` comes first: landing on chat (from the wizard, a
    /// brain landing, anywhere) arms the session-open latch before the effects
    /// are read, so the open job is issued on the same pass.
    pub fn sync_effects(&mut self) -> Vec<Job> {
        self.router.arm_chat_on_screen();
        let screen = self.router.screen();
        let persona = self.router.persona_name().to_string();
        let chat_armed = self.router.should_open_session();
        self.effects.sync(screen, &persona, chat_armed)
    }

    // -----------------------------------------------------------------------
    // Internals
    // -----------------------------------------------------------------------

    /// Whether the router's persona resolves against the host's list — the
    /// `persona` in `App.tsx`, which the view precedence reads.
    fn persona_present(&self, env: &DispatchEnv<'_>) -> bool {
        app_dispatch::selected_persona(env.personas, self.router.persona_name()).is_some()
    }

    fn view(&self, env: &DispatchEnv<'_>) -> View {
        self.router.view(self.persona_present(env))
    }

    /// Dispatch one input event through the router, the overlay/screen key
    /// tables and the screen states. Returns whether an event was applied.
    fn apply_event(&mut self, env: &DispatchEnv<'_>, event: &str, steps: &mut Vec<Step>) -> bool {
        // `exitOnCtrlC: false` at mount: ^c is the chat's `abortTurn("stop")`
        // and the `^q`-only quit, never a process exit from the renderer.
        let Some(decoded) = keypress::decode_input(event, false) else {
            return false;
        };
        let command = app_dispatch::dispatch(&mut self.router, &mut self.states, env, &decoded);
        match command {
            HostCommand::None => {}
            HostCommand::Quit => steps.push(Step::Quit),
            command => steps.push(Step::Host(command)),
        }
        true
    }

    /// Everything that must be true after ANY event (input, timer, job
    /// result): the viewport resets, the drop-run window, the clocks.
    fn sync_state(
        &mut self,
        env: &DispatchEnv<'_>,
        now_ms: u64,
        turn_since: Option<u64>,
        steps: &mut Vec<Step>,
    ) {
        // A new turn (`useEffect([busySince])`) or a switched session
        // (`useEffect([transcript])`) snaps the viewport back to the live
        // end: the reply just asked for must not arrive off screen.
        let session = self.router.session_persona().map(|s| s.to_string());
        self.ensure_screens(env);
        let session_changed = session != self.last_session;
        self.last_session = session;
        let turn_changed = turn_since != self.last_turn_since;
        let turn_started = turn_changed && turn_since.is_some();
        self.last_turn_since = turn_since;
        if (session_changed || turn_started) && self.states.chat.scroll != 0 {
            self.states.chat.scroll = 0;
            self.states.chat.goal = None;
            push_render(steps);
        }
        // A parked brain test is a fresh screen (`key={seq}` remounts it):
        // its overlay state is created here as `app_dispatch::sync_overlays`
        // creates it on a key, so a probe already in flight arms the spinner
        // without waiting for one.
        if self.router.brain_test().is_none() {
            self.states.overlay.brain_test = None;
        } else if self.states.overlay.brain_test.is_none() {
            self.states.overlay.brain_test = Some(BrainTestState::testing());
        }
        self.sync_drop_run(env, now_ms);
        self.sync_clocks(env, now_ms, turn_since);
    }

    /// The drop-run quiet window: armed by every plain-text chunk on the
    /// chat screen, restarted by the next one, and dropped (with the run)
    /// when the screen goes.
    fn sync_drop_run(&mut self, env: &DispatchEnv<'_>, now_ms: u64) {
        let on_chat = self.view(env) == View::Screen(Screen::Chat);
        if !on_chat {
            // A run still open when the screen goes is dropped with it: no
            // timer left behind, and nothing copied into the inbox for a
            // box that is gone.
            if self.states.chat.drop_run.take().is_some() {
                self.drop_settle_at = None;
                self.drop_run_text = None;
            }
            self.drop_settle_at = None;
            self.drop_settle_deferred = false;
            self.drop_run_text = None;
            return;
        }
        let text = self
            .states
            .chat
            .drop_run
            .as_ref()
            .map(|run| run.text.clone());
        match text.as_deref() {
            Some(text) if self.drop_run_text.as_deref() != Some(text) => {
                // A new chunk — or the extension of a run — restarts the
                // window: the end of a drop comes from time, never from the
                // bytes.
                self.drop_settle_at = Some(now_ms + DROP_SETTLE_MS);
                self.drop_settle_deferred = false;
            }
            Some(_) => {}
            None => {
                self.drop_settle_at = None;
                self.drop_settle_deferred = false;
            }
        }
        self.drop_run_text = text;
    }

    /// Arm, keep or clear the spinner and elapsed clocks from what is on
    /// screen: the chat's activity line while its turn runs, and the brain
    /// test's spinner while its probe is in flight.
    fn sync_clocks(&mut self, env: &DispatchEnv<'_>, now_ms: u64, turn_since: Option<u64>) {
        let view = self.view(env);
        let chat_busy = view == View::Screen(Screen::Chat) && turn_since.is_some();
        let brain_testing = view == View::BrainTest
            && matches!(
                self.states.overlay.brain_test.as_ref().map(|s| &s.stage),
                Some(BrainTestStage::Testing)
            );
        if chat_busy || brain_testing {
            if self.spinner_at.is_none() {
                self.spinner_at = Some(now_ms + SPINNER_INTERVAL_MS);
            }
        } else {
            self.spinner_at = None;
            // `useSpinnerFrame(false)` starts the next run from frame 0.
            self.spinner_tick = 0;
        }
        if chat_busy {
            if self.elapsed_at.is_none() {
                self.elapsed_at = Some(now_ms + ELAPSED_INTERVAL_MS);
            }
        } else {
            self.elapsed_at = None;
        }
    }
}

/// Ask for a repaint, never twice in a row: several events in one chunk
/// coalesce into one paint, as React batches them in one macrotask.
fn push_render(steps: &mut Vec<Step>) {
    if !matches!(steps.last(), Some(Step::Render)) {
        steps.push(Step::Render);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::StartScreen;
    use crate::tui::app_dispatch::DispatchEnv;
    use crate::tui::app_dispatch::SystemScope;
    use crate::tui::brain_test::BrainTestRequest;
    use crate::tui::dashboard::PersonaSnapshot;
    use crate::tui::keys::KeyRow;
    use crate::tui::mcp::McpServerRow;

    const T0: u64 = 1_000;

    struct Env {
        personas: Vec<PersonaSnapshot>,
        keys_rows: Vec<KeyRow>,
        mcp_servers: Vec<McpServerRow>,
        types: Vec<String>,
        sys_personas: Vec<String>,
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
                keys_rows: Vec::new(),
                mcp_servers: Vec::new(),
                types: vec!["all".to_string()],
                sys_personas: vec!["all".to_string()],
            }
        }

        fn env(&self) -> DispatchEnv<'_> {
            DispatchEnv {
                personas: &self.personas,
                keys_rows: &self.keys_rows,
                mcp_servers: &self.mcp_servers,
                system: SystemScope {
                    body_rows: 10,
                    filtered_len: 0,
                    types: &self.types,
                    personas: &self.sys_personas,
                    source_count: 1,
                },
                configure: None,
                inbox: "/tmp/inbox",
                rows: 40,
            }
        }
    }

    /// A shell opened on the chat screen with a session already open. The
    /// first sync records the session the viewport is bound to — the host
    /// does this right after the session opens, before any key arrives.
    fn shell(env: &DispatchEnv<'_>) -> Shell {
        let mut shell = Shell::new(RouterOptions {
            start_persona: Some("robbie".to_string()),
            default_persona: "robbie".to_string(),
            ..Default::default()
        });
        shell.router.set_session("robbie");
        shell.sync(env, T0, None);
        shell
    }

    #[test]
    fn typing_lands_in_the_chat_box_and_asks_for_one_render() {
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        let steps = sh.feed(&env, "hi", T0, None);
        assert_eq!(steps, vec![Step::Render]);
        assert_eq!(sh.states.chat.input.text, "hi");
    }

    #[test]
    fn several_events_in_one_chunk_coalesce_into_one_render() {
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        // A fast typist's batched Enter: the text and the return in one read.
        let steps = sh.feed(&env, "hi\r", T0, None);
        assert_eq!(
            steps,
            vec![
                Step::Host(HostCommand::ChatSend {
                    text: "hi".to_string(),
                    attached: "hi".to_string(),
                }),
                Step::Render,
            ]
        );
    }

    #[test]
    fn ctrl_q_quits_without_a_render() {
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        // ^q is 0x11; the router's global handler turns it into Quit.
        let steps = sh.feed(&env, "\u{11}", T0, None);
        assert_eq!(steps, vec![Step::Quit]);
    }

    #[test]
    fn a_lone_escape_is_flushed_on_the_next_tick() {
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        // ^s opens the dashboard; a lone ESC sits pending, due at once.
        sh.feed(&env, "\u{13}", T0, None);
        assert_eq!(sh.router.screen(), Screen::Dashboard);
        let steps = sh.feed(&env, "\u{1b}", T0 + 5, None);
        assert!(steps.is_empty(), "a pending escape dispatches nothing yet");
        assert_eq!(sh.next_deadline(), Some(T0 + 5));
        let steps = sh.tick(&env, T0 + 5, None);
        assert_eq!(steps, vec![Step::Render]);
        assert_eq!(sh.router.screen(), Screen::Chat);
    }

    #[test]
    fn a_split_sequence_joins_across_reads_when_input_is_read_first() {
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        // A CSI split across two reads: no flush happened in between, so the
        // parser joins the halves into one arrow key.
        assert!(sh.feed(&env, "\u{1b}[", T0, None).is_empty());
        assert_eq!(sh.next_deadline(), Some(T0));
        let steps = sh.feed(&env, "A", T0 + 1, None);
        assert_eq!(steps, vec![Step::Render]);
        assert_eq!(sh.states.chat.scroll, 1, "the joined arrow scrolled");
    }

    #[test]
    fn a_timer_only_fires_when_no_input_is_waiting() {
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        // A lone ESC scheduled a flush at T0; the next chunk arrives first
        // and joins it instead of being split into escape + 'A'.
        sh.feed(&env, "\u{1b}", T0, None);
        sh.feed(&env, "[A", T0, None);
        assert_eq!(sh.states.chat.scroll, 1);
        assert_eq!(sh.next_deadline(), None, "nothing left pending");
    }

    #[test]
    fn the_drop_run_restarts_its_quiet_window_on_every_chunk() {
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        // A dropped path arrives over two reads: the window starts at the
        // first chunk and moves on the second.
        sh.feed(&env, "/tmp/a", T0, None);
        assert_eq!(sh.next_deadline(), Some(T0 + DROP_SETTLE_MS));
        sh.feed(&env, "bc", T0 + 40, None);
        assert_eq!(sh.next_deadline(), Some(T0 + 40 + DROP_SETTLE_MS));
        // Not due yet: nothing happens, the run is still open.
        assert!(sh.tick(&env, T0 + 40 + DROP_SETTLE_MS - 1, None).is_empty());
        assert!(sh.states.chat.drop_run.is_some());
        // Due: the first tick only arms the deferred settle (setImmediate).
        let due = T0 + 40 + DROP_SETTLE_MS;
        assert!(sh.tick(&env, due, None).is_empty());
        assert!(sh.states.chat.drop_run.is_some());
        assert_eq!(sh.next_deadline(), Some(due));
        // The next tick judges and clears it (not a path, so the box stays).
        let steps = sh.tick(&env, due, None);
        assert!(steps.is_empty(), "not an image path, nothing to paint");
        assert!(sh.states.chat.drop_run.is_none());
        assert_eq!(sh.next_deadline(), None);
    }

    #[test]
    fn a_chunk_landing_at_the_deadline_joins_the_run() {
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        // The drop stalls: a chunk is already waiting when the window comes
        // due. The due tick only arms the settle, so the chunk is read and
        // extends the run instead of being split into a second one.
        sh.feed(&env, "/tmp/a", T0, None);
        let due = T0 + DROP_SETTLE_MS;
        assert!(sh.tick(&env, due, None).is_empty());
        assert!(sh.states.chat.drop_run.is_some(), "not judged yet");
        sh.feed(&env, "bc", due, None);
        assert_eq!(
            sh.states.chat.drop_run.as_ref().map(|r| r.text.as_str()),
            Some("/tmp/abc"),
            "the late chunk joined the run"
        );
        assert_eq!(sh.next_deadline(), Some(due + DROP_SETTLE_MS));
        // The extended window settles at its own deadline (+ one tick).
        assert!(sh.tick(&env, due + DROP_SETTLE_MS, None).is_empty());
        assert!(sh.states.chat.drop_run.is_some());
        assert!(sh.tick(&env, due + DROP_SETTLE_MS, None).is_empty());
        assert!(sh.states.chat.drop_run.is_none());
        assert_eq!(sh.next_deadline(), None);
    }

    #[test]
    fn a_plain_key_settles_the_run_before_it_acts() {
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        sh.feed(&env, "abc", T0, None);
        assert_eq!(sh.next_deadline(), Some(T0 + DROP_SETTLE_MS));
        let steps = sh.feed(&env, "\r", T0 + 10, None);
        assert_eq!(
            steps,
            vec![
                Step::Host(HostCommand::ChatSend {
                    text: "abc".to_string(),
                    attached: "abc".to_string(),
                }),
                Step::Render,
            ]
        );
        assert_eq!(sh.next_deadline(), None, "the run settled with the key");
    }

    #[test]
    fn the_open_drop_run_dies_with_the_screen() {
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        sh.feed(&env, "abcd", T0, None);
        assert!(sh.next_deadline().is_some());
        // ^s leaves chat for the dashboard: no timer, no run left behind.
        sh.feed(&env, "\u{13}", T0 + 5, None);
        assert_eq!(sh.router.screen(), Screen::Dashboard);
        assert!(sh.states.chat.drop_run.is_none());
        assert!(sh.next_deadline().is_none());
    }

    #[test]
    fn the_spinner_ticks_every_80ms_while_a_chat_turn_runs() {
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        // Idle: no clocks.
        assert!(sh.sync(&env, T0, None).is_empty());
        assert_eq!(sh.next_deadline(), None);
        // A turn started: the spinner arms at 80 ms and the elapsed clock at
        // 250 ms.
        assert!(sh.sync(&env, T0, Some(T0)).is_empty());
        assert_eq!(sh.next_deadline(), Some(T0 + SPINNER_INTERVAL_MS));
        assert_eq!(sh.spinner_frame(), "⠋");
        let steps = sh.tick(&env, T0 + SPINNER_INTERVAL_MS, Some(T0));
        assert_eq!(steps, vec![Step::Render]);
        assert_eq!(sh.spinner_frame(), "⠙");
        assert_eq!(sh.next_deadline(), Some(T0 + 2 * SPINNER_INTERVAL_MS));
        // The turn ended before the next frame: the clocks stop.
        assert!(sh.sync(&env, T0 + 100, None).is_empty());
        assert_eq!(sh.next_deadline(), None);
        assert_eq!(sh.spinner_frame(), "⠋", "the next run starts at frame 0");
    }

    #[test]
    fn the_elapsed_clock_ticks_at_250ms_beside_the_spinner() {
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        sh.sync(&env, T0, Some(T0));
        // Advance the spinner to 240 ms, then the 250 ms elapsed tick lands.
        sh.tick(&env, T0 + 80, Some(T0));
        sh.tick(&env, T0 + 160, Some(T0));
        sh.tick(&env, T0 + 240, Some(T0));
        assert_eq!(sh.next_deadline(), Some(T0 + 250));
        let steps = sh.tick(&env, T0 + 250, Some(T0));
        assert_eq!(steps, vec![Step::Render]);
        // The elapsed clock re-arms 250 ms on, the spinner stays at 80.
        assert_eq!(sh.next_deadline(), Some(T0 + 320));
    }

    #[test]
    fn a_brain_test_probe_in_flight_ticks_the_spinner() {
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        sh.router
            .park_brain_test(BrainTestRequest::new("robbie", "claude"));
        assert_eq!(sh.router.view(true), View::BrainTest);
        sh.sync(&env, T0, None);
        // Only the spinner runs: no elapsed clock on the brain test screen.
        assert_eq!(sh.next_deadline(), Some(T0 + SPINNER_INTERVAL_MS));
        sh.tick(&env, T0 + SPINNER_INTERVAL_MS, None);
        assert_eq!(sh.next_deadline(), Some(T0 + 2 * SPINNER_INTERVAL_MS));
    }

    #[test]
    fn a_new_turn_snaps_the_chat_viewport_back_to_the_live_end() {
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        sh.sync(&env, T0, None);
        sh.states.chat.scroll = 12;
        // The same idle reading does not move the viewport.
        assert!(sh.sync(&env, T0, None).is_empty());
        assert_eq!(sh.states.chat.scroll, 12);
        // A turn starts: back to the live end, repaint.
        assert_eq!(sh.sync(&env, T0 + 1, Some(T0 + 1)), vec![Step::Render]);
        assert_eq!(sh.states.chat.scroll, 0);
        // A second turn is a new timestamp and snaps a second time.
        sh.states.chat.scroll = 4;
        assert_eq!(sh.sync(&env, T0 + 2, Some(T0 + 2)), vec![Step::Render]);
        assert_eq!(sh.states.chat.scroll, 0);
    }

    #[test]
    fn a_session_switch_snaps_the_chat_viewport_back_to_the_live_end() {
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        sh.sync(&env, T0, None);
        sh.states.chat.scroll = 9;
        sh.router.set_session("alice");
        assert_eq!(sh.sync(&env, T0 + 1, None), vec![Step::Render]);
        assert_eq!(sh.states.chat.scroll, 0);
    }

    #[test]
    fn home_pins_the_scroll_and_the_render_writes_the_clamp_back() {
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        // Home sets the scroll to MAX_SAFE_INTEGER; the next render clamps it
        // to the top of the transcript and the loop writes that back, or the
        // following PgDn has nothing to move.
        let steps = sh.feed(&env, "\u{1b}[H", T0, None);
        assert_eq!(steps, vec![Step::Render]);
        assert_eq!(sh.states.chat.scroll, 9_007_199_254_740_991);
        let steps = sh.after_render(RenderSync {
            page: 30,
            prompt_width: 96,
            chat_offset: Some(42),
        });
        assert_eq!(steps, vec![Step::Render]);
        assert_eq!(sh.states.chat.scroll, 42);
        // A second render at the same offset has nothing to fix.
        assert!(sh
            .after_render(RenderSync {
                page: 30,
                prompt_width: 96,
                chat_offset: Some(42),
            })
            .is_empty());
    }

    #[test]
    fn page_and_prompt_width_are_written_before_the_next_key() {
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        sh.after_render(RenderSync {
            page: 30,
            prompt_width: 96,
            chat_offset: None,
        });
        assert_eq!(sh.states.chat.page, 30);
        assert_eq!(sh.states.chat.prompt_width, 96);
        // PgUp moves by `page - 1` (the row the marker takes), not the
        // default page of 10.
        sh.feed(&env, "\u{1b}[5~", T0, None);
        assert_eq!(sh.states.chat.scroll, 29);
    }

    #[test]
    fn a_command_snaps_the_viewport_back_to_the_live_end() {
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        sh.feed(&env, "\u{1b}[A\u{1b}[A", T0, None);
        assert_eq!(sh.states.chat.scroll, 2);
        assert_eq!(sh.command_started(), vec![Step::Render]);
        assert_eq!(sh.states.chat.scroll, 0);
        // Already live: nothing to paint.
        assert!(sh.command_started().is_empty());
    }

    #[test]
    fn a_command_shaped_send_goes_to_the_dispatcher_and_anything_else_to_a_turn() {
        assert_eq!(
            route_send("/status", "/status".to_string()),
            Send::Command("/status".to_string())
        );
        // Command-shaped but unknown: still the dispatcher's (it answers
        // "unknown command" instead of handing the line to the model).
        assert_eq!(
            route_send("/wat", "/wat".to_string()),
            Send::Command("/wat".to_string())
        );
        // A path is not a command: the attached text is what is submitted.
        assert_eq!(
            route_send(
                "look at /etc/hosts",
                "look at /etc/hosts\n[attached: /tmp/inbox/a.png]".to_string()
            ),
            Send::Prompt("look at /etc/hosts\n[attached: /tmp/inbox/a.png]".to_string())
        );
    }

    #[test]
    fn the_configuring_screen_still_opens_its_flow_through_the_loop() {
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        // ^s → Dashboard → ↓ to Configure is router work; check the loop's
        // host command path on a known row instead: Chat → ^s → dashboard.
        sh.feed(&env, "\u{13}", T0, None);
        assert_eq!(sh.router.screen(), Screen::Dashboard);
        let steps = sh.feed(&env, "\u{1b}", T0 + 1, None);
        assert!(steps.is_empty());
        let steps = sh.tick(&env, T0 + 1, None);
        assert_eq!(steps, vec![Step::Render]);
        assert_eq!(sh.router.screen(), Screen::Chat);
        // A boot that lands on Configure keeps StartScreen in the contract.
        let mut sh = Shell::new(RouterOptions {
            start_persona: Some("robbie".to_string()),
            start_screen: Some(StartScreen::Configure),
            default_persona: "robbie".to_string(),
            ..Default::default()
        });
        assert_eq!(sh.router.screen(), Screen::Persona);
        assert!(sh.feed(&env, "\u{1b}", T0, None).is_empty());
        let steps = sh.tick(&env, T0, None);
        assert_eq!(steps, vec![Step::Render]);
        assert_eq!(sh.router.screen(), Screen::Chat);
    }

    #[test]
    fn park_question_lands_each_flow_question_on_its_screen() {
        use super::super::app_questions::ProbeAnswer;
        use super::super::ask::AskRequest;
        use super::super::brain_test::BrainTestRequest;
        use super::super::choose::ChooseRequest;
        use super::super::confirm::ConfirmRequest;
        use super::super::search_list::SearchListRequest;
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        assert!(sh.park_question(ScreenQuestion::Confirm(ConfirmRequest {
            title: "Apply?".to_string(),
            ..Default::default()
        })));
        assert_eq!(
            sh.router.confirm().map(|c| c.title.as_str()),
            Some("Apply?")
        );
        assert!(sh.park_question(ScreenQuestion::Value(AskRequest::default())));
        assert!(sh.router.ask().is_some());
        assert!(sh.park_question(ScreenQuestion::Choice(ChooseRequest::default())));
        assert!(sh.router.choose().is_some());
        assert!(sh.park_question(ScreenQuestion::Search(SearchListRequest::default())));
        assert!(sh.router.search_ask().is_some());
        assert!(
            sh.park_question(ScreenQuestion::BrainTest(BrainTestRequest::new(
                "robbie", "claude"
            )))
        );
        assert!(sh.router.brain_test().is_some());
        // The brain test screen opens on Testing; the probe's outcome draws
        // on the parked screen.
        let mut sh = shell(&env);
        sh.park_question(ScreenQuestion::BrainTest(BrainTestRequest::new(
            "robbie", "claude",
        )));
        assert!(
            sh.park_question(ScreenQuestion::BrainTestProbed(ProbeAnswer {
                ok: true,
                detail: "pong".to_string(),
            }))
        );
        assert_eq!(
            sh.states.overlay.brain_test.as_ref().map(|s| &s.stage),
            Some(&BrainTestStage::Success {
                detail: "pong".to_string()
            })
        );
    }

    #[test]
    fn park_question_opens_progresses_and_closes_the_reembed_panel_and_flow_done_drops_it() {
        use super::super::reembed::ReembedState;
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        let state = |done, total| ReembedState {
            done,
            total,
            path: "notes/one.md".to_string(),
            errors: 0,
            finished: false,
            error: None,
        };
        assert!(sh.park_question(ScreenQuestion::ReembedOpened {
            space: "v1:old".to_string(),
            state: state(0, 10),
        }));
        assert_eq!(
            sh.router
                .reembed()
                .map(|r| (r.space.as_str(), r.state.done, r.state.total)),
            Some(("v1:old", 0, 10))
        );
        assert!(sh.park_question(ScreenQuestion::ReembedProgress(state(4, 10))));
        assert_eq!(
            sh.router
                .reembed()
                .map(|r| (r.space.as_str(), r.state.done, r.state.total)),
            Some(("v1:old", 4, 10))
        );
        assert!(sh.park_question(ScreenQuestion::ReembedClosed));
        assert!(sh.router.reembed().is_none());
        // A progress fact for an already closed panel leaves it closed.
        assert!(sh.park_question(ScreenQuestion::ReembedProgress(state(5, 10))));
        assert!(sh.router.reembed().is_none());
        // A flow that dies mid-write must not leave its panel up.
        assert!(sh.park_question(ScreenQuestion::ReembedOpened {
            space: "v1:old".to_string(),
            state: state(0, 10),
        }));
        assert!(sh.park_question(ScreenQuestion::FlowDone("memory failed: boom".to_string())));
        assert!(sh.router.reembed().is_none());
    }

    #[test]
    fn a_probe_outcome_after_esc_is_ignored() {
        use super::super::app_questions::ProbeAnswer;
        use super::super::brain_test::BrainTestRequest;
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        sh.park_question(ScreenQuestion::BrainTest(BrainTestRequest::new(
            "robbie", "claude",
        )));
        sh.sync(&env, T0, None);
        assert_eq!(
            sh.states.overlay.brain_test.as_ref().map(|s| &s.stage),
            Some(&BrainTestStage::Testing)
        );
        // esc closes the screen while the probe runs.
        sh.feed(&env, "\u{1b}", T0, None);
        sh.tick(&env, T0, None);
        assert!(sh.router.brain_test().is_none());
        // The outcome lands afterwards: no screen is left to draw it on.
        assert!(
            !sh.park_question(ScreenQuestion::BrainTestProbed(ProbeAnswer {
                ok: true,
                detail: "pong".to_string(),
            }))
        );
        assert!(sh.states.overlay.brain_test.is_none());
    }

    #[test]
    fn a_flow_note_lands_on_the_notice_bar_its_first_line_only() {
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        assert!(sh.park_question(ScreenQuestion::Note {
            title: "Channels".to_string(),
            body: "saved\nsecond line".to_string(),
        }));
        assert_eq!(sh.router.notice(), Some("Channels: saved"));
    }

    #[test]
    fn a_flow_note_without_a_title_lands_whole() {
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        assert!(sh.park_question(ScreenQuestion::Note {
            title: String::new(),
            body: "restarted\nsecond line".to_string(),
        }));
        assert_eq!(sh.router.notice(), Some("restarted\nsecond line"));
    }

    #[test]
    fn a_flow_done_lands_the_notice_and_ends_the_prompting_latch() {
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        sh.router.set_prompting(true);
        assert!(sh.park_question(ScreenQuestion::FlowDone(
            "channels saved · telegram: 1 allowed user".to_string()
        )));
        assert_eq!(
            sh.router.notice(),
            Some("channels saved · telegram: 1 allowed user")
        );
        assert!(!sh.router.prompting());
        assert_eq!(
            sh.effects.detail_nonce(),
            1,
            "the flow's finally refresh re-gathers the settings reading"
        );
    }

    #[test]
    fn a_flow_done_without_a_notice_leaves_the_bar_as_it_was() {
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        sh.router.set_notice("kept");
        sh.router.set_prompting(true);
        assert!(sh.park_question(ScreenQuestion::FlowDone(String::new())));
        assert_eq!(sh.router.notice(), Some("kept"));
        assert!(!sh.router.prompting());
        assert_eq!(
            sh.effects.detail_nonce(),
            1,
            "the row ended, so the snapshot still refreshes"
        );
    }

    #[test]
    fn a_flow_done_drops_any_question_screen_still_parked() {
        use crate::tui::ask::AskRequest;
        use crate::tui::choose::ChooseRequest;
        use crate::tui::confirm::ConfirmRequest;

        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        // A flow that never took its answers, or died on its probe, leaves
        // its screens parked: they must go with the flow that asked them.
        sh.router.park_confirm(ConfirmRequest::default());
        assert!(sh.park_question(ScreenQuestion::Value(AskRequest::default())));
        assert!(sh.park_question(ScreenQuestion::Choice(ChooseRequest::default())));
        let probe = BrainTestRequest::new("robbie", "claude");
        assert!(sh.park_question(ScreenQuestion::BrainTest(probe)));
        assert!(sh.router.confirm().is_some());
        assert!(sh.router.ask().is_some());
        assert!(sh.router.choose().is_some());
        assert!(sh.router.brain_test().is_some());
        // The screen's own state as the loop's sync would arm it.
        use crate::tui::app_dispatch::ChooseScreenState;
        use crate::tui::ask::AskState;
        use crate::tui::confirm::ConfirmState;
        use crate::tui::search_list::{SearchListRequest, SearchListState};

        sh.states.overlay.brain_test = Some(BrainTestState::testing());
        // A flow that keyed into a screen leaves its state behind: the
        // stale confirm cursor and typed name-gate must not carry into the
        // next flow's confirm (`sync_overlays` builds one only when none is
        // there).
        sh.states.overlay.confirm = Some(ConfirmState {
            index: 1,
            typed: "ghost".to_string(),
        });
        sh.states.overlay.ask = Some((1, AskState::for_request(&AskRequest::default())));
        sh.states.overlay.choose =
            Some((1, ChooseScreenState::for_request(&ChooseRequest::default())));
        sh.states.overlay.search = Some((
            1,
            SearchListState::for_request(&SearchListRequest::default()),
        ));
        assert!(sh.park_question(ScreenQuestion::FlowDone(String::new())));
        assert!(sh.router.confirm().is_none());
        assert!(sh.router.ask().is_none());
        assert!(sh.router.choose().is_none());
        assert!(sh.router.brain_test().is_none());
        assert!(sh.states.overlay.confirm.is_none());
        assert!(sh.states.overlay.ask.is_none());
        assert!(sh.states.overlay.choose.is_none());
        assert!(sh.states.overlay.search.is_none());
        assert!(sh.states.overlay.brain_test.is_none());
    }

    #[test]
    fn an_open_editor_question_reads_the_file_it_names() {
        let bag = Env::new();
        let env = bag.env();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("IDENTITY.md");
        std::fs::write(&path, "you are robbie\n").unwrap();
        let path = path.to_string_lossy().into_owned();
        let mut sh = shell(&env);
        // A stale draft from another file must be gone on the mount.
        sh.states.editor = Some(super::super::file_editor::FileEditorState::loaded("stale"));
        assert!(sh.park_question(ScreenQuestion::OpenEditor(path.clone())));
        assert_eq!(sh.router.editor_path(), Some(path.as_str()));
        assert_eq!(sh.router.screen(), Screen::Editor);
        let editor = sh.states.editor.as_mut().expect("the editor is mounted");
        assert_eq!(editor.load_error, None);
        assert!(!editor.is_dirty());
        assert_eq!(
            editor.apply_key(super::super::file_editor::FileEditorKey::CtrlS, 35),
            super::super::file_editor::FileEditorAction::Save {
                text: "you are robbie\n".to_string(),
                exit: false,
            }
        );
    }

    #[test]
    fn an_open_editor_question_for_a_missing_file_starts_an_empty_buffer() {
        let bag = Env::new();
        let env = bag.env();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("SOUL.md");
        let path = path.to_string_lossy().into_owned();
        let mut sh = shell(&env);
        assert!(sh.park_question(ScreenQuestion::OpenEditor(path)));
        let editor = sh.states.editor.as_ref().expect("the editor is mounted");
        assert_eq!(editor.load_error, None, "a missing file is a new file");
        assert!(!editor.is_dirty());
    }

    #[test]
    fn a_configure_brain_landing_moves_to_chat_only_when_verified() {
        use super::super::question_queue::BrainLanding;
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        sh.router.go(Screen::Persona);
        assert!(sh.park_question(ScreenQuestion::BrainLanded {
            landing: BrainLanding::Configure,
            landing_is_chat: false,
        }));
        assert_eq!(
            sh.router.screen(),
            Screen::Persona,
            "an unverified brain leaves Configure as it is"
        );
        assert!(sh.park_question(ScreenQuestion::BrainLanded {
            landing: BrainLanding::Configure,
            landing_is_chat: true,
        }));
        assert_eq!(sh.router.screen(), Screen::Chat);
    }

    #[test]
    fn a_wizard_brain_landing_opens_chat_or_configure_under_the_new_persona() {
        use super::super::question_queue::BrainLanding;
        let bag = Env::new();
        let env = bag.env();
        let mut sh = shell(&env);
        assert!(sh.park_question(ScreenQuestion::BrainLanded {
            landing: BrainLanding::Wizard {
                persona: "atlas".to_string(),
            },
            landing_is_chat: false,
        }));
        assert_eq!(sh.router.screen(), Screen::Persona);
        assert_eq!(sh.router.persona_name(), "atlas");
        assert_eq!(sh.router.nav_depth(), 0);
        assert!(sh.park_question(ScreenQuestion::BrainLanded {
            landing: BrainLanding::Wizard {
                persona: "atlas".to_string(),
            },
            landing_is_chat: true,
        }));
        assert_eq!(sh.router.screen(), Screen::Chat);
        // The import started in the wizard follows the same rule.
        assert!(sh.park_question(ScreenQuestion::BrainLanded {
            landing: BrainLanding::Imported {
                persona: "bob".to_string(),
            },
            landing_is_chat: false,
        }));
        assert_eq!(sh.router.screen(), Screen::Persona);
        assert_eq!(sh.router.persona_name(), "bob");
        assert_eq!(sh.router.nav_depth(), 0);
        assert!(sh.park_question(ScreenQuestion::BrainLanded {
            landing: BrainLanding::Imported {
                persona: "bob".to_string(),
            },
            landing_is_chat: true,
        }));
        assert_eq!(sh.router.screen(), Screen::Chat);
    }
}
