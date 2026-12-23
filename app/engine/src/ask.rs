//! `phantombot ask` (src/cli/ask.ts, R7): fire one prompt through the
//! persona's harness chain, print the reply, and exit.
//!
//! The one-shot entry point for callers that want a persona's brain as a
//! tool: the voice agent's Twilio relay (`phantombot ask --stream -- -`),
//! shell scripts and pollers. Defaults to `--no-history`, so each
//! invocation is stateless; `--history` plus `--conversation` threads asks
//! together.
//!
//! `ask` NEVER sets `trusted`: it is the entry point for untrusted callers —
//! the email/Plane poller, the voice agent's relay, scripts, future apps — so
//! it fails closed. runTurn defaults `trusted` to false, so the content is
//! screened by the tool-less threat judge before any capable harness sees
//! it. The ONLY trust origin is the Telegram adapter's allow-listed
//! principal check. Do not add a `--trusted` flag here; that would be a
//! perimeter bypass.
//!
//! Output is the FINAL assistant text only — no progress chatter, no
//! tool-call traces. Exit codes: 0 success, 1 generic failure (the turn
//! threw, the chain produced no text, the durable-facts enqueue failed),
//! 2 configuration error (empty prompt, persona missing, no harnesses, stdin
//! unreadable).

use crate::config::{self, Config};
use crate::js;
use crate::memory::api::{Drawers, Journal, TurnStore};
use crate::memory::store::{open as open_memory, SqliteMemoryStore};
use crate::turn::chain::build_harness_chain;
use crate::turn::durable_facts::{make_durable_fact_puller, request_fact_extraction_if_enabled};
use crate::turn::harness::{AbortSignal, Harness, HarnessChunk};
use crate::turn::orchestrator::{
    run_turn, HookFn, PullFactsFn, RetrieveFn, ScreenFn, TurnError, TurnInput,
};
use crate::turn::screen::{make_screener, ScreenerDeps};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;

/// Written when `ask` has no prompt and stdin is a terminal.
pub const MISSING_PROMPT: &str =
    "phantombot ask: missing PROMPT. Pass it as an argument, or \"-\" / a pipe to read stdin.\n";

/// `readAllStdin`'s refusal: asking for `-` from a terminal would hang on an
/// EOF that only arrives on Ctrl-D, so fail fast with a clear message.
pub const STDIN_IS_TTY: &str = "cannot read prompt from \"-\": stdin is a TTY. Pipe input (e.g. `echo \"hi\" | phantombot ask -`) or pass the prompt as an argument.";

/// Where `ask` takes its prompt from (`promptSource`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptSource {
    Arg(String),
    Stdin,
    Missing,
}

/// `promptSource`: `-` means stdin, whether citty kept it as the positional
/// (after `--`) or swallowed it as an option (a bare `-` before `--`, seen
/// only in rawArgs). With no prompt at all, a piped stdin is the prompt; a
/// terminal is not.
pub fn prompt_source(
    prompt: Option<&str>,
    raw_args: &[String],
    stdin_is_tty: bool,
) -> PromptSource {
    if prompt == Some("-") {
        return PromptSource::Stdin;
    }
    if let Some(p) = prompt {
        return PromptSource::Arg(p.to_string());
    }
    let end = raw_args.iter().position(|a| a == "--");
    let options = match end {
        Some(i) => &raw_args[..i],
        None => raw_args,
    };
    if options.iter().any(|a| a == "-") {
        return PromptSource::Stdin;
    }
    if stdin_is_tty {
        PromptSource::Missing
    } else {
        PromptSource::Stdin
    }
}

/// `readAllStdin`: read all of `reader` as UTF-8, refusing a TTY.
pub fn read_all_stdin(reader: &mut dyn Read, is_tty: bool) -> Result<String, String> {
    if is_tty {
        return Err(STDIN_IS_TTY.to_string());
    }
    let mut buf = Vec::new();
    match reader.read_to_end(&mut buf) {
        Ok(_) => Ok(String::from_utf8_lossy(&buf).into_owned()),
        Err(e) => Err(e.to_string()),
    }
}

