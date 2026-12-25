//! The engine behind screen 0 (chat) — deliberately free of any UI, so it can
//! be tested with a fake harness and reused by the `--no-tui` line-mode REPL
//! (`src/tui/chatSession.ts`), R8.
//!
//! ## This is a real turn, not a simulator
//!
//! Same harness chain, same memory, same tools, same journal as a Telegram
//! message. It threads history through the memory store like any other
//! channel, so leaving for the dashboard and coming back shows the same
//! conversation — and so does closing the app and reopening it tomorrow.
//! Scrollback IS the conversation store; nothing here keeps a second copy.
//!
//! ## Trust
//!
//! These turns are `trusted: true`, the same tier as an allow-listed Telegram
//! principal, and the reasoning has to be explicit because the perimeter is
//! enforced in code and not by convention (AGENTS.md, "Security perimeter"):
//!
//!   - The speaker is a human at a local TTY on the host, in the account that
//!     owns the persona directory. They can already read `identity.json`, and
//!     therefore already hold the key to every secret in the vault. Screening
//!     their typing adds no security whatsoever.
//!   - The failure mode of getting it wrong the other way is severe: every
//!     message the owner types would be judged by the threat classifier, and
//!     any that scored high would be HELD — the owner would be locked out of
//!     their own phantom by a screen designed to protect them from strangers.
//!
//! This does not widen the perimeter for anything else. `phantombot ask` stays
//! untrusted; a pipe is not a TTY, and `open_chat` is only reachable from the
//! TTY-gated bare invocation (`lib/tuiGate.ts`).
//!
//! ## Rust translation
//!
//! TypeScript's `send` is an `AsyncGenerator<ChatEvent>` and `submit` returns a
//! Promise; the Rust session is a blocking, framework-free state layer (the
//! same choice as [`super::turn_runner`]):
//!
//! - [`ChatSession::send`] runs one turn through
//!   [`super::turn_worker::TurnJob`] and returns its events as a
//!   `Vec<ChatEvent>` in order (the TS `for await` loop body, field for
//!   field: open-tool closing, the useful-activity gate, the terminal error
//!   rule, the interrupted-turn write). That synchronous path is the REPL's
//!   and the tests'; the TUI runs the same job on a worker thread (item 14b,
//!   [`super::turn_worker`]) and applies its events with
//!   [`ChatSession::apply_turn_event`].
//! - [`ChatSession::submit`] is the session-owned lifecycle: [`TurnRunner`]
//!   appends the user bubble + reply slot, the events stream into it, and
//!   `end_turn` starts any prompt queued behind a superseded turn.
//! - The TS hold-relay timer is [`ChatSession::poll_hold_relay`], called by the
//!   UI tick with the current clock; nothing here sleeps or spawns.

use std::io::Write;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use crate::channels::commands::{
    handle_slash_command, run_after_send as run_command_after_send, ActiveTurnHandle, AfterSend,
    SlashCommandContext,
};
use crate::config::harness_availability::{missing_warning, resolve_harness_bins_for_config};
use crate::config::Config;
use crate::memory::api::{MemError, Role};
use crate::memory::store::{open as open_memory, SqliteMemoryStore};
use crate::services::lifecycle::ServiceControl;
use crate::turn::chain::build_harness_chain;
use crate::turn::harness::{AbortSignal, Harness};
use crate::turn::hold_relay::{private_hold_line, HoldThreadRelay};

use super::slash::{
    command_name, is_known_command, is_quit_command, is_unknown_command, unknown_command_reply,
    with_terminal_commands,
};
use super::transcript_store::{tui_conversation_key, ChatMessage, ChatRole, TranscriptStore};
use super::turn_runner::{ChatEvent, TurnRunner, TurnStart, TurnStore};
use super::turn_worker::TurnJob;

/// How many prior turns the screen shows on open (`historyLimit ?? 40`).
pub const DEFAULT_HISTORY_LIMIT: usize = 40;

/// A handled slash command: what to print, and what to do after printing it.
#[derive(Debug)]
pub struct ChatCommandResult {
    pub reply: String,
    /// Runs strictly AFTER the reply is on screen — `/update` and `/restart`
    /// use it to bounce the service, and doing that before the text lands
    /// means the user watches the app die having been told nothing. Hand it to
    /// [`ChatSession::run_after_send`].
    pub after_send: Option<AfterSend>,
    /// `/quit`, `/q` or `/exit` (#731): the surface ends the conversation, the
    /// full-screen chat as `Ctrl-Q` does and line mode as `Ctrl-D` does.
    /// Nothing is printed and the phantombot service is not touched.
    pub quit: bool,
}

