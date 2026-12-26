//! The mounted app's live loop (`src/tui/App.tsx`'s render loop and
//! `src/tui/index.tsx`'s `waitUntilExit`), R8b.
//!
//! [`super::app_shell::Shell`] decides what a keystroke, a timer or a job
//! answer MEANS and hands back [`Step`]s; this module is what walks those
//! steps until the app is left: it performs the host commands, paints the
//! frame the render switch produced (diffed by the
//! [`FrameWriter`](super::paint::FrameWriter)) and writes the chat's ref
//! values back into the key state before the next key.
//!
//! The loop order is the one the shell documents, every iteration:
//!
//! 1. `now = clock()`;
//! 2. timers BEFORE input, as Node runs its timers phase ahead of poll:
//!    [`Shell::tick`] — the pending-escape flush, the drop settle, the spinner
//!    and elapsed clocks;
//! 3. block on the terminal until the next wake: a stdin chunk (then
//!    [`Shell::feed`]) or a background job's answer (then
//!    [`app_host::apply_answer`], which also re-syncs the clocks) — never
//!    past the earliest deadline of the shell's own timers or the host's
//!    ([`DriverHost::next_deadline`]); a deadline ending the wait runs the
//!    host's due work ([`DriverHost::idle`]);
//! 4. perform the returned [`Step`]s in order: `Host` to the host, `Render` to
//!    the screen and the diffed writer, `Quit` out of the loop;
//! 5. after painting, hand the frame's ref writes to
//!    [`Shell::after_render`] — the clamped chat scroll offset moves the
//!    scroll state, and that itself asks for one more render — then start the
//!    jobs the effects now due ([`app_host::start_jobs`]).
//!
//! Deliberately free of a real terminal, threads and a clock: the three seams
//! are traits ([`DriverScene`], [`DriverHost`], [`DriverPort`]), so the whole
//! loop runs against a scripted port in tests.

use super::app::RouterOptions;
use super::app_dispatch::{DispatchEnv, HostCommand};
use super::app_host::{self, EffectsHost, HostAnswer};
use super::app_render::{self, RenderEnv};
use super::app_shell::{Shell, Step};
use super::paint::FrameWriter;
use super::snapshot::HostSnapshot;

/// One external wake the loop waited for.
#[derive(Debug)]
pub enum Wake {
    /// Raw bytes from stdin, as one read (a read may batch several keys).
    Input(String),
    /// A background job's answer from the host.
    Answer(HostAnswer),
    /// The host's data moved without a key or a job: a chat token or tool
    /// step, a turn that ended, a refreshed snapshot.
    Changed,
    /// The window was resized.
    Resize { cols: usize, rows: usize },
}

/// What the loop reads from the app's loaded data: the host's snapshots and
/// the chat session's view, assembled into the two envs the key dispatch and
/// the render switch read.
///
/// The loop's own state — the router, the screens' `useState`s, the effects —
/// is the [`Shell`]'s; everything here is what the host loaded from outside
/// it.
pub trait DriverScene {
    /// Bring the scene in step with the loop's own state before it is read:
    /// the typed text, the cursors, the scroll offset, the open question, the
    /// selected persona, the effects' answers. Called ahead of every dispatch
    /// and every paint.
    fn sync(&mut self, shell: &Shell, now_ms: u64);
    /// The window's new height: the row budget the next dispatch reads
    /// (`useTerminalSize()` in TS, which both the render and the key handlers
    /// read). Called when the terminal is resized.
    fn resize(&mut self, rows: usize);
    /// Whether the router's persona resolves against the host's list — the
    /// `persona` the view precedence reads.
    fn persona_present(&self) -> bool;
    /// The loaded host snapshot (`host` in `App.tsx`): what a screen callback
    /// resolves its row against — the selected phantom, the host's default
    /// and release ring, the persona count.
    fn host(&self) -> &HostSnapshot;
    /// The snapshots a keypress resolves its rows against.
    fn dispatch_env(&self) -> DispatchEnv<'_>;
    /// The snapshots and screen data one frame paints from.
    fn render_env(&self) -> RenderEnv<'_>;
    /// `TurnState::busy_since` — the clock the spinner and elapsed counter
    /// count from; `None` while idle.
    fn busy_since(&self) -> Option<u64>;
}

/// The host end of the loop: answers the jobs the effects start
/// ([`EffectsHost`]), and performs the screen callbacks a key asked for
/// ([`HostCommand`]).
pub trait DriverHost: EffectsHost {
    /// Perform one `HostCommand` the key dispatch returned (a chat send, a
    /// settings row's flow, the doctor run, …). `host` is the loaded host
    /// snapshot the callback resolves its row against. The render that
    /// follows is the loop's, never the command's: the visible state is
    /// painted from the shell's state, as React re-renders after a handler.
    fn command(&mut self, shell: &mut Shell, host: &HostSnapshot, command: HostCommand);