/// `resolvePersona`: the explicit flag, then the harness-injected
/// PHANTOMBOT_PERSONA, then the configured default.
pub fn resolve_persona(explicit: Option<&str>, config: &Config) -> String {
    if let Some(p) = explicit {
        if !p.is_empty() {
            return p.to_string();
        }
    }
    if let Ok(env) = std::env::var("PHANTOMBOT_PERSONA") {
        if !env.is_empty() {
            return env;
        }
    }
    config.default_persona.clone()
}

/// One `runAsk` call. The `out`/`err` sinks are the TS `out`/`err` options;
/// the rest are the injection points its tests use.
pub struct RunAskInput<'a> {
    pub prompt: String,
    pub persona: Option<String>,
    pub conversation: Option<String>,
    pub history: bool,
    pub stream: bool,
    /// Test injection: an already-loaded config (no config file is read).
    pub config: Option<&'a Config>,
    /// Test injection: the harness chain (no bins are resolved or probed).
    pub harnesses: Option<&'a [Arc<dyn Harness>]>,
    /// Test injection: replace the threat screen.
    pub screen: Option<&'a ScreenFn<'a>>,
    /// Test injection: an already-open memory store.
    pub memory: Option<&'a Arc<SqliteMemoryStore>>,
    /// Test injection: the turn's working directory.
    pub working_dir: Option<PathBuf>,
    /// Test injection: where the turn registry stamps a running turn.
    pub registry_dir: Option<PathBuf>,
    /// Test injection: where background-turn digests are written.
    pub digest_dir: Option<PathBuf>,
    pub out: &'a mut dyn Write,
    pub err: &'a mut dyn Write,
}