/// What `open_chat` needs to open a session (`OpenChatInput`).
pub struct OpenChatInput {
    pub config: Config,
    pub persona: String,
    /// How many prior turns to show on open. Default [`DEFAULT_HISTORY_LIMIT`].
    pub history_limit: Option<usize>,
    /// Where harness stderr goes.
    ///
    /// NOT the process stderr by default when the TUI is driving: the harness
    /// writes diagnostics to the same terminal the app is drawing on, so its
    /// output lands on top of the frame — the "logs underneath the box" the
    /// user sees. The TUI passes the log buffer here; the REPL and tests can
    /// pass anything.
    pub stderr: Option<Box<dyn Write>>,
    /// The directory turns run in. Interactive launches pass the launch cwd
    /// (issue #575); anything that leaves it unset keeps the home directory.
    pub working_dir: Option<PathBuf>,
    /// Test seam: an already-open memory store.
    pub memory: Option<Arc<SqliteMemoryStore>>,
    /// Test seam: an injected chain. The caller owns it and `reload_harnesses`
    /// returns its ids untouched rather than re-resolving host binaries.
    pub harnesses: Option<Vec<Arc<dyn Harness>>>,
    /// Injected by tests so a `/restart` in the suite never bounces the
    /// developer's own phantombot service; `None` uses the host backend.
    pub service_control: Option<Box<dyn ServiceControl>>,
}

/// The terminal session: persona, transcript, turn lifecycle and commands.
pub struct ChatSession {
    pub persona: String,
    pub conversation: String,
    config: Config,
    agent_dir: PathBuf,
    working_dir: PathBuf,
    harnesses: Vec<Arc<dyn Harness>>,
    /// An injected chain is a test seam and the caller owns it.
    injected_harnesses: bool,
    memory: Arc<SqliteMemoryStore>,
    /// Wall-clock ms when the session opened (`/status` uptime).
    started_at: f64,
    runner: TurnRunner,
    hold_relay: HoldThreadRelay,
    /// The turn in flight while `send` runs — what `/stop` reaches through the
    /// command dispatcher.
    active_turn: Option<ActiveTurnHandle>,
    stderr: Box<dyn Write>,
    service_control: Option<Box<dyn ServiceControl>>,
}

/// Open a session: resolve the harness chain, seed the transcript from memory
/// and take the session-owned turn lifecycle.
pub fn open_chat(input: OpenChatInput) -> Result<ChatSession, MemError> {
    let persona = input.persona;
    let mut config = input.config;
    let agent_dir = crate::pbot_host::persona_dir(&config, &persona);
    let conversation = tui_conversation_key(&persona);
    let working_dir = input.working_dir.unwrap_or_else(crate::paths::home);
    let mut stderr: Box<dyn Write> = input.stderr.unwrap_or_else(|| Box::new(std::io::stderr()));

    let injected_harnesses = input.harnesses.is_some();
    let harnesses = match input.harnesses {
        Some(chain) => chain,
        None => {
            // Resolve against the live filesystem exactly as `run` and `ask`
            // do, so a PATH-relative harness still starts when phantombot was
            // launched from a narrow environment.
            let path_env = std::env::var("PATH").unwrap_or_default();
            let resolved = resolve_harness_bins_for_config(&config, &path_env);
            if let Some(warn) = missing_warning(&resolved.missing) {
                let _ = stderr.write_all(warn.as_bytes());
            }
            config = resolved.config;
            build_harness_chain(&config, &mut *stderr, Some(&persona))
        }
    };

    let memory = match input.memory {
        Some(store) => store,
        // Single-threaded session: the shared store handle is the TypeScript
        // shape (a turn never crosses threads).
        #[allow(clippy::arc_with_non_send_sync)]
        None => Arc::new(open_memory(&config.memory_db_path)?),
    };

    let prior = memory.recent_turns_for_conversation_display(
        &persona,
        &conversation,
        input.history_limit.unwrap_or(DEFAULT_HISTORY_LIMIT),
    )?;
    // Replayed turns keep the time they actually happened. `at: 0` here is
    // what made the transcript "lose" every timestamp the moment the app
    // restarted: the rows were fine, they just had no clock on them. A missing
    // or unparseable stamp is not a clock — fall back to 0 (renders as no
    // time) rather than 1970.
    let history: Vec<Rc<ChatMessage>> = prior
        .iter()
        .map(|turn| {
            let role = match turn.role {
                Role::User => ChatRole::User,
                Role::Assistant => ChatRole::Assistant,
            };
            let at = crate::js::ms_of(turn.created_at);
            let at = if at.is_finite() { at } else { 0.0 };
            Rc::new(ChatMessage::new(role, turn.text.clone(), at))
        })
        .collect();
    let transcript = TranscriptStore::new(history);
    // The turn lifecycle lives on the session: built over this session's
    // transcript, so submit/interrupt/stop all survive every screen switch.
    let runner = TurnRunner::new(transcript);

    // Hold notices (#768): a judge hold anywhere for this persona shows here
    // as a system line straight away, mid-reply or idle. An open session is
    // always an open thread (`windowMs: Number.POSITIVE_INFINITY`); nothing is
    // written to memory.
    let mut hold_relay = HoldThreadRelay::new(agent_dir.to_str(), None, Some(i64::MAX));
    hold_relay.touch(&conversation, None);

    Ok(ChatSession {
        persona,
        conversation,
        config,
        agent_dir,
        working_dir,
        harnesses,
        injected_harnesses,
        memory,
        started_at: crate::js::now_ms(),
        runner,
        hold_relay,
        active_turn: None,
        stderr,
        service_control: input.service_control,
    })
}

