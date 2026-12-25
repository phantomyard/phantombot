//! The chat turn on its own thread (item 14b: `ChatSession::send` moved off
//! the UI loop).
//!
//! `App.tsx` starts a turn with `for await (const event of send(text))` and
//! the app keeps painting and reading keys while it runs. The Rust session's
//! [`ChatSession::send`] is a blocking call, and the session is
//! single-threaded by design (`Rc` messages and `Box<dyn Fn()>` listeners in
//! the transcript), so the turn's work is copied out of the session into a
//! [`TurnJob`], the same owned snapshot `channels/daemon_turn.rs` builds on a
//! channel worker:
//!
//! - [`TurnJob::run`] runs the turn through `run_turn_streaming`, translates
//!   its chunks into [`ChatEvent`]s and hands each one to the caller's sink as
//!   it happens (the live-chunk sink `chat_session.rs` documents as the
//!   runtime shell's);
//! - [`spawn`] runs the job on a `tui-turn` thread and sends every event back
//!   as a [`TurnMessage`], calling `notify` after each one so the loop wakes
//!   (`Wake::Changed`); [`TurnMessage::Ended`] always follows;
//! - the loop applies each event with [`super::chat_session::ChatSession::apply_turn_event`]
//!   and, on `Ended`, calls [`super::chat_session::ChatSession::finish_turn`] —
//!   which returns the prompt queued behind an interrupt so the loop starts
//!   that one the same way.
//!
//! The abort signal is the runner's own ([`super::turn_runner::TurnStart`]`s
//! signal, cloned into the job), so `^c`, `/stop` and type-to-interrupt all
//! reach a running turn.
//!
//! The worker opens its own memory connection from the job's
//! `memory_db_path`: the session's `Arc<SqliteMemoryStore>` is not `Send`
//! (rusqlite's `Connection` is not `Sync`), and a channel turn already runs
//! over its own connection on its worker. WAL makes the two connections see
//! each other's writes. `memory_db_path` comes from `config`, so an
//! `OpenChatInput::memory` store whose file lives elsewhere is the session's
//! history view, never the turn's write target.
//!
//! Durable-fact extraction is NOT part of the turn: it is a model call of its
//! own and `run_turn_streaming` would run the hook inline, holding `Done`
//! back and keeping the screen busy until it returned (TS starts it un-awaited
//! for the same reason). A completed turn therefore leaves `extract_facts`
//! unset and starts `extract_durable_facts` on its own thread after the
//! stream, with its own signal and its own memory connection.

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;

use crate::config::Config;
use crate::memory::api::{Drawers, Journal, TurnOrigin, TurnStore as MemoryTurnStore};
use crate::memory::store::open as open_memory;
use crate::turn::harness::{AbortSignal, Harness, HarnessChunk};
use crate::turn::interrupted::{persist_interrupted_turn, InterruptedTurnInput};
use crate::turn::orchestrator::{run_turn_streaming, ReplyAudience, TurnError, TurnInput};
use crate::turn::tool_activity::useful_tool_activity_line;

use super::turn_runner::ChatEvent;

/// `makeRetriever`: `(query, signal) -> memory block`.
type Retriever<'a> = dyn Fn(&str, Option<&AbortSignal>) -> Option<String> + 'a;

/// `makeDurableFactPuller`: `signal -> durable-fact block`.
type FactPuller<'a> = dyn Fn(Option<&AbortSignal>) -> Option<String> + 'a;

/// The message a turn without a harness answers (the TS `send` guard).
pub const NO_HARNESS: &str =
    "No harness available. Open settings (ctrl+s) → the phantom's Brain to pick one.";

/// The worker thread that could not be spawned.
pub const SPAWN_FAILED: &str = "could not start a worker thread";

/// The event the worker sends when the turn panicked (the TS `catch` around
/// the `for await` loop).
pub const WORKER_PANICKED: &str = "the turn stopped unexpectedly";

/// What the turn worker sends over its channel, in stream order.
#[derive(Debug)]
pub enum TurnMessage {
    /// One event of the turn's stream: apply it with
    /// [`ChatSession::apply_turn_event`](super::chat_session::ChatSession::apply_turn_event).
    Event(ChatEvent),
    /// The stream ended without throwing: call
    /// [`ChatSession::finish_turn`](super::chat_session::ChatSession::finish_turn).
    /// Always the last message.
    Ended,
}

