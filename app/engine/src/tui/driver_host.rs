//! The production [`DriverHost`]: what the loop's host commands do to the
//! real engine (item 14b, `App.tsx`'s handlers and effects).
//!
//! [`super::driver::Driver`] walks the loop and hands each [`HostCommand`] to
//! its host; this module is that host in production. It owns the pieces the
//! pure app layer cannot:
//!
//! - the effects host ([`EngineHost`]): `open_session`, `gather_status`,
//!   `probe_service`, `run_doctor`, each answering through the loop's own
//!   answer channel (the mount pumps it onto `Wake::Answer`);
//! - the question pump of the flow on its `tui-flow` thread
//!   ([`QuestionPump`]): [`RuntimeHost::wake`] drains it onto the shell
//!   (`Shell::park_question`), and a question's answer goes back through
//!   [`QuestionPump::answer_command`] from [`RuntimeHost::command`];
//! - the chat session: `ChatSend` / `ChatAbort` run [`app_commands`]'s chat
//!   family on the session the effects hold ([`AppEffects::session`]), the
//!   turn is spawned on its `tui-turn` worker ([`super::turn_worker`]) after
//!   the command's frame is on the terminal, its events are applied in
//!   `wake`, the prompt queued behind an ended turn is started the same way,
//!   and `afterSend` (`/update`, `/restart`) waits for the frame too;
//! - the chat view the scene paints ([`super::app_scene::ChatMirror`]): the
//!   session's transcript and the running turn are copied into the shared
//!   cell the scene reads on every sync.
//!
//! Ordering rules the loop's step list decides:
//!
//! - a flow's `CreatedPersona` / `BrainLanded` bumps the effects' refresh
//!   nonce BEFORE the landing is parked (`await refresh()` before
//!   `setPersonaName` in `App.tsx`); the scene re-reads `hostSnapshot()` in
//!   the sync the next paint performs, so the new persona is listed when the
//!   frame resolves the selected phantom against it;
//! - `BrainLanded` also reloads the open session's harness chain
//!   (`refreshChatBrain`) before the landing, never masking the flow's own
//!   notice when the reload fails;
//! - an `Ended` turn hands back the prompt queued behind it
//!   (`ChatSession::finish_turn`), which is begun (`begin_turn`, for `/status`
//!   and `/stop`) and spawned again;
//! - a worker abandoned without draining `Ended` (session closed, persona
//!   switched, the app leaving) has its turn's signal aborted so it does not
//!   finish into memory with nobody to show it;
//! - a removed persona is no longer selected once its flow ends: the
//!   selection hands over to the host's default phantom (`onRemove`'s
//!   `setPersonaName(current => current === name ? defaultPersona : current)`);
//! - an open chat session also arms the hold-relay poll
//!   ([`ChatSession::poll_hold_relay`] every `HOLD_RELAY_POLL_MS`, the TS
//!   `startHoldRelay` timer): the host publishes the next poll as its own
//!   deadline ([`DriverHost::next_deadline`]) and runs it from
//!   [`DriverHost::idle`], so a judge hold anywhere for this persona becomes
//!   a system line in the TUI chat even while the loop is idle. It stops
//!   when the session closes.
//!
//! The MCP screen's rows are wired: Configure → MCP reads the registry off
//! disk (`mcp_row::load_mcp_servers`), `t` / `a` run each probe on its own
//! `tui-mcp-probe` worker and land the verdict by name when the worker wakes
//! the loop, and `d` runs the two confirms on a flow
//! (`mcp_row::start_remove_mcp_server`). The OpenClaw import and archive
//! restore run on [`super::persona_import`]: the questions, the CLI's own
//! write paths, the landing, the wizard's Brain steps for the import from the
//! wizard, and the restart offer.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

use super::app::{Screen, View};
use super::app_commands::{self, ChatSent};
use super::app_dispatch::HostCommand;
use super::app_host::EffectsHost;
use super::app_mcp;
use super::app_scene::{ChatMirror, SharedChat, TurnActivity};
use super::app_shell::Shell;
use super::autostart_row::{self, AutostartTarget};
use super::brain_row;
use super::channels_row;
use super::chat::ChatView;
use super::chat_session::ChatSession;
use super::configure::{ConfigureAction, ConfigureTarget};
use super::create_persona_routes;
use super::decision_model_row;
use super::driver::{DriverHost, Wake};
use super::engine_host::EngineHost;
use super::keys_row;
use super::mcp::McpAction;
use super::mcp_flow::ProbeResult;
use super::mcp_row::{self, McpProbe};
use super::memory_row;
use super::persona_import;
use super::persona_routes;
use super::question_queue::{QuestionPump, ScreenQuestion};
use super::snapshot::{HostSnapshot, PersonaSnapshot};
use super::turn_runner::{ChatEvent, TurnStart};
use super::turn_worker::{self, TurnMessage, TurnWorker};
use super::voice_row;
use crate::channels::commands::AfterSend;
use crate::turn::hold_relay::HOLD_RELAY_POLL_MS;

/// The production [`DriverHost`] over the real engine.
pub struct RuntimeHost {
    engine: EngineHost,
    /// The loop's wake sender: a flow's question, a turn's event and a turn
    /// ending all send [`Wake::Changed`] so the loop parks or applies them.
    waker: Sender<Wake>,
    /// The flow currently asking screens, if one is running.
    pump: Option<QuestionPump>,
    /// The chat view and turn activity the scene paints.
    chat: SharedChat,
    /// The wall clock (`Date.now()`) for the chat commands and the turn's
    /// activity clock; injectable for tests.
    clock: Box<dyn Fn() -> u64>,
    /// The turn worker of the session in `session_token`, while one runs.
    turn: Option<TurnWorker>,
    /// The session token the chat view and the turn worker belong to.
    session_token: Option<u64>,
    /// `/update` and `/restart`: run once the reply's frame is painted.
    after_send: Option<AfterSend>,
    /// A turn a command started: spawned once its frame is painted.
    pending_turn: Option<TurnStart>,
    /// `RemovePersona(name)`'s flow: the selection hands over to the host's
    /// default phantom when the flow ends and the directory is gone.
    removing: Option<String>,
    /// The next hold-relay poll (`HOLD_RELAY_POLL_MS` after the session
    /// opened or the last poll); `None` while no chat session is held. The
    /// loop's own deadline ([`DriverHost::next_deadline`]).
    hold_poll_at: Option<u64>,
    /// The probe a row's `t` / `a` runs: the live hub in the app
    /// ([`mcp_row::LiveMcpProbe`]), a scripted answer in a test. Shared with
    /// the `tui-mcp-probe` worker.
    probe: Arc<dyn McpProbe>,
    /// One probe's verdict on its way back from its worker: the row it was
    /// asked for, and what the probe answered.
    probe_tx: Sender<(String, Result<ProbeResult, String>)>,
    probe_rx: Receiver<(String, Result<ProbeResult, String>)>,
}

impl RuntimeHost {
    /// The host over the engine's effects host. `waker` is the loop's wake
    /// sender (`TerminalPort::waker`), `chat` the cell shared with the scene
    /// ([`super::app_scene::AppScene::with_chat_mirror`]).
    pub fn new(engine: EngineHost, waker: Sender<Wake>, chat: SharedChat) -> Self {
        let (probe_tx, probe_rx) = mpsc::channel();
        RuntimeHost {
            engine,
            waker,
            pump: None,
            chat,
            clock: Box::new(|| crate::js::now_ms() as u64),
            turn: None,
            session_token: None,
            after_send: None,
            pending_turn: None,
            removing: None,
            hold_poll_at: None,
            probe: Arc::new(mcp_row::LiveMcpProbe),
            probe_tx,
            probe_rx,
        }
    }

    /// The MCP probe the rows run (tests).
    pub fn with_prober(mut self, prober: impl McpProbe) -> Self {
        self.probe = Arc::new(prober);
        self
    }

    /// The wall clock the chat commands and turn activity read (tests).
    pub fn with_clock(mut self, clock: impl Fn() -> u64 + 'static) -> Self {
        self.clock = Box::new(clock);
        self
    }

    /// The flow pump, for tests that drive questions without a real row.
    #[cfg(test)]
    pub(crate) fn set_pump(&mut self, pump: QuestionPump) {
        self.pump = Some(pump);
    }

    /// The effects host behind this host (tests inspect the held sessions).
    #[cfg(test)]
    pub(crate) fn engine(&self) -> &EngineHost {
        &self.engine
    }

    fn now(&self) -> u64 {
        (self.clock)()
    }