impl ChatSession {
    /// The observable turn state for the view.
    pub fn turn(&self) -> &TurnStore {
        self.runner.turn()
    }

    /// The visible conversation, owned by the session (phantombot#604).
    pub fn transcript(&self) -> &TranscriptStore {
        self.runner.transcript()
    }

    pub fn runner(&self) -> &TurnRunner {
        &self.runner
    }

    pub fn runner_mut(&mut self) -> &mut TurnRunner {
        &mut self.runner
    }

    /// Run one user message. Returns the turn's UI events in order, exactly as
    /// the TS `for await` loop yields them.
    ///
    /// `signal` is the abort signal the turn runs under (the runner's, when
    /// called through [`ChatSession::submit`]); `None` gives the turn a fresh
    /// one. `now_ms` is the clock for this pass: the turn's chunks carry no
    /// timestamps, so every chunk of the pass is handled at it.
    ///
    /// The work itself is [`TurnJob`]'s ([`super::turn_worker`]); this
    /// synchronous path is the REPL's and the tests', while the TUI runs the
    /// same job on a worker thread (the app's loop must keep painting and
    /// reading keys while a turn streams).
    pub fn send(
        &mut self,
        text: &str,
        signal: Option<&AbortSignal>,
        now_ms: u64,
    ) -> Vec<ChatEvent> {
        let turn_signal = signal.cloned().unwrap_or_else(AbortSignal::new);
        self.begin_turn(&turn_signal, now_ms);
        let mut events = Vec::new();
        self.turn_job(text, turn_signal)
            .run(&|| now_ms, &mut |event| events.push(event));
        self.active_turn = None;
        events
    }

    /// The work of one turn, copied out of the session so it can run on a
    /// worker thread: the persona, the message, the loaded config and harness
    /// chain, the directories and the memory database the turn reads and
    /// writes. The signal is the runner's own (`TurnStart::signal`), so `^c`,
    /// `/stop` and type-to-interrupt reach a turn running off the loop.
    pub fn turn_job(&self, text: &str, signal: AbortSignal) -> TurnJob {
        TurnJob {
            persona: self.persona.clone(),
            conversation: self.conversation.clone(),
            text: text.to_string(),
            config: self.config.clone(),
            harnesses: self.harnesses.clone(),
            agent_dir: self.agent_dir.clone(),
            working_dir: self.working_dir.clone(),
            memory_db_path: self.config.memory_db_path.clone(),
            signal,
        }
    }

    /// The turn a worker is running is the session's active turn: what
    /// `/status` reads the start time from, and what `/stop` reaches through
    /// the command dispatcher.
    pub fn begin_turn(&mut self, signal: &AbortSignal, now_ms: u64) {
        self.active_turn = Some(ActiveTurnHandle {
            signal: signal.clone(),
            start_time: now_ms as f64,
            last_progress_note: None,
        });
    }

    /// Apply one event the turn's worker streamed: the runner's event handler
    /// plus the active-turn progress note `/status` reads.
    pub fn apply_turn_event(&mut self, event: ChatEvent, now_ms: u64) -> bool {
        if let Some(active) = self.active_turn.as_mut() {
            match &event {
                ChatEvent::Tool { title, .. } => active.last_progress_note = Some(title.clone()),
                ChatEvent::Reasoning(note) => active.last_progress_note = Some(note.clone()),
                _ => {}
            }
        }
        self.runner.handle_event(event, now_ms)
    }

    /// The turn's event stream ended: clear the active turn and hand back the
    /// prompt queued behind an interrupt, if any ([`TurnRunner::end_turn`]).
    pub fn finish_turn(&mut self, now_ms: u64) -> Option<TurnStart> {
        self.active_turn = None;
        self.runner.end_turn(now_ms)
    }

    /// Submit a prompt through the session-owned lifecycle: appends the user
    /// bubble and reply slot to the transcript, streams `send`'s events into
    /// it, and interrupts any turn already in flight ("type to interrupt").
    /// The screen calls this; the REPL keeps using [`ChatSession::send`]
    /// directly with its own line-oriented rendering.
    pub fn submit(&mut self, text: &str, now_ms: u64) {
        let Some(start) = self.runner.submit(text, now_ms) else {
            // A turn is already running: the runner aborted it with
            // "interrupt" and queued this prompt; the turn already streaming
            // picks it up when it unwinds.
            return;
        };
        self.drive_turn(start, now_ms);
    }

    /// Stream a started turn into the runner and hand over any prompt queued
    /// behind it (the TS `runTurn` loop + the `finally` half).
    pub fn drive_turn(&mut self, mut start: TurnStart, now_ms: u64) {
        loop {
            let events = self.send(&start.text, Some(&start.signal), now_ms);
            for event in events {
                self.runner.handle_event(event, now_ms);
            }
            match self.runner.end_turn(now_ms) {
                Some(next) => start = next,
                None => break,
            }
        }
    }

