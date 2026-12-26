//! The production effects host: the engine behind [`EffectsHost`] (R8b).
//!
//! `App.tsx` starts its async work directly — `openChat`, `gatherStatus`,
//! `probeServiceActive`, `runDoctor` — and waits for each to answer back into
//! the effect state. This module is that host in Rust: [`EngineHost`]
//! implements [`EffectsHost`] over the engine and sends every answer through
//! one [`std::sync::mpsc`] channel, so the loop learns of an answer the same
//! way it learns of a keystroke ([`HostAnswer`]).
//!
//! Three effects run OFF the calling thread, as the `EffectsHost` contract
//! asks: the `/status` probes reach the network (5 s deadline), the service
//! probe costs a subprocess, and a doctor run takes seconds — the settings
//! screen paints `…`, the doctor screen `running checks...` and the app stays
//! quittable while they are in flight. Each runs on its own named
//! `tui-effect` thread and answers through the channel.
//!
//! `open_session` is the deliberate exception: the chat session is
//! single-threaded by design (`TranscriptStore` holds `Rc` messages and
//! `Box<dyn Fn()>` listeners, and a turn never crosses threads — see
//! [`super::chat_session`]), so the session cannot be built on a worker thread
//! and handed back. The open runs on the calling thread — the FRAME IS FROZEN
//! for the whole open (config load, sqlite seed, harness resolution) — and the
//! `SessionOpened` answer is queued straight away, as the TS promise settles:
//! the frame before the call (`opening <persona>…`) has already been painted,
//! and the work is the same `loadConfigForPersona` + `openChat` the TS event
//! loop runs on its own single thread between awaits.
//!
//! Harness stderr goes to the log pane, never onto the frame: the host hands
//! every open a writer into the [`LogSink`] the mount gave
//! [`crate::log_sink::set_log_sink`] (`App.tsx`'s
//! `{ write: chunk => logBuffer.push(chunk) }`). It is the host's sink, so a
//! re-resolve inside a turn lands there too, not just the open.
//!
//! The engine itself is behind [`EffectBackend`] so the host's threading,
//! tokens and answers are pinned by tests without touching the network, the
//! service manager or a doctor run.

use std::collections::HashMap;
use std::io::Write;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

use super::app_host::{EffectsHost, HostAnswer};
use super::chat_session::{open_chat, ChatSession, OpenChatInput};
use super::doctor::DoctorReport;
use super::snapshot;
use super::status::{self, StatusInput, StatusRows};
use crate::log_sink::LogSink;

/// The engine work behind the host's calls.
///
/// Production is [`SystemBackend`]; tests inject a fake so the host's tokens,
/// threads and answers are checked without network, service-manager or doctor
/// side effects. `open` runs on the calling thread; the other three run on
/// the host's worker threads, so the backend must be `Send + Sync`.
pub trait EffectBackend: Send + Sync + 'static {
    /// `openChat({config, persona, workingDir, stderr})`: open the chat
    /// session for `persona`. Called on the host's thread (see the module
    /// docs); `working_dir` is the launch cwd (`props.workingDir`) and
    /// `stderr` is where the harness writes: the log pane, never the frame.
    fn open(
        &self,
        persona: &str,
        working_dir: Option<PathBuf>,
        stderr: Box<dyn Write>,
    ) -> Result<ChatSession, String>;

    /// `gatherStatus({persona, chain})`: the live `/status` rows, with the
    /// probes the slash command prints.
    fn gather_status(&self, persona: &str, chain: Option<&[String]>) -> Result<StatusRows, String>;

    /// `probeServiceActive()`.
    fn probe_service(&self) -> Option<bool>;

    /// `runDoctor({persona, json: true, repair: false})`: the checks, read
    /// only, read back as the report document.
    fn run_doctor(&self, persona: &str) -> Result<Box<DoctorReport>, String>;
}

/// The production backend over the real engine.
pub struct SystemBackend;