    /// The loop's wake callback for a flow: every question wakes it so the
    /// question is parked before the next key is read.
    fn wake_changed(&self) -> impl Fn() + Send + 'static {
        let waker = self.waker.clone();
        move || {
            let _ = waker.send(Wake::Changed);
        }
    }

    /// The session the effects hold for `token`.
    fn session_mut(&mut self, token: u64) -> Option<&mut ChatSession> {
        self.engine.session_mut(token)
    }

    /// The effects' live session token and persona.
    fn active_session(shell: &Shell) -> Option<(u64, String)> {
        shell
            .effects
            .session()
            .map(|(token, persona)| (token, persona.to_string()))
    }

    /// Stop a turn worker the host is abandoning: its turn's signal is
    /// aborted (`"stop"`, the reason `^c` records) so the detached thread
    /// does not finish the turn into memory with no consumer.
    fn abandon_worker(&mut self) {
        if self.turn.take().is_none() {
            return;
        }
        if let Some(token) = self.session_token {
            if let Some(session) = self.engine.session(token) {
                if let Some(signal) = session.runner().active_signal() {
                    signal.abort_with_reason("stop");
                }
            }
        }
    }

    /// Apply every turn message waiting on the worker: the events into the
    /// session, and on `Ended` finish the turn and start the prompt queued
    /// behind it. Returns whether anything changed.
    fn drain_turn(&mut self, shell: &Shell) -> bool {
        let mut messages: Vec<TurnMessage> = Vec::new();
        if let Some(worker) = &self.turn {
            while let Some(message) = worker.try_next() {
                messages.push(message);
            }
        }
        if messages.is_empty() {
            return false;
        }
        let now = self.now();
        let token = Self::active_session(shell).map(|(token, _)| token);
        let mut changed = false;
        for message in messages {
            match message {
                TurnMessage::Event(event) => {
                    if let Some(token) = token {
                        if let Some(session) = self.session_mut(token) {
                            session.apply_turn_event(event, now);
                            changed = true;
                        }
                    }
                }
                TurnMessage::Ended => {
                    self.turn = None;
                    changed = true;
                    if let Some(token) = token {
                        let next = self
                            .session_mut(token)
                            .and_then(|session| session.finish_turn(now));
                        if let Some(next) = next {
                            self.start_turn(token, next, now);
                        }
                    }
                    break;
                }
            }
        }
        changed
    }

    /// Begin the turn (`begin_turn`: `/status`'s start, `/stop`'s handle) and
    /// run it on its `tui-turn` worker. A worker that cannot start answers
    /// the turn with its error and still settles it (the TS `catch`/`finally`
    /// around `for await`), starting any prompt queued behind it.
    fn start_turn(&mut self, token: u64, start: TurnStart, now: u64) {
        let job = match self.session_mut(token) {
            Some(session) => {
                session.begin_turn(&start.signal, now);
                session.turn_job(&start.text, start.signal.clone())
            }
            None => return,
        };
        let notify = self.wake_changed();
        match turn_worker::spawn(job, notify) {
            Ok(worker) => self.turn = Some(worker),
            Err(message) => {
                let next = self.session_mut(token).and_then(|session| {
                    session.apply_turn_event(ChatEvent::Error(message), now);
                    session.finish_turn(now)
                });
                if let Some(next) = next {
                    self.start_turn(token, next, now);
                }
            }
        }
    }

    /// Copy the session's live transcript and turn activity into the shared
    /// chat cell the scene paints. Returns whether the cell changed.
    fn sync_chat(&mut self, shell: &Shell) -> bool {
        let active = Self::active_session(shell);
        let token = active.as_ref().map(|(token, _)| *token);
        if token != self.session_token {
            // A persona switch or a close: the worker belongs to the session
            // that is going.
            self.abandon_worker();
            self.session_token = token;
        }
        // The hold-relay poll (`startHoldRelay`) runs while a session is held
        // and stops with it: armed on the first sync that finds one, one
        // deadline per interval until none is left.
        let held = token.is_some_and(|token| self.engine.session(token).is_some());
        match (held, self.hold_poll_at) {
            (true, None) => self.hold_poll_at = Some(self.now() + HOLD_RELAY_POLL_MS as u64),
            (false, Some(_)) => self.hold_poll_at = None,
            _ => {}
        }
        let next = match &active {
            Some((token, persona)) => self.engine.session(*token).map(|session| {
                let mut view = ChatView::new(persona, "");
                view.messages = session.transcript().snapshot().to_vec();
                let turn = session.turn().get_snapshot();
                let busy = turn.busy.then(|| TurnActivity {
                    since_ms: turn.busy_since.unwrap_or_else(|| self.now()),
                    activity: turn.activity.clone(),
                });
                ChatMirror {
                    chat: Some(view),
                    busy,
                }
            }),
            None => None,
        }
        .unwrap_or_default();

        let mut mirror = self.chat.borrow_mut();
        if *mirror == next {
            return false;
        }
        *mirror = next;
        true
    }

    /// Reload the open session's harness chain (`refreshChatBrain`): the
    /// brain rows just wrote a new chain, and a chat that keeps the old one
    /// answers with the pre-configuration harness. A reload that fails is
    /// logged and never masks the flow's own notice.
    fn refresh_chat_brain(&mut self, shell: &Shell) {
        let Some((token, persona)) = Self::active_session(shell) else {
            return;
        };
        let loaded = match crate::config::load_for_persona(&persona) {
            Ok(config) => config,
            Err(error) => {
                crate::log::warn(
                    "tui: could not refresh the chat harness chain",
                    &[("error", serde_json::Value::String(error.to_string()))],
                );
                return;
            }
        };
        if let Some(session) = self.session_mut(token) {
            session.reload_harnesses(loaded);
        }
    }

    /// Park one flow question on the shell; a landing that depends on a
    /// write (`CreatedPersona`, `BrainLanded`) refreshes first.
    fn park_flow_question(
        &mut self,
        shell: &mut Shell,
        host: &HostSnapshot,
        question: ScreenQuestion,
    ) -> bool {
        match &question {
            ScreenQuestion::CreatedPersona(_) => {
                // `await refresh(); setPersonaName(name)`: the scene re-reads
                // the snapshot in the sync before the next paint, so the new
                // phantom is listed when the frame resolves its selection.
                shell.effects.refresh();
            }
            ScreenQuestion::BrainLanded { .. } => {
                self.refresh_chat_brain(shell);
                shell.effects.refresh();
            }
            ScreenQuestion::FlowDone(_) => {
                if let Some(name) = self.removing.take() {
                    let gone = !Path::new(&host.personas_dir).join(&name).is_dir();
                    if gone && shell.router.persona_name() == name {
                        shell.router.set_persona(host.default_persona.clone());
                    }
                }
            }
            _ => {}
        }
        shell.park_question(question)
    }

    /// Route a Configure row's action.
    fn configure_row(&mut self, shell: &mut Shell, host: &HostSnapshot, action: ConfigureAction) {
        let Some(persona) = selected_persona(host, shell.router.persona_name()) else {
            return;
        };
        let name = persona.name.clone();
        let wake = self.wake_changed();
        let pump = match action {
            ConfigureAction::Back => None,
            ConfigureAction::EditIdentity => {
                let files = persona_routes::identity_rows(&persona.identity.files);
                persona_routes::start_edit_identity(shell, name, files, wake)
            }
            ConfigureAction::ChangeBrain => brain_row::start_change_brain(shell, name, wake),
            ConfigureAction::ChangeChannels => {
                channels_row::start_change_channels(shell, name, wake)
            }
            ConfigureAction::ChangeAutostart => {
                let target = AutostartTarget {
                    name,
                    autostart: persona.autostart,
                    autostart_mode: persona.autostart_mode.clone(),
                    is_default: persona.is_default,
                    autostart_via_default: persona.autostart_via_default,
                };
                autostart_row::start_change_autostart(shell, target, wake)
            }
            ConfigureAction::MakeDefault => persona_routes::start_change_default_persona(
                shell,
                name,
                persona.is_default,
                host.personas.len(),
                host.default_persona.clone(),
                wake,
            ),
            ConfigureAction::ToggleRelease => persona_routes::start_change_release_channel(
                shell,
                name,
                host.update_channel.clone(),
                wake,
            ),
            ConfigureAction::Open(target) => match target {
                ConfigureTarget::Memory => memory_row::start_change_memory(
                    shell,
                    name,
                    persona.memory.indexed_total.map(|v| v.max(0) as u64),
                    wake,
                ),
                ConfigureTarget::Voice => voice_row::start_change_voice(shell, name, wake),
                ConfigureTarget::Jev => {
                    decision_model_row::start_change_decision_model(shell, name, wake)
                }
                ConfigureTarget::Mcp => {
                    // `setMcpServers(undefined); go("mcp"); void
                    // loadMcpServers(persona.dir)`: the previous persona's
                    // servers must not flash as this one's, and the registry
                    // read is what fills the list. An unreadable registry
                    // lands its notice instead of a silently empty list.
                    shell.mcp_servers = None;
                    shell.router.open_mcp();
                    shell.states.enter_view(shell.router.view(true));
                    if let Some(notice) =
                        mcp_row::load_mcp_servers(&mut shell.mcp_servers, Path::new(&persona.dir))
                    {
                        shell.router.set_notice(&notice);
                    }
                    None
                }
            },
        };
        if let Some(pump) = pump {
            self.pump = Some(pump);
        }
    }

    /// Route one action of the MCP screen (`onTest` / `onTestAll` /
    /// `onDelete` in `App.tsx`).
    ///
    /// A probe flips its row to `probing` here so the frame can show which
    /// server is being waited on, then runs on a `tui-mcp-probe` worker —
    /// the probe reaches a stdio child or an HTTP endpoint under its own
    /// deadline, so the screen stays live and `^q` quittable meanwhile. The
    /// verdict lands by name when the worker wakes the loop ([`Self::wake`]).
    fn mcp_command(&mut self, shell: &mut Shell, host: &HostSnapshot, action: McpAction) {
        let Some(persona) = selected_persona(host, shell.router.persona_name()) else {
            return;
        };
        let dir = PathBuf::from(&persona.dir);
        match action {
            McpAction::Test(name) => {
                app_mcp::start_probe(&mut shell.mcp_servers, &name);
                self.spawn_probe(&dir, name);
            }
            // `for (const server of mcpServers ?? []) void
            // probeOneMcpServer(persona.dir, server.name)`: every row is
            // marked probing at once and the probes run side by side.
            McpAction::TestAll => {
                let names: Vec<String> = shell
                    .mcp_servers
                    .as_deref()
                    .unwrap_or(&[])
                    .iter()
                    .map(|row| row.name.clone())
                    .collect();
                for name in names {
                    app_mcp::start_probe(&mut shell.mcp_servers, &name);
                    self.spawn_probe(&dir, name);
                }
            }
            McpAction::Delete(name) => {
                let wake = self.wake_changed();
                let rows = shell.mcp_servers.clone().unwrap_or_default();
                if let Some(pump) = mcp_row::start_remove_mcp_server(
                    shell,
                    &persona.name,
                    &persona.dir,
                    rows,
                    &name,
                    wake,
                ) {
                    self.pump = Some(pump);
                }
            }
            // `Back` and `Cursor` never reach the host: the key dispatch
            // handles them on the router and the screen state.
            McpAction::Back | McpAction::Cursor(_) => {}
        }
    }

    /// Start one probe for the row named `name` on its own `tui-mcp-probe`
    /// worker; the verdict comes back on the probe channel and wakes the loop.
    fn spawn_probe(&self, persona_dir: &Path, name: String) {
        let probe = Arc::clone(&self.probe);
        let dir = persona_dir.to_path_buf();
        let tx = self.probe_tx.clone();
        let waker = self.waker.clone();
        let asked = name.clone();
        let spawned = std::thread::Builder::new()
            .name("tui-mcp-probe".to_string())
            .spawn(move || {
                // A probe that panics must not leave its row on `probing`:
                // TS catches the throw and marks the row bad.
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    probe.probe(&dir, &asked)
                }))
                .unwrap_or_else(|_| Err("the probe stopped unexpectedly".to_string()));
                let _ = tx.send((asked, result));
                let _ = waker.send(Wake::Changed);
            });
        if spawned.is_err() {
            // The probe never ran: its row must not stay `probing` forever.
            let _ = self
                .probe_tx
                .send((name, Err("could not start a worker thread".to_string())));
            let _ = self.waker.send(Wake::Changed);
        }
    }

    /// The launch `--prompt` seed (`Chat.tsx`'s mount effect, issue #575):
    /// taken exactly once, the moment the chat screen renders with its
    /// session open on the launch persona, and dispatched through the same
    /// split as Enter (a slash command runs as a command, anything else is a
    /// turn). `onSeedSent` comes before the trim: an empty seed is consumed
    /// too, and a remount never resends it.
    fn send_seed_prompt(&mut self, shell: &mut Shell, host: &HostSnapshot) -> bool {
        let present = selected_persona(host, shell.router.persona_name()).is_some();
        if shell.router.view(present) != View::Screen(Screen::Chat) {
            return false;
        }
        let Some(text) = shell.router.seed_prompt_for_session().map(str::to_string) else {
            return false;
        };
        shell.router.seed_sent();
        let text = text.trim().to_string();
        if text.is_empty() {
            return false;
        }
        let Some((token, _)) = Self::active_session(shell) else {
            return false;
        };
        let now = self.now();
        let command = HostCommand::ChatSend {
            text: text.clone(),
            attached: text,
        };
        if let Some(session) = self.session_mut(token) {
            match app_commands::chat_send(shell, session, &command, now) {
                ChatSent::NotMine | ChatSent::Done => {}
                ChatSent::AfterReply(after) => self.after_send = Some(after),
                ChatSent::Turn(start) => self.pending_turn = Some(start),
            }
        }
        self.sync_chat(shell)
    }
}