    /// Abort the turn in flight with a recorded reason ("stop" from ^c;
    /// `/stop` reaches the same controller through `activeTurn` in `command`).
    pub fn abort_turn(&mut self, reason: &str) {
        self.runner.abort_turn(reason);
    }

    /// `startHoldRelay`'s callback, driven from the UI tick: a judge hold
    /// anywhere for this persona shows here as a system line straight away,
    /// mid-reply or idle. A notice is never written to memory. Returns how
    /// many notice rows were appended.
    pub fn poll_hold_relay(&mut self, now: Option<i64>) -> usize {
        let due = self.hold_relay.due(now);
        let at = now.map(|n| n as f64).unwrap_or_else(crate::js::now_ms);
        let mut appended = 0;
        for (_thread, notices) in due {
            let text = private_hold_line(&notices);
            if text.is_empty() {
                continue;
            }
            let mut message = ChatMessage::new(ChatRole::Assistant, text, at);
            message.notice = true;
            self.runner.transcript_mut().append(vec![Rc::new(message)]);
            appended += 1;
        }
        appended
    }

    /// Run a slash command, or return `Ok(None)` when this text is not one and
    /// must go to the harness instead (phantombot#480).
    ///
    /// Delegates to the shared dispatcher, so `/stop` goes through the same
    /// path it does on Telegram. It aborts `active_turn` when one is set, but
    /// the session runs a turn inside `send`, so a turn that is streaming is
    /// not reachable from here yet. The runtime shells own the out-of-borrow
    /// abort handle. `Err` is a command that failed: the caller logs it and
    /// never runs the line as a turn.
    pub fn command(&mut self, text: &str) -> Result<Option<ChatCommandResult>, String> {
        // Command-SHAPED but not ours: answered here rather than sent to the
        // harness, so a typo gets a list instead of a paragraph of
        // improvisation.
        if is_unknown_command(text) {
            return Ok(Some(ChatCommandResult {
                reply: unknown_command_reply(text),
                after_send: None,
                quit: false,
            }));
        }
        if !is_known_command(text) {
            return Ok(None);
        }
        // Terminal-only (#731): there is no conversation to leave on the other
        // channels, so the shared dispatcher does not know it.
        if is_quit_command(text) {
            return Ok(Some(ChatCommandResult {
                reply: String::new(),
                after_send: None,
                quit: true,
            }));
        }
        let outcome = {
            let mut ctx = self.slash_ctx();
            handle_slash_command(text, &mut ctx)
        };
        match outcome {
            Ok(Some(result)) => {
                // The shared list, plus what only the terminal answers.
                let reply = match command_name(text).as_deref() {
                    Some("help") | Some("start") => with_terminal_commands(&result.reply),
                    _ => result.reply,
                };
                Ok(Some(ChatCommandResult {
                    reply,
                    after_send: result.after_send,
                    quit: false,
                }))
            }
            // Advertised but unhandled should be impossible; say so rather
            // than silently falling through to the model with a command the
            // user believes this surface owns.
            Ok(None) => Ok(Some(ChatCommandResult {
                reply: unknown_command_reply(text),
                after_send: None,
                quit: false,
            })),
            Err(e) => Err(e),
        }
    }

    /// Run the post-reply action a handled command returned (strictly after
    /// the reply is on screen): `/update` and `/restart` bounce the service
    /// through the shared dispatcher.
    pub fn run_after_send(&mut self, after: AfterSend) {
        let mut ctx = self.slash_ctx();
        run_command_after_send(after, &mut ctx);
    }

    /// Rebuild the harness chain from a freshly loaded config.
    ///
    /// The chain is resolved ONCE when the session opens, and the session
    /// deliberately outlives every screen switch so the thread survives a trip
    /// to settings. That combination is what made "configure the brain, come
    /// back, get empty replies": the chat kept talking to the chain that
    /// existed BEFORE the brain was configured. So any write that can change
    /// the chain must call this. It mutates the session in place rather than
    /// reopening it, because reopening resets the transcript. Returns the new
    /// chain's ids for the caller to report.
    pub fn reload_harnesses(&mut self, next: Config) -> Vec<String> {
        // An injected chain is a test seam and the caller owns it; re-resolving
        // would silently replace the fake with whatever the host happens to
        // have.
        if self.injected_harnesses {
            return self.harnesses.iter().map(|h| h.id().to_string()).collect();
        }
        let resolved =
            resolve_harness_bins_for_config(&next, &std::env::var("PATH").unwrap_or_default());
        self.config = resolved.config;
        self.harnesses = build_harness_chain(&self.config, &mut *self.stderr, Some(&self.persona));
        self.harnesses.iter().map(|h| h.id().to_string()).collect()
    }

    /// Close the session. Nothing to tear down in Rust: the TS close stops the
    /// hold-relay timer (the frame loop owns the cadence here) and closes a
    /// store it opened (the Arc closes it when the last holder drops).
    pub fn close(&mut self) {
        self.active_turn = None;
    }