    /// Called on [`Wake::Changed`], before the repaint: the host drains what
    /// its worker threads handed over — a flow's question screen
    /// (`question_queue`) — and parks it on the shell. Returns whether the
    /// shell changed. The default does nothing: a host with no threads behind
    /// it has nothing to drain.
    fn wake(&mut self, _shell: &mut Shell, _host: &HostSnapshot) -> bool {
        false
    }

    /// Called once the render that follows a command has reached the
    /// terminal: the host runs what had to wait for that frame. That is a
    /// command's `afterSend` (`/update` and `/restart` end the process, so
    /// their reply must be on screen first) and the start of a chat turn.
    /// Returns whether to paint again. The default does nothing.
    fn painted(&mut self, _shell: &mut Shell, _host: &HostSnapshot) -> bool {
        false
    }

    /// The earliest moment the host itself has something to do while the
    /// loop would otherwise sleep (the chat's hold-relay poll). The wait for
    /// a wake never goes past it. The default has no such timer.
    fn next_deadline(&self) -> Option<u64> {
        None
    }

    /// Called when the wait ended at a deadline instead of a wake: the host
    /// does its own due work (a worker's hand-over is [`DriverHost::wake`]'s
    /// job, not this). Returns whether the shell's data changed, so the loop
    /// re-syncs and paints. The default does nothing.
    fn idle(&mut self, _shell: &mut Shell, _host: &HostSnapshot) -> bool {
        false
    }
}

/// The outside world: the clock, the terminal, the job answers.
pub trait DriverPort {
    /// The wall clock in Unix milliseconds (`Date.now()`).
    fn now_ms(&mut self) -> u64;
    /// Wait up to `timeout_ms` (`None` = with no deadline) for stdin input or
    /// a job answer; `None` when the wait timed out.
    fn next_wake(&mut self, timeout_ms: Option<u64>) -> Option<Wake>;
    /// Write bytes to the terminal (the screen brackets and the frame diffs).
    fn write(&mut self, bytes: &str);
}

/// The mounted app: the shell's state, the terminal's memory of the frame
/// (the diffed writer) and the size the frame is painted for.
#[derive(Debug)]
pub struct Driver {
    pub shell: Shell,
    writer: FrameWriter,
    cols: usize,
    rows: usize,
}

impl Driver {
    /// Mount the app: the router starts where its options open it, and the
    /// first frame (drawn by [`Driver::run`]) paints for `cols` x `rows`.
    pub fn new(options: RouterOptions, cols: usize, rows: usize) -> Self {
        Driver {
            shell: Shell::new(options),
            writer: FrameWriter::new(),
            cols,
            rows,
        }
    }

    /// The window was resized: lay the frame out for the new size and forget
    /// the frame the writer has on screen (the next paint is full).
    pub fn resize(&mut self, cols: usize, rows: usize) {
        if (cols, rows) != (self.cols, self.rows) {
            self.cols = cols;
            self.rows = rows;
            self.writer.invalidate();
        }
    }

    /// The live loop, until the app is left (`^q`, or a Quit answer on a
    /// question screen). Returns the exit code: 0.
    ///
    /// The first frame is painted before anything wakes, as React's mount
    /// render is: the app must never wait for a key to draw itself.
    pub fn run(
        &mut self,
        scene: &mut dyn DriverScene,
        host: &mut dyn DriverHost,
        port: &mut dyn DriverPort,
    ) -> i32 {
        self.paint(scene, host, port);
        loop {
            // 2. Timers run before input: a due escape flush, the drop-run
            //    settle, the spinner ticks.
            let steps = self.tick(scene, port);
            if !self.perform(scene, host, port, steps) {
                return 0;
            }

            // 3. Block until the next wake, never past the earliest deadline:
            //    the shell's own timers or the host's (`next_deadline`).
            let timeout = [self.shell.next_deadline(), host.next_deadline()]
                .into_iter()
                .flatten()
                .min()
                .map(|due| due.saturating_sub(port.now_ms()));
            match port.next_wake(timeout) {
                // Deadline passed (or nothing more is due): timers again, and
                // the host's own due work when its deadline is what passed.
                None => {
                    if host.idle(&mut self.shell, scene.host()) && !self.refresh(scene, host, port)
                    {
                        return 0;
                    }
                }
                Some(Wake::Input(chunk)) => {
                    let now = port.now_ms();
                    scene.sync(&self.shell, now);
                    let busy = scene.busy_since();
                    let steps = {
                        let env = scene.dispatch_env();
                        self.shell.feed(&env, &chunk, now, busy)
                    };
                    if !self.perform(scene, host, port, steps) {
                        return 0;
                    }
                }
                Some(Wake::Answer(answer)) => {
                    let notices = app_host::apply_answer(&mut self.shell.effects, host, answer);
                    for notice in notices {
                        self.shell.router.set_notice(notice);
                    }
                    // The opened session is what turns the chat screen from
                    // its opening frame into the transcript: the router holds
                    // the session the effects kept.
                    self.sync_session();
                    // A job answer can arm or stop a clock (a turn started,
                    // the doctor finished) and snap the viewport: re-sync
                    // before the repaint. A repaint of an unchanged frame
                    // writes nothing (the writer diffs it away).
                    if !self.refresh(scene, host, port) {
                        return 0;
                    }
                }
                Some(Wake::Changed) => {
                    // A flow sends this right after its question. Parked only
                    // here, a key queued ahead of it still goes to the screen
                    // the user was looking at.
                    host.wake(&mut self.shell, scene.host());
                    if !self.refresh(scene, host, port) {
                        return 0;
                    }
                }
                Some(Wake::Resize { cols, rows }) => {
                    self.resize(cols, rows);
                    scene.resize(rows);
                    if !self.refresh(scene, host, port) {
                        return 0;
                    }
                }
            }
        }
    }