/// The persona a screen callback names: the router's persona resolved
/// against the snapshot, falling back to the first phantom (`persona` in
/// `App.tsx`).
fn selected_persona<'a>(host: &'a HostSnapshot, name: &str) -> Option<&'a PersonaSnapshot> {
    host.personas
        .iter()
        .find(|p| p.name == name)
        .or_else(|| host.personas.first())
}

impl EffectsHost for RuntimeHost {
    fn open_session(&mut self, token: u64, persona: &str) {
        self.engine.open_session(token, persona);
    }

    fn close_session(&mut self, token: u64) {
        if self.session_token == Some(token) {
            self.abandon_worker();
        }
        self.engine.close_session(token);
    }

    fn gather_status(&mut self, token: u64, persona: &str, chain: Option<&[String]>) {
        self.engine.gather_status(token, persona, chain);
    }

    fn probe_service(&mut self) {
        self.engine.probe_service();
    }

    fn run_doctor(&mut self, token: u64, persona: &str) {
        self.engine.run_doctor(token, persona);
    }
}

impl DriverHost for RuntimeHost {
    fn command(&mut self, shell: &mut Shell, host: &HostSnapshot, command: HostCommand) {
        match command {
            HostCommand::None | HostCommand::Quit => {}
            // A parked question's answer goes back to the flow that asked it.
            HostCommand::Confirm(_)
            | HostCommand::Ask(_)
            | HostCommand::Choose(_)
            | HostCommand::SearchList(_)
            | HostCommand::BrainTest(_) => {
                if let Some(pump) = &self.pump {
                    pump.answer_command(&command);
                }
            }
            HostCommand::RunDoctor(_) | HostCommand::DoctorRerun => {
                app_commands::doctor(shell, &mut self.engine, host, &command);
            }
            HostCommand::FileEditorSave { .. } => {
                app_commands::file_editor_save(shell, &command);
            }
            HostCommand::ChatAbort => {
                if let Some((token, _)) = Self::active_session(shell) {
                    if let Some(session) = self.session_mut(token) {
                        app_commands::chat_abort(session, &command);
                    }
                }
            }
            HostCommand::ChatSend { .. } => {
                let Some((token, _)) = Self::active_session(shell) else {
                    return;
                };
                let now = self.now();
                if let Some(session) = self.session_mut(token) {
                    match app_commands::chat_send(shell, session, &command, now) {
                        ChatSent::NotMine | ChatSent::Done => {}
                        // Both wait for the frame that shows the reply (or the
                        // prompt and its busy row) to reach the terminal.
                        ChatSent::AfterReply(after) => self.after_send = Some(after),
                        ChatSent::Turn(start) => self.pending_turn = Some(start),
                    }
                }
                // The frame the loop paints next must already carry the reply
                // (or the prompt and its busy row): `painted` runs `afterSend`
                // (`/restart`, `/update`) in the same call, before any repaint,
                // so a reply only copied there would never reach the terminal
                // before the process bounces.
                self.sync_chat(shell);
            }
            HostCommand::Configure(action) => self.configure_row(shell, host, action),
            HostCommand::Keys(action) => {
                let Some(persona) = selected_persona(host, shell.router.persona_name()) else {
                    return;
                };
                let name = persona.name.clone();
                let wake = self.wake_changed();
                if let Some(pump) = keys_row::start_keys_row(shell, name, action, wake) {
                    self.pump = Some(pump);
                }
            }
            HostCommand::RemovePersona(name) => {
                let autostarted = host
                    .personas
                    .iter()
                    .find(|p| p.name == name)
                    .map(|p| p.autostart)
                    .unwrap_or(false);
                let wake = self.wake_changed();
                if let Some(pump) = persona_routes::start_remove_persona(
                    shell,
                    name.clone(),
                    autostarted,
                    host.default_persona.clone(),
                    host.personas.len(),
                    wake,
                ) {
                    self.removing = Some(name);
                    self.pump = Some(pump);
                }
            }
            HostCommand::WizardFinish(answers) => {
                let wake = self.wake_changed();
                if let Some(pump) = create_persona_routes::start_wizard_finish(shell, answers, wake)
                {
                    self.pump = Some(pump);
                }
            }
            HostCommand::CreatePersonaFinish(answers) => {
                let wake = self.wake_changed();
                if let Some(pump) =
                    create_persona_routes::start_create_persona(shell, answers, wake)
                {
                    self.pump = Some(pump);
                }
            }
            HostCommand::ImportAgent { from_wizard } => {
                let existing: Vec<String> = host.personas.iter().map(|p| p.name.clone()).collect();
                // OpenClaw's own default workspace: prefilled only when it is
                // really there, so the common case is one Enter and a wrong
                // guess is never shown.
                let openclaw_default = {
                    let default = crate::paths::home().join(".openclaw").join("workspace");
                    default.exists().then(|| default.display().to_string())
                };
                let wake = self.wake_changed();
                if let Some(pump) = persona_import::start_import_agent(
                    shell,
                    from_wizard,
                    existing,
                    openclaw_default,
                    wake,
                ) {
                    self.pump = Some(pump);
                }
            }
            HostCommand::RestoreArchived => {
                let existing: Vec<String> = host.personas.iter().map(|p| p.name.clone()).collect();
                let wake = self.wake_changed();
                if let Some(pump) = persona_import::start_restore_archived(
                    shell,
                    host.personas_dir.clone(),
                    existing,
                    wake,
                ) {
                    self.pump = Some(pump);
                }
            }
            HostCommand::Mcp(action) => self.mcp_command(shell, host, action),
        }
    }

    fn wake(&mut self, shell: &mut Shell, host: &HostSnapshot) -> bool {
        let mut changed = self.drain_turn(shell);
        // A probe verdict lands on the row that asked for it, by name: a row
        // deleted while the probe was out is gone and gets nothing.
        while let Ok((name, result)) = self.probe_rx.try_recv() {
            app_mcp::finish_probe(&mut shell.mcp_servers, &name, result);
            changed = true;
        }
        let mut questions: Vec<ScreenQuestion> = Vec::new();
        if let Some(pump) = &self.pump {
            while let Some(question) = pump.try_next() {
                questions.push(question);
            }
        }
        for question in questions {
            changed |= self.park_flow_question(shell, host, question);
        }
        changed |= self.sync_chat(shell);
        changed
    }

    fn painted(&mut self, shell: &mut Shell, host: &HostSnapshot) -> bool {
        // The tool timeline's timer (`setTimeout(showTool, toolMinMs)`): a tool
        // step running longer than the minimum gets its row while it runs,
        // not when it ends. Before the chat copy, so the frame the loop paints
        // next carries it.
        let now = self.now();
        if let Some((token, _)) = Self::active_session(shell) {
            if let Some(session) = self.session_mut(token) {
                session.runner_mut().flush_timers(now);
            }
        }
        // Settle the chat session's identity FIRST: a turn started below
        // belongs to the session `sync_chat` records, never to a worker a
        // later token change would mistake for a previous session's.
        let mut changed = self.sync_chat(shell);
        // The launch `--prompt` seed (`Chat.tsx`'s mount effect, issue #575):
        // the chat screen is up with its session, so the prompt goes out the
        // same way a typed Enter does.
        // Its own `after_send` waits for the next frame, the one that shows the
        // reply: only what an earlier frame already showed runs below.
        let after_send = self.after_send.take();
        changed |= self.send_seed_prompt(shell, host);
        if self.after_send.is_some() {
            let _ = self.waker.send(Wake::Changed);
        }
        if let Some(after) = after_send {
            if let Some((token, _)) = Self::active_session(shell) {
                if let Some(session) = self.session_mut(token) {
                    session.run_after_send(after);
                }
            }
        }
        if let Some(start) = self.pending_turn.take() {
            if let Some((token, _)) = Self::active_session(shell) {
                self.start_turn(token, start, now);
            }
        }
        changed |= self.sync_chat(shell);
        changed
    }

    fn next_deadline(&self) -> Option<u64> {
        self.hold_poll_at
    }

    fn idle(&mut self, shell: &mut Shell, _host: &HostSnapshot) -> bool {
        let now = self.now();
        let Some(due) = self.hold_poll_at else {
            return false;
        };
        if now < due {
            return false;
        }
        let Some((token, _)) = Self::active_session(shell) else {
            self.hold_poll_at = None;
            return false;
        };
        let Some(session) = self.session_mut(token) else {
            self.hold_poll_at = None;
            return false;
        };
        let appended = session.poll_hold_relay(Some(now as i64));
        // One poll per interval, whether or not the record had anything new;
        // a notice is a system line, never written to memory.
        self.hold_poll_at = Some(now + HOLD_RELAY_POLL_MS as u64);
        if appended == 0 {
            return false;
        }
        self.sync_chat(shell)
    }
}