/// One turn's work, copied out of the session so it can cross to a worker
/// thread.
pub struct TurnJob {
    pub(crate) persona: String,
    pub(crate) conversation: String,
    pub(crate) text: String,
    pub(crate) config: Config,
    pub(crate) harnesses: Vec<Arc<dyn Harness>>,
    pub(crate) agent_dir: PathBuf,
    pub(crate) working_dir: PathBuf,
    pub(crate) memory_db_path: PathBuf,
    pub(crate) signal: AbortSignal,
}

fn turn_error_message(e: &TurnError) -> String {
    match e {
        TurnError::Persona(le) => match le {
            crate::persona::LoadError::NotFound => {
                "persona not found: no SOUL.md, BOOT.md or IDENTITY.md".to_string()
            }
            crate::persona::LoadError::Io(e) => e.to_string(),
        },
        TurnError::Memory(m) => m.to_string(),
        TurnError::Security(msg) => msg.clone(),
    }
}

/// Close a tool call in flight, if any: the previous tool ended `now_ms` after
/// it started.
fn close_open_tool(open_tool: &mut Option<(usize, u64)>, now_ms: u64) -> Option<ChatEvent> {
    open_tool
        .take()
        .map(|(index, started_at)| ChatEvent::ToolDone {
            index,
            ms: now_ms.saturating_sub(started_at),
        })
}

/// Keep the user's message when the turn is stopped (`^c`, `/stop`) or
/// superseded by a new message: `run_turn` only writes history on success, so
/// without this the terminal forgot what it had been asked.
fn persist_if_interrupted(
    memory: &dyn MemoryTurnStore,
    persona: &str,
    conversation: &str,
    text: &str,
    final_text: &str,
    signal: &AbortSignal,
    completed: bool,
) -> bool {
    if !signal.is_aborted() || completed {
        return false;
    }
    let reason = signal
        .abort_reason()
        .unwrap_or_else(|| "aborted".to_string());
    let _ = persist_interrupted_turn(&InterruptedTurnInput {
        memory,
        persona,
        conversation,
        reason: &reason,
        user_message: text,
        partial_reply: Some(final_text),
        trusted: true,
        channel: "tui",
    });
    true
}

/// The chunk stream translated to [`ChatEvent`]s, chunk by chunk, in order.
///
/// The live sink `run_turn_streaming` takes is `&dyn Fn`, so the translator's
/// own state sits in a [`RefCell`] while the turn runs.
struct Translator<'a> {
    emit: &'a mut dyn FnMut(ChatEvent),
    clock: &'a dyn Fn() -> u64,
    signal: AbortSignal,
    open_tool: Option<(usize, u64)>,
    next_tool_index: usize,
    final_text: String,
    /// True once a terminal `Done` chunk arrived: `run_turn` wrote history,
    /// so an abort that lands afterwards must not write a second,
    /// "interrupted" copy of a turn that actually finished.
    completed: bool,
}