impl EffectBackend for SystemBackend {
    fn open(
        &self,
        persona: &str,
        working_dir: Option<PathBuf>,
        stderr: Box<dyn Write>,
    ) -> Result<ChatSession, String> {
        // `loadConfigForPersona(personaName)` → `openChat`: the config is the
        // persona's own layer, the same one the turn runs against.
        let config = crate::config::load_for_persona(persona).map_err(|e| e.to_string())?;
        open_chat(OpenChatInput {
            config,
            persona: persona.to_string(),
            history_limit: None,
            stderr: Some(stderr),
            working_dir,
            memory: None,
            harnesses: None,
            service_control: None,
        })
        .map_err(|e| e.to_string())
    }

    fn gather_status(&self, persona: &str, chain: Option<&[String]>) -> Result<StatusRows, String> {
        // `load_for_persona`, not TS `loadConfig(persona)`: this is the layer
        // the live turn runs against (host harness bins applied), so the
        // `(unavailable)` marker always agrees with what a turn would start.
        let config = crate::config::load_for_persona(persona).map_err(|e| e.to_string())?;
        let mut probes = |config: &crate::config::Config, persona: &str| {
            crate::channels::status_probes::gather_status_probes_live(config, persona)
        };
        Ok(status::gather_status(
            &config,
            StatusInput { persona, chain },
            &mut probes,
        ))
    }

    fn probe_service(&self) -> Option<bool> {
        snapshot::probe_service_active()
    }

    fn run_doctor(&self, persona: &str) -> Result<Box<DoctorReport>, String> {
        let load = |persona: Option<&str>| crate::config::load(persona).map_err(|e| e.to_string());
        let mut ask = crate::doctor_cli::ask_key_live;
        let mut input = crate::doctor_cli::RunDoctorInput::new(&load, &mut ask);
        input.persona = Some(persona);
        input.json = true;
        // Read-only: opening a health screen must not repair anything behind
        // the user's back.
        input.repair = false;
        let mut out: Vec<u8> = Vec::new();
        let mut err: Vec<u8> = Vec::new();
        // A finding (code 1) is still a report: what the JSON document says is
        // what the screen paints. Only an unreadable document is an error.
        let _ = crate::doctor_cli::run_doctor(input, &mut out, &mut err);
        if out.is_empty() {
            // No document at all: `run_doctor` wrote why to `err` (a config
            // that does not parse, an unknown persona). TS throws that message
            // into the notice; a JSON error about empty input says nothing.
            let why = String::from_utf8_lossy(&err);
            let why = why.trim();
            if !why.is_empty() {
                return Err(why.strip_prefix("doctor: ").unwrap_or(why).to_string());
            }
        }
        let json = String::from_utf8_lossy(&out);
        super::doctor_report::from_cli_json(&json).map(Box::new)
    }
}

/// The answer a worker thread that could not be spawned sends, so a screen
/// waiting on `…` or `running checks...` is never left waiting forever.
const SPAWN_FAILED: &str = "could not start a worker thread";

/// The answer of a worker whose work panicked: TS catches any throw here.
const WORKER_PANICKED: &str = "the check stopped unexpectedly";

/// Harness stderr into the log pane (`{ write: chunk => logBuffer.push(chunk) }`).
struct SinkWriter(LogSink);

impl Write for SinkWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        (self.0)(&String::from_utf8_lossy(buf));
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The production [`EffectsHost`]: the engine behind the app's effects.
pub struct EngineHost {
    backend: Arc<dyn EffectBackend>,
    answers: Sender<HostAnswer>,
    /// The sessions this host holds, by the token of the open that made them
    /// (`opened` in `App.tsx`): the same persona can have two opens in
    /// flight, and each token closes only its own session.
    sessions: HashMap<u64, ChatSession>,
    /// The launch cwd turns run in (issue #575): passed to every open.
    working_dir: Option<PathBuf>,
    /// The log pane: where every session's harness stderr goes.
    log: LogSink,
}

impl EngineHost {
    /// The host over the real engine. Returns the host and the receiving end
    /// of its answers: the loop drains that receiver for [`HostAnswer`]s.
    /// `log` is the log pane's sink, the same one the mount gives
    /// [`crate::log_sink::set_log_sink`].
    pub fn new(log: LogSink) -> (Self, Receiver<HostAnswer>) {
        Self::with_backend(Arc::new(SystemBackend), log)
    }

    /// The host over an injected backend (tests).
    pub fn with_backend(
        backend: Arc<dyn EffectBackend>,
        log: LogSink,
    ) -> (Self, Receiver<HostAnswer>) {
        let (tx, rx) = mpsc::channel();
        (
            EngineHost {
                backend,
                answers: tx,
                sessions: HashMap::new(),
                working_dir: None,
                log,
            },
            rx,
        )
    }