impl Drop for RuntimeHost {
    fn drop(&mut self) {
        // The loop is leaving: a turn still running must not finish into
        // memory with nobody to show it.
        self.abandon_worker();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_sink::LogSink;
    use crate::persona_complete::{PersonaCompleteness, WizardStep};
    use crate::tui::app::{RouterOptions, Screen};
    use crate::tui::app_effects::Opened;
    use crate::tui::doctor::DoctorReport;
    use crate::tui::engine_host::EffectBackend;
    use crate::tui::keys::KeysAction;
    use crate::tui::mcp::McpServerRow;
    use crate::tui::question_queue::{self, BrainLanding};
    use crate::tui::snapshot::{IdentitySnapshot, MemorySnapshot};
    use crate::tui::status::StatusRows;
    use crate::turn::harness::Harness;
    use std::cell::RefCell;
    use std::io::Write;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::sync::mpsc::{self, Receiver};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn quiet() -> LogSink {
        Arc::new(|_| {})
    }

    fn persona(name: &str) -> PersonaSnapshot {
        PersonaSnapshot {
            name: name.to_string(),
            dir: format!("/tmp/personas/{name}"),
            is_default: false,
            autostart: false,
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
            identity: IdentitySnapshot {
                files: Vec::new(),
                description: None,
            },
            channel_details: Vec::new(),
            nightly: None,
            secret_names: None,
            mcp_servers: None,
            memory: MemorySnapshot {
                db_path: format!("/tmp/personas/{name}/memory.sqlite"),
                db_bytes: None,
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
                persona: name.to_string(),
                complete: true,
                requirements: Vec::new(),
                resume_at: WizardStep::Done,
            },
            config_sources: None,
        }
    }

    fn snapshot_of(personas: Vec<PersonaSnapshot>, default_persona: &str) -> HostSnapshot {
        HostSnapshot {
            version: "1.1.600".to_string(),
            service_active: Some(true),
            update_channel: "stable".to_string(),
            default_persona: default_persona.to_string(),
            personas_dir: "/tmp/personas".to_string(),
            personas,
        }
    }

    fn shell_on(name: &str) -> Shell {
        Shell::new(RouterOptions {
            start_persona: Some(name.to_string()),
            default_persona: name.to_string(),
            ..Default::default()
        })
    }

    /// The effects backend that has no work: every row starts its flow, but
    /// no chat opens.
    struct NoopBackend;

    impl EffectBackend for NoopBackend {
        fn open(
            &self,
            _persona: &str,
            _working_dir: Option<PathBuf>,
            _stderr: Box<dyn Write>,
        ) -> Result<ChatSession, String> {
            Err("no chat in this test".to_string())
        }
        fn gather_status(
            &self,
            _persona: &str,
            _chain: Option<&[String]>,
        ) -> Result<StatusRows, String> {
            Ok(Vec::new())
        }
        fn probe_service(&self) -> Option<bool> {
            None
        }
        fn run_doctor(&self, _persona: &str) -> Result<Box<DoctorReport>, String> {
            Err("no doctor in this test".to_string())
        }
    }

    fn row_host() -> (RuntimeHost, Receiver<Wake>, SharedChat) {
        let (tx, rx) = mpsc::channel();
        let (engine, _answers) = EngineHost::with_backend(Arc::new(NoopBackend), quiet());
        let chat: SharedChat = Rc::new(RefCell::new(ChatMirror::default()));
        (
            RuntimeHost::new(engine, tx, chat.clone()).with_clock(|| 1_000),
            rx,
            chat,
        )
    }

    fn wait_wake(rx: &Receiver<Wake>) {
        rx.recv_timeout(Duration::from_secs(5))
            .expect("the worker wakes the loop");
    }

    // --- the flow rows -------------------------------------------------....

    #[test]
    fn a_keys_row_parks_its_value_screen_and_routes_the_answer_back() {
        let (mut host, wake_rx, _chat) = row_host();
        let mut shell = shell_on("robbie");
        let snap = snapshot_of(vec![persona("robbie")], "robbie");

        host.command(
            &mut shell,
            &snap,
            HostCommand::Keys(KeysAction::Set("GITHUB_TOKEN".to_string())),
        );
        assert!(shell.router.prompting(), "the flow latches the prompt");

        // The flow's question reaches the loop on a Changed wake and is
        // parked on the router.
        wait_wake(&wake_rx);
        assert!(host.wake(&mut shell, &snap));
        assert!(shell.router.ask().is_some(), "the value screen is parked");

        // esc on the screen: the answer goes back to the waiting flow, which
        // dismisses the row without writing (empty notice, no prompt).
        host.command(&mut shell, &snap, HostCommand::Ask(None));
        wait_wake(&wake_rx);
        assert!(host.wake(&mut shell, &snap));
        assert!(!shell.router.prompting(), "the latch ends with the flow");
        assert_eq!(shell.router.notice(), None, "a dismissed row says nothing");
        assert!(shell.router.ask().is_none(), "FlowDone clears the screen");
    }

    #[test]
    fn the_import_route_parks_its_source_box_and_ends_on_cancel() {
        let (mut host, wake_rx, _chat) = row_host();
        let mut shell = shell_on("robbie");
        let snap = snapshot_of(vec![persona("robbie")], "robbie");

        host.command(
            &mut shell,
            &snap,
            HostCommand::ImportAgent { from_wizard: false },
        );
        assert!(shell.router.prompting(), "the flow latches the prompt");
        wait_wake(&wake_rx);
        assert!(host.wake(&mut shell, &snap));
        let ask = shell.router.ask().expect("the source box is parked");
        assert_eq!(ask.request.title, "Import from OpenClaw");

        // esc on the source box: the import stands down without asking more.
        host.command(&mut shell, &snap, HostCommand::Ask(None));
        wait_wake(&wake_rx);
        assert!(host.wake(&mut shell, &snap));
        assert!(!shell.router.prompting(), "the latch ends with the flow");
        assert_eq!(shell.router.notice(), Some("import cancelled"));
    }

    #[test]
    fn the_restore_route_lands_its_notice_when_there_is_nothing_to_restore() {
        let (mut host, wake_rx, _chat) = row_host();
        let mut shell = shell_on("robbie");
        let dir = tempfile::tempdir().unwrap();
        let mut snap = snapshot_of(vec![persona("robbie")], "robbie");
        snap.personas_dir = dir.path().join("personas").display().to_string();

        host.command(&mut shell, &snap, HostCommand::RestoreArchived);
        assert!(shell.router.prompting(), "the flow latches the prompt");
        wait_wake(&wake_rx);
        assert!(host.wake(&mut shell, &snap));
        assert!(!shell.router.prompting(), "the latch ends with the flow");
        assert_eq!(
            shell.router.notice(),
            Some("no archived personas to restore")
        );
    }

    #[test]
    fn the_make_default_guard_lands_without_starting_a_flow() {
        let (mut host, _wake_rx, _chat) = row_host();
        let mut shell = shell_on("robbie");
        let mut robbie = persona("robbie");
        robbie.is_default = true;
        let snap = snapshot_of(vec![robbie, persona("alex")], "robbie");

        host.command(
            &mut shell,
            &snap,
            HostCommand::Configure(ConfigureAction::MakeDefault),
        );

        assert!(!shell.router.prompting(), "no flow was started");
        assert!(shell.router.notice().is_some(), "the guard explains itself");
    }

    #[test]
    fn a_question_answer_without_a_pump_is_ignored() {
        let (mut host, _wake_rx, _chat) = row_host();
        let mut shell = shell_on("robbie");
        let snap = snapshot_of(vec![persona("robbie")], "robbie");
        host.command(&mut shell, &snap, HostCommand::Confirm(true));
        host.command(&mut shell, &snap, HostCommand::Ask(Some("x".to_string())));
        assert!(!host.wake(&mut shell, &snap));
    }

    #[test]
    fn the_configure_mcp_row_opens_the_mcp_screen() {
        let (mut host, _wake_rx, _chat) = row_host();
        let mut shell = shell_on("robbie");
        let snap = snapshot_of(vec![persona("robbie")], "robbie");
        host.command(
            &mut shell,
            &snap,
            HostCommand::Configure(ConfigureAction::Open(ConfigureTarget::Mcp)),
        );
        assert_eq!(shell.router.screen(), Screen::Mcp);
    }

    // --- the MCP rows -----------------------------------------------------

    /// A persona whose directory holds a registry file: the rows read off it.
    fn persona_in(dir: &std::path::Path, name: &str) -> PersonaSnapshot {
        let mut persona = persona(name);
        persona.dir = dir.to_string_lossy().into_owned();
        persona
    }

    fn registry(dir: &std::path::Path, body: &str) {
        std::fs::write(dir.join("mcp.json"), body).unwrap();
    }

    fn mcp_row_for(name: &str, status: crate::tui::mcp::McpProbeStatus) -> McpServerRow {
        McpServerRow {
            name: name.to_string(),
            transport: "stdio".to_string(),
            auth: None,
            target: Some(name.to_string()),
            tools: None,
            status,
            detail: None,
            secrets: Vec::new(),
        }
    }

    /// The probe that waits until the test lets it answer: one `enter` per
    /// probe, one token released per answer.
    struct HoldingProbe {
        entered: mpsc::Sender<String>,
        release: std::sync::Mutex<Receiver<()>>,
    }

    impl McpProbe for HoldingProbe {
        fn probe(&self, _persona_dir: &Path, name: &str) -> Result<ProbeResult, String> {
            let _ = self.entered.send(name.to_string());
            let rx = self.release.lock().unwrap();
            let _ = rx.recv();
            Ok(ProbeResult {
                ok: true,
                tools: Some(3),
                detail: "3 tool(s)".to_string(),
            })
        }
    }

    /// The probe that answers at once, by name: `alpha` three tools, anything
    /// else unreachable.
    struct QuickProbe;

    impl McpProbe for QuickProbe {
        fn probe(&self, _persona_dir: &Path, name: &str) -> Result<ProbeResult, String> {
            if name == "alpha" {
                Ok(ProbeResult {
                    ok: true,
                    tools: Some(3),
                    detail: "3 tool(s)".to_string(),
                })
            } else {
                Ok(ProbeResult {
                    ok: false,
                    tools: None,
                    detail: "401 Unauthorized".to_string(),
                })
            }
        }
    }

    #[test]
    fn opening_the_mcp_row_reads_the_registry_into_the_screen() {
        let dir = tempfile::tempdir().unwrap();
        registry(
            dir.path(),
            r#"{"mcpServers":{"alpha":{"transport":"stdio","command":"a"},"beta":{"transport":"http","url":"https://example.invalid/mcp"}}}"#,
        );
        let (mut host, _wake_rx, _chat) = row_host();
        let mut shell = shell_on("robbie");
        let snap = snapshot_of(vec![persona_in(dir.path(), "robbie")], "robbie");

        host.command(
            &mut shell,
            &snap,
            HostCommand::Configure(ConfigureAction::Open(ConfigureTarget::Mcp)),
        );

        let rows = shell.mcp_servers.as_ref().expect("the registry was read");
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "beta"]);
        assert!(rows
            .iter()
            .all(|r| r.status == crate::tui::mcp::McpProbeStatus::Unknown));
    }

    #[test]
    fn an_unreadable_registry_lands_its_notice_on_opening() {
        let dir = tempfile::tempdir().unwrap();
        registry(dir.path(), "{not json");
        let (mut host, _wake_rx, _chat) = row_host();
        let mut shell = shell_on("robbie");
        let snap = snapshot_of(vec![persona_in(dir.path(), "robbie")], "robbie");

        host.command(
            &mut shell,
            &snap,
            HostCommand::Configure(ConfigureAction::Open(ConfigureTarget::Mcp)),
        );

        assert_eq!(shell.mcp_servers, Some(Vec::new()));
        let notice = shell.router.notice().expect("the bar says so");
        assert!(
            notice.starts_with("mcp registry unreadable: "),
            "got {notice:?}"
        );
    }

    #[test]
    fn a_probe_shows_probing_first_and_lands_its_verdict_by_name() {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (host, wake_rx, _chat) = row_host();
        let mut host = host.with_prober(HoldingProbe {
            entered: entered_tx,
            release: std::sync::Mutex::new(release_rx),
        });
        let mut shell = shell_on("robbie");
        let snap = snapshot_of(vec![persona("robbie")], "robbie");
        shell.mcp_servers = Some(vec![
            mcp_row_for("alpha", crate::tui::mcp::McpProbeStatus::Unknown),
            mcp_row_for("beta", crate::tui::mcp::McpProbeStatus::Unknown),
        ]);

        host.command(
            &mut shell,
            &snap,
            HostCommand::Mcp(McpAction::Test("beta".to_string())),
        );
        // The frame the key returns paints the row as probing at once.
        let rows = shell.mcp_servers.as_ref().unwrap();
        assert_eq!(rows[0].status, crate::tui::mcp::McpProbeStatus::Unknown);
        assert_eq!(rows[1].status, crate::tui::mcp::McpProbeStatus::Probing);
        assert_eq!(
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            "beta"
        );

        release_tx.send(()).unwrap();
        wait_wake(&wake_rx);
        assert!(host.wake(&mut shell, &snap));
        let rows = shell.mcp_servers.as_ref().unwrap();
        assert_eq!(rows[0].status, crate::tui::mcp::McpProbeStatus::Unknown);
        assert_eq!(rows[1].status, crate::tui::mcp::McpProbeStatus::Ok);
        assert_eq!(rows[1].tools, Some(3));
        assert_eq!(rows[1].detail.as_deref(), Some("3 tool(s)"));
    }

    struct PanickingProbe;

    impl McpProbe for PanickingProbe {
        fn probe(&self, _persona_dir: &Path, _name: &str) -> Result<ProbeResult, String> {
            panic!("probe exploded");
        }
    }

    #[test]
    fn a_panicking_probe_lands_its_row_bad_instead_of_leaving_it_probing() {
        let (host, wake_rx, _chat) = row_host();
        let mut host = host.with_prober(PanickingProbe);
        let mut shell = shell_on("robbie");
        let snap = snapshot_of(vec![persona("robbie")], "robbie");
        shell.mcp_servers = Some(vec![mcp_row_for(
            "alpha",
            crate::tui::mcp::McpProbeStatus::Unknown,
        )]);

        host.command(
            &mut shell,
            &snap,
            HostCommand::Mcp(McpAction::Test("alpha".to_string())),
        );
        wait_wake(&wake_rx);
        assert!(host.wake(&mut shell, &snap));
        let rows = shell.mcp_servers.as_ref().unwrap();
        assert_eq!(rows[0].status, crate::tui::mcp::McpProbeStatus::Bad);
        assert_eq!(
            rows[0].detail.as_deref(),
            Some("the probe stopped unexpectedly")
        );
    }

    #[test]
    fn test_all_probes_every_row_and_each_verdict_finds_its_own() {
        let (host, wake_rx, _chat) = row_host();
        let mut host = host.with_prober(QuickProbe);
        let mut shell = shell_on("robbie");
        let snap = snapshot_of(vec![persona("robbie")], "robbie");
        shell.mcp_servers = Some(vec![
            mcp_row_for("alpha", crate::tui::mcp::McpProbeStatus::Unknown),
            mcp_row_for("beta", crate::tui::mcp::McpProbeStatus::Unknown),
        ]);

        host.command(&mut shell, &snap, HostCommand::Mcp(McpAction::TestAll));
        let rows = shell.mcp_servers.as_ref().unwrap();
        assert!(rows
            .iter()
            .all(|r| r.status == crate::tui::mcp::McpProbeStatus::Probing));

        // Both workers answer; the loop drains until no row is probing.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let done = shell
                .mcp_servers
                .as_ref()
                .unwrap()
                .iter()
                .all(|r| r.status != crate::tui::mcp::McpProbeStatus::Probing);
            if done || Instant::now() > deadline {
                break;
            }
            let _ = wake_rx.recv_timeout(Duration::from_secs(5));
            host.wake(&mut shell, &snap);
        }

        let rows = shell.mcp_servers.as_ref().unwrap();
        assert_eq!(rows[0].status, crate::tui::mcp::McpProbeStatus::Ok);
        assert_eq!(rows[0].tools, Some(3));
        assert_eq!(rows[1].status, crate::tui::mcp::McpProbeStatus::Bad);
        assert_eq!(rows[1].detail.as_deref(), Some("401 Unauthorized"));
    }

    #[test]
    fn the_mcp_delete_runs_its_confirm_and_drops_the_row() {
        let dir = tempfile::tempdir().unwrap();
        registry(
            dir.path(),
            r#"{"mcpServers":{"alpha":{"transport":"stdio","command":"a"}}}"#,
        );
        let (mut host, wake_rx, _chat) = row_host();
        let mut shell = shell_on("robbie");
        let snap = snapshot_of(vec![persona_in(dir.path(), "robbie")], "robbie");
        host.command(
            &mut shell,
            &snap,
            HostCommand::Configure(ConfigureAction::Open(ConfigureTarget::Mcp)),
        );
        assert_eq!(shell.mcp_servers.as_ref().map(|rows| rows.len()), Some(1));

        host.command(
            &mut shell,
            &snap,
            HostCommand::Mcp(McpAction::Delete("alpha".to_string())),
        );
        assert!(shell.router.prompting(), "the flow latches the prompt");
        wait_wake(&wake_rx);
        assert!(host.wake(&mut shell, &snap));
        let confirm = shell
            .router
            .confirm()
            .expect("the delete confirm is parked");
        assert_eq!(confirm.title, "Remove MCP server 'alpha' from robbie?");

        host.command(&mut shell, &snap, HostCommand::Confirm(true));
        // The row drops on the first drain; the flow's `FlowDone` notice
        // lands on the next wake.
        let deadline = Instant::now() + Duration::from_secs(5);
        while shell.router.notice().is_none() && Instant::now() < deadline {
            let _ = wake_rx.recv_timeout(Duration::from_secs(1));
            host.wake(&mut shell, &snap);
        }

        assert_eq!(shell.mcp_servers, Some(Vec::new()), "the row is gone");
        assert_eq!(shell.router.notice(), Some("removed alpha"));
        assert!(!shell.router.prompting(), "the latch ends with the flow");
        assert!(
            shell.router.confirm().is_none(),
            "FlowDone clears the screen"
        );
        let left = std::fs::read_to_string(dir.path().join("mcp.json")).unwrap();
        assert!(
            !left.contains("alpha"),
            "the registry lost the entry: {left}"
        );
    }

    // --- the flow's landings ......---------------------------------------

    #[test]
    fn a_created_persona_bumps_the_refresh_nonce_before_it_lands() {
        let (mut host, _wake_rx, _chat) = row_host();
        let mut shell = shell_on("robbie");
        let snap = snapshot_of(vec![persona("robbie")], "robbie");
        let (pump, questions) = question_queue::question_channel(|| {});
        host.set_pump(pump);

        questions.created_persona("newbie");
        assert!(host.wake(&mut shell, &snap));

        // The snapshot reload is due before the frame resolves the selection
        // against it (`await refresh()` then `setPersonaName`).
        assert_eq!(shell.effects.detail_nonce(), 1);
        assert_eq!(shell.router.persona_name(), "newbie");
        assert_eq!(shell.router.screen(), Screen::Persona);
    }

    #[test]
    fn a_brain_landing_bumps_the_refresh_nonce_and_lands_where_it_decided() {
        let (mut host, _wake_rx, _chat) = row_host();
        let mut shell = shell_on("robbie");
        let snap = snapshot_of(vec![persona("robbie")], "robbie");
        let (pump, questions) = question_queue::question_channel(|| {});
        host.set_pump(pump);

        questions.brain_landed(BrainLanding::Configure, true);
        assert!(host.wake(&mut shell, &snap));

        assert_eq!(shell.effects.detail_nonce(), 1);
        assert_eq!(shell.router.screen(), Screen::Chat);
    }

    #[test]
    fn a_removed_persona_hands_the_selection_to_the_host_default() {
        let (mut host, _wake_rx, _chat) = row_host();
        let mut shell = shell_on("bob");
        // bob's directory is gone: the flow archived him.
        let dir = std::env::temp_dir().join(format!("pb-driver-host-gone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut snap = snapshot_of(vec![persona("alice"), persona("bob")], "alice");
        snap.personas_dir = dir.to_string_lossy().into_owned();
        let (pump, questions) = question_queue::question_channel(|| {});
        host.set_pump(pump);
        host.removing = Some("bob".to_string());

        questions.finish("removed bob — archived as bob.1");
        assert!(host.wake(&mut shell, &snap));

        assert_eq!(shell.router.persona_name(), "alice");
        assert_eq!(host.removing, None);

        // The directory still there (a declined or failed removal): the
        // selection stays where it was.
        let keep = std::env::temp_dir().join(format!("pb-driver-host-kept-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&keep);
        std::fs::create_dir_all(keep.join("bob")).unwrap();
        snap.personas_dir = keep.to_string_lossy().into_owned();
        let mut shell = shell_on("bob");
        let (pump, questions) = question_queue::question_channel(|| {});
        host.set_pump(pump);
        host.removing = Some("bob".to_string());
        questions.finish("");
        assert!(host.wake(&mut shell, &snap));
        assert_eq!(shell.router.persona_name(), "bob");
    }

    // --- the chat session ............------------------------------------

    type HarnessFactory = Arc<dyn Fn() -> Vec<Arc<dyn Harness>> + Send + Sync>;

    /// The effects backend whose `open` builds a real session over the
    /// scripted harness: a scratch persona dir with a SOUL.md and a memory
    /// database in the same scratch root.
    struct ChatBackend {
        factory: HarnessFactory,
        scratch: PathBuf,
    }

    impl ChatBackend {
        fn scratch_for(test: &str) -> PathBuf {
            let dir =
                std::env::temp_dir().join(format!("pb-driver-host-{test}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }
    }

    impl EffectBackend for ChatBackend {
        fn open(
            &self,
            persona: &str,
            _working_dir: Option<PathBuf>,
            _stderr: Box<dyn Write>,
        ) -> Result<ChatSession, String> {
            let persona_dir = self.scratch.join("personas").join(persona);
            std::fs::create_dir_all(&persona_dir).unwrap();
            std::fs::write(persona_dir.join("SOUL.md"), "soul").unwrap();
            let config = crate::tui::chat_session::testing::test_config(
                self.scratch.join("personas"),
                self.scratch.join("memory.sqlite"),
            );
            crate::tui::chat_session::open_chat(crate::tui::chat_session::OpenChatInput {
                config,
                persona: persona.to_string(),
                history_limit: None,
                stderr: Some(Box::new(Vec::new())),
                working_dir: Some(self.scratch.clone()),
                memory: None,
                harnesses: Some((self.factory)()),
                service_control: None,
            })
            .map_err(|e| e.to_string())
        }
        fn gather_status(
            &self,
            _persona: &str,
            _chain: Option<&[String]>,
        ) -> Result<StatusRows, String> {
            Ok(Vec::new())
        }
        fn probe_service(&self) -> Option<bool> {
            None
        }
        fn run_doctor(&self, _persona: &str) -> Result<Box<DoctorReport>, String> {
            Err("no doctor in this test".to_string())
        }
    }

    fn chat_host(
        test: &str,
        factory: impl Fn() -> Vec<Arc<dyn Harness>> + Send + Sync + 'static,
    ) -> (RuntimeHost, Receiver<Wake>, SharedChat) {
        let (tx, rx) = mpsc::channel();
        let scratch = ChatBackend::scratch_for(test);
        let (engine, _answers) = EngineHost::with_backend(
            Arc::new(ChatBackend {
                factory: Arc::new(factory),
                scratch,
            }),
            quiet(),
        );
        let chat: SharedChat = Rc::new(RefCell::new(ChatMirror::default()));
        (
            RuntimeHost::new(engine, tx, chat.clone()).with_clock(|| 1_000),
            rx,
            chat,
        )
    }

    /// Open the effects' chat session for `phantom` through the host.
    fn open_session(host: &mut RuntimeHost, shell: &mut Shell) {
        let _ = shell.effects.sync(Screen::Chat, "phantom", true);
        host.open_session(1, "phantom");
        assert_eq!(shell.effects.session_opened(1, "phantom"), Opened::Keep);
    }

    fn send(shell: &mut Shell, host: &mut RuntimeHost, snap: &HostSnapshot, text: &str) {
        host.command(
            shell,
            snap,
            HostCommand::ChatSend {
                text: text.to_string(),
                attached: text.to_string(),
            },
        );
        host.painted(shell, snap);
    }

    /// Wake until `done` says the turn has been fully applied, or fail.
    fn wait_until(
        host: &mut RuntimeHost,
        shell: &mut Shell,
        snap: &HostSnapshot,
        rx: &Receiver<Wake>,
        what: &str,
        done: impl Fn(&RuntimeHost) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            host.wake(shell, snap);
            if done(host) {
                return;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let tr = host.engine().session(1).map(|s| {
                    s.transcript()
                        .snapshot()
                        .iter()
                        .map(|m| (m.text.clone(), m.error.clone()))
                        .collect::<Vec<_>>()
                });
                panic!(
                    "the turn never reached: {what}; transcript={tr:?}; turn_worker={} token={:?}",
                    host.turn.is_some(),
                    host.session_token
                );
            }
            let _ = rx.recv_timeout(left);
        }
    }

    #[test]
    fn a_launch_prompt_is_sent_once_the_chat_session_opens() {
        let (mut host, rx, _chat) = chat_host("seed", || {
            vec![crate::tui::chat_session::testing::mock(|_| {
                vec![crate::tui::chat_session::testing::done("hi there")]
            })]
        });
        let mut shell = Shell::new(RouterOptions {
            start_persona: Some("phantom".to_string()),
            seed_prompt: Some("  hello  ".to_string()),
            default_persona: "phantom".to_string(),
            ..Default::default()
        });
        let snap = snapshot_of(vec![persona("phantom")], "phantom");

        // The `starting` frame: no session yet, so the seed is untouched.
        assert!(!host.painted(&mut shell, &snap));

        open_session(&mut host, &mut shell);
        shell.router.set_session("phantom");
        assert!(host.painted(&mut shell, &snap));
        let first = host
            .engine()
            .session(1)
            .expect("the session is held")
            .transcript()
            .snapshot()
            .to_vec();
        assert_eq!(first[0].text, "hello", "the seed is trimmed and sent");
        assert_eq!(
            shell.router.seed_prompt_for_session(),
            None,
            "the seed is taken exactly once"
        );

        wait_until(&mut host, &mut shell, &snap, &rx, "the reply", |host| {
            host.engine()
                .session(1)
                .map(|s| {
                    let snap = s.transcript().snapshot();
                    snap.len() >= 2 && snap[1].text == "hi there" && !s.turn().get_snapshot().busy
                })
                .unwrap_or(false)
        });

        // A later paint never resends it.
        host.painted(&mut shell, &snap);
        let after = host
            .engine()
            .session(1)
            .expect("the session is held")
            .transcript()
            .snapshot()
            .to_vec();
        assert_eq!(after.len(), 2, "no second send: {after:?}");
    }

    #[test]
    fn a_blank_launch_prompt_is_consumed_without_a_turn() {
        let (mut host, _rx, _chat) = chat_host("seed-blank", || {
            vec![crate::tui::chat_session::testing::mock(|_| {
                vec![crate::tui::chat_session::testing::done("unexpected")]
            })]
        });
        let mut shell = Shell::new(RouterOptions {
            start_persona: Some("phantom".to_string()),
            seed_prompt: Some("   ".to_string()),
            default_persona: "phantom".to_string(),
            ..Default::default()
        });
        let snap = snapshot_of(vec![persona("phantom")], "phantom");
        open_session(&mut host, &mut shell);
        shell.router.set_session("phantom");
        host.painted(&mut shell, &snap);
        assert_eq!(
            shell.router.seed_prompt_for_session(),
            None,
            "the blank seed is consumed too"
        );
        let session = host.engine().session(1).expect("the session is held");
        assert!(session.transcript().snapshot().is_empty());
        assert!(host.turn.is_none(), "no turn was started");
    }

    #[test]
    fn a_chat_send_runs_the_turn_on_its_worker_and_lands_in_the_session() {
        let (mut host, rx, chat) = chat_host("send", || {
            vec![crate::tui::chat_session::testing::mock(|_| {
                vec![crate::tui::chat_session::testing::done("hi there")]
            })]
        });
        let mut shell = shell_on("phantom");
        let snap = snapshot_of(vec![persona("phantom")], "phantom");
        open_session(&mut host, &mut shell);

        send(&mut shell, &mut host, &snap, "hello");

        // The prompt is in the transcript before its frame paints.
        let session = host.engine().session(1).expect("the session is held");
        assert_eq!(session.transcript().snapshot()[0].text, "hello");

        wait_until(&mut host, &mut shell, &snap, &rx, "the reply", |host| {
            host.engine()
                .session(1)
                .map(|s| {
                    let snap = s.transcript().snapshot();
                    snap.len() >= 2 && snap[1].text == "hi there" && !s.turn().get_snapshot().busy
                })
                .unwrap_or(false)
        });
        assert!(host.turn.is_none(), "the worker ended with the turn");

        // The scene's chat cell carries the transcript and no running turn.
        let mirror = chat.borrow();
        let view = mirror.chat.as_ref().expect("the chat view is mirrored");
        assert_eq!(view.persona, "phantom");
        assert_eq!(view.messages.len(), 2);
        assert_eq!(view.messages[1].text, "hi there");
        assert!(mirror.busy.is_none());
    }

    #[test]
    fn a_prompt_typed_while_a_turn_runs_lands_when_that_turn_ends() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;

        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let gate = Arc::new(Mutex::new(gate_rx));
        let calls = Arc::new(AtomicUsize::new(0));
        let (mut host, rx, _chat) = chat_host("queued", move || {
            let gate = Arc::clone(&gate);
            let calls = Arc::clone(&calls);
            let entered_tx = entered_tx.clone();
            vec![crate::tui::chat_session::testing::mock(move |_req| {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    let _ = entered_tx.send(());
                    let _ = gate.lock().unwrap().recv();
                    vec![crate::tui::chat_session::testing::done("first")]
                } else {
                    vec![crate::tui::chat_session::testing::done("second")]
                }
            })]
        });
        let mut shell = shell_on("phantom");
        let snap = snapshot_of(vec![persona("phantom")], "phantom");
        open_session(&mut host, &mut shell);

        send(&mut shell, &mut host, &snap, "one");
        // The first turn is held open in the harness: a second prompt
        // interrupts it and waits in the runner.
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the first turn reached its harness");
        send(&mut shell, &mut host, &snap, "two");
        let _ = gate_tx.send(());
        drop(gate_tx);

        wait_until(
            &mut host,
            &mut shell,
            &snap,
            &rx,
            "the second reply",
            |host| {
                host.engine()
                    .session(1)
                    .map(|s| {
                        let snap = s.transcript().snapshot();
                        snap.iter().any(|m| m.text == "second") && !s.turn().get_snapshot().busy
                    })
                    .unwrap_or(false)
            },
        );
    }

    #[test]
    fn closing_the_session_aborts_a_turn_still_running() {
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let gate = Arc::new(std::sync::Mutex::new(gate_rx));
        let (mut host, _rx, _chat) = chat_host("close", move || {
            let gate = Arc::clone(&gate);
            vec![crate::tui::chat_session::testing::mock(move |_| {
                let _ = gate.lock().unwrap().recv();
                vec![crate::tui::chat_session::testing::done("late")]
            })]
        });
        let mut shell = shell_on("phantom");
        let snap = snapshot_of(vec![persona("phantom")], "phantom");
        open_session(&mut host, &mut shell);
        send(&mut shell, &mut host, &snap, "hello");

        let signal = host
            .engine()
            .session(1)
            .expect("the session is held")
            .runner()
            .active_signal()
            .cloned()
            .expect("the turn is active");
        assert!(!signal.is_aborted());

        host.close_session(1);
        assert!(signal.is_aborted(), "the abandoned turn is stopped");
        assert!(host.turn.is_none());
        let _ = gate_tx.send(());
    }

    #[test]
    fn dropping_the_host_aborts_a_turn_still_running() {
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let gate = Arc::new(std::sync::Mutex::new(gate_rx));
        let (mut host, _rx, _chat) = chat_host("drop", move || {
            let gate = Arc::clone(&gate);
            vec![crate::tui::chat_session::testing::mock(move |_| {
                let _ = gate.lock().unwrap().recv();
                vec![crate::tui::chat_session::testing::done("late")]
            })]
        });
        let mut shell = shell_on("phantom");
        let snap = snapshot_of(vec![persona("phantom")], "phantom");
        open_session(&mut host, &mut shell);
        send(&mut shell, &mut host, &snap, "hello");
        let signal = host
            .engine()
            .session(1)
            .expect("the session is held")
            .runner()
            .active_signal()
            .cloned()
            .expect("the turn is active");

        drop(host);
        assert!(signal.is_aborted());
        let _ = gate_tx.send(());
    }

    #[test]
    fn ctrl_c_stops_the_live_turn_worker_on_the_open_session() {
        // `^c` on Chat is `HostCommand::ChatAbort`: routed through the host
        // it must stop the turn worker running for the open session with the
        // `stop` reason, and the worker must settle once the harness lets go.
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let gate = Arc::new(std::sync::Mutex::new(gate_rx));
        let (mut host, rx, _chat) = chat_host("abort", move || {
            let gate = Arc::clone(&gate);
            vec![crate::tui::chat_session::testing::mock(move |_| {
                let _ = gate.lock().unwrap().recv();
                vec![crate::tui::chat_session::testing::done("late")]
            })]
        });
        let mut shell = shell_on("phantom");
        let snap = snapshot_of(vec![persona("phantom")], "phantom");
        open_session(&mut host, &mut shell);
        send(&mut shell, &mut host, &snap, "hello");
        assert!(host.turn.is_some(), "the turn worker is in flight");

        let signal = host
            .engine()
            .session(1)
            .expect("the session is held")
            .runner()
            .active_signal()
            .cloned()
            .expect("the turn is active");
        assert!(!signal.is_aborted());

        host.command(&mut shell, &snap, HostCommand::ChatAbort);

        assert!(signal.is_aborted(), "the live worker is stopped");
        assert_eq!(signal.abort_reason().as_deref(), Some("stop"));

        let _ = gate_tx.send(());
        wait_until(
            &mut host,
            &mut shell,
            &snap,
            &rx,
            "the aborted turn to settle",
            |host| {
                host.turn.is_none()
                    && host
                        .engine()
                        .session(1)
                        .map(|s| !s.turn().get_snapshot().busy)
                        .unwrap_or(false)
            },
        );
    }

    #[test]
    fn a_stop_command_typed_in_the_box_stops_the_live_turn_worker() {
        // `/stop` in the send box reaches the same controller as `^c` (the
        // session's active turn), not just the idle graph: the live worker's
        // signal is aborted, the reply slot carries the elapsed time, and the
        // worker settles when the harness lets go.
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let gate = Arc::new(std::sync::Mutex::new(gate_rx));
        let (mut host, rx, _chat) = chat_host("abortcmd", move || {
            let gate = Arc::clone(&gate);
            vec![crate::tui::chat_session::testing::mock(move |_| {
                let _ = gate.lock().unwrap().recv();
                vec![crate::tui::chat_session::testing::done("late")]
            })]
        });
        let mut shell = shell_on("phantom");
        let snap = snapshot_of(vec![persona("phantom")], "phantom");
        open_session(&mut host, &mut shell);
        send(&mut shell, &mut host, &snap, "hello");
        let signal = host
            .engine()
            .session(1)
            .expect("the session is held")
            .runner()
            .active_signal()
            .cloned()
            .expect("the turn is active");
        assert!(!signal.is_aborted());

        send(&mut shell, &mut host, &snap, "/stop");

        assert!(signal.is_aborted(), "the live worker is stopped");
        assert_eq!(signal.abort_reason().as_deref(), Some("stop"));
        let reply = host
            .engine()
            .session(1)
            .expect("the session is held")
            .transcript()
            .snapshot()
            .iter()
            .map(|m| m.text.clone())
            .find(|text| text.starts_with("stopped (was running "));
        assert!(reply.is_some(), "/stop answers in the box's reply slot");

        let _ = gate_tx.send(());
        wait_until(
            &mut host,
            &mut shell,
            &snap,
            &rx,
            "the stopped turn to settle",
            |host| {
                host.turn.is_none()
                    && host
                        .engine()
                        .session(1)
                        .map(|s| !s.turn().get_snapshot().busy)
                        .unwrap_or(false)
            },
        );
    }

    #[test]
    fn a_chat_send_without_an_open_session_does_nothing() {
        let (mut host, _rx, _chat) = chat_host("nosession", Vec::new);
        let mut shell = shell_on("phantom");
        let snap = snapshot_of(vec![persona("phantom")], "phantom");
        host.command(
            &mut shell,
            &snap,
            HostCommand::ChatSend {
                text: "hello".to_string(),
                attached: "hello".to_string(),
            },
        );
        assert!(host.pending_turn.is_none());
        host.command(&mut shell, &snap, HostCommand::ChatAbort);
        assert!(host.turn.is_none());
    }

    // --- the landing, the timers and the paint order (review fixes) ------

    #[test]
    fn a_brain_landing_on_chat_arms_the_session_open() {
        use crate::tui::app_effects::Job;
        let mut shell = Shell::new(RouterOptions::default());
        assert_eq!(shell.router.screen(), Screen::Wizard);
        assert!(!shell.router.chat_armed());
        assert!(shell.park_question(ScreenQuestion::BrainLanded {
            landing: BrainLanding::Wizard {
                persona: "phantom".to_string(),
            },
            landing_is_chat: true,
        }));
        assert_eq!(shell.router.screen(), Screen::Chat);
        let jobs = shell.sync_effects();
        assert!(
            jobs.iter().any(|job| matches!(
                job,
                Job::OpenSession { persona, .. } if persona == "phantom"
            )),
            "landing on chat must arm the open: {jobs:?}"
        );
    }

    /// A harness that yields one tool start and then holds the turn open
    /// until the test releases it (`setTimeout(showTool, toolMinMs)`).
    struct HeldTool {
        detail: crate::turn::tool_note::ToolCallDetail,
        release: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl Harness for HeldTool {
        fn id(&self) -> &str {
            "mock"
        }
        fn available(&self) -> bool {
            true
        }
        fn invoke(
            &self,
            _req: crate::turn::harness::HarnessRequest,
        ) -> crate::turn::harness::ChunkStream {
            let release = self
                .release
                .lock()
                .unwrap()
                .take()
                .expect("the harness is invoked once");
            let mut first = Some(crate::turn::harness::HarnessChunk::Progress {
                note: "Reading main.rs".to_string(),
                tool: Some(self.detail.clone()),
            });
            let mut release = Some(release);
            Box::new(std::iter::from_fn(move || {
                if let Some(chunk) = first.take() {
                    return Some(chunk);
                }
                let rx = release.take()?;
                let _ = rx.recv();
                None
            }))
        }
    }

    fn tool_rows(chat: &SharedChat) -> usize {
        let cell = chat.borrow();
        cell.chat
            .as_ref()
            .map(|view| {
                view.messages
                    .iter()
                    .map(|m| {
                        m.parts
                            .iter()
                            .filter(|p| {
                                matches!(
                                    p,
                                    crate::tui::transcript_store::ChatMessagePart::Tool { .. }
                                )
                            })
                            .count()
                    })
                    .sum()
            })
            .unwrap_or(0)
    }

    #[test]
    fn a_tool_step_still_running_is_drawn_by_painted_once_it_outlives_the_minimum() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::Mutex;

        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let clock = Arc::new(AtomicU64::new(1_000));
        let harness: Arc<dyn Harness> = Arc::new(HeldTool {
            detail: crate::tui::chat_session::testing::read_detail(),
            release: Mutex::new(Some(release_rx)),
        });
        let (tx, rx) = mpsc::channel();
        let scratch = ChatBackend::scratch_for("held-tool");
        let (engine, _answers) = EngineHost::with_backend(
            Arc::new(ChatBackend {
                factory: Arc::new(move || vec![harness.clone()]),
                scratch,
            }),
            quiet(),
        );
        let chat: SharedChat = Rc::new(RefCell::new(ChatMirror::default()));
        let clock_handle = Arc::clone(&clock);
        let mut host = RuntimeHost::new(engine, tx, chat.clone())
            .with_clock(move || clock_handle.load(Ordering::Relaxed));
        let mut shell = shell_on("phantom");
        let snap = snapshot_of(vec![persona("phantom")], "phantom");
        open_session(&mut host, &mut shell);

        send(&mut shell, &mut host, &snap, "run the long tool");

        // The tool start reaches the host on the worker's first wake.
        rx.recv_timeout(Duration::from_secs(5))
            .expect("the tool start wakes the loop");
        host.wake(&mut shell, &snap);
        assert_eq!(
            tool_rows(&chat),
            0,
            "a held tool step is not drawn before its minimum"
        );

        clock.store(61_000, Ordering::Relaxed);
        host.painted(&mut shell, &snap);
        assert_eq!(
            tool_rows(&chat),
            1,
            "the painted hook draws the held tool step while the turn is still open"
        );

        let _ = release_tx.send(());
    }

    /// A `ServiceControl` that records its restart in the log the port writes
    /// frames to, so the order of the two is one sequence.
    struct RecordingControl {
        log: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl crate::services::lifecycle::ServiceControl for RecordingControl {
        fn is_active(&mut self) -> bool {
            true
        }
        fn start(&mut self) -> crate::services::lifecycle::ServiceControlResult {
            crate::services::lifecycle::ServiceControlResult {
                ok: true,
                stderr: None,
            }
        }
        fn stop(&mut self) -> crate::services::lifecycle::ServiceControlResult {
            crate::services::lifecycle::ServiceControlResult {
                ok: true,
                stderr: None,
            }
        }
        fn restart(&mut self) -> crate::services::lifecycle::ServiceControlResult {
            self.log.lock().unwrap().push("restart".to_string());
            crate::services::lifecycle::ServiceControlResult {
                ok: true,
                stderr: None,
            }
        }
        fn rerender_unit_if_stale(&mut self) -> crate::services::lifecycle::RerenderResult {
            crate::services::lifecycle::RerenderResult::default()
        }
    }

    /// The effects backend whose `open` builds a real session with the
    /// recording service control.
    struct RestartBackend {
        log: Arc<std::sync::Mutex<Vec<String>>>,
        scratch: PathBuf,
    }

    impl EffectBackend for RestartBackend {
        fn open(
            &self,
            persona: &str,
            _working_dir: Option<PathBuf>,
            _stderr: Box<dyn Write>,
        ) -> Result<ChatSession, String> {
            let persona_dir = self.scratch.join("personas").join(persona);
            std::fs::create_dir_all(&persona_dir).unwrap();
            std::fs::write(persona_dir.join("SOUL.md"), "soul").unwrap();
            let config = crate::tui::chat_session::testing::test_config(
                self.scratch.join("personas"),
                self.scratch.join("memory.sqlite"),
            );
            crate::tui::chat_session::open_chat(crate::tui::chat_session::OpenChatInput {
                config,
                persona: persona.to_string(),
                history_limit: None,
                stderr: Some(Box::new(Vec::new())),
                working_dir: Some(self.scratch.clone()),
                memory: None,
                harnesses: Some(Vec::new()),
                service_control: Some(Box::new(RecordingControl {
                    log: Arc::clone(&self.log),
                })),
            })
            .map_err(|e| e.to_string())
        }
        fn gather_status(
            &self,
            _persona: &str,
            _chain: Option<&[String]>,
        ) -> Result<StatusRows, String> {
            Ok(Vec::new())
        }
        fn probe_service(&self) -> Option<bool> {
            None
        }
        fn run_doctor(&self, _persona: &str) -> Result<Box<DoctorReport>, String> {
            Err("no doctor in this test".to_string())
        }
    }

    /// A port that drains the host's answers before its scripted wakes and
    /// writes every frame into the shared log, so frame order and side
    /// effects are one sequence.
    struct ScriptPort {
        now: u64,
        wakes: std::collections::VecDeque<Option<Wake>>,
        answers: Receiver<crate::tui::app_host::HostAnswer>,
        log: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl crate::tui::driver::DriverPort for ScriptPort {
        fn now_ms(&mut self) -> u64 {
            self.now
        }
        fn next_wake(&mut self, _timeout_ms: Option<u64>) -> Option<Wake> {
            if let Ok(answer) = self.answers.try_recv() {
                return Some(Wake::Answer(answer));
            }
            self.wakes.pop_front().unwrap_or(None)
        }
        fn write(&mut self, bytes: &str) {
            self.log.lock().unwrap().push(format!("write:{bytes}"));
        }
    }

    /// The lifecycle lock is process-global: `/restart` tests run one at a
    /// time, and any holder left by an earlier test is cleared first.
    fn lifecycle_serial() -> std::sync::MutexGuard<'static, ()> {
        let g = crate::lifecycle_lock::TEST_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::lifecycle_lock::reset_lifecycle_lock();
        g
    }

    /// A port that drains the host's answers and presses `^q` once `leave`
    /// says the run is over, or at the deadline so a run that never gets
    /// there fails instead of hanging. `quit_pressed` records whether the
    /// sentinel was needed.
    /// Predicate on the entries the port has logged so far: the run is over
    /// once it holds.
    type LeaveFn = Box<dyn Fn(&[String]) -> bool>;

    struct TimedPort {
        now: u64,
        wakes: Receiver<Wake>,
        answers: Receiver<crate::tui::app_host::HostAnswer>,
        log: Arc<std::sync::Mutex<Vec<String>>>,
        leave: LeaveFn,
        deadline: Instant,
        quit_pressed: bool,
    }

    impl crate::tui::driver::DriverPort for TimedPort {
        fn now_ms(&mut self) -> u64 {
            self.now
        }
        fn next_wake(&mut self, _timeout_ms: Option<u64>) -> Option<Wake> {
            if let Ok(wake) = self.wakes.try_recv() {
                return Some(wake);
            }
            if let Ok(answer) = self.answers.recv_timeout(Duration::from_millis(25)) {
                return Some(Wake::Answer(answer));
            }
            let due = (self.leave)(&self.log.lock().unwrap()) || Instant::now() >= self.deadline;
            if due {
                self.quit_pressed = true;
                return Some(Wake::Input("\u{11}".to_string()));
            }
            None
        }
        fn write(&mut self, bytes: &str) {
            self.log.lock().unwrap().push(format!("write:{bytes}"));
        }
    }

    /// Run the real `Driver::run` loop on the launch `--prompt` seed (nothing
    /// typed): returns the exit code, every frame written and the host's side
    /// effects, and whether the `^q` sentinel was needed to leave.
    fn run_seed_prompt(
        tag: &str,
        seed: &str,
        leave: impl Fn(&[String]) -> bool + 'static,
    ) -> (i32, Vec<String>, bool) {
        use crate::tui::app_scene::AppScene;
        use crate::tui::driver::Driver;

        let dir = std::env::temp_dir().join(format!("pb-seed-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let scope = crate::engine_scope::EngineScope {
            config_home: dir.join("config").to_string_lossy().into_owned(),
            data_home: dir.join("data").to_string_lossy().into_owned(),
            state_home: dir.join("state").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let log: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let snap = snapshot_of(vec![persona("phantom")], "phantom");
        let log_for_run = Arc::clone(&log);
        let seed = seed.to_string();
        let (code, quit_pressed) = crate::engine_scope::run_in_engine_scope(scope, || {
            let scratch = dir.join("scratch");
            std::fs::create_dir_all(&scratch).unwrap();
            let (engine, answers) = EngineHost::with_backend(
                Arc::new(RestartBackend {
                    log: Arc::clone(&log_for_run),
                    scratch,
                }),
                quiet(),
            );
            let (tx, wake_rx) = mpsc::channel();
            let chat: SharedChat = Rc::new(RefCell::new(ChatMirror::default()));
            let mut host = RuntimeHost::new(engine, tx, chat.clone()).with_clock(|| 1_000);
            let mut scene = AppScene::new(snap.clone(), "/tmp/inbox/phantom", 40)
                .with_chat_mirror(chat.clone());
            let mut driver = Driver::new(
                RouterOptions {
                    start_persona: Some("phantom".to_string()),
                    default_persona: "phantom".to_string(),
                    seed_prompt: Some(seed.clone()),
                    ..Default::default()
                },
                100,
                40,
            );
            let mut port = TimedPort {
                now: 1_000,
                wakes: wake_rx,
                answers,
                log: Arc::clone(&log_for_run),
                leave: Box::new(leave),
                deadline: Instant::now() + Duration::from_secs(8),
                quit_pressed: false,
            };
            let code = driver.run(&mut scene, &mut host, &mut port);
            (code, port.quit_pressed)
        });
        let entries = log.lock().unwrap().clone();
        (code, entries, quit_pressed)
    }

    #[test]
    fn a_quit_launch_prompt_closes_the_app() {
        let _serial = lifecycle_serial();
        let (code, log, quit_pressed) = run_seed_prompt("quit", "/quit", |_| false);
        assert_eq!(code, 0, "the /quit seed left the loop cleanly");
        assert!(
            !quit_pressed,
            "the /quit seed must close the app without a key: {log:?}"
        );
    }

    #[test]
    fn a_restart_launch_prompt_paints_its_reply_before_the_service_is_bounced() {
        let _serial = lifecycle_serial();
        let (code, log, quit_pressed) = run_seed_prompt("restart", "/restart", |log| {
            log.iter().any(|entry| entry == "restart")
        });
        assert_eq!(code, 0, "the ^q left the loop cleanly");
        assert!(quit_pressed, "the bounce happened and ^q left: {log:?}");
        let restart_at = log
            .iter()
            .position(|entry| entry == "restart")
            .expect("the restart ran");
        assert!(
            log[..restart_at]
                .iter()
                .any(|entry| entry.contains("restarting")),
            "the reply frame must be written before the bounce: {log:?}"
        );
    }

    #[test]
    fn a_restart_reply_is_painted_before_the_service_is_bounced() {
        let _serial = lifecycle_serial();
        use crate::tui::app_scene::AppScene;
        use crate::tui::driver::Driver;

        let dir = std::env::temp_dir().join(format!("pb-restart-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let scope = crate::engine_scope::EngineScope {
            config_home: dir.join("config").to_string_lossy().into_owned(),
            data_home: dir.join("data").to_string_lossy().into_owned(),
            state_home: dir.join("state").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let log: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let snap = snapshot_of(vec![persona("phantom")], "phantom");
        let log_for_run = Arc::clone(&log);
        let code = crate::engine_scope::run_in_engine_scope(scope, || {
            let scratch = dir.join("scratch");
            std::fs::create_dir_all(&scratch).unwrap();
            let (engine, answers) = EngineHost::with_backend(
                Arc::new(RestartBackend {
                    log: Arc::clone(&log_for_run),
                    scratch,
                }),
                quiet(),
            );
            let (tx, _wake_rx) = mpsc::channel();
            let chat: SharedChat = Rc::new(RefCell::new(ChatMirror::default()));
            let mut host = RuntimeHost::new(engine, tx, chat.clone()).with_clock(|| 1_000);
            let mut scene = AppScene::new(snap.clone(), "/tmp/inbox/phantom", 40)
                .with_chat_mirror(chat.clone());
            let mut driver = Driver::new(
                RouterOptions {
                    start_persona: Some("phantom".to_string()),
                    default_persona: "phantom".to_string(),
                    ..Default::default()
                },
                100,
                40,
            );
            let mut port = ScriptPort {
                now: 1_000,
                wakes: [
                    Some(Wake::Input("/restart\r".to_string())),
                    Some(Wake::Input("\u{11}".to_string())),
                ]
                .into_iter()
                .collect(),
                answers,
                log: Arc::clone(&log_for_run),
            };
            driver.run(&mut scene, &mut host, &mut port)
        });
        assert_eq!(code, 0, "the ^q left the loop cleanly");
        let log = log.lock().unwrap();
        let restart_at = log
            .iter()
            .position(|entry| entry == "restart")
            .expect("the restart ran");
        assert!(
            log[..restart_at]
                .iter()
                .any(|entry| entry.contains("restarting")),
            "the reply frame must be written before the bounce: {log:?}"
        );
    }

    #[test]
    fn an_idle_hold_relay_poll_appends_the_notice_and_rearms_its_deadline() {
        let base = crate::js::now_ms() as u64 + 60_000;
        let scratch = ChatBackend::scratch_for("hold-relay-idle");
        let (tx, _rx) = mpsc::channel();
        let (engine, _answers) = EngineHost::with_backend(
            Arc::new(ChatBackend {
                factory: Arc::new(|| {
                    vec![crate::tui::chat_session::testing::mock(|_| {
                        vec![crate::tui::chat_session::testing::done("ok")]
                    })]
                }),
                scratch: scratch.clone(),
            }),
            quiet(),
        );
        let chat: SharedChat = Rc::new(RefCell::new(ChatMirror::default()));
        let clock = Rc::new(std::cell::Cell::new(base));
        let host_clock = Rc::clone(&clock);
        let mut host =
            RuntimeHost::new(engine, tx, chat.clone()).with_clock(move || host_clock.get());
        let mut shell = shell_on("phantom");
        let snap = snapshot_of(vec![persona("phantom")], "phantom");
        open_session(&mut host, &mut shell);
        host.painted(&mut shell, &snap);
        // The open session arms the poll one interval out.
        assert_eq!(host.next_deadline(), Some(base + HOLD_RELAY_POLL_MS as u64));
        // Before the deadline its idle work does nothing.
        clock.set(base + 5_000);
        assert!(!host.idle(&mut shell, &snap));
        // A hold notice published elsewhere arrives on the next deadline.
        let persona_dir = scratch.join("personas").join("phantom");
        assert!(crate::turn::hold_relay::publish_hold_notice(
            persona_dir.to_str(),
            "judge",
            1,
            "\u{1f512} I held a request",
            (base + 6_000) as i64,
        ));
        clock.set(base + HOLD_RELAY_POLL_MS as u64);
        assert!(host.idle(&mut shell, &snap));
        {
            let mirror = chat.borrow();
            let messages = &mirror.chat.as_ref().expect("a chat view").messages;
            assert_eq!(messages.len(), 1);
            assert!(messages[0].notice);
            assert_eq!(messages[0].text, "\u{1f512} I held a request");
        }
        // One poll per interval: the deadline moves a whole interval forward.
        assert_eq!(
            host.next_deadline(),
            Some(base + 2 * HOLD_RELAY_POLL_MS as u64)
        );
    }
}