impl Translator<'_> {
    /// One chunk of the stream: the old `ChatSession::send` match arms, in
    /// the order the chunks arrive.
    fn chunk(&mut self, chunk: &HarnessChunk) {
        match chunk {
            HarnessChunk::Text(text) => {
                // The model is writing its reply, so any tool it called has
                // ended: close it here rather than stretching its duration to
                // the next chunk.
                if let Some(done) = close_open_tool(&mut self.open_tool, (self.clock)()) {
                    (self.emit)(done);
                }
                self.final_text.push_str(text);
                (self.emit)(ChatEvent::Text(text.clone()));
            }
            HarnessChunk::Progress { note, tool } => {
                // Tool-less progress (raw non-JSON stdout lines) is not a tool
                // call: no TUI step for it.
                if let Some(tool) = tool {
                    if let Some(done) = close_open_tool(&mut self.open_tool, (self.clock)()) {
                        (self.emit)(done);
                    }
                    if let Some(line) = useful_tool_activity_line(tool) {
                        let index = self.next_tool_index;
                        self.next_tool_index += 1;
                        self.open_tool = Some((index, (self.clock)()));
                        // A nameless call's note is the bare "tool": show the
                        // useful derived description as the row title instead
                        // of dropping it.
                        let title = if note == "tool" { line } else { note.clone() };
                        (self.emit)(ChatEvent::Tool { index, title });
                    }
                }
            }
            HarnessChunk::Replay(note) => {
                // Model-written reasoning after a quiet window: the tool phase
                // is over, so close the in-flight tool first. Narration-decay
                // liveness (issue #551). A dedicated kind: it is NOT a tool
                // boundary, no tool row is appended, and the note only rides
                // the activity line.
                if let Some(done) = close_open_tool(&mut self.open_tool, (self.clock)()) {
                    (self.emit)(done);
                }
                (self.emit)(ChatEvent::Reasoning(note.clone()));
            }
            HarnessChunk::Heartbeat => (self.emit)(ChatEvent::Thinking),
            HarnessChunk::Done {
                final_text: done_text,
                ..
            } => {
                if let Some(done) = close_open_tool(&mut self.open_tool, (self.clock)()) {
                    (self.emit)(done);
                }
                self.final_text = done_text.clone();
                self.completed = true;
                (self.emit)(ChatEvent::Done(done_text.clone()));
            }
            HarnessChunk::Error(err) => {
                // A stop is not a failure: the harness's "aborted" error chunk
                // would otherwise paint a red error under a turn the user
                // ended.
                if self.signal.is_aborted() {
                    return;
                }
                if let Some(done) = close_open_tool(&mut self.open_tool, (self.clock)()) {
                    (self.emit)(done);
                }
                // Surface EVERY error chunk that gets this far: the chain only
                // yields terminal and chain-exhausted ones, and both mean the
                // user got no reply.
                (self.emit)(ChatEvent::Error(err.error.clone()));
            }
        }
    }
}

fn terminal(chunk: &HarnessChunk) -> bool {
    matches!(chunk, HarnessChunk::Done { .. } | HarnessChunk::Error(_))
}