fn turn_error_message(e: &TurnError) -> String {
    match e {
        // `PersonaNotFoundError: no SOUL.md, BOOT.md or IDENTITY.md` — the TS
        // loadPersona message.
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

/// `runAsk`: exit code 0 / 1 / 2 (see the module docs).
pub fn run_ask(input: RunAskInput<'_>) -> i32 {
    let RunAskInput {
        prompt,
        persona: explicit_persona,
        conversation,
        history,
        stream,
        config: injected_config,
        harnesses: injected_harnesses,
        screen: injected_screen,
        memory: injected_memory,
        working_dir,
        registry_dir,
        digest_dir,
        out,
        err,
    } = input;

    let prompt = js::trim(&prompt).to_string();
    if prompt.is_empty() {
        let _ = err.write_all(b"phantombot ask: empty prompt\n");
        return 2;
    }

    // Target persona first, THEN its effective config (phantombot#439). `ask`
    // is the documented way a poller or script wakes a NON-default persona; on
    // the default layer it would answer with the wrong harness chain, voice and
    // retrieval policy.
    let loaded: Option<Config> = match injected_config {
        Some(_) => None,
        None => match config::load_for_persona(explicit_persona.as_deref().unwrap_or("")) {
            Ok(c) => Some(c),
            Err(e) => {
                let _ = writeln!(err, "phantombot ask: {e}");
                return 1;
            }
        },
    };
    let config: &Config = match injected_config {
        Some(c) => c,
        None => loaded.as_ref().expect("config loaded above"),
    };
    let persona = resolve_persona(explicit_persona.as_deref(), config);
    let agent_dir = config.personas_dir.join(&persona);
    if !agent_dir.exists() {
        let _ = writeln!(
            err,
            "phantombot ask: persona '{persona}' not found at {}",
            agent_dir.display()
        );
        return 2;
    }

    // Resolve harness binaries against the live filesystem like `run` does, so
    // an `ask` invoked from a systemd context (e.g. a command-task that shells
    // out to `phantombot ask`) doesn't hit `exit 127` on a PATH-relative `pi`
    // that lives outside the unit's narrow Environment=PATH (#181 §1).
    let resolved_bins: Option<Config>;
    let chain: Vec<Arc<dyn Harness>> = match injected_harnesses {
        Some(h) => h.to_vec(),
        None => {
            let path_env = std::env::var("PATH").unwrap_or_default();
            let resolved = crate::config::harness_availability::resolve_harness_bins_for_config(
                config, &path_env,
            );
            if let Some(warn) =
                crate::config::harness_availability::missing_warning(&resolved.missing)
            {
                let _ = err.write_all(warn.as_bytes());
            }
            resolved_bins = Some(resolved.config);
            let next = resolved_bins.as_ref().expect("resolved above");
            build_harness_chain(next, err, Some(&persona))
        }
    };
    if chain.is_empty() {
        let _ = err.write_all(
            b"phantombot ask: no harnesses configured. Run `phantombot harness` to pick at least one.\n",
        );
        return 2;
    }

    // Single-threaded CLI: `make_screener` takes the shared store handle in
    // TypeScript shape; the turn never crosses threads.
    #[allow(clippy::arc_with_non_send_sync)]
    let opened: Option<Arc<SqliteMemoryStore>> = match injected_memory {
        Some(_) => None,
        None => match open_memory(&config.memory_db_path) {
            Ok(m) => Some(Arc::new(m)),
            Err(e) => {
                let _ = writeln!(err, "phantombot ask: {e}");
                return 1;
            }
        },
    };
    let memory_arc: &Arc<SqliteMemoryStore> = match injected_memory {
        Some(m) => m,
        None => opened.as_ref().expect("memory opened above"),
    };
    let memory: &SqliteMemoryStore = memory_arc.as_ref();

    let conversation = conversation.unwrap_or_else(|| "cli:ask".to_string());
    let working_dir = working_dir.unwrap_or_else(crate::paths::home);

    // Instinct layer: auto-retrieve relevant memory/kb, but only for
    // conversational asks (history on). One-shot, no-history asks are
    // typically scripted/programmatic — skip the embed round-trip there.
    // Same conversational-only gating for the turn indexer and durable facts.
    let mut turn_indexer: Option<Box<HookFn<'_>>> = None;
    let mut retriever: Option<Box<RetrieveFn<'_>>> = None;
    let mut fact_puller: Option<Box<PullFactsFn<'_>>> = None;
    if history {
        let turn_indexing =
            crate::memory::turn_index::turn_indexing_from_retrieval(config.retrieval.as_ref());
        let retrieval =
            crate::memory::retrieval::retrieval_settings_from_config(config.retrieval.as_ref());
        let resolved_cfg =
            crate::vault::resolve::host().and_then(|host| crate::memory::config::resolve(&host));
        let index_path = crate::memory::index_path(&persona);
        if let Some(settings) = turn_indexing {
            let max_chars = resolved_cfg
                .as_ref()
                .and_then(|cfg| cfg.embeddings.document_chunk_chars())
                .unwrap_or(crate::memory::turn_index::TURN_EMBED_FALLBACK_MAX_CHARS);
            let embedder = resolved_cfg
                .as_ref()
                .and_then(|cfg| crate::memory::embed_job::ConfigEmbedder::new(&cfg.embeddings));
            let space = embedder.as_ref().and_then(|e| e.space.clone());
            let p = persona.clone();
            let c = conversation.clone();
            let ip = index_path.clone();
            turn_indexer = Some(Box::new(move || {
                let _ = crate::memory::turn_index::index_conversation_turns_if_due(
                    &crate::memory::turn_index::IndexConversationTurnsInput {
                        persona: &p,
                        conversation: &c,
                        memory,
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
            }) as Box<HookFn<'_>>);
        }
        if retrieval.enabled {
            let settings = retrieval.clone();
            let embeddings = resolved_cfg
                .as_ref()
                .map(|c| c.embeddings.clone())
                .unwrap_or(crate::memory::config::Embeddings::None);
            let persona_dir = agent_dir.clone();
            let ip = index_path.clone();
            let conv = conversation.clone();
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
        if let Some(puller) = make_durable_fact_puller(config, &persona, &conversation, memory) {
            fact_puller = Some(Box::new(move |_s: Option<&AbortSignal>| puller()));
        }
    }

    let mut turn = TurnInput::new(
        &persona,
        &conversation,
        &prompt,
        &agent_dir,
        &working_dir,
        &chain,
        memory,
        config.harness_idle_timeout_ms,
    );
    // Daily journal + standing memory: a conversational ask gets the same
    // memory instincts any other turn does.
    turn.journal = Some(memory as &dyn Journal);
    turn.drawers = Some(memory as &dyn Drawers);
    turn.no_history = !history;
    turn.hard_timeout_ms = Some(config.harness_hard_timeout_ms);
    turn.soft_timeout_ms = config.harness_soft_timeout_ms;
    turn.nudge_cap = config.harness_nudge_cap;
    turn.tool_timeout_ms = config.harness_tool_timeout_ms;
    turn.thinking_timeout_ms = config.harness_thinking_timeout_ms;
    let pc = config.prompt_cache_or_default();
    turn.prompt_cache = if pc.enabled { Some(pc) } else { None };
    turn.retrieve = retriever.as_deref();
    turn.index_turns = turn_indexer.as_deref();
    turn.pull_facts = fact_puller.as_deref();
    // #626 — NEVER extract in-process here: ask is a oneshot whose exit closes
    // the shared SQLite handle under the fire-and-forget extraction, silently
    // dropping the facts. The awaited enqueue after the turn hands the pass to
    // the daemon's drain loop instead.
    turn.extract_facts = None;
    // `phantombot ask --stream` is what the voice agent's Twilio relay calls
    // into: narrate before tools so a spoken reply can start on the first
    // sentence.
    turn.tool_narration = stream;
    turn.registry_dir = registry_dir;
    turn.digest_dir = digest_dir;
    turn.task_cancellation =
        crate::sandbox::task_capability::inherited_task_cancellation(&persona, None);
    // GHSA-w7w8: the production host behind this untrusted turn's bounded
    // session — the persona's own phantombot and vault.
    turn.session_host = Some(Arc::new(crate::sandbox::host::PersonaHost::new(&agent_dir)));

    // Threat screen. `ask` is always untrusted, so every turn is judged by the
    // tool-less classifier (running on the chain's claude harness) before the
    // harness runs. If the chain has no harness to judge with, the screener
    // HOLDS — same posture as a judge outage (#663).
    #[allow(clippy::arc_with_non_send_sync)]
    let screener = make_screener(
        config,
        &persona,
        &conversation,
        chain.clone(),
        Some(memory_arc.clone() as Arc<dyn TurnStore>),
        ScreenerDeps::default(),
    );
    let screener_ref: &ScreenFn<'_> = &*screener;
    turn.screen = Some(injected_screen.unwrap_or(screener_ref));

    let mut streamed_text = String::new();
    let mut harness_final = String::new();
    let mut succeeded = false;
    match run_turn(&turn) {
        Ok(chunks) => {
            for chunk in &chunks {
                match chunk {
                    HarnessChunk::Text(text) => {
                        if stream {
                            // NOTE: `run_turn` returns the turn's chunks
                            // after the turn completes (no chunk sink exists
                            // on this branch), so `--stream` currently writes
                            // the reply once the turn is over — it does NOT
                            // preserve first-sentence latency for the Twilio
                            // voice relay yet (R9 gate). Text chunks are
                            // assistant-spoken text only — tool calls and
                            // chain-of-thought come through as
                            // progress/heartbeat and are dropped here, same as
                            // non-stream mode.
                            let _ = out.write_all(text.as_bytes());
                            streamed_text.push_str(text);
                        }
                    }
                    HarnessChunk::Done { final_text, .. } => {
                        harness_final = final_text.clone();
                        succeeded = true;
                    }
                    _ => {}
                }
            }
        }
        Err(e) => {
            let _ = writeln!(err, "phantombot ask: {}", turn_error_message(&e));
            return 1;
        }
    }

    // #626 — hand eviction-cliff extraction to the daemon drain. AWAITED (a
    // plain INSERT) so the request is durable BEFORE the handle closes. A
    // failed enqueue FAILS THE COMMAND (exit 1): permanent silent loss is the
    // bug.
    if history {
        if let Err(e) = request_fact_extraction_if_enabled(config, &persona, &conversation, memory)
        {
            let _ = writeln!(
                err,
                "phantombot ask: durable-facts extraction enqueue failed: {e}"
            );
            return 1;
        }
    }

    if !succeeded {
        let _ = err.write_all(b"phantombot ask: harness chain produced no final reply\n");
        return 1;
    }

    if !stream {
        let _ = out.write_all(harness_final.as_bytes());
    }
    // Trail a newline if the emitted text didn't, so shell consumers don't get
    // a half-line at the prompt. Idempotent. In stream mode we check what we
    // actually streamed (`streamedText`) rather than the harness's reformatted
    // `finalText` — the two can disagree, and only what we wrote determines
    // whether stdout ends on a newline.
    let emitted: &str = if stream {
        &streamed_text
    } else {
        &harness_final
    };
    if !emitted.ends_with('\n') {
        let _ = out.write_all(b"\n");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::harness::{ChunkStream, HarnessRequest};
    use crate::turn::orchestrator::{ScreenAction, ScreenVerdict};
    use serde_json::Value;
    use std::sync::Mutex;

    struct ScriptedHarness {
        id: String,
        script: Vec<HarnessChunk>,
        invocations: Arc<Mutex<usize>>,
        last_user_message: Arc<Mutex<Option<String>>>,
    }

    impl ScriptedHarness {
        fn new(id: &str, script: Vec<HarnessChunk>) -> Self {
            ScriptedHarness {
                id: id.to_string(),
                script,
                invocations: Arc::new(Mutex::new(0)),
                last_user_message: Arc::new(Mutex::new(None)),
            }
        }
        fn invocations(&self) -> usize {
            *self.invocations.lock().unwrap()
        }
        fn last_user_message(&self) -> Option<String> {
            self.last_user_message.lock().unwrap().clone()
        }
    }

    impl Harness for ScriptedHarness {
        fn id(&self) -> &str {
            &self.id
        }
        fn available(&self) -> bool {
            true
        }
        fn invoke(&self, req: HarnessRequest) -> ChunkStream {
            *self.invocations.lock().unwrap() += 1;
            *self.last_user_message.lock().unwrap() = Some(req.user_message.clone());
            let out = self.script.clone();
            Box::new(out.into_iter())
        }
    }

    fn done(text: &str) -> HarnessChunk {
        HarnessChunk::Done {
            final_text: text.to_string(),
            final_segment: None,
            meta: serde_json::Map::new(),
        }
    }

    struct Fixture {
        dir: tempfile::TempDir,
        config: Config,
        memory: Arc<SqliteMemoryStore>,
        registry_dir: PathBuf,
        digest_dir: PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let personas = dir.path().join("personas");
        let agent_dir = personas.join("phantom");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(agent_dir.join("BOOT.md"), "# Phantom\n").unwrap();
        // testEnvIsolation: harnesses in tests keep the sandbox off.
        std::fs::write(
            agent_dir.join("security-policy.json"),
            r#"{"version":1,"enabled":false,"grants":[]}"#,
        )
        .unwrap();
        #[allow(clippy::arc_with_non_send_sync)]
        let memory = Arc::new(open_memory(&dir.path().join("memory.sqlite")).unwrap());
        let config = Config {
            default_persona: "phantom".into(),
            autostart_personas: None,
            autostart_modes: None,
            persona_layer: None,
            harness_idle_timeout_ms: 5000,
            harness_hard_timeout_ms: 5000,
            harness_soft_timeout_ms: None,
            harness_nudge_cap: None,
            harness_tool_timeout_ms: None,
            harness_thinking_timeout_ms: None,
            harness_startup_timeout_ms: 5000,
            personas_dir: personas,
            memory_db_path: dir.path().join("memory.sqlite"),
            config_path: dir.path().join("config.toml"),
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
                pi: crate::config::PiHarness::default(),
                codex: None,
            },
            channels: Value::Null,
            telegram_streaming: None,
            prompt_cache: None,
            tick: None,
            chattiness: None,
            update_channel: None,
            vault_agent_env: None,
            embeddings: Value::Null,
            retrieval: None,
            durable_facts: None,
            voice: Value::Null,
            jev: None,
            p2p: None,
        };
        let registry_dir = dir.path().join("turns");
        let digest_dir = dir.path().join("digests");
        Fixture {
            dir,
            config,
            memory,
            registry_dir,
            digest_dir,
        }
    }

    fn pass_screen(_content: &str, _signal: Option<&AbortSignal>) -> Option<ScreenVerdict> {
        Some(ScreenVerdict {
            action: ScreenAction::Pass,
            score: 0.0,
            reason: "test-bypass".into(),
            question: None,
            held_message: None,
        })
    }

    struct RunOpts<'a> {
        prompt: &'a str,
        persona: Option<&'a str>,
        conversation: Option<&'a str>,
        history: bool,
        stream: bool,
        harnesses: &'a [Arc<dyn Harness>],
    }

    impl<'a> RunOpts<'a> {
        fn new(prompt: &'a str, harnesses: &'a [Arc<dyn Harness>]) -> Self {
            RunOpts {
                prompt,
                // Explicit: the test process can carry an ambient
                // PHANTOMBOT_PERSONA, which `resolvePersona` prefers.
                persona: Some("phantom"),
                conversation: None,
                history: false,
                stream: false,
                harnesses,
            }
        }
    }

    fn run(fx: &Fixture, opts: RunOpts<'_>) -> (i32, String, String) {
        let mut out: Vec<u8> = Vec::new();
        let mut err: Vec<u8> = Vec::new();
        let screen: &ScreenFn<'_> = &pass_screen;
        let code = run_ask(RunAskInput {
            prompt: opts.prompt.to_string(),
            persona: opts.persona.map(str::to_string),
            conversation: opts.conversation.map(str::to_string),
            history: opts.history,
            stream: opts.stream,
            config: Some(&fx.config),
            harnesses: Some(opts.harnesses),
            screen: Some(screen),
            memory: Some(&fx.memory),
            working_dir: Some(fx.dir.path().to_path_buf()),
            registry_dir: Some(fx.registry_dir.clone()),
            digest_dir: Some(fx.digest_dir.clone()),
            out: &mut out,
            err: &mut err,
        });
        (
            code,
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8_lossy(&err).into_owned(),
        )
    }

    #[test]
    fn prints_the_harnesss_final_reply_and_exits_zero() {
        let fx = fixture();
        let h = Arc::new(ScriptedHarness::new(
            "h",
            vec![
                HarnessChunk::Text("Hi! ".into()),
                HarnessChunk::Text("I'm Robbie.".into()),
                done("Hi! I'm Robbie."),
            ],
        ));
        let chain: Vec<Arc<dyn Harness>> = vec![h.clone()];
        let (code, out, err) = run(&fx, RunOpts::new("who are you?", &chain));
        assert_eq!(code, 0, "stderr: {err}");
        assert_eq!(out, "Hi! I'm Robbie.\n");
        assert_eq!(err, "");
        // The turn ran once, on this chain, with the trimmed prompt.
        assert_eq!(h.invocations(), 1);
        assert_eq!(h.last_user_message().as_deref(), Some("who are you?"));
    }

    #[test]
    fn preserves_a_trailing_newline_the_harness_already_sent() {
        let fx = fixture();
        let chain: Vec<Arc<dyn Harness>> =
            vec![Arc::new(ScriptedHarness::new("h", vec![done("answer\n")]))];
        let (code, out, _err) = run(&fx, RunOpts::new("q", &chain));
        assert_eq!(code, 0);
        assert_eq!(out, "answer\n");
    }

    #[test]
    fn stream_mode_writes_the_text_chunks_it_streamed() {
        let fx = fixture();
        let chain: Vec<Arc<dyn Harness>> = vec![Arc::new(ScriptedHarness::new(
            "h",
            vec![
                HarnessChunk::Text("Hi! ".into()),
                HarnessChunk::Text("I'm Robbie.".into()),
                // The harness's reformatted final text differs from the
                // streamed deltas: the newline check follows what was emitted.
                done("Hi! I'm Robbie. (reformatted)"),
            ],
        ))];
        let mut opts = RunOpts::new("who are you?", &chain);
        opts.stream = true;
        let (code, out, _err) = run(&fx, opts);
        assert_eq!(code, 0);
        assert_eq!(out, "Hi! I'm Robbie.\n");
    }

    #[test]
    fn default_is_stateless_no_turns_persisted() {
        let fx = fixture();
        let chain: Vec<Arc<dyn Harness>> =
            vec![Arc::new(ScriptedHarness::new("h", vec![done("ok")]))];
        let (code, _out, _err) = run(&fx, RunOpts::new("first", &chain));
        assert_eq!(code, 0);
        assert!(fx
            .memory
            .recent_turns("phantom", "cli:ask", 50)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn history_persists_user_and_assistant_turns() {
        let fx = fixture();
        let chain: Vec<Arc<dyn Harness>> =
            vec![Arc::new(ScriptedHarness::new("h", vec![done("ok")]))];
        let mut opts = RunOpts::new("remember this", &chain);
        opts.history = true;
        opts.conversation = Some("voice-agent:call-42");
        let (code, _out, err) = run(&fx, opts);
        assert_eq!(code, 0, "stderr: {err}");
        let turns = fx
            .memory
            .recent_turns("phantom", "voice-agent:call-42", 50)
            .unwrap();
        assert_eq!(turns.len(), 2);
    }

    #[test]
    fn empty_prompt_exits_two() {
        let fx = fixture();
        let chain: Vec<Arc<dyn Harness>> = vec![Arc::new(ScriptedHarness::new("h", vec![]))];
        let (code, _out, err) = run(&fx, RunOpts::new("   ", &chain));
        assert_eq!(code, 2);
        assert!(err.contains("empty prompt"), "{err}");
    }

    #[test]
    fn missing_persona_dir_exits_two() {
        let fx = fixture();
        let chain: Vec<Arc<dyn Harness>> = vec![Arc::new(ScriptedHarness::new("h", vec![]))];
        let mut opts = RunOpts::new("hi", &chain);
        opts.persona = Some("ghost");
        let (code, _out, err) = run(&fx, opts);
        assert_eq!(code, 2);
        assert!(err.contains("persona 'ghost' not found"), "{err}");
    }

    #[test]
    fn no_harnesses_exits_two() {
        let fx = fixture();
        let chain: Vec<Arc<dyn Harness>> = vec![];
        let (code, _out, err) = run(&fx, RunOpts::new("hi", &chain));
        assert_eq!(code, 2);
        assert!(err.contains("no harnesses configured"), "{err}");
    }

    #[test]
    fn a_chain_that_produces_no_done_chunk_exits_one() {
        let fx = fixture();
        let chain: Vec<Arc<dyn Harness>> = vec![Arc::new(ScriptedHarness::new(
            "h",
            vec![HarnessChunk::Text("partial...".into())],
        ))];
        let (code, _out, err) = run(&fx, RunOpts::new("hi", &chain));
        assert_eq!(code, 1);
        assert!(err.contains("no final reply"), "{err}");
    }

    #[test]
    fn prompt_source_matches_the_typescript_table() {
        let argv = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(
            prompt_source(Some("hi"), &argv(&["hi"]), true),
            PromptSource::Arg("hi".into())
        );
        // `ask -- -`: citty keeps the marker as the positional.
        assert_eq!(
            prompt_source(Some("-"), &argv(&["--", "-"]), true),
            PromptSource::Stdin
        );
        // `ask -` / `ask --persona kai -`: citty swallows a bare "-".
        assert_eq!(
            prompt_source(None, &argv(&["-"]), false),
            PromptSource::Stdin
        );
        assert_eq!(
            prompt_source(None, &argv(&["--persona", "kai", "-"]), false),
            PromptSource::Stdin
        );
        // No prompt, piped stdin.
        assert_eq!(
            prompt_source(None, &argv(&["--persona", "kai"]), false),
            PromptSource::Stdin
        );
        // No prompt in a terminal is a usage error, not a hang on Ctrl-D.
        assert_eq!(prompt_source(None, &argv(&[]), true), PromptSource::Missing);
        // A literal prompt after `--` is the prompt, even one that looks like
        // a flag.
        assert_eq!(
            prompt_source(Some("--hidden"), &argv(&["--", "--hidden"]), true),
            PromptSource::Arg("--hidden".into())
        );
    }

    #[test]
    fn read_all_stdin_refuses_a_tty() {
        let mut data: &[u8] = b"hi from stdin\n";
        let err = read_all_stdin(&mut data, true).unwrap_err();
        assert_eq!(err, STDIN_IS_TTY);
        let mut data: &[u8] = b"hi from stdin\n";
        assert_eq!(read_all_stdin(&mut data, false).unwrap(), "hi from stdin\n");
    }

    #[test]
    fn resolve_persona_prefers_the_flag_then_the_ambient_persona() {
        let fx = fixture();
        assert_eq!(resolve_persona(Some("kai"), &fx.config), "kai");
        // Without a flag: the harness-injected PHANTOMBOT_PERSONA, then the
        // configured default.
        let env_persona = std::env::var("PHANTOMBOT_PERSONA")
            .ok()
            .filter(|s| !s.is_empty());
        match env_persona {
            Some(p) => assert_eq!(resolve_persona(None, &fx.config), p),
            None => assert_eq!(resolve_persona(None, &fx.config), "phantom"),
        }
    }
}