    /// Run turns in `dir`: the launch cwd (`props.workingDir`, issue #575).
    pub fn with_working_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.working_dir = dir;
        self
    }

    /// The session held under `token`: the chat session an answered
    /// `open_session` opened and no `close_session` has closed yet.
    pub fn session(&self, token: u64) -> Option<&ChatSession> {
        self.sessions.get(&token)
    }

    /// The session held under `token`, to drive its turn and its commands
    /// (the loop's [`super::driver_host::RuntimeHost`] is the one caller).
    pub fn session_mut(&mut self, token: u64) -> Option<&mut ChatSession> {
        self.sessions.get_mut(&token)
    }

    /// The tokens of the sessions currently held, ascending (tests and
    /// diagnostics; nothing in the loop reads this).
    pub fn held_tokens(&self) -> Vec<u64> {
        let mut tokens: Vec<u64> = self.sessions.keys().copied().collect();
        tokens.sort_unstable();
        tokens
    }
}

/// Run `work` on its own thread and send its answer on `answers`. A thread
/// that cannot be spawned answers at once with `failed(..)`, and so does work
/// that panics: a screen is never left on `…` or `running checks...`.
fn off_loop(
    answers: &Sender<HostAnswer>,
    work: impl FnOnce() -> HostAnswer + Send + 'static,
    failed: impl Fn(&str) -> HostAnswer + Clone + Send + 'static,
) {
    let tx = answers.clone();
    let panicked = failed.clone();
    let spawned = std::thread::Builder::new()
        .name("tui-effect".to_string())
        .spawn(move || {
            let answer =
                catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|_| panicked(WORKER_PANICKED));
            let _ = tx.send(answer);
        });
    if spawned.is_err() {
        let _ = answers.send(failed(SPAWN_FAILED));
    }
}

impl EffectsHost for EngineHost {
    fn open_session(&mut self, token: u64, persona: &str) {
        // A token that still holds a session replaces it: the old session is
        // closed first, never leaked.
        if let Some(mut old) = self.sessions.remove(&token) {
            old.close();
        }
        let stderr = Box::new(SinkWriter(Arc::clone(&self.log)));
        let result = match self.backend.open(persona, self.working_dir.clone(), stderr) {
            Ok(session) => {
                self.sessions.insert(token, session);
                Ok(())
            }
            Err(message) => Err(message),
        };
        let _ = self.answers.send(HostAnswer::SessionOpened {
            token,
            persona: persona.to_string(),
            result,
        });
    }

    fn close_session(&mut self, token: u64) {
        if let Some(mut session) = self.sessions.remove(&token) {
            session.close();
        }
    }

    fn gather_status(&mut self, token: u64, persona: &str, chain: Option<&[String]>) {
        let backend = Arc::clone(&self.backend);
        let persona = persona.to_string();
        let chain = chain.map(|c| c.to_vec());
        off_loop(
            &self.answers,
            move || HostAnswer::StatusRows {
                token,
                result: backend.gather_status(&persona, chain.as_deref()),
            },
            move |why| HostAnswer::StatusRows {
                token,
                result: Err(why.to_string()),
            },
        );
    }

    fn probe_service(&mut self) {
        let backend = Arc::clone(&self.backend);
        off_loop(
            &self.answers,
            move || HostAnswer::ServiceProbed(backend.probe_service()),
            |_| HostAnswer::ServiceProbed(None),
        );
    }