impl TurnJob {
    /// Run the turn on this thread, its chunks translated into
    /// [`ChatEvent`]s and handed to `emit` in stream order as they arrive.
    ///
    /// `clock` is the time source for the tool-step durations and the
    /// interrupt write: the session's synchronous `send` passes its fixed
    /// `now_ms`, the worker passes the wall clock (`Date.now()`).
    ///
    /// Mirrors `ChatSession::send` chunk for chunk: the non-terminal chunks
    /// stream through `run_turn_streaming`'s live sink as they happen, and
    /// the terminal ones (`Done`, `Error`) come from the returned chunk list,
    /// as the engine's own streaming turn does. Everything this writes
    /// (history, interrupted turn, turn indexing, durable facts) goes through
    /// the worker's own memory connection.
    pub fn run(self, clock: &dyn Fn() -> u64, emit: &mut dyn FnMut(ChatEvent)) {
        if self.harnesses.is_empty() {
            emit(ChatEvent::Error(NO_HARNESS.to_string()));
            return;
        }
        // The SQLite connection is created and consumed on this thread: the
        // session's handle is not `Send`, and a channel turn already opens its
        // own on the worker (channels/daemon_turn.rs).
        #[allow(clippy::arc_with_non_send_sync)]
        let memory = match open_memory(&self.memory_db_path) {
            Ok(store) => Arc::new(store),
            Err(error) => {
                emit(ChatEvent::Error(error.to_string()));
                return;
            }
        };

        // Retrieval, turn indexing and durable facts behave on a terminal turn
        // exactly as they do on Telegram (TS `makeRetriever`,
        // `makeTurnIndexer`, `makeDurableFactPuller`, `makeFactExtractor`).
        let turn_indexing =
            crate::memory::turn_index::turn_indexing_from_retrieval(self.config.retrieval.as_ref());
        let retrieval = crate::memory::retrieval::retrieval_settings_from_config(
            self.config.retrieval.as_ref(),
        );
        let embeddings = crate::memory::config::Embeddings::of(&self.config);
        let index_path = crate::memory::index_path(&self.persona);

        let mut turn_indexer: Option<Box<dyn Fn()>> = None;
        if let Some(settings) = turn_indexing {
            let max_chars = embeddings
                .document_chunk_chars()
                .unwrap_or(crate::memory::turn_index::TURN_EMBED_FALLBACK_MAX_CHARS);
            let embedder = crate::memory::embed_job::ConfigEmbedder::new(&embeddings);
            let space = embedder.as_ref().and_then(|e| e.space.clone());
            let p = self.persona.clone();
            let c = self.conversation.clone();
            let ip = index_path.clone();
            let store = Arc::clone(&memory);
            turn_indexer = Some(Box::new(move || {
                let _ = crate::memory::turn_index::index_conversation_turns_if_due(
                    &crate::memory::turn_index::IndexConversationTurnsInput {
                        persona: &p,
                        conversation: &c,
                        memory: store.as_ref(),
                        settings: &settings,
                        index_path: &ip,
                        force: false,
                        embedder: embedder
                            .as_ref()
                            .map(|e| e as &dyn crate::memory::embed_job::Embedder),
                        space: space.as_ref(),
                        turn_embed_max_chars: max_chars,
                        now_ms: crate::js::now_ms() as i64,
                    },
                );
            }));
        }

        let mut retriever: Option<Box<Retriever<'_>>> = None;
        if retrieval.enabled {
            let settings = retrieval.clone();
            let persona_dir = self.agent_dir.clone();
            let ip = index_path.clone();
            let conv = self.conversation.clone();
            retriever = Some(Box::new(
                move |query: &str, _signal: Option<&AbortSignal>| {
                    crate::memory::retrieval::retrieve_context(
                        &crate::memory::retrieval::RetrieveContextOptions {
                            query,
                            persona_dir: &persona_dir,
                            index_path: &ip,
                            embeddings: &embeddings,
                            settings: &settings,
                            conversation: Some(conv.as_str()),
                            now_ms: crate::js::now_ms(),
                        },
                    )
                },
            ));
        }

        let fact_puller = crate::turn::durable_facts::make_durable_fact_puller(
            &self.config,
            &self.persona,
            &self.conversation,
            memory.as_ref(),
        );
        let puller: Option<Box<FactPuller<'_>>> = fact_puller
            .map(|f| Box::new(move |_s: Option<&AbortSignal>| f()) as Box<FactPuller<'_>>);

        let mut turn = TurnInput::new(
            &self.persona,
            &self.conversation,
            &self.text,
            &self.agent_dir,
            &self.working_dir,
            &self.harnesses,
            memory.as_ref(),
            self.config.harness_idle_timeout_ms,
        );
        turn.journal = Some(memory.as_ref() as &dyn Journal);
        turn.drawers = Some(memory.as_ref() as &dyn Drawers);
        turn.hard_timeout_ms = Some(self.config.harness_hard_timeout_ms);
        turn.soft_timeout_ms = self.config.harness_soft_timeout_ms;
        turn.nudge_cap = self.config.harness_nudge_cap;
        turn.tool_timeout_ms = self.config.harness_tool_timeout_ms;
        turn.thinking_timeout_ms = self.config.harness_thinking_timeout_ms;
        let pc = self.config.prompt_cache_or_default();
        turn.prompt_cache = if pc.enabled { Some(pc) } else { None };
        // A terminal conversation is a conversation: history, retrieval,
        // durable facts and turn indexing all behave as they do on Telegram.
        turn.no_history = false;
        turn.retrieve = retriever.as_deref();
        turn.index_turns = turn_indexer.as_deref();
        turn.pull_facts = puller.as_deref();
        // Unset: extraction runs after the stream on its own thread (see the
        // module docs), never inline before `Done`.
        turn.extract_facts = None;
        // See the trust note at chat_session.rs's top. Trusted turns skip the
        // threat screen, so no screener is built here.
        turn.trusted = true;
        // Interactive and private: this turn is eligible to receive pending
        // background-turn digests, which is exactly where the owner should see
        // what a poller did on their behalf.
        turn.origin = Some(TurnOrigin::Channel);
        turn.reply_audience = ReplyAudience::Private;
        // Pre-tool narration: the intent sentence flushes before the tool's
        // silence begins, which is the whole reason tool calls are visible on
        // this screen.
        turn.tool_narration = true;
        turn.signal = Some(self.signal.clone());

        let state = RefCell::new(Translator {
            emit,
            clock,
            signal: self.signal.clone(),
            open_tool: None,
            next_tool_index: 0,
            final_text: String::new(),
            completed: false,
        });
        // What the live sink saw, in order. The sink is gated on the abort
        // signal, and `run_turn_streaming` never streams the terminal chunks,
        // so the returned list carries everything the sink saw as a prefix
        // plus what came after it stopped. Walking the list and skipping that
        // prefix translates every chunk exactly once and in order: the same
        // list `ChatSession::send` used to translate after the turn returned.
        let seen: RefCell<Vec<HarnessChunk>> = RefCell::new(Vec::new());
        let live = |chunk: &HarnessChunk| {
            seen.borrow_mut().push(chunk.clone());
            if !terminal(chunk) {
                state.borrow_mut().chunk(chunk);
            }
        };
        let result = run_turn_streaming(&turn, Some(&live));
        let mut translator = state.into_inner();
        let seen = seen.into_inner();

        match result {
            Ok(chunks) => {
                let mut already = 0usize;
                for chunk in &chunks {
                    if already < seen.len() && *chunk == seen[already] {
                        already += 1;
                        // A terminal chunk the sink saw (an Error) was not
                        // streamed: translate it here, in its place.
                        if terminal(chunk) {
                            translator.chunk(chunk);
                        }
                    } else {
                        translator.chunk(chunk);
                    }
                }
                if persist_if_interrupted(
                    memory.as_ref(),
                    &self.persona,
                    &self.conversation,
                    &self.text,
                    &translator.final_text,
                    &translator.signal,
                    translator.completed,
                ) {
                    (translator.emit)(ChatEvent::Done(translator.final_text.clone()));
                }
            }
            Err(e) => {
                // An aborted turn is the user pressing ^c (or typing /stop), or
                // a new message superseding it, not a failure to report as one.
                if translator.signal.is_aborted() {
                    persist_if_interrupted(
                        memory.as_ref(),
                        &self.persona,
                        &self.conversation,
                        &self.text,
                        &translator.final_text,
                        &translator.signal,
                        translator.completed,
                    );
                    let final_text = translator.final_text.clone();
                    (translator.emit)(ChatEvent::Done(final_text));
                } else {
                    let message = turn_error_message(&e);
                    (translator.emit)(ChatEvent::Error(message));
                }
            }
        }

        // Durable-fact extraction: a model call of its own, started only
        // after a turn that finished (`Done` arrived), on its own thread with
        // its own signal so neither `^c` nor a slow fact call can hold the
        // reply back. The extractor opens its own memory connection.
        if translator.completed
            && self.config.durable_facts.is_some_and(|s| s.enabled)
            && !self.harnesses.is_empty()
        {
            let config = self.config.clone();
            let persona = self.persona.clone();
            let conversation = self.conversation.clone();
            let agent_dir = self.agent_dir.clone();
            let harnesses = self.harnesses.clone();
            let spawned = std::thread::Builder::new()
                .name("tui-extract".to_string())
                .spawn(crate::engine_scope::inherit_scope(move || {
                    crate::channels::daemon_turn::extract_durable_facts(
                        &config,
                        &persona,
                        &conversation,
                        &agent_dir,
                        &harnesses,
                        &AbortSignal::new(),
                    );
                }));
            if let Err(error) = spawned {
                crate::log::warn(
                    "tui: could not start durable-fact extraction",
                    &[("error", serde_json::Value::String(error.to_string()))],
                );
            }
        }
    }
}

/// One turn running on a `tui-turn` thread: its messages arrive in stream
/// order, the last one always [`TurnMessage::Ended`].
pub struct TurnWorker {
    messages: Receiver<TurnMessage>,
}

impl TurnWorker {
    /// Take the next message the worker sent, without blocking. `None` when
    /// nothing is waiting; `notify` woke the loop when a message landed.
    pub fn try_next(&self) -> Option<TurnMessage> {
        self.messages.try_recv().ok()
    }