    /// Re-sync the clocks and the viewport from the host's data, then paint.
    /// Returns `false` when a step the sync produced ended the app (a command
    /// that asked to quit).
    fn refresh(
        &mut self,
        scene: &mut dyn DriverScene,
        host: &mut dyn DriverHost,
        port: &mut dyn DriverPort,
    ) -> bool {
        let now = port.now_ms();
        scene.sync(&self.shell, now);
        let busy = scene.busy_since();
        let mut steps = {
            let env = scene.dispatch_env();
            self.shell.sync(&env, now, busy)
        };
        if steps.is_empty() {
            steps.push(Step::Render);
        }
        self.perform(scene, host, port, steps)
    }

    fn tick(&mut self, scene: &mut dyn DriverScene, port: &mut dyn DriverPort) -> Vec<Step> {
        let now = port.now_ms();
        scene.sync(&self.shell, now);
        let busy = scene.busy_since();
        let env = scene.dispatch_env();
        self.shell.tick(&env, now, busy)
    }

    /// Perform the steps in order. Returns `false` when the app is done.
    fn perform(
        &mut self,
        scene: &mut dyn DriverScene,
        host: &mut dyn DriverHost,
        port: &mut dyn DriverPort,
        steps: Vec<Step>,
    ) -> bool {
        for step in steps {
            match step {
                Step::Quit => return false,
                Step::Host(command) => {
                    host.command(&mut self.shell, scene.host(), command);
                    // `/quit` from the command path: a command ends the app
                    // the same way `^q` does (`props.onQuit()` in Chat.tsx).
                    if self.shell.router.take_quit_request() {
                        return false;
                    }
                }
                Step::Render => {
                    self.paint(scene, host, port);
                    if host.painted(&mut self.shell, scene.host()) {
                        self.paint(scene, host, port);
                    }
                    // A `/quit` launch prompt is dispatched from `painted`.
                    if self.shell.router.take_quit_request() {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// Paint the frame the app's current state renders to, then hand the
    /// render's ref writes to the shell and start any job the effects now
    /// due.
    ///
    /// `after_render` returns a `Render` step when the chat's clamped scroll
    /// offset moved the scroll state (`setScroll(view.offset)` in
    /// `Chat.tsx`): the frame just drawn shows the pre-clamp scroll, so the
    /// same frame is rendered once more — now at the clamped row.
    fn paint(
        &mut self,
        scene: &mut dyn DriverScene,
        host: &mut dyn DriverHost,
        port: &mut dyn DriverPort,
    ) {
        loop {
            let now = port.now_ms();
            // The screens the loop builds itself (the wizard, Create Persona)
            // are mounted BEFORE the scene copies the shell's state: React
            // renders the component and its props on the same pass, so the
            // first frame already shows the wizard rather than the empty
            // placeholder.
            {
                let env = scene.dispatch_env();
                self.shell.ensure_screens(&env);
            }
            scene.sync(&self.shell, now);
            let frame = {
                let env = scene.render_env();
                app_render::render_frame(
                    &self.shell.router,
                    scene.persona_present(),
                    &env,
                    self.cols,
                    self.rows,
                )
            };
            let bytes = self.writer.write(&frame.canvas);
            if !bytes.is_empty() {
                port.write(&bytes);
            }
            let mut again = false;
            if let Some(sync) = frame.sync {
                for step in self.shell.after_render(sync) {
                    if matches!(step, Step::Render) {
                        again = true;
                    }
                }
            }
            if !again {
                let jobs = self.shell.sync_effects();
                app_host::start_jobs(&jobs, host);
                // A closed session (`Job::CloseSession`: the persona switched)
                // puts the chat back on its opening frame, and a kept one
                // opens the transcript: repaint when the router moved.
                again = self.sync_session();
            }
            if !again {
                break;
            }
        }
    }

    /// Keep the router's open session in step with the session the effects
    /// hold: `None` while an open is in flight or after a close, `Some(p)`
    /// once the open landed for `p`. Returns whether the router changed.
    fn sync_session(&mut self) -> bool {
        let held = self.shell.effects.session_persona().map(str::to_string);
        let known = self.shell.router.session_persona().map(str::to_string);
        if held == known {
            return false;
        }
        match held {
            Some(persona) => self.shell.router.set_session(&persona),
            None => self.shell.router.clear_session(),
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app_dispatch::SystemScope;
    use crate::tui::app_host::HostAnswer;
    use crate::tui::chat::{ChatRuntime, ChatView};
    use crate::tui::dashboard;
    use crate::tui::doctor::Platform;
    use crate::tui::keys::KeysState;
    use crate::tui::snapshot::{self, HostSnapshot};
    use crate::tui::system::SystemLogState;

    const COLS: usize = 100;
    const ROWS: usize = 40;

    // --- the scripted port ------------------------------------------------

    type Log = std::rc::Rc<std::cell::RefCell<Vec<&'static str>>>;

    /// A port that hands out pre-scripted wakes and records what was written
    /// and how long the loop was willing to wait.
    struct Port {
        now: u64,
        wakes: std::collections::VecDeque<Option<Wake>>,
        written: Vec<String>,
        timeouts: Vec<Option<u64>>,
        log: Log,
    }

    impl Port {
        fn new(now: u64, wakes: Vec<Option<Wake>>) -> Self {
            Port {
                now,
                wakes: wakes.into(),
                written: Vec::new(),
                timeouts: Vec::new(),
                log: Log::default(),
            }
        }
    }

    impl DriverPort for Port {
        fn now_ms(&mut self) -> u64 {
            self.now
        }
        fn next_wake(&mut self, timeout_ms: Option<u64>) -> Option<Wake> {
            self.timeouts.push(timeout_ms);
            self.wakes.pop_front().unwrap_or(None)
        }
        fn write(&mut self, bytes: &str) {
            self.written.push(bytes.to_string());
            self.log.borrow_mut().push("write");
        }
    }

    // --- the host ---------------------------------------------------------

    #[derive(Default)]
    struct Host {
        commands: Vec<HostCommand>,
        opened: Vec<(u64, String)>,
        /// The flow questions the fake worker threads parked: drained in
        /// [`DriverHost::wake`], as the production host drains its pump.
        asked: Vec<crate::tui::question_queue::ScreenQuestion>,
        /// A command that asks the app to quit (`/quit` from the command path).
        quit_on_command: bool,
        /// The host's own deadline (`next_deadline`), cleared once `idle` runs.
        deadline: Option<u64>,
        /// What `idle` reports back: whether its work changed the shell.
        idle_changes: bool,
        /// What happened in which order, shared with the [`Port`].
        log: Log,
    }

    impl EffectsHost for Host {
        fn open_session(&mut self, token: u64, persona: &str) {
            self.opened.push((token, persona.to_string()));
        }
        fn close_session(&mut self, _token: u64) {}
        fn gather_status(&mut self, _token: u64, _persona: &str, _chain: Option<&[String]>) {}
        fn probe_service(&mut self) {}
        fn run_doctor(&mut self, _token: u64, _persona: &str) {}
    }

    impl DriverHost for Host {
        fn command(&mut self, shell: &mut Shell, _host: &HostSnapshot, command: HostCommand) {
            self.commands.push(command);
            self.log.borrow_mut().push("command");
            if self.quit_on_command {
                shell.router.request_quit();
            }
        }
        fn wake(&mut self, shell: &mut Shell, _host: &HostSnapshot) -> bool {
            let mut changed = false;
            for question in self.asked.drain(..) {
                changed |= shell.park_question(question);
            }
            changed
        }
        fn painted(&mut self, _shell: &mut Shell, _host: &HostSnapshot) -> bool {
            self.log.borrow_mut().push("painted");
            false
        }
        fn next_deadline(&self) -> Option<u64> {
            self.deadline
        }
        fn idle(&mut self, _shell: &mut Shell, _host: &HostSnapshot) -> bool {
            self.deadline = None;
            self.log.borrow_mut().push("idle");
            self.idle_changes
        }
    }

    // --- the scene --------------------------------------------------------

    struct Scene {
        host: HostSnapshot,
        view: dashboard::HostSnapshot,
        chat: Option<ChatView>,
        keys_state: KeysState,
        system_state: SystemLogState,
        /// `TurnState::busy_since` — the turn in flight, when one is running.
        busy: Option<u64>,
        /// The shell's scroll offset, as of the last sync.
        scroll: i64,
        /// The window's height, as of the last resize.
        rows: usize,
    }

    /// The one persona both test scenes mount: `robbie`, complete.
    fn robbie() -> snapshot::PersonaSnapshot {
        use crate::persona_complete::{PersonaCompleteness, WizardStep};
        snapshot::PersonaSnapshot {
            name: "robbie".to_string(),
            dir: "/tmp/personas/robbie".to_string(),
            is_default: true,
            autostart: true,
            autostart_mode: "login".to_string(),
            autostart_via_default: false,
            chain: Vec::new(),
            native_keys: Vec::new(),
            resolved_harness: None,
            brain_configured: false,
            channels: vec!["cli only".to_string()],
            voice_provider: None,
            voice_key_env: None,
            voice_name: None,
            voice_hears: false,
            identity: snapshot::IdentitySnapshot {
                files: Vec::new(),
                description: None,
            },
            channel_details: Vec::new(),
            nightly: None,
            secret_names: None,
            mcp_servers: None,
            memory: snapshot::MemorySnapshot {
                db_path: "/tmp/personas/robbie/memory.sqlite".to_string(),
                db_bytes: Some(1024),
                journal_rows: None,
                oldest_journal_day: None,
                drawer_counts: None,
                kb_notes: None,
                kb_links: None,
                embedding: None,
                indexed_in_space: None,
                indexed_total: None,
            },
            completeness: PersonaCompleteness {
                persona: "robbie".to_string(),
                complete: true,
                requirements: Vec::new(),
                resume_at: WizardStep::Done,
            },
            config_sources: None,
        }
    }

    impl Scene {
        fn new(chat: Option<ChatView>) -> Self {
            let host = HostSnapshot {
                version: crate::version::VERSION.to_string(),
                service_active: None,
                update_channel: "stable".to_string(),
                default_persona: "robbie".to_string(),
                personas_dir: "/tmp/personas".to_string(),
                personas: vec![robbie()],
            };
            let view = crate::tui::app_scene::dashboard_host(&host, None);
            Scene {
                host,
                view,
                chat,
                keys_state: KeysState::default(),
                system_state: SystemLogState::default(),
                busy: None,
                scroll: 0,
                rows: ROWS,
            }
        }
    }

    impl DriverScene for Scene {
        fn sync(&mut self, shell: &Shell, _now_ms: u64) {
            self.scroll = shell.states.chat.scroll;
            if let Some(chat) = self.chat.as_mut() {
                chat.input = shell.states.chat.input.text.clone();
                chat.cursor = shell.states.chat.input.cursor;
            }
        }
        fn resize(&mut self, rows: usize) {
            self.rows = rows;
        }
        fn persona_present(&self) -> bool {
            true
        }
        fn host(&self) -> &HostSnapshot {
            &self.host
        }
        fn dispatch_env(&self) -> DispatchEnv<'_> {
            DispatchEnv {
                personas: &self.view.personas,
                keys_rows: &[],
                mcp_servers: &[],
                system: SystemScope {
                    body_rows: 10,
                    filtered_len: 0,
                    types: &[],
                    personas: &[],
                    source_count: 0,
                },
                configure: None,
                inbox: "/tmp/inbox",
                rows: self.rows,
            }
        }
        fn render_env(&self) -> RenderEnv<'_> {
            RenderEnv {
                version: crate::version::VERSION,
                host: &self.view,
                persona: self.view.personas.first(),
                chat: self.chat.as_ref(),
                chat_runtime: ChatRuntime {
                    scroll: self.scroll,
                    ..ChatRuntime::default()
                },
                configure: None,
                configure_status: None,
                keys: None,
                system: None,
                system_logs: None,
                doctor_report: None,
                doctor_status: &[],
                doctor_running: false,
                platform: Platform::Linux,
                mcp_servers: &[],
                archive_count: None,
                editor: None,
                wizard: None,
                create_persona: None,
                dashboard_cursor: 0,
                configure_cursor: 0,
                keys_state: &self.keys_state,
                system_state: &self.system_state,
                doctor_offset: 0,
                mcp_cursor: 0,
                new_persona_cursor: 0,
                confirm_state: None,
                ask_state: None,
                choose_cursor: None,
                search_state: None,
                brain_test_state: None,
                brain_test_spinner: "",
                reembed_elapsed_ms: 0.0,
            }
        }
        fn busy_since(&self) -> Option<u64> {
            self.busy
        }
    }

    fn mounted() -> Driver {
        Driver::new(
            RouterOptions {
                start_persona: Some("robbie".to_string()),
                default_persona: "robbie".to_string(),
                ..Default::default()
            },
            COLS,
            ROWS,
        )
    }

    fn chat_scene() -> Scene {
        Scene::new(Some(ChatView::new("robbie", "stable")))
    }

    /// The answer the host sends when the mount's session open succeeds: the
    /// first open takes token 1.
    fn opened() -> Option<Wake> {
        Some(Wake::Answer(HostAnswer::SessionOpened {
            token: 1,
            persona: "robbie".to_string(),
            result: Ok(()),
        }))
    }

    fn quit() -> Option<Wake> {
        Some(Wake::Input("\u{11}".to_string()))
    }

    #[test]
    fn a_fresh_install_paints_the_wizard_on_the_very_first_frame() {
        // No phantom yet: the router opens on the wizard, and the loop must
        // mount the screen BEFORE the scene copies the shell's state — the
        // first frame is the wizard, never the `no phantom selected`
        // placeholder (the order `paint` runs is what this pins).
        let empty = HostSnapshot {
            version: crate::version::VERSION.to_string(),
            service_active: None,
            update_channel: "stable".to_string(),
            default_persona: "phantom".to_string(),
            personas_dir: "/tmp/personas".to_string(),
            personas: Vec::new(),
        };
        let mut scene = crate::tui::app_scene::AppScene::new(empty, "/tmp/inbox", ROWS);
        let mut host = Host::default();
        let mut port = Port::new(1_000, Vec::new());
        let mut driver = Driver::new(
            RouterOptions {
                default_persona: "phantom".to_string(),
                ..Default::default()
            },
            COLS,
            ROWS,
        );

        driver.paint(&mut scene, &mut host, &mut port);

        let first = port.written.concat();
        assert!(
            !first.contains("no phantom selected"),
            "the first frame must be the wizard, got {first:?}"
        );
        let wizard = driver
            .shell
            .states
            .wizard
            .as_ref()
            .expect("the wizard is mounted before the frame");
        assert_eq!(
            wizard.name_request().initial.as_deref(),
            Some(""),
            "a fresh install starts with an empty name box, never the default phantom"
        );
    }

    #[test]
    fn a_resize_moves_the_scenes_row_budget() {
        let mut scene = chat_scene();
        let mut host = Host::default();
        let mut port = Port::new(
            1_000,
            vec![
                Some(Wake::Resize {
                    cols: COLS,
                    rows: 24,
                }),
                quit(),
            ],
        );
        let mut driver = mounted();
        assert_eq!(driver.run(&mut scene, &mut host, &mut port), 0);
        assert_eq!(scene.rows, 24);
        assert_eq!(scene.dispatch_env().rows, 24);
    }

    #[test]
    fn the_loop_waits_no_longer_than_the_host_deadline_and_paints_idle_changes() {
        let mut scene = chat_scene();
        let mut host = Host {
            deadline: Some(6_000),
            idle_changes: true,
            ..Host::default()
        };
        let mut port = Port::new(1_000, vec![None, quit()]);
        let mut driver = mounted();
        assert_eq!(driver.run(&mut scene, &mut host, &mut port), 0);
        // The wait was capped by the host's own deadline (6_000 - 1_000).
        assert_eq!(port.timeouts[0], Some(5_000));
        // The deadline, not a wake, ended the wait: the host ran its idle
        // work and the change it reported was painted on the next frame.
        assert_eq!(*host.log.borrow(), vec!["idle", "painted"]);
        // With the deadline cleared the next wait has no deadline again.
        assert_eq!(port.timeouts[1], None);
    }

    #[test]
    fn an_idle_that_changes_nothing_does_not_repaint() {
        let mut scene = chat_scene();
        let mut host = Host {
            deadline: Some(6_000),
            ..Host::default()
        };
        let mut port = Port::new(1_000, vec![None, quit()]);
        let mut driver = mounted();
        assert_eq!(driver.run(&mut scene, &mut host, &mut port), 0);
        assert_eq!(port.timeouts[0], Some(5_000));
        assert_eq!(*host.log.borrow(), vec!["idle"]);
    }

    #[test]
    fn the_first_frame_is_painted_before_any_wake_and_quit_ends_the_loop() {
        let mut scene = chat_scene();
        let mut host = Host::default();
        let mut port = Port::new(1_000, vec![quit()]);
        let mut driver = mounted();
        assert_eq!(driver.run(&mut scene, &mut host, &mut port), 0);
        // The mount render painted the opening frame before any key arrived...
        assert!(!port.written.is_empty(), "the mount frame must paint");
        // ...and the mount effect started the session open.
        assert_eq!(host.opened, vec![(1, "robbie".to_string())]);
        // ^q asked no host command for itself.
        assert!(host.commands.is_empty());
    }

    #[test]
    fn the_opened_session_turns_the_opening_frame_into_the_chat_screen() {
        let mut scene = chat_scene();
        let mut host = Host::default();
        let mut port = Port::new(1_000, vec![opened(), quit()]);
        let mut driver = mounted();
        driver.run(&mut scene, &mut host, &mut port);
        assert_eq!(driver.shell.router.session_persona(), Some("robbie"));
        assert_eq!(driver.shell.router.screen(), crate::tui::app::Screen::Chat);
        // Two distinct paints: the opening frame, then the chat frame on the
        // answer.
        assert!(port.written.len() >= 2);
    }

    #[test]
    fn a_command_is_performed_before_the_frame_is_painted() {
        let mut scene = chat_scene();
        let mut host = Host::default();
        // "hi\r" in one read: the text lands, Return asks for the send.
        let mut port = Port::new(
            1_000,
            vec![opened(), Some(Wake::Input("hi\r".to_string())), quit()],
        );
        let mut driver = mounted();
        driver.run(&mut scene, &mut host, &mut port);
        assert_eq!(
            host.commands,
            vec![HostCommand::ChatSend {
                text: "hi".to_string(),
                attached: "hi".to_string(),
            }]
        );
        assert_eq!(driver.shell.states.chat.input.text, "");
    }

    #[test]
    fn the_work_a_command_left_runs_after_its_frame_is_on_the_terminal() {
        let mut scene = chat_scene();
        let mut host = Host::default();
        let mut port = Port::new(
            1_000,
            vec![
                opened(),
                Some(Wake::Input("hi".to_string())),
                Some(Wake::Input("\r".to_string())),
                quit(),
            ],
        );
        port.log = host.log.clone();
        let mut driver = mounted();
        assert_eq!(driver.run(&mut scene, &mut host, &mut port), 0);
        let log = host.log.borrow();
        let sent = log.iter().position(|at| *at == "command").unwrap();
        assert_eq!(log[sent..sent + 3], ["command", "write", "painted"]);
    }

    #[test]
    fn a_command_that_asks_to_quit_ends_the_loop_without_another_wake() {
        let mut scene = chat_scene();
        let mut host = Host {
            quit_on_command: true,
            ..Host::default()
        };
        // The quit wake after the send is never reached: /quit ends the loop
        // the moment the command runs.
        let mut port = Port::new(
            1_000,
            vec![opened(), Some(Wake::Input("hi\r".to_string())), quit()],
        );
        let mut driver = mounted();
        assert_eq!(driver.run(&mut scene, &mut host, &mut port), 0);
        assert_eq!(host.commands.len(), 1);
        assert_eq!(port.wakes.len(), 1, "the quit wake must never be read");
        assert!(!driver.shell.router.take_quit_request());
    }

    #[test]
    fn a_chat_render_writes_its_refs_back_and_a_clamped_offset_repaints() {
        let mut scene = chat_scene();
        let mut host = Host::default();
        let mut port = Port::new(1_000, vec![opened(), quit()]);
        let mut driver = mounted();
        // Scrolled far past the transcript's top: the chat render clamps to 0
        // and the loop must write that back into the scroll state.
        driver.shell.states.chat.scroll = 1 << 50;
        driver.run(&mut scene, &mut host, &mut port);
        assert_eq!(driver.shell.states.chat.scroll, 0);
        // page/prompt_width were written by the chat render before the next
        // key (the values the transcript geometry yields).
        assert!(driver.shell.states.chat.page > 0);
        assert!(driver.shell.states.chat.prompt_width > 0);
    }

    #[test]
    fn a_lone_escape_is_flushed_on_the_tick_before_any_more_input() {
        let mut scene = chat_scene();
        let mut host = Host::default();
        // ^s opens the settings screen; a bare ESC sits pending until the
        // next macrotask, which the loop runs as the timer at the top of its
        // next pass — BEFORE it waits for more input — so the dashboard is
        // already back on the chat screen when the next chunk ("^q") arrives.
        let mut port = Port::new(
            1_000,
            vec![
                opened(),
                Some(Wake::Input("\u{13}".to_string())),
                Some(Wake::Input("\u{1b}".to_string())),
                quit(),
            ],
        );
        let mut driver = mounted();
        driver.run(&mut scene, &mut host, &mut port);
        // Had the escape not flushed before "^q" was read, the app would
        // still be sitting on the dashboard.
        assert_eq!(driver.shell.router.screen(), crate::tui::app::Screen::Chat);
    }

    #[test]
    fn a_busy_turn_bounds_the_wait_by_the_spinner_tick() {
        let mut scene = chat_scene();
        scene.busy = Some(1_000);
        let mut host = Host::default();
        // The turn is running: the spinner ticks in 80 ms, so the wait may be
        // no longer than that. The scripted timeout then lets the tick paint.
        let mut port = Port::new(1_000, vec![opened(), None, quit()]);
        let mut driver = mounted();
        driver.run(&mut scene, &mut host, &mut port);
        assert!(port.timeouts.contains(&Some(80)));
    }

    #[test]
    fn a_job_answer_lands_in_the_effects_and_repaints() {
        let mut scene = chat_scene();
        let mut host = Host::default();
        let mut port = Port::new(
            1_000,
            vec![
                opened(),
                Some(Wake::Answer(HostAnswer::ServiceProbed(Some(true)))),
                quit(),
            ],
        );
        let mut driver = mounted();
        driver.run(&mut scene, &mut host, &mut port);
        assert_eq!(driver.shell.effects.service_active(), Some(true));
    }

    #[test]
    fn an_idle_wait_has_no_deadline() {
        let mut scene = chat_scene();
        let mut host = Host::default();
        let mut port = Port::new(1_000, vec![opened(), quit()]);
        let mut driver = mounted();
        driver.run(&mut scene, &mut host, &mut port);
        // Nothing is due after the chat settles: the last wait passed None.
        assert!(port.timeouts.contains(&None));
    }

    #[test]
    fn a_failed_session_open_sets_the_notice_and_keeps_running() {
        let mut scene = chat_scene();
        let mut host = Host::default();
        // The session open the mount effect started (token 1) fails; the app
        // must stay quittable and say why.
        let mut port = Port::new(
            1_000,
            vec![
                Some(Wake::Answer(HostAnswer::SessionOpened {
                    token: 1,
                    persona: "robbie".to_string(),
                    result: Err("boom".to_string()),
                })),
                quit(),
            ],
        );
        let mut driver = mounted();
        assert_eq!(driver.run(&mut scene, &mut host, &mut port), 0);
        assert_eq!(
            driver.shell.router.notice(),
            Some("could not open robbie: boom")
        );
        assert_eq!(driver.shell.router.session_persona(), None);
    }

    /// Twenty messages: taller than the transcript window.
    fn tall_scene() -> Scene {
        use crate::tui::transcript_store::{ChatMessage, ChatRole};
        let mut scene = chat_scene();
        let view = scene.chat.as_mut().unwrap();
        view.messages = (0..60)
            .map(|i| {
                std::rc::Rc::new(ChatMessage::new(
                    ChatRole::User,
                    format!("message {i}"),
                    0.0,
                ))
            })
            .collect();
        scene
    }

    #[test]
    fn typed_text_reaches_the_painted_frame() {
        let mut scene = chat_scene();
        let mut host = Host::default();
        let mut port = Port::new(
            1_000,
            vec![opened(), Some(Wake::Input("hello".to_string())), quit()],
        );
        let mut driver = mounted();
        driver.run(&mut scene, &mut host, &mut port);
        assert_eq!(driver.shell.states.chat.input.text, "hello");
        assert!(port.written.last().unwrap().contains("hello"));
    }

    #[test]
    fn page_up_scrolls_the_transcript_and_stays_scrolled() {
        let mut scene = tall_scene();
        let mut host = Host::default();
        let mut port = Port::new(
            1_000,
            vec![opened(), Some(Wake::Input("\u{1b}[5~".to_string())), quit()],
        );
        let mut driver = mounted();
        driver.run(&mut scene, &mut host, &mut port);
        assert!(driver.shell.states.chat.scroll > 0);
    }

    #[test]
    fn a_question_parked_on_a_wake_draws_and_the_next_key_answers_it() {
        use crate::tui::confirm::ConfirmRequest;
        use crate::tui::question_queue::ScreenQuestion;
        let mut scene = chat_scene();
        let mut host = Host::default();
        // A flow's worker thread asks a yes/no while the loop sleeps; the
        // question is parked on the wake, painted, and 'y' answers it.
        host.asked.push(ScreenQuestion::Confirm(ConfirmRequest {
            title: "apply this?".to_string(),
            ..ConfirmRequest::default()
        }));
        let mut port = Port::new(
            1_000,
            vec![
                opened(),
                Some(Wake::Changed),
                Some(Wake::Input("y".to_string())),
                quit(),
            ],
        );
        let mut driver = mounted();
        driver.run(&mut scene, &mut host, &mut port);
        assert!(
            port.written.iter().any(|w| w.contains("apply this?")),
            "the parked question was painted"
        );
        assert!(host.commands.contains(&HostCommand::Confirm(true)));
    }

    #[test]
    fn a_key_typed_before_the_question_was_painted_does_not_answer_it() {
        use crate::tui::confirm::ConfirmRequest;
        use crate::tui::question_queue::ScreenQuestion;
        let mut scene = chat_scene();
        let mut host = Host::default();
        host.asked.push(ScreenQuestion::Confirm(ConfirmRequest {
            title: "apply this?".to_string(),
            ..ConfirmRequest::default()
        }));
        // The key was queued ahead of the question's own wake.
        let mut port = Port::new(
            1_000,
            vec![
                Some(Wake::Input("y".to_string())),
                Some(Wake::Changed),
                quit(),
            ],
        );
        let mut driver = mounted();
        driver.run(&mut scene, &mut host, &mut port);
        assert!(!host.commands.contains(&HostCommand::Confirm(true)));
        assert!(port.written.iter().any(|w| w.contains("apply this?")));
    }

    #[test]
    fn a_chat_token_and_a_resize_wake_the_loop() {
        let mut scene = tall_scene();
        let mut host = Host::default();
        let mut port = Port::new(
            1_000,
            vec![
                opened(),
                Some(Wake::Changed),
                Some(Wake::Resize { cols: 80, rows: 24 }),
                quit(),
            ],
        );
        let mut driver = mounted();
        driver.run(&mut scene, &mut host, &mut port);
        // Opening frame, chat frame, resized frame; the unchanged wake is
        // diffed away.
        assert_eq!(port.written.len(), 3);
    }
}