    fn run_doctor(&mut self, token: u64, persona: &str) {
        let backend = Arc::clone(&self.backend);
        let persona = persona.to_string();
        off_loop(
            &self.answers,
            move || HostAnswer::DoctorReport {
                token,
                result: backend.run_doctor(&persona),
            },
            move |why| HostAnswer::DoctorReport {
                token,
                result: Err(why.to_string()),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::TryRecvError;
    use std::sync::{Condvar, Mutex};
    use std::time::{Duration, Instant};

    /// One answer, waiting at most a couple of seconds: a worker thread that
    /// never answers has wedged the host, which is what these tests are for.
    fn next_answer(rx: &Receiver<HostAnswer>) -> HostAnswer {
        rx.recv_timeout(Duration::from_secs(5))
            .expect("an answer within 5s")
    }

    fn quiet() -> LogSink {
        Arc::new(|_| {})
    }

    /// A latch the fake parks on until the test releases it, so a host that
    /// ran the effect on the calling thread cannot pass: the call would block
    /// here and the answer would already be queued before the release.
    #[derive(Default)]
    struct Gate {
        open: Mutex<bool>,
        cv: Condvar,
    }

    impl Gate {
        fn new() -> Arc<Self> {
            Arc::new(Gate::default())
        }

        /// Block until released, at most a few seconds: a worker the test
        /// never releases must not hang the whole test run.
        fn wait(&self) {
            let mut open = self.open.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !*open {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return;
                }
                let (guard, _) = self.cv.wait_timeout(open, left).unwrap();
                open = guard;
            }
        }

        fn release(&self) {
            *self.open.lock().unwrap() = true;
            self.cv.notify_all();
        }
    }

    /// A backend whose four effects return scripted results and record the
    /// calls it saw.
    struct FakeBackend {
        dir: PathBuf,
        calls: Mutex<Vec<String>>,
        open_err: Option<String>,
        status: Mutex<Result<StatusRows, String>>,
        service: Option<bool>,
        doctor_err: Option<String>,
        /// When set, `gather_status` and `run_doctor` park here first.
        gate: Mutex<Option<Arc<Gate>>>,
    }

    impl FakeBackend {
        fn new() -> Self {
            FakeBackend {
                dir: PathBuf::from("/tmp/pb-engine-host"),
                calls: Mutex::new(Vec::new()),
                open_err: None,
                status: Mutex::new(Ok(vec![("phantom".to_string(), "alice · v1".to_string())])),
                service: Some(true),
                doctor_err: Some("no doctor in the fake".to_string()),
                gate: Mutex::new(None),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl EffectBackend for FakeBackend {
        fn open(
            &self,
            persona: &str,
            working_dir: Option<PathBuf>,
            stderr: Box<dyn Write>,
        ) -> Result<ChatSession, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("open {persona} {}", working_dir.is_some()));
            if let Some(message) = &self.open_err {
                return Err(message.clone());
            }
            let dir = tempfile::tempdir().unwrap();
            let memory_db = dir.path().join("memory.sqlite");
            #[allow(clippy::arc_with_non_send_sync)]
            let memory = Arc::new(crate::memory::store::open(&memory_db).unwrap());
            let config = crate::config::Config {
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
                personas_dir: self.dir.clone(),
                memory_db_path: memory_db,
                config_path: PathBuf::from("/config.toml"),
                harnesses: crate::config::Harnesses {
                    chain: Vec::new(),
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
            };
            open_chat(OpenChatInput {
                config,
                persona: persona.to_string(),
                history_limit: None,
                stderr: Some(stderr),
                working_dir,
                memory: Some(memory),
                harnesses: Some(Vec::new()),
                service_control: None,
            })
            .map_err(|e| e.to_string())
        }

        fn gather_status(
            &self,
            persona: &str,
            chain: Option<&[String]>,
        ) -> Result<StatusRows, String> {
            self.calls.lock().unwrap().push(format!(
                "status {persona} {}",
                chain.map(|c| c.join(",")).unwrap_or_default()
            ));
            let gate = self.gate.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.wait();
            }
            self.status.lock().unwrap().clone()
        }

        fn probe_service(&self) -> Option<bool> {
            self.calls.lock().unwrap().push("probe".to_string());
            self.service
        }

        fn run_doctor(&self, persona: &str) -> Result<Box<DoctorReport>, String> {
            self.calls.lock().unwrap().push(format!("doctor {persona}"));
            let gate = self.gate.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.wait();
            }
            Err(self.doctor_err.clone().unwrap_or_else(|| "ok".to_string()))
        }
    }

    fn backend() -> Arc<FakeBackend> {
        let dir = tempfile::tempdir().unwrap();
        let personas = dir.path().join("personas");
        std::fs::create_dir_all(personas.join("phantom")).unwrap();
        std::fs::write(personas.join("phantom").join("SOUL.md"), "soul").unwrap();
        // Keep the TempDir alive for the whole test by leaking it: a test
        // process is short-lived and the fixture is a few files.
        let dir = dir.keep();
        Arc::new(FakeBackend {
            dir: dir.join("personas"),
            ..FakeBackend::new()
        })
    }

    #[test]
    fn open_session_holds_the_session_and_answers_with_its_token() {
        let b = backend();
        let (mut host, rx) = EngineHost::with_backend(b.clone(), quiet());
        host.open_session(7, "phantom");
        match next_answer(&rx) {
            HostAnswer::SessionOpened {
                token,
                persona,
                result,
            } => {
                assert_eq!(token, 7);
                assert_eq!(persona, "phantom");
                assert_eq!(result, Ok(()));
            }
            other => panic!("expected SessionOpened, got {other:?}"),
        }
        assert_eq!(host.held_tokens(), vec![7]);
        assert_eq!(b.calls(), vec!["open phantom false"]);
    }

    #[test]
    fn a_session_that_cannot_open_answers_the_error_and_holds_nothing() {
        let mut fake = FakeBackend::new();
        fake.open_err = Some("permission denied".to_string());
        let (mut host, rx) = EngineHost::with_backend(Arc::new(fake), quiet());
        host.open_session(3, "phantom");
        match next_answer(&rx) {
            HostAnswer::SessionOpened {
                token,
                persona,
                result,
            } => {
                assert_eq!(token, 3);
                assert_eq!(persona, "phantom");
                assert_eq!(result, Err("permission denied".to_string()));
            }
            other => panic!("expected SessionOpened, got {other:?}"),
        }
        assert!(host.held_tokens().is_empty());
    }

    #[test]
    fn close_session_only_closes_the_token_it_names() {
        let b = backend();
        let (mut host, rx) = EngineHost::with_backend(b, quiet());
        host.open_session(1, "phantom");
        host.open_session(2, "phantom");
        let _ = next_answer(&rx);
        let _ = next_answer(&rx);
        assert_eq!(host.held_tokens(), vec![1, 2]);
        host.close_session(1);
        assert_eq!(host.held_tokens(), vec![2]);
        // A token that holds nothing is a no-op, as the TS cleanup is.
        host.close_session(99);
        assert_eq!(host.held_tokens(), vec![2]);
    }

    #[test]
    fn reopening_under_the_same_token_replaces_the_held_session() {
        let b = backend();
        let (mut host, rx) = EngineHost::with_backend(b, quiet());
        host.open_session(4, "phantom");
        let _ = next_answer(&rx);
        host.open_session(4, "phantom");
        let _ = next_answer(&rx);
        assert_eq!(host.held_tokens(), vec![4]);
    }

    #[test]
    fn the_working_dir_is_the_launch_cwd() {
        let b = backend();
        let (host, rx) = EngineHost::with_backend(b.clone(), quiet());
        let mut host = host.with_working_dir(Some(PathBuf::from("/tmp/somewhere")));
        host.open_session(1, "phantom");
        let _ = next_answer(&rx);
        assert_eq!(b.calls(), vec!["open phantom true"]);
    }

    #[test]
    fn gather_status_runs_off_the_calling_thread_and_answers_its_token() {
        let b = backend();
        let gate = Gate::new();
        *b.gate.lock().unwrap() = Some(Arc::clone(&gate));
        let (mut host, rx) = EngineHost::with_backend(b.clone(), quiet());
        // The call RETURNS while the worker is still parked in the backend:
        // an effect run on the calling thread would block here instead.
        host.gather_status(11, "phantom", Some(&["claude".to_string()]));
        assert!(
            matches!(rx.try_recv(), Err(TryRecvError::Empty)),
            "the answer must wait for the worker, not land before release"
        );
        gate.release();
        match next_answer(&rx) {
            HostAnswer::StatusRows { token, result } => {
                assert_eq!(token, 11);
                assert_eq!(
                    result,
                    Ok(vec![("phantom".to_string(), "alice · v1".to_string())])
                );
            }
            other => panic!("expected StatusRows, got {other:?}"),
        }
        assert_eq!(b.calls(), vec!["status phantom claude"]);
    }

    #[test]
    fn a_failing_gather_answers_the_error_and_not_a_blank_reading() {
        let b = backend();
        *b.status.lock().unwrap() = Err("no config".to_string());
        let (mut host, rx) = EngineHost::with_backend(b, quiet());
        host.gather_status(12, "phantom", None);
        match next_answer(&rx) {
            HostAnswer::StatusRows { token, result } => {
                assert_eq!(token, 12);
                assert_eq!(result, Err("no config".to_string()));
            }
            other => panic!("expected StatusRows, got {other:?}"),
        }
    }

    #[test]
    fn probe_service_answers_the_service_state() {
        let b = backend();
        let (mut host, rx) = EngineHost::with_backend(b, quiet());
        host.probe_service();
        match next_answer(&rx) {
            HostAnswer::ServiceProbed(active) => assert_eq!(active, Some(true)),
            other => panic!("expected ServiceProbed, got {other:?}"),
        }
    }

    #[test]
    fn run_doctor_runs_off_the_calling_thread_and_answers_its_token() {
        let b = backend();
        let gate = Gate::new();
        *b.gate.lock().unwrap() = Some(Arc::clone(&gate));
        let (mut host, rx) = EngineHost::with_backend(b.clone(), quiet());
        // The call RETURNS while the worker is still parked in the backend:
        // an effect run on the calling thread would block here instead.
        host.run_doctor(21, "phantom");
        assert!(
            matches!(rx.try_recv(), Err(TryRecvError::Empty)),
            "the answer must wait for the worker, not land before release"
        );
        gate.release();
        match next_answer(&rx) {
            HostAnswer::DoctorReport { token, result } => {
                assert_eq!(token, 21);
                assert_eq!(result.err().as_deref(), Some("no doctor in the fake"));
            }
            other => panic!("expected DoctorReport, got {other:?}"),
        }
        assert_eq!(b.calls(), vec!["doctor phantom"]);
    }

    /// Run `f` as a host whose `config.toml` is `config` and nothing else.
    fn with_config<T>(config: &str, f: impl FnOnce() -> T) -> T {
        let dir = tempfile::tempdir().unwrap();
        let home = |name: &str| {
            let home = dir.path().join(name);
            std::fs::create_dir_all(home.join("phantombot")).unwrap();
            home.to_str().unwrap().to_string()
        };
        let scope = crate::engine_scope::EngineScope {
            config_home: home("config"),
            data_home: home("data"),
            state_home: home("state"),
            log_sink: Some(quiet()),
            persona: None,
        };
        std::fs::write(dir.path().join("config/phantombot/config.toml"), config).unwrap();
        crate::engine_scope::run_in_engine_scope(scope, f)
    }

    #[test]
    fn harness_warnings_go_to_the_log_pane_not_onto_the_frame() {
        let seen = Arc::new(Mutex::new(String::new()));
        let into = Arc::clone(&seen);
        let (mut host, rx) =
            EngineHost::new(Arc::new(move |chunk| into.lock().unwrap().push_str(chunk)));
        with_config(
            "[harnesses]\nchain = [\"claude\"]\n[harnesses.claude]\nbin = \"/nope/claude\"\n",
            || host.open_session(1, "phantom"),
        );
        match next_answer(&rx) {
            HostAnswer::SessionOpened { result, .. } => assert_eq!(result, Ok(())),
            other => panic!("expected SessionOpened, got {other:?}"),
        }
        let seen = seen.lock().unwrap();
        assert!(seen.contains("claude"), "log pane got: {seen:?}");
    }

    #[test]
    fn a_doctor_that_cannot_load_the_config_says_why() {
        let message = with_config("this is not toml", || {
            SystemBackend.run_doctor("phantom").unwrap_err()
        });
        assert!(message.contains("config.toml"), "{message}");
    }

    #[test]
    fn work_that_panics_still_answers() {
        let (tx, rx) = mpsc::channel();
        off_loop(
            &tx,
            || panic!("boom"),
            |why| HostAnswer::DoctorReport {
                token: 5,
                result: Err(why.to_string()),
            },
        );
        match next_answer(&rx) {
            HostAnswer::DoctorReport { token, result } => {
                assert_eq!(token, 5);
                assert_eq!(result.err().as_deref(), Some(WORKER_PANICKED));
            }
            other => panic!("expected DoctorReport, got {other:?}"),
        }
    }
}
