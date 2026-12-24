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
//! and handed back. The open runs on the calling thread and the `SessionOpened`
//! answer is queued straight away, as the TS promise settles: the frame before
//! the call (`opening <persona>…`) has already been painted, and the work is
//! the same `loadConfigForPersona` + `openChat` the TS event loop runs on its
//! own single thread between awaits.
//!
//! The engine itself is behind [`EffectBackend`] so the host's threading,
//! tokens and answers are pinned by tests without touching the network, the
//! service manager or a doctor run.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

use super::app_host::{EffectsHost, HostAnswer};
use super::chat_session::{open_chat, ChatSession, OpenChatInput};
use super::doctor::DoctorReport;
use super::snapshot;
use super::status::{self, StatusInput, StatusRows};

/// The engine work behind the host's calls.
///
/// Production is [`SystemBackend`]; tests inject a fake so the host's tokens,
/// threads and answers are checked without network, service-manager or doctor
/// side effects. `open` runs on the calling thread; the other three run on
/// the host's worker threads, so the backend must be `Send + Sync`.
pub trait EffectBackend: Send + Sync + 'static {
    /// `openChat({config, persona, workingDir, stderr})`: open the chat
    /// session for `persona`. Called on the host's thread (see the module
    /// docs); `working_dir` is the launch cwd (`props.workingDir`).
    fn open(&self, persona: &str, working_dir: Option<PathBuf>) -> Result<ChatSession, String>;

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
    fn open(&self, persona: &str, working_dir: Option<PathBuf>) -> Result<ChatSession, String> {
        // `loadConfigForPersona(personaName)` → `openChat`: the config is the
        // persona's own layer, the same one the turn runs against.
        let config = crate::config::load_for_persona(persona).map_err(|e| e.to_string())?;
        open_chat(OpenChatInput {
            config,
            persona: persona.to_string(),
            history_limit: None,
            // The harness chain is resolved against the live filesystem inside
            // `open_chat`, as `run` and `ask` do.
            stderr: None,
            working_dir,
            memory: None,
            harnesses: None,
            service_control: None,
        })
        .map_err(|e| e.to_string())
    }

    fn gather_status(&self, persona: &str, chain: Option<&[String]>) -> Result<StatusRows, String> {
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
        let json = String::from_utf8_lossy(&out);
        super::doctor_report::from_cli_json(&json).map(Box::new)
    }
}

/// The answer a worker thread that could not be spawned sends, so a screen
/// waiting on `…` or `running checks...` is never left waiting forever.
const SPAWN_FAILED: &str = "could not start a worker thread";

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
}

impl EngineHost {
    /// The host over the real engine. Returns the host and the receiving end
    /// of its answers: the loop drains that receiver for [`HostAnswer`]s.
    pub fn new() -> (Self, Receiver<HostAnswer>) {
        Self::with_backend(Arc::new(SystemBackend))
    }

    /// The host over an injected backend (tests).
    pub fn with_backend(backend: Arc<dyn EffectBackend>) -> (Self, Receiver<HostAnswer>) {
        let (tx, rx) = mpsc::channel();
        (
            EngineHost {
                backend,
                answers: tx,
                sessions: HashMap::new(),
                working_dir: None,
            },
            rx,
        )
    }

    /// Run turns in `dir`: the launch cwd (`props.workingDir`, issue #575).
    pub fn with_working_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.working_dir = dir;
        self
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
/// that cannot be spawned answers at once with `failed()` instead.
fn off_loop(
    answers: &Sender<HostAnswer>,
    work: impl FnOnce() -> HostAnswer + Send + 'static,
    failed: impl FnOnce() -> HostAnswer,
) {
    let tx = answers.clone();
    let spawned = std::thread::Builder::new()
        .name("tui-effect".to_string())
        .spawn(move || {
            let _ = tx.send(work());
        });
    if spawned.is_err() {
        let _ = answers.send(failed());
    }
}

impl EffectsHost for EngineHost {
    fn open_session(&mut self, token: u64, persona: &str) {
        // A token that still holds a session replaces it: the old session is
        // closed first, never leaked.
        if let Some(mut old) = self.sessions.remove(&token) {
            old.close();
        }
        let result = match self.backend.open(persona, self.working_dir.clone()) {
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
            move || HostAnswer::StatusRows {
                token,
                result: Err(SPAWN_FAILED.to_string()),
            },
        );
    }