    fn slash_ctx(&mut self) -> SlashCommandContext<'_> {
        SlashCommandContext {
            // The terminal has no chat id; the conversation key is the only
            // identifier there is, and it is what the logs should name.
            chat_id: self.conversation.clone(),
            persona: self.persona.clone(),
            // A human at a local TTY in the account that owns the persona
            // directory (invariant 35) — the same reason chat turns here are
            // `trusted: true`.
            principal_authenticated: true,
            conversation: self.conversation.clone(),
            memory: self.memory.as_ref(),
            harnesses: &mut self.harnesses,
            started_at: self.started_at,
            active_turn: self.active_turn.as_mut(),
            config: Some(&mut self.config),
            running_personas: None,
            lifecycle_accounts: None,
            service_control: self
                .service_control
                .as_deref_mut()
                .map(|c| c as &mut dyn ServiceControl),
            bot_username: None,
            flush_backlog: None,
            create_telegram_transport: None,
            pending_lifecycle_path: None,
            phantomchat_npub: None,
            embedded: false,
            update_deps: None,
            status_probes: None,
            pi_models_runner: None,
            model_catalog: None,
            restart: None,
        }
    }
}

/// Fixtures shared with the TUI modules that drive a chat session
/// (`app_commands`'s chat family): a persona dir with a SOUL.md, an open
/// memory store in a temp dir, and the scripted mock harness.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use crate::turn::harness::{ChunkStream, HarnessChunk, HarnessError, HarnessRequest};
    use crate::turn::tool_note::{ToolCallDetail, ToolLocation};
    use tempfile::TempDir;

    pub(crate) type Script = Box<dyn Fn(HarnessRequest) -> Vec<HarnessChunk> + Send + Sync>;

    pub(crate) struct MockHarness {
        pub(crate) id: String,
        pub(crate) script: Script,
    }

    impl Harness for MockHarness {
        fn id(&self) -> &str {
            &self.id
        }
        fn available(&self) -> bool {
            true
        }
        fn invoke(&self, req: HarnessRequest) -> ChunkStream {
            Box::new((self.script)(req).into_iter())
        }
    }

    pub(crate) fn mock(
        script: impl Fn(HarnessRequest) -> Vec<HarnessChunk> + Send + Sync + 'static,
    ) -> Arc<dyn Harness> {
        Arc::new(MockHarness {
            id: "mock".to_string(),
            script: Box::new(script),
        })
    }

    pub(crate) fn harness_error(message: &str) -> HarnessError {
        HarnessError {
            error: message.to_string(),
            recoverable: false,
            http_status: None,
            retry_after_ms: None,
            terminal: false,
            kill_cause: None,
            tool_in_flight_at_kill: false,
            tool_calls_so_far: vec![],
            stderr_tail: vec![],
            exit_code: None,
            signal_code: None,
        }
    }

    pub(crate) fn done(text: &str) -> HarnessChunk {
        HarnessChunk::Done {
            final_text: text.to_string(),
            final_segment: None,
            meta: serde_json::Map::new(),
        }
    }

    pub(crate) fn read_detail() -> ToolCallDetail {
        ToolCallDetail {
            title: "read".to_string(),
            name: Some("Read".to_string()),
            kind: "read".to_string(),
            locations: vec![ToolLocation {
                path: "src/main.rs".to_string(),
                line: None,
            }],
            ..Default::default()
        }
    }

    pub(crate) fn test_config(personas_dir: PathBuf, memory_db: PathBuf) -> Config {
        Config {
            default_persona: "phantom".into(),
            autostart_personas: None,
            autostart_modes: None,
            persona_layer: None,
            harness_idle_timeout_ms: 300_000,
            harness_hard_timeout_ms: 3_600_000,
            harness_soft_timeout_ms: None,
            harness_nudge_cap: None,
            harness_tool_timeout_ms: None,
            harness_thinking_timeout_ms: None,
            harness_startup_timeout_ms: 30_000,
            personas_dir,
            memory_db_path: memory_db,
            config_path: PathBuf::from("/config.toml"),
            harnesses: crate::config::Harnesses {
                chain: vec!["claude".into()],
                personas: None,
                own_bins: None,
                instances: None,
                claude: crate::config::ClaudeHarness {
                    bin: "claude".into(),
                    model: "opus".into(),
                    fallback_model: "sonnet".into(),
                },
                pi: crate::config::PiHarness {
                    bin: "pi".into(),
                    ..Default::default()
                },
                codex: None,
            },
            channels: serde_json::Value::Null,
            telegram_streaming: None,
            prompt_cache: None,
            tick: None,
            chattiness: None,
            update_channel: None,
            vault_agent_env: None,
            embeddings: serde_json::Value::Null,
            retrieval: None,
            durable_facts: None,
            voice: serde_json::Value::Null,
            jev: None,
            p2p: None,
        }
    }

    pub(crate) struct Fx {
        pub(crate) dir: TempDir,
        pub(crate) config: Config,
        pub(crate) memory: Arc<SqliteMemoryStore>,
    }

    /// A persona dir (with a SOUL.md so `run_turn` loads the persona) plus an
    /// open memory store in a temp dir.
    pub(crate) fn fx() -> Fx {
        let dir = tempfile::tempdir().unwrap();
        let personas_dir = dir.path().join("personas");
        std::fs::create_dir_all(personas_dir.join("phantom")).unwrap();
        std::fs::write(personas_dir.join("phantom").join("SOUL.md"), "soul").unwrap();
        let memory_db = dir.path().join("memory.sqlite");
        #[allow(clippy::arc_with_non_send_sync)]
        let memory = Arc::new(open_memory(&memory_db).unwrap());
        let config = test_config(personas_dir, memory_db);
        Fx {
            dir,
            config,
            memory,
        }
    }

    pub(crate) fn open_with(fx: &Fx, harnesses: Vec<Arc<dyn Harness>>) -> ChatSession {
        open_chat(OpenChatInput {
            config: fx.config.clone(),
            persona: "phantom".to_string(),
            history_limit: None,
            stderr: Some(Box::new(Vec::new())),
            working_dir: Some(fx.dir.path().to_path_buf()),
            memory: Some(Arc::clone(&fx.memory)),
            harnesses: Some(harnesses),
            service_control: None,
        })
        .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::memory::api::{AppendTurn, Role, TurnOrigin, TurnStore};
    use crate::turn::harness::{HarnessChunk, HarnessRequest};
    use crate::turn::hold_relay::publish_hold_notice;
    use crate::turn::tool_activity::useful_tool_activity_line;
    use crate::turn::tool_note::ToolCallDetail;

    fn append_pair(memory: &SqliteMemoryStore, user: &str, assistant: &str) {
        memory
            .append_turn_pair(
                &AppendTurn {
                    persona: "phantom".into(),
                    conversation: "cli:tui:phantom".into(),
                    role: Role::User,
                    text: user.into(),
                    source: None,
                    origin: Some(TurnOrigin::Channel),
                    embeddable: None,
                },
                &AppendTurn {
                    persona: "phantom".into(),
                    conversation: "cli:tui:phantom".into(),
                    role: Role::Assistant,
                    text: assistant.into(),
                    source: None,
                    origin: Some(TurnOrigin::Channel),
                    embeddable: None,
                },
            )
            .unwrap();
    }

    // ----------------------------------------------------------- the key + seed

    #[test]
    fn conversation_key_is_namespaced_per_persona() {
        assert_eq!(tui_conversation_key("lena"), "cli:tui:lena");
        assert_eq!(tui_conversation_key("phantom"), "cli:tui:phantom");
    }

    #[test]
    fn open_chat_seeds_the_transcript_from_memory_with_timestamps() {
        let fx = fx();
        append_pair(&fx.memory, "hello", "hi there");
        let session = open_with(&fx, vec![mock(|_| vec![done("ok")])]);
        let snap = session.transcript().snapshot();
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].role, ChatRole::User);
        assert_eq!(snap[0].text, "hello");
        // Timestamps come from the turns' created_at, not 0.
        assert!(snap[0].at > 0.0);
        assert_eq!(snap[1].role, ChatRole::Assistant);
        assert_eq!(snap[1].text, "hi there");
        assert!(snap[1].at > 0.0);
        // Replayed rows carry no timeline or error.
        assert!(snap[0].parts.is_empty());
        assert!(snap[1].error.is_none());
    }

    #[test]
    fn open_chat_honours_history_limit_and_empty_memory() {
        let populated = fx();
        append_pair(&populated.memory, "u1", "a1");
        append_pair(&populated.memory, "u2", "a2");
        let session = open_chat(OpenChatInput {
            config: populated.config.clone(),
            persona: "phantom".to_string(),
            history_limit: Some(2),
            stderr: Some(Box::new(Vec::new())),
            working_dir: Some(populated.dir.path().to_path_buf()),
            memory: Some(Arc::clone(&populated.memory)),
            harnesses: Some(vec![mock(|_| vec![done("ok")])]),
            service_control: None,
        })
        .unwrap();
        let snap = session.transcript().snapshot();
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].text, "u2");
        assert_eq!(snap[1].text, "a2");

        let fresh = fx();
        let session = open_with(&fresh, vec![mock(|_| vec![done("ok")])]);
        assert!(session.transcript().is_empty());
    }

    // ------------------------------------------------------------------- send

    #[test]
    fn send_without_a_harness_reports_the_settings_hint() {
        let fx = fx();
        let mut session = open_with(&fx, Vec::new());
        let events = session.send("hello", None, 1000);
        assert_eq!(
            events,
            vec![ChatEvent::Error(
                "No harness available. Open settings (ctrl+s) → the phantom's Brain to pick one."
                    .to_string()
            )]
        );
        // Nothing was written to memory.
        assert!(fx
            .memory
            .recent_turns_for_conversation_display("phantom", "cli:tui:phantom", 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn send_maps_chunks_to_events_and_closes_open_tools() {
        let fx = fx();
        let detail = read_detail();
        let line = useful_tool_activity_line(&detail).unwrap();
        let mut session = open_with(
            &fx,
            vec![mock(move |_| {
                vec![
                    HarnessChunk::Text("Hel".into()),
                    HarnessChunk::Progress {
                        note: "Reading main.rs".into(),
                        tool: Some(detail.clone()),
                    },
                    HarnessChunk::Text("lo".into()),
                    done("Hello"),
                ]
            })],
        );
        let events = session.send("hi", None, 1000);
        assert_eq!(
            events,
            vec![
                ChatEvent::Text("Hel".into()),
                ChatEvent::Tool {
                    index: 0,
                    title: "Reading main.rs".into(),
                },
                ChatEvent::ToolDone { index: 0, ms: 0 },
                ChatEvent::Text("lo".into()),
                ChatEvent::Done("Hello".into()),
            ]
        );
        // The detail derives a useful line; the note was already descriptive.
        assert_eq!(line, "Reading main.rs");
    }

    #[test]
    fn a_nameless_tool_note_gets_the_derived_title_and_useless_tools_are_dropped() {
        let fx = fx();
        let detail = read_detail();
        let expected = useful_tool_activity_line(&detail).unwrap();
        let useless = ToolCallDetail {
            title: "t".into(),
            name: None,
            kind: "search".into(),
            ..Default::default()
        };
        let mut session = open_with(
            &fx,
            vec![mock(move |_| {
                vec![
                    // A nameless call's note is the bare "tool".
                    HarnessChunk::Progress {
                        note: "tool".into(),
                        tool: Some(detail.clone()),
                    },
                    // A tool with no useful description is not a TUI step.
                    HarnessChunk::Progress {
                        note: "tool".into(),
                        tool: Some(useless.clone()),
                    },
                    done("ok"),
                ]
            })],
        );
        let events = session.send("hi", None, 1000);
        assert_eq!(
            events,
            vec![
                ChatEvent::Tool {
                    index: 0,
                    title: expected,
                },
                ChatEvent::ToolDone { index: 0, ms: 0 },
                ChatEvent::Done("ok".into()),
            ]
        );
    }

    #[test]
    fn reasoning_heartbeat_and_errors_map_one_to_one() {
        let fx = fx();
        let mut session = open_with(
            &fx,
            vec![mock(|_| {
                vec![
                    HarnessChunk::Replay("checking the file".into()),
                    HarnessChunk::Heartbeat,
                    HarnessChunk::Error(harness_error("boom")),
                ]
            })],
        );
        let events = session.send("hi", None, 1000);
        assert_eq!(
            events,
            vec![
                ChatEvent::Reasoning("checking the file".into()),
                ChatEvent::Thinking,
                ChatEvent::Error("boom".into()),
            ]
        );
    }

    #[test]
    fn an_aborted_turn_skips_the_error_and_persists_the_interrupted_user_message() {
        let fx = fx();
        let signal = AbortSignal::new();
        let abort_from_harness = signal.clone();
        let mut session = open_with(
            &fx,
            vec![mock(move |_| {
                // The turn is aborted while it is streaming (^c / `/stop`).
                abort_from_harness.abort_with_reason("stop");
                vec![
                    HarnessChunk::Text("partial".into()),
                    HarnessChunk::Error(harness_error("aborted")),
                ]
            })],
        );
        let events = session.send("remember this", Some(&signal), 1000);
        // Text already streamed, the aborted error chunk is skipped, and the
        // interrupted turn is written to history and closed with Done.
        assert_eq!(
            events,
            vec![
                ChatEvent::Text("partial".into()),
                ChatEvent::Done("partial".into()),
            ]
        );
        let turns = fx
            .memory
            .recent_turns_for_conversation_display("phantom", "cli:tui:phantom", 10)
            .unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].text, "remember this");
        assert_eq!(turns[1].role, Role::Assistant);
        assert!(turns[1]
            .text
            .contains(crate::turn::orchestrator::INTERRUPTED_MARKER));
        assert!(turns[1].text.contains("partial"));
    }

    // ------------------------------------------------------- durable facts

    #[test]
    fn fact_extraction_runs_in_the_agent_dir_not_the_working_dir() {
        use crate::turn::harness::ToolsMode;
        let mut fx = fx();
        fx.config.durable_facts = Some(crate::config::DEFAULT_DURABLE_FACTS);
        // Seed more than the 30-turn window so the oldest rows are evicted and
        // the post-turn extraction fires. Its harness temp files belong under
        // the persona dir, not the project the TUI was launched from (#426).
        for i in 0..16 {
            append_pair(&fx.memory, &format!("u{i}"), &format!("a{i}"));
        }
        let seen: Arc<std::sync::Mutex<Vec<HarnessRequest>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let capture = Arc::clone(&seen);
        let harness = mock(move |req| {
            capture.lock().unwrap().push(req);
            vec![done("[]")]
        });
        let mut session = open_with(&fx, vec![harness]);
        session.send("hello", None, 1000);
        let expected = fx.config.personas_dir.join("phantom");
        let expected_tmp = expected.join("tmp");
        // Extraction runs on its own thread after the turn (it must never hold
        // Done back): wait for its request to land before reading it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let (working_dir, tmp_base_dir) = loop {
            {
                let requests = seen.lock().unwrap();
                if let Some(found) = requests
                    .iter()
                    .find(|r| r.tools_mode == Some(ToolsMode::None) && r.mcp_none)
                {
                    break (found.working_dir.clone(), found.tmp_base_dir.clone());
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the extraction request never arrived"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        };
        assert_eq!(working_dir.as_deref(), Some(expected.as_path()));
        assert_eq!(tmp_base_dir.as_deref(), Some(expected_tmp.as_path()));
    }

    // ----------------------------------------------------------------- submit

    #[test]
    fn submit_streams_the_turn_into_the_session_transcript() {
        let fx = fx();
        let mut session = open_with(
            &fx,
            vec![mock(|_| {
                vec![
                    HarnessChunk::Text("hi ".into()),
                    HarnessChunk::Text("there".into()),
                    done("hi there"),
                ]
            })],
        );
        session.submit("hello", 1000);
        let snap = session.transcript().snapshot();
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].role, ChatRole::User);
        assert_eq!(snap[0].text, "hello");
        assert_eq!(snap[1].role, ChatRole::Assistant);
        assert_eq!(snap[1].text, "hi there");
        assert!(!session.turn().get_snapshot().busy);
    }

    #[test]
    fn submit_without_a_harness_records_the_error_on_the_reply_slot() {
        let fx = fx();
        let mut session = open_with(&fx, Vec::new());
        session.submit("hello", 1000);
        let snap = session.transcript().snapshot();
        assert_eq!(snap.len(), 2);
        assert_eq!(
            snap[1].error.as_deref(),
            Some("No harness available. Open settings (ctrl+s) → the phantom's Brain to pick one.")
        );
    }

    #[test]
    fn abort_turn_reaches_the_active_turn_signal() {
        let fx = fx();
        let mut session = open_with(&fx, vec![mock(|_| vec![done("ok")])]);
        let start = session.runner_mut().submit("hello", 1000).unwrap();
        assert!(!start.signal.is_aborted());
        session.abort_turn("stop");
        assert!(start.signal.is_aborted());
        assert_eq!(start.signal.abort_reason().as_deref(), Some("stop"));
    }

    // ---------------------------------------------------------------- commands

    #[test]
    fn command_answers_unknown_quit_and_help_and_passes_plain_text() {
        let fx = fx();
        let mut session = open_with(&fx, vec![mock(|_| vec![done("ok")])]);
        assert!(session.command("hello there").unwrap().is_none());
        assert!(session.command("/usr/bin/env").unwrap().is_none());

        let unknown = session.command("/wat").unwrap().unwrap();
        assert!(!unknown.quit);
        assert!(unknown.reply.starts_with("unknown command /wat"));

        let quit = session.command("/q").unwrap().unwrap();
        assert!(quit.quit);
        assert!(quit.reply.is_empty());
        assert!(session.command("/exit").unwrap().unwrap().quit);

        let help = session.command("/help").unwrap().unwrap();
        assert!(!help.quit);
        // The shared list plus the terminal-only /quit line.
        assert!(help.reply.contains("/status"));
        assert!(help.reply.contains("/quit — "));
    }

    #[test]
    fn command_runs_the_shared_dispatcher() {
        let fx = fx();
        let mut session = open_with(&fx, vec![mock(|_| vec![done("ok")])]);
        let stop = session.command("/stop").unwrap().unwrap();
        assert!(!stop.quit);
        // Nothing in flight: the dispatcher answers instead of aborting.
        assert!(!stop.reply.is_empty());
    }

    // ------------------------------------------------------ hold relay + reload

    #[test]
    fn poll_hold_relay_appends_a_notice_row_and_never_writes_to_memory() {
        let fx = fx();
        let mut session = open_with(&fx, vec![mock(|_| vec![done("ok")])]);
        let base = crate::js::now_ms() as i64;
        assert!(publish_hold_notice(
            session.agent_dir.to_str(),
            "judge",
            1,
            "🔒 held a request",
            base + 1000
        ));
        assert_eq!(session.poll_hold_relay(Some(base + 2000)), 1);
        let snap = session.transcript().snapshot();
        assert_eq!(snap.len(), 1);
        assert!(snap[0].notice);
        assert_eq!(snap[0].role, ChatRole::Assistant);
        assert_eq!(snap[0].text, "🔒 held a request");
        // Polling again hands back nothing new.
        assert_eq!(session.poll_hold_relay(Some(base + 3000)), 0);
        // Never written to memory.
        assert!(fx
            .memory
            .recent_turns_for_conversation_display("phantom", "cli:tui:phantom", 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn reload_harnesses_returns_the_injected_chain_untouched() {
        let fx = fx();
        let mut session = open_with(&fx, vec![mock(|_| vec![done("ok")])]);
        let ids = session.reload_harnesses(fx.config.clone());
        assert_eq!(ids, vec!["mock".to_string()]);
    }
}