    /// Block until the worker's next message, or `None` when the worker is
    /// gone. The loop reads its messages after `notify`; this is for tests
    /// and for a caller that would rather wait than poll.
    pub fn recv(&self) -> Option<TurnMessage> {
        self.messages.recv().ok()
    }
}

/// Run `job` on a `tui-turn` thread. Every [`ChatEvent`] the turn produces is
/// sent as [`TurnMessage::Event`] as it happens, followed by
/// [`TurnMessage::Ended`]; `notify` runs after each send so the loop wakes
/// (`Wake::Changed`).
///
/// A panic in the turn lands as an error event (`WORKER_PANICKED`) before
/// `Ended`, so the loop never waits on a turn that can no longer finish. A
/// thread that cannot be started comes back as `Err(SPAWN_FAILED)`.
pub fn spawn(job: TurnJob, notify: impl Fn() + Send + 'static) -> Result<TurnWorker, String> {
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("tui-turn".to_string())
        .spawn(move || {
            let send = |message: TurnMessage| {
                let _ = tx.send(message);
                notify();
            };
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let clock = || crate::js::now_ms() as u64;
                job.run(&clock, &mut |event| send(TurnMessage::Event(event)));
            }));
            if ran.is_err() {
                send(TurnMessage::Event(ChatEvent::Error(
                    WORKER_PANICKED.to_string(),
                )));
            }
            send(TurnMessage::Ended);
        });
    match spawned {
        Ok(_) => Ok(TurnWorker { messages: rx }),
        Err(_) => Err(SPAWN_FAILED.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::chat_session::testing::*;
    use super::*;
    use crate::turn::harness::HarnessRequest;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    fn collect(messages: &TurnWorker, within: Duration) -> Vec<TurnMessage> {
        let deadline = Instant::now() + within;
        let mut out = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                panic!("the worker did not end its turn in time; got {out:?}");
            }
            match messages.messages.recv_timeout(left) {
                Ok(message) => {
                    let ended = matches!(message, TurnMessage::Ended);
                    out.push(message);
                    if ended {
                        return out;
                    }
                }
                Err(error) => panic!("the worker stopped: {error}; got {out:?}"),
            }
        }
    }

    fn events_of(messages: &[TurnMessage]) -> Vec<ChatEvent> {
        messages
            .iter()
            .filter_map(|message| match message {
                TurnMessage::Event(event) => Some(event.clone()),
                TurnMessage::Ended => None,
            })
            .collect()
    }

    #[test]
    fn a_job_without_a_harness_reports_the_settings_hint() {
        let fx = fx();
        let session = open_with(&fx, Vec::new());
        let job = session.turn_job("hello", AbortSignal::new());
        let mut events = Vec::new();
        job.run(&|| 1000, &mut |event| events.push(event));
        assert_eq!(events, vec![ChatEvent::Error(NO_HARNESS.to_string())]);
    }

    #[test]
    fn a_job_streams_the_same_events_as_the_session_send() {
        let detail = read_detail();
        let script = move || {
            vec![
                HarnessChunk::Text("Hel".into()),
                HarnessChunk::Progress {
                    note: "Reading main.rs".into(),
                    tool: Some(detail.clone()),
                },
                HarnessChunk::Text("lo".into()),
                done("Hello"),
            ]
        };
        let sync_fx = fx();
        let mut session = open_with(&sync_fx, vec![mock(move |_| script())]);
        let sent = session.send("hi", None, 1000);

        let worker_fx = fx();
        let detail = read_detail();
        let job_session = open_with(
            &worker_fx,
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
        let job = job_session.turn_job("hi", AbortSignal::new());
        let mut streamed = Vec::new();
        job.run(&|| 1000, &mut |event| streamed.push(event));

        assert_eq!(streamed, sent);
        assert_eq!(
            streamed,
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
        // The turn landed in the shared memory database, over the worker's
        // own connection.
        let turns = worker_fx
            .memory
            .recent_turns_for_conversation_display("phantom", "cli:tui:phantom", 10)
            .unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].text, "hi");
        assert_eq!(turns[1].text, "Hello");
    }

    /// Kai's parity ask on #1232: the seen-prefix skip must hold for a
    /// terminal `Error` (streamed to the sink, translated only in the walk)
    /// and for a fallback (a recoverable error from the first harness, the
    /// second answering) — the same events `ChatSession::send` returns.
    #[test]
    fn run_and_session_send_agree_on_terminal_errors_and_fallback() {
        // (a) A terminal Error chunk after streamed text.
        fn terminal_error_chain() -> Vec<Arc<dyn Harness>> {
            vec![mock(|_| {
                vec![
                    HarnessChunk::Text("partial".into()),
                    HarnessChunk::Error(harness_error("boom")),
                ]
            })]
        }
        let sync_fx = fx();
        let mut sync_session = open_with(&sync_fx, terminal_error_chain());
        let sent = sync_session.send("hi", None, 1000);
        let job_fx = fx();
        let job_session = open_with(&job_fx, terminal_error_chain());
        let job = job_session.turn_job("hi", AbortSignal::new());
        let mut streamed = Vec::new();
        job.run(&|| 1000, &mut |event| streamed.push(event));
        assert_eq!(streamed, sent);
        assert_eq!(
            streamed,
            vec![
                ChatEvent::Text("partial".into()),
                ChatEvent::Error("boom".into())
            ]
        );

        // (b) The first harness streams text and fails recoverably; the
        // second answers the turn.
        fn fallback_chain(tag: &str) -> Vec<Arc<dyn Harness>> {
            // The cooldown store is process-wide: each run gets its own ids so
            // the first run's failure never cools down the second's primary.
            let primary: Arc<dyn Harness> = Arc::new(MockHarness {
                id: format!("test-primary-fallback-{tag}"),
                script: Box::new(|_| {
                    let mut err = harness_error("rate limited");
                    err.recoverable = true;
                    vec![
                        HarnessChunk::Text("hello ".into()),
                        HarnessChunk::Error(err),
                    ]
                }),
            });
            let backup: Arc<dyn Harness> = Arc::new(MockHarness {
                id: format!("test-backup-fallback-{tag}"),
                script: Box::new(|_| vec![done("hello world")]),
            });
            vec![primary, backup]
        }
        let sync_fx = fx();
        let mut sync_session = open_with(&sync_fx, fallback_chain("sync"));
        let sent = sync_session.send("hi", None, 1000);
        let job_fx = fx();
        let job_session = open_with(&job_fx, fallback_chain("job"));
        let job = job_session.turn_job("hi", AbortSignal::new());
        let mut streamed = Vec::new();
        job.run(&|| 1000, &mut |event| streamed.push(event));
        assert_eq!(streamed, sent);
        assert_eq!(
            streamed,
            vec![
                ChatEvent::Text("hello ".into()),
                ChatEvent::Done("hello world".into())
            ]
        );
    }

    #[test]
    fn spawn_streams_the_events_then_ended_and_wakes_the_loop_each_time() {
        let fx = fx();
        let session = open_with(
            &fx,
            vec![mock(|_| {
                vec![HarnessChunk::Text("hi ".into()), done("hi there")]
            })],
        );
        let job = session.turn_job("hello", AbortSignal::new());
        let notified = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&notified);
        let worker = spawn(job, move || {
            counter.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();
        let messages = collect(&worker, Duration::from_secs(5));
        assert!(matches!(messages.last(), Some(TurnMessage::Ended)));
        assert_eq!(
            events_of(&messages),
            vec![
                ChatEvent::Text("hi ".into()),
                ChatEvent::Done("hi there".into())
            ]
        );
        // One wake per message: the loop learns of every event the same way
        // it learns of a keystroke. (The send lands before the wake, so wait
        // for the last wake to be counted.)
        let deadline = Instant::now() + Duration::from_secs(1);
        while notified.load(Ordering::SeqCst) < messages.len() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(notified.load(Ordering::SeqCst), messages.len());
        assert!(worker.try_next().is_none());
    }

    /// A harness that never answers until its turn is aborted: the shape of a
    /// slow model call the user interrupts.
    struct HeldHarness {
        started: Arc<AtomicBool>,
    }

    impl Harness for HeldHarness {
        fn id(&self) -> &str {
            "held"
        }
        fn available(&self) -> bool {
            true
        }
        fn invoke(&self, req: HarnessRequest) -> crate::turn::harness::ChunkStream {
            self.started.store(true, Ordering::SeqCst);
            let signal = req.signal.clone();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !signal.as_ref().is_some_and(|signal| signal.is_aborted()) {
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Box::new(std::iter::empty())
        }
    }

    #[test]
    fn an_aborted_turn_stops_the_harness_and_ends_with_the_interrupted_reply() {
        let fx = fx();
        let started = Arc::new(AtomicBool::new(false));
        let harness = Arc::new(HeldHarness {
            started: Arc::clone(&started),
        });
        let session = open_with(&fx, vec![harness]);
        let signal = AbortSignal::new();
        let job = session.turn_job("stop me", signal.clone());
        let worker = spawn(job, || {}).unwrap();

        // Wait for the harness to be in flight, then ^c.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !started.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "the harness never started");
            std::thread::sleep(Duration::from_millis(2));
        }
        signal.abort_with_reason("stop");

        let messages = collect(&worker, Duration::from_secs(2));
        let events = events_of(&messages);
        assert_eq!(events.last(), Some(&ChatEvent::Done(String::new())));
        // The aborted turn is not an error: no Error event, and what the user
        // typed is kept in history.
        assert!(!events
            .iter()
            .any(|event| matches!(event, ChatEvent::Error(_))));
        let turns = fx
            .memory
            .recent_turns_for_conversation_display("phantom", "cli:tui:phantom", 10)
            .unwrap();
        assert!(turns.iter().any(|turn| turn.text == "stop me"));
    }

    #[test]
    fn a_prompt_typed_mid_turn_is_queued_and_handed_back_by_finish_turn() {
        let fx = fx();
        let started = Arc::new(AtomicBool::new(false));
        let harness = Arc::new(HeldHarness {
            started: Arc::clone(&started),
        });
        let mut session = open_with(&fx, vec![harness]);
        let first = session.runner_mut().submit("one", 1000).unwrap();
        session.begin_turn(&first.signal, 1000);
        let job = session.turn_job(&first.text, first.signal.clone());
        let worker = spawn(job, || {}).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while !started.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "the harness never started");
            std::thread::sleep(Duration::from_millis(2));
        }
        // A second prompt interrupts the running turn and waits for it.
        assert!(session.runner_mut().submit("two", 1001).is_none());
        assert!(first.signal.is_aborted());

        for message in collect(&worker, Duration::from_secs(2)) {
            if let TurnMessage::Event(event) = message {
                session.apply_turn_event(event, 1002);
            }
        }
        let next = session.finish_turn(1003).expect("the queued prompt");
        assert_eq!(next.text, "two");
    }

    #[test]
    fn ended_arrives_while_durable_fact_extraction_is_still_held_open() {
        use crate::memory::api::{AppendTurn, Role, TurnOrigin, TurnStore};
        use crate::turn::harness::ToolsMode;

        let mut fx = fx();
        fx.config.durable_facts = Some(crate::config::DEFAULT_DURABLE_FACTS);
        // Seed past the 30-turn window so a finished turn evicts and extracts.
        for i in 0..16 {
            let pair = |role: Role, text: String| AppendTurn {
                persona: "phantom".into(),
                conversation: "cli:tui:phantom".into(),
                role,
                text,
                source: None,
                origin: Some(TurnOrigin::Channel),
                embeddable: None,
            };
            fx.memory
                .append_turn_pair(
                    &pair(Role::User, format!("u{i}")),
                    &pair(Role::Assistant, format!("a{i}")),
                )
                .unwrap();
        }
        let started = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let was_started = Arc::clone(&started);
        let held = Arc::clone(&release);
        let harness = mock(move |req| {
            if req.tools_mode == Some(ToolsMode::None) && req.mcp_none {
                // The extraction model call: held open until the test lets go.
                was_started.store(true, Ordering::SeqCst);
                let deadline = Instant::now() + Duration::from_secs(5);
                while !held.load(Ordering::SeqCst) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(2));
                }
                return vec![done("[]")];
            }
            vec![HarnessChunk::Text("hi".into()), done("hi")]
        });
        let session = open_with(&fx, vec![harness]);
        let job = session.turn_job("hello", AbortSignal::new());
        let worker = spawn(job, || {}).unwrap();

        // The whole turn's stream ends while the extraction call is still
        // held open: Done and Ended never wait on a model call of their own.
        let messages = collect(&worker, Duration::from_secs(5));
        assert!(matches!(messages.last(), Some(TurnMessage::Ended)));
        assert_eq!(
            events_of(&messages).last(),
            Some(&ChatEvent::Done("hi".into()))
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !started.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(started.load(Ordering::SeqCst), "extraction never started");
        release.store(true, Ordering::SeqCst);
    }

    #[test]
    fn a_panicking_turn_lands_as_an_error_and_still_ends() {
        let fx = fx();
        let session = open_with(&fx, vec![mock(|_| panic!("the mock harness exploded"))]);
        let job = session.turn_job("hello", AbortSignal::new());
        let worker = spawn(job, || {}).unwrap();
        let messages = collect(&worker, Duration::from_secs(5));
        assert!(matches!(messages.last(), Some(TurnMessage::Ended)));
        assert_eq!(
            events_of(&messages),
            vec![ChatEvent::Error(WORKER_PANICKED.to_string())]
        );
    }
}