    fn probe_service(&mut self) {
        let backend = Arc::clone(&self.backend);
        off_loop(
            &self.answers,
            move || HostAnswer::ServiceProbed(backend.probe_service()),
            || HostAnswer::ServiceProbed(None),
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
            move || HostAnswer::DoctorReport {
                token,
                result: Err(SPAWN_FAILED.to_string()),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;

    /// One answer, waiting at most a couple of seconds: a worker thread that
    /// never answers has wedged the host, which is what these tests are for.
    fn next_answer(rx: &Receiver<HostAnswer>) -> HostAnswer {
        rx.recv_timeout(Duration::from_secs(5))
            .expect("an answer within 5s")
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
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl EffectBackend for FakeBackend {
        fn open(&self, persona: &str, working_dir: Option<PathBuf>) -> Result<ChatSession, String> {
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
                stderr: Some(Box::new(Vec::new())),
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
            self.status.lock().unwrap().clone()
        }

        fn probe_service(&self) -> Option<bool> {
            self.calls.lock().unwrap().push("probe".to_string());
            self.service
        }

        fn run_doctor(&self, persona: &str) -> Result<Box<DoctorReport>, String> {
            self.calls.lock().unwrap().push(format!("doctor {persona}"));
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
        let (mut host, rx) = EngineHost::with_backend(b.clone());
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
        let (mut host, rx) = EngineHost::with_backend(Arc::new(fake));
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
        let (mut host, rx) = EngineHost::with_backend(b);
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
        let (mut host, rx) = EngineHost::with_backend(b);
        host.open_session(4, "phantom");
        let _ = next_answer(&rx);
        host.open_session(4, "phantom");
        let _ = next_answer(&rx);
        assert_eq!(host.held_tokens(), vec![4]);
    }

    #[test]
    fn the_working_dir_is_the_launch_cwd() {
        let b = backend();
        let (host, rx) = EngineHost::with_backend(b);
        let mut host = host.with_working_dir(Some(PathBuf::from("/tmp/somewhere")));
        host.open_session(1, "phantom");
        let _ = next_answer(&rx);
        assert_eq!(host.working_dir, Some(PathBuf::from("/tmp/somewhere")));
    }

    #[test]
    fn gather_status_runs_off_the_calling_thread_and_answers_its_token() {
        let b = backend();
        let (mut host, rx) = EngineHost::with_backend(b.clone());
        // The call RETURNS before the answer: nothing has been sent yet (the
        // worker may not have run), and the loop keeps painting either way.
        host.gather_status(11, "phantom", Some(&["claude".to_string()]));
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
        let (mut host, rx) = EngineHost::with_backend(b);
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
        let (mut host, rx) = EngineHost::with_backend(b);
        host.probe_service();
        match next_answer(&rx) {
            HostAnswer::ServiceProbed(active) => assert_eq!(active, Some(true)),
            other => panic!("expected ServiceProbed, got {other:?}"),
        }
    }

    #[test]
    fn run_doctor_runs_off_the_calling_thread_and_answers_its_token() {
        let b = backend();
        let (mut host, rx) = EngineHost::with_backend(b.clone());
        host.run_doctor(21, "phantom");
        match next_answer(&rx) {
            HostAnswer::DoctorReport { token, result } => {
                assert_eq!(token, 21);
                assert_eq!(result.err().as_deref(), Some("no doctor in the fake"));
            }
            other => panic!("expected DoctorReport, got {other:?}"),
        }
        assert_eq!(b.calls(), vec!["doctor phantom"]);
    }
}
