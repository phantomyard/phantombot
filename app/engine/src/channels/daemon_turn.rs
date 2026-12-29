//! Build interactive turns on the blocking worker that owns their memory handle.

use std::{
    io::Write,
    path::Path,
    sync::{Arc, Mutex},
};

use crate::{
    config::{harness_availability, Config},
    memory::{api::TurnStore, store},
    sandbox::host::PersonaHost,
    turn::{
        chain::build_harness_chain,
        durable_facts::make_durable_fact_puller,
        harness::{AbortSignal, Harness, HarnessChunk},
        orchestrator::{PullFactsFn, ReplyAudience, RetrieveFn, TurnInput},
        screen::{make_screener, ScreenerDeps},
    },
};

use super::{
    daemon_startup::Fleet,
    reactions::{run_reaction_turn, ChannelReaction, ReactionTurnInput},
    turn_reply::{run_channel_turn, ChannelReply, ReplyChannel},
};

pub(super) struct DaemonTurnRunner {
    /// Shared so a voice-model change from the app reaches the next turn
    /// without a restart (`apply_voice`).
    config: Mutex<Config>,
    persona: String,
    /// Shared with the slash-command dispatcher: `/harness` reorders the chain
    /// for the next turn exactly as the TypeScript adapter's mutable array does.
    harnesses: Mutex<Vec<Arc<dyn Harness>>>,
    /// Wall-clock ms when this runner started (`serverStartedAt`).
    started_at: f64,
    /// Every persona this process serves, for the slash commands.
    fleet: Option<Arc<Fleet>>,
}

pub(super) struct DaemonTurn<'a> {
    pub channel: ReplyChannel,
    pub conversation: &'a str,
    pub text: &'a str,
    pub detail: Option<String>,
    pub audience: ReplyAudience,
    pub trusted: bool,
    /// The principal's own message started this turn.
    pub by_principal: bool,
    pub tool_narration: bool,
    pub prompt_suffix: String,
}

/// The memory instincts every interactive channel turn gets — TypeScript's
/// `makeRetriever`, `makeTurnIndexer` and `makeDurableFactPuller` as
/// `engine.ts` and PhantomChat's `server.ts` wire them (`None` means that
/// instinct is disabled in config). Durable-fact extraction is deliberately
/// NOT here: TS fires it out of band, and a channel turn runs it only after
/// the reply has been delivered (see [`DaemonTurnOutcome`]).
pub(crate) struct TurnHooks<'a> {
    retriever: Option<Box<RetrieveFn<'a>>>,
    turn_indexer: Option<Box<dyn Fn()>>,
    fact_puller: Option<Box<PullFactsFn<'a>>>,
    #[cfg(test)]
    embeddings: crate::memory::config::Embeddings,
}

/// What one channel turn hands back: the reply for the transport to deliver,
/// plus the durable-fact extraction job that runs only after delivery.
pub(super) struct DaemonTurnOutcome {
    pub reply: ChannelReply,
    pub after_delivery: Option<PostDelivery>,
}

/// The daemon's out-of-band fact extraction: started on its own blocking
/// thread after the reply is delivered, so a slow model call can never hold
/// the reply back, and given the daemon signal so shutdown aborts it.
pub(super) struct PostDelivery(Box<dyn FnOnce() + Send>);

impl PostDelivery {
    pub(crate) fn new(run: impl FnOnce() + Send + 'static) -> Self {
        Self(Box::new(run))
    }

    pub(crate) fn spawn(self) -> std::thread::JoinHandle<()> {
        std::thread::spawn(crate::engine_scope::inherit_scope(self.0))
    }
}

/// Run the durable-fact extractor for one evicted conversation window. Opens
/// its own SQLite handle on the extraction thread.
pub(crate) fn extract_durable_facts(
    config: &Config,
    persona: &str,
    conversation: &str,
    agent_dir: &Path,
    harnesses: &[Arc<dyn Harness>],
    signal: &AbortSignal,
) {
    let Ok(memory) = store::open(&config.memory_db_path) else {
        return;
    };
    #[allow(clippy::arc_with_non_send_sync)]
    let memory: Arc<dyn TurnStore> = Arc::new(memory);
    if let Some(extract) = crate::turn::durable_facts::make_fact_extractor_with_signal(
        config,
        persona,
        conversation,
        memory,
        harnesses,
        Some(agent_dir),
        None,
        Some(signal.clone()),
    ) {
        extract();
    }
}

pub(crate) fn build_turn_hooks<'a>(
    config: &'a Config,
    persona: &'a str,
    conversation: &'a str,
    agent_dir: &'a Path,
    memory: &'a Arc<store::SqliteMemoryStore>,
) -> TurnHooks<'a> {
    let retrieval =
        crate::memory::retrieval::retrieval_settings_from_config(config.retrieval.as_ref());
    let turn_indexing =
        crate::memory::turn_index::turn_indexing_from_retrieval(config.retrieval.as_ref());
    // The persona's own config — TS's makeRetriever/makeTurnIndexer read
    // `config.embeddings` of the persona taking the turn, never the host or
    // default persona's.
    let embeddings = crate::memory::config::Embeddings::of(config);
    let index_path = crate::memory::index_path(persona);

    let mut turn_indexer: Option<Box<dyn Fn()>> = None;
    if let Some(settings) = turn_indexing {
        let max_chars = embeddings
            .document_chunk_chars()
            .unwrap_or(crate::memory::turn_index::TURN_EMBED_FALLBACK_MAX_CHARS);
        let embedder = crate::memory::embed_job::ConfigEmbedder::new(&embeddings);
        let space = embedder.as_ref().and_then(|e| e.space.clone());
        let p = persona.to_string();
        let c = conversation.to_string();
        let ip = index_path.clone();
        let store = Arc::clone(memory);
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

    let mut retriever: Option<Box<RetrieveFn<'a>>> = None;
    if retrieval.enabled {
        let settings = retrieval.clone();
        let retriever_embeddings = embeddings.clone();
        let persona_dir = agent_dir.to_path_buf();
        let ip = index_path.clone();
        let conv = conversation.to_string();
        retriever = Some(Box::new(
            move |query: &str, _signal: Option<&AbortSignal>| {
                crate::memory::retrieval::retrieve_context(
                    &crate::memory::retrieval::RetrieveContextOptions {
                        query,
                        persona_dir: &persona_dir,
                        index_path: &ip,
                        embeddings: &retriever_embeddings,
                        settings: &settings,
                        conversation: Some(conv.as_str()),
                        now_ms: crate::js::now_ms(),
                    },
                )
            },
        ));
    }

    let fact_puller = make_durable_fact_puller(config, persona, conversation, memory.as_ref())
        .map(|f| Box::new(move |_s: Option<&AbortSignal>| f()) as Box<PullFactsFn<'_>>);

    TurnHooks {
        retriever,
        turn_indexer,
        fact_puller,
        #[cfg(test)]
        embeddings,
    }
}

/// Apply the hooks to one turn. Split out so a test pins that none of the
/// three is ever left unset (and that extraction stays out of `TurnInput`).
pub(crate) fn apply_turn_hooks<'a>(turn: &mut TurnInput<'a>, hooks: &'a TurnHooks<'a>) {
    turn.retrieve = hooks.retriever.as_deref();
    turn.index_turns = hooks.turn_indexer.as_deref();
    turn.pull_facts = hooks.fact_puller.as_deref();
    turn.extract_facts = None;
}

impl DaemonTurnRunner {
    pub fn new(config: Config, persona: String, warn: &mut dyn Write) -> Result<Self, String> {
        let path = std::env::var("PATH").unwrap_or_default();
        let resolved = harness_availability::resolve_harness_bins_for_config(&config, &path);
        if let Some(message) = harness_availability::missing_warning(&resolved.missing) {
            let _ = warn.write_all(message.as_bytes());
        }
        let config = resolved.config;
        let harnesses = build_harness_chain(&config, warn, Some(&persona));
        if harnesses.is_empty() {
            return Err(format!("persona '{persona}' has no usable harnesses"));
        }
        Ok(Self::with_harnesses(config, persona, harnesses))
    }

    /// With a chain the host already built.
    pub(super) fn with_harnesses(
        config: Config,
        persona: String,
        harnesses: Vec<Arc<dyn Harness>>,
    ) -> Self {
        Self {
            config: Mutex::new(config),
            persona,
            harnesses: Mutex::new(harnesses),
            started_at: crate::js::now_ms(),
            fleet: None,
        }
    }

    #[cfg(test)]
    pub(super) fn for_tests(config: Config, persona: &str) -> Self {
        Self {
            config: Mutex::new(config),
            persona: persona.to_owned(),
            harnesses: Mutex::new(Vec::new()),
            started_at: crate::js::now_ms(),
            fleet: None,
        }
    }

    pub(super) fn with_fleet(mut self, fleet: Arc<Fleet>) -> Self {
        self.fleet = Some(fleet);
        self
    }

    pub(super) fn fleet(&self) -> Option<&Fleet> {
        self.fleet.as_deref()
    }

    pub(super) fn persona(&self) -> &str {
        &self.persona
    }

    /// The persona's agent directory (`personas_dir/<persona>`).
    pub(super) fn persona_dir(&self) -> std::path::PathBuf {
        self.config_guard().personas_dir.join(&self.persona)
    }

    /// The loaded config as it stands now, cloned so no guard crosses an await.
    pub(super) fn config(&self) -> Config {
        self.config_guard().clone()
    }

    fn config_guard(&self) -> std::sync::MutexGuard<'_, Config> {
        self.config
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Take the `voice` block the app just wrote (`voiceModels` `set`): the
    /// next turn and voice-note transcription see it without a restart.
    pub(super) fn apply_voice(&self, voice: serde_json::Value) {
        self.config_guard().voice = voice;
    }

    /// Redact every withdrawn id for this persona's sender, then drain any
    /// owed cleanup. Opens its own handle: deletes are rare and never ride the
    /// turn path. Failures are logged and never thrown.
    pub(super) fn purge_deleted_messages(&self, sender: &str, message_ids: &[String]) {
        let memory_db_path = self.config_guard().memory_db_path.clone();
        let memory = match store::open(&memory_db_path) {
            Ok(memory) => memory,
            Err(error) => {
                eprintln!(
                    "phantomchat[{}]: delete purge failed to open memory: {error:?}",
                    self.persona
                );
                return;
            }
        };
        crate::channels::message_delete::purge_deleted_messages(
            &memory.db,
            &self.persona,
            sender,
            message_ids,
            &crate::channels::message_delete::DrainSeams::default(),
        );
    }

    pub(super) fn started_at(&self) -> f64 {
        self.started_at
    }

    /// The persona's own loaded config, cloned for the slash dispatcher: the
    /// commands that mutate it (`/model`, `/chattiness`, `/update`) persist
    /// through their own paths.
    pub(super) fn config_copy(&self) -> Config {
        self.config()
    }

    /// The chain as it currently stands, for the slash dispatcher to reorder.
    pub(super) fn harnesses_snapshot(&self) -> Vec<Arc<dyn Harness>> {
        self.harnesses
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub(super) fn replace_harnesses(&self, next: Vec<Arc<dyn Harness>>) {
        *self
            .harnesses
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = next;
    }

    pub fn run(
        &self,
        request: DaemonTurn<'_>,
        signal: &AbortSignal,
        on_chunk: &dyn Fn(&HarnessChunk),
    ) -> Result<DaemonTurnOutcome, String> {
        if signal.is_aborted() {
            return Ok(DaemonTurnOutcome {
                reply: ChannelReply::Silent,
                after_delivery: None,
            });
        }
        let config = self.config();
        let config = &config;
        let harnesses = self.harnesses_snapshot();
        let agent_dir = config.personas_dir.join(&self.persona);
        let working_dir = crate::paths::home();
        // The SQLite connection is created and consumed on this worker.
        #[allow(clippy::arc_with_non_send_sync)]
        let memory = Arc::new(store::open(&config.memory_db_path).map_err(|e| e.to_string())?);
        // Retrieval, turn indexing and durable facts behave on a channel turn
        // exactly as they do on TS Telegram/PhantomChat (makeRetriever,
        // makeTurnIndexer, makeDurableFactPuller, makeFactExtractor).
        let hooks = build_turn_hooks(
            config,
            &self.persona,
            request.conversation,
            &agent_dir,
            &memory,
        );
        let mut turn = TurnInput::new(
            &self.persona,
            request.conversation,
            request.text,
            &agent_dir,
            &working_dir,
            &harnesses,
            memory.as_ref(),
            config.harness_idle_timeout_ms,
        );
        turn.channel_detail = request.detail;
        turn.reply_audience = request.audience;
        turn.trusted = request.trusted;
        turn.by_principal = request.by_principal;
        turn.tool_narration = request.tool_narration;
        turn.system_prompt_suffix = Some(request.prompt_suffix);
        turn.explicit_silence = matches!(
            request.channel,
            ReplyChannel::PhantomChat {
                woken_by_phantom: true
            }
        );
        turn.journal = Some(memory.as_ref());
        turn.drawers = Some(memory.as_ref());
        turn.hard_timeout_ms = Some(config.harness_hard_timeout_ms);
        turn.soft_timeout_ms = config.harness_soft_timeout_ms;
        turn.nudge_cap = config.harness_nudge_cap;
        turn.tool_timeout_ms = config.harness_tool_timeout_ms;
        turn.thinking_timeout_ms = config.harness_thinking_timeout_ms;
        turn.startup_timeout_ms = Some(config.harness_startup_timeout_ms);
        let prompt_cache = config.prompt_cache_or_default();
        turn.prompt_cache = prompt_cache.enabled.then_some(prompt_cache);
        apply_turn_hooks(&mut turn, &hooks);
        turn.session_host = Some(Arc::new(PersonaHost::new(&agent_dir)));

        let screener = make_screener(
            config,
            &self.persona,
            request.conversation,
            harnesses.clone(),
            Some(memory.clone() as Arc<dyn TurnStore>),
            ScreenerDeps::default(),
        );
        turn.screen = Some(&*screener);
        let result = run_channel_turn(request.channel, turn, signal, on_chunk)
            .map_err(|error| format!("{error:?}"))?;
        let after_delivery = if result.succeeded
            && config.durable_facts.is_some_and(|s| s.enabled)
            && !self.harnesses.lock().unwrap().is_empty()
        {
            let config = config.clone();
            let persona = self.persona.clone();
            let conversation = request.conversation.to_string();
            let agent_dir = agent_dir.clone();
            let harnesses = self.harnesses.lock().unwrap().clone();
            let signal = signal.clone();
            Some(PostDelivery::new(move || {
                extract_durable_facts(
                    &config,
                    &persona,
                    &conversation,
                    &agent_dir,
                    &harnesses,
                    &signal,
                );
            }))
        } else {
            None
        };
        Ok(DaemonTurnOutcome {
            reply: result.reply,
            after_delivery,
        })
    }

    /// Run one wake-but-silent reaction turn on the blocking worker. Returns
    /// the material reply text, if the model chose to speak, for the caller to
    /// deliver through its shutdown-guarded transport.
    pub fn run_reaction(
        &self,
        reaction: &ChannelReaction,
        target_text: Option<&str>,
        conversation: &str,
        signal: &AbortSignal,
    ) -> Result<Option<String>, String> {
        if signal.is_aborted() {
            return Ok(None);
        }
        let config = self.config();
        let config = &config;
        let harnesses = self.harnesses_snapshot();
        let agent_dir = config.personas_dir.join(&self.persona);
        // The SQLite connection is created and consumed on this worker.
        #[allow(clippy::arc_with_non_send_sync)]
        let memory = Arc::new(store::open(&config.memory_db_path).map_err(|e| e.to_string())?);
        // A reaction turn gets the same retrieval and durable-fact read as TS
        // (engine.ts / server.ts runReactionTurn).
        let hooks = build_turn_hooks(config, &self.persona, conversation, &agent_dir, &memory);
        let prompt_cache = config.prompt_cache_or_default();
        let send = |_: &str| Ok(());
        let input = ReactionTurnInput {
            reaction,
            target_text,
            persona: &self.persona,
            conversation,
            agent_dir: &agent_dir,
            harnesses: &harnesses,
            memory: memory.as_ref(),
            idle_timeout_ms: config.harness_idle_timeout_ms,
            hard_timeout_ms: Some(config.harness_hard_timeout_ms),
            soft_timeout_ms: config.harness_soft_timeout_ms,
            nudge_cap: config.harness_nudge_cap,
            tool_timeout_ms: config.harness_tool_timeout_ms,
            thinking_timeout_ms: config.harness_thinking_timeout_ms,
            startup_timeout_ms: Some(config.harness_startup_timeout_ms),
            prompt_cache: prompt_cache.enabled.then_some(prompt_cache),
            trusted: true,
            send: &send,
            retrieve: hooks.retriever.as_deref(),
            pull_facts: hooks.fact_puller.as_deref(),
            signal: Some(signal.clone()),
        };
        Ok(run_reaction_turn(&input))
    }

    /// Produce the PhantomChat onboarding greeting in this persona's voice:
    /// one throwaway harness turn with no memory read or write. Any failure
    /// degrades to `Hello 👋` so onboarding never blocks on the model.
    pub fn resolve_greeting(&self, signal: &AbortSignal) -> String {
        let config = self.config();
        let agent_dir = config.personas_dir.join(&self.persona);
        let harnesses = self.harnesses_snapshot();
        super::phantomchat_greet::resolve_greeting(
            &super::phantomchat_greet::GreetingHarness {
                harnesses: &harnesses,
                persona: &self.persona,
                agent_dir: &agent_dir,
                idle_timeout_ms: config.harness_idle_timeout_ms,
                hard_timeout_ms: Some(config.harness_hard_timeout_ms),
                tool_timeout_ms: config.harness_tool_timeout_ms,
                thinking_timeout_ms: config.harness_thinking_timeout_ms,
                startup_timeout_ms: Some(config.harness_startup_timeout_ms),
            },
            signal,
        )
    }
}

/// The native PhantomChat listener's handle on the inbound message ledger,
/// attached to the same per-persona memory DB the turn runner already uses.
impl super::daemon_phantomchat::InboundLedger for DaemonTurnRunner {
    fn record(
        &self,
        sender: &str,
        ids: &[String],
        conversation: &str,
        text: &str,
        kind: crate::memory::ledger::LedgerKind,
        attachment_path: Option<&str>,
    ) {
        if ids.is_empty() || text.is_empty() {
            return;
        }
        let memory_db_path = self.config_guard().memory_db_path.clone();
        let memory = match store::open(&memory_db_path) {
            Ok(memory) => memory,
            Err(error) => {
                eprintln!(
                    "phantomchat[{}]: ledger record failed to open memory: {error:?}",
                    self.persona
                );
                return;
            }
        };
        let input = crate::memory::ledger::RecordInboundMessageInput {
            persona: &self.persona,
            sender,
            message_ids: ids.to_vec(),
            conversation,
            text,
            kind: Some(kind),
            attachment_path,
            received_at_ms: None,
        };
        if let Err(error) = crate::memory::ledger::record_inbound_message(&memory.db, &input) {
            eprintln!(
                "phantomchat[{}]: ledger record failed: {error:?}",
                self.persona
            );
        }
    }

    fn deleted(&self, sender: &str, ids: &[String]) -> Option<String> {
        if ids.is_empty() {
            return None;
        }
        let memory_db_path = self.config_guard().memory_db_path.clone();
        let Ok(memory) = store::open(&memory_db_path) else {
            return None;
        };
        crate::memory::ledger::is_inbound_message_deleted(&memory.db, &self.persona, sender, ids)
            .unwrap_or(None)
    }

    fn drain(&self) {
        let memory_db_path = self.config_guard().memory_db_path.clone();
        let Ok(memory) = store::open(&memory_db_path) else {
            return;
        };
        if let Err(error) = crate::channels::message_delete::drain_redaction_cleanup(
            &memory.db,
            &self.persona,
            &crate::channels::message_delete::DrainSeams::default(),
        ) {
            eprintln!(
                "phantomchat[{}]: redaction cleanup drain failed: {error}",
                self.persona
            );
        }
    }

    fn reapply_deletes(&self, sender: &str, ids: &[String]) {
        let Some(deleted) = super::daemon_phantomchat::InboundLedger::deleted(self, sender, ids)
        else {
            return;
        };
        self.purge_deleted_messages(sender, &[deleted]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_workers_skip_opening_memory_for_both_channels() {
        let dir = tempfile::tempdir().unwrap();
        let memory_db_path = dir.path().join("memory.sqlite");
        let scope = crate::engine_scope::EngineScope {
            config_home: dir.path().join("config").display().to_string(),
            data_home: dir.path().join("data").display().to_string(),
            state_home: dir.path().join("state").display().to_string(),
            log_sink: None,
            persona: None,
        };
        let mut config =
            crate::engine_scope::run_in_engine_scope(scope, || crate::config::load(None).unwrap());
        config.memory_db_path = memory_db_path.clone();
        let runner = DaemonTurnRunner {
            fleet: None,
            config: Mutex::new(config),
            persona: "kai".into(),
            harnesses: Mutex::new(Vec::new()),
            started_at: 0.0,
        };
        let shutdown = AbortSignal::new();
        let effective = AbortSignal::any([AbortSignal::new(), shutdown.clone()]);
        shutdown.abort_with_reason("daemon shutdown");
        for (channel, conversation) in [
            (ReplyChannel::Telegram, "telegram:42"),
            (
                ReplyChannel::PhantomChat {
                    woken_by_phantom: false,
                },
                "phantomchat:sender",
            ),
        ] {
            let reply = runner
                .run(
                    DaemonTurn {
                        channel,
                        conversation,
                        text: "hello",
                        detail: None,
                        audience: ReplyAudience::Private,
                        trusted: true,
                        by_principal: false,
                        tool_narration: false,
                        prompt_suffix: String::new(),
                    },
                    &effective,
                    &|_| panic!("cancelled turn emitted a chunk"),
                )
                .unwrap()
                .reply;
            assert_eq!(reply, ChannelReply::Silent);
        }
        assert!(!memory_db_path.exists());
    }

    #[test]
    fn channel_turn_carries_retrieval_indexing_and_durable_fact_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let config_home = dir.path().join("config");
        let host_dir = config_home.join("phantombot");
        std::fs::create_dir_all(&host_dir).unwrap();
        std::fs::write(
            host_dir.join("config.toml"),
            "default_persona = \"main\"\n[harnesses]\nchain = [\"claude\"]\n",
        )
        .unwrap();
        let scope = crate::engine_scope::EngineScope {
            config_home: config_home.display().to_string(),
            data_home: dir.path().join("data").display().to_string(),
            state_home: dir.path().join("state").display().to_string(),
            log_sink: None,
            persona: None,
        };
        crate::engine_scope::run_in_engine_scope(scope, || {
            let config = crate::config::load(None).unwrap();
            let persona_dir = config.personas_dir.join("main");
            std::fs::create_dir_all(&persona_dir).unwrap();
            let mut warn: Vec<u8> = Vec::new();
            let harnesses = build_harness_chain(&config, &mut warn, Some("main"));
            assert!(!harnesses.is_empty(), "test needs a usable harness chain");
            #[allow(clippy::arc_with_non_send_sync)]
            let memory = Arc::new(store::open(&config.memory_db_path).unwrap());
            let hooks = build_turn_hooks(&config, "main", "telegram:42", &persona_dir, &memory);
            let mut turn = TurnInput::new(
                "main",
                "telegram:42",
                "hello",
                &persona_dir,
                dir.path(),
                &harnesses,
                memory.as_ref(),
                config.harness_idle_timeout_ms,
            );
            apply_turn_hooks(&mut turn, &hooks);
            assert!(turn.retrieve.is_some(), "retrieve is not wired");
            assert!(turn.index_turns.is_some(), "index_turns is not wired");
            assert!(turn.pull_facts.is_some(), "pull_facts is not wired");
            assert!(
                turn.extract_facts.is_none(),
                "fact extraction must stay out of TurnInput on channel turns"
            );
        });
    }

    #[test]
    fn non_default_persona_turn_hooks_use_its_own_embeddings() {
        let dir = tempfile::tempdir().unwrap();
        let config_home = dir.path().join("config");
        let host_dir = config_home.join("phantombot");
        std::fs::create_dir_all(&host_dir).unwrap();
        std::fs::write(
            host_dir.join("config.toml"),
            "default_persona = \"main\"\n[harnesses]\nchain = [\"claude\"]\n\
             [embeddings]\nprovider = \"gemini\"\n[embeddings.gemini]\n\
             api_key = \"host-key\"\nmodel = \"main-embedding-001\"\ndims = 1536\n",
        )
        .unwrap();
        let data_home = dir.path().join("data");
        let personas_dir = data_home.join("phantombot").join("personas");
        std::fs::create_dir_all(personas_dir.join("other")).unwrap();
        std::fs::write(
            personas_dir.join("other").join("config.toml"),
            "[embeddings]\nprovider = \"openai-compatible\"\n\
             [embeddings.openai_compatible]\n\
             base_url = \"http://127.0.0.1:9/v1\"\nmodel = \"other-embedding-001\"\n\
             api_key = \"other-key\"\ndims = 8\n",
        )
        .unwrap();
        let scope = crate::engine_scope::EngineScope {
            config_home: config_home.display().to_string(),
            data_home: data_home.display().to_string(),
            state_home: dir.path().join("state").display().to_string(),
            log_sink: None,
            persona: None,
        };
        crate::engine_scope::run_in_engine_scope(scope, || {
            let config = crate::config::load(Some("other")).unwrap();
            let persona_dir = config.personas_dir.join("other");
            assert!(persona_dir.is_dir(), "persona dir missing");
            #[allow(clippy::arc_with_non_send_sync)]
            let memory = Arc::new(store::open(&config.memory_db_path).unwrap());
            let hooks = build_turn_hooks(&config, "other", "telegram:42", &persona_dir, &memory);
            match &hooks.embeddings {
                crate::memory::config::Embeddings::OpenAi { model, dims, .. } => {
                    assert_eq!(model, "other-embedding-001");
                    assert_eq!(*dims, 8);
                }
                other => {
                    panic!("expected the persona's own openai-compatible embeddings, got {other:?}")
                }
            }
        });
    }

    #[test]
    fn a_blocked_fact_extraction_does_not_hold_back_the_reply() {
        use crate::turn::harness::{ChunkStream, HarnessRequest};
        use std::sync::{Condvar, Mutex};

        // Answers the turn immediately; blocks the tool-less extraction call
        // (mcp_none) until released.
        struct BlockingExtraction {
            started: std::sync::mpsc::Sender<()>,
            release: Arc<(Mutex<bool>, Condvar)>,
        }
        impl Harness for BlockingExtraction {
            fn id(&self) -> &str {
                "mock-blocking-extraction"
            }
            fn available(&self) -> bool {
                true
            }
            fn invoke(&self, req: HarnessRequest) -> ChunkStream {
                let done = |text: &str| -> Vec<HarnessChunk> {
                    vec![
                        HarnessChunk::Text(text.to_string()),
                        HarnessChunk::Done {
                            final_text: text.to_string(),
                            final_segment: None,
                            meta: serde_json::Map::new(),
                        },
                    ]
                };
                if req.mcp_none {
                    let _ = self.started.send(());
                    let (lock, cond) = &*self.release;
                    let mut released = lock.lock().unwrap();
                    while !*released {
                        released = cond.wait(released).unwrap();
                    }
                    return Box::new(done("[]").into_iter());
                }
                Box::new(done("hello back").into_iter())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let config_home = dir.path().join("config");
        let host_dir = config_home.join("phantombot");
        std::fs::create_dir_all(&host_dir).unwrap();
        std::fs::write(
            host_dir.join("config.toml"),
            "default_persona = \"main\"\n[harnesses]\nchain = [\"claude\"]\n",
        )
        .unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let scope = crate::engine_scope::EngineScope {
            config_home: config_home.display().to_string(),
            data_home: dir.path().join("data").display().to_string(),
            state_home: dir.path().join("state").display().to_string(),
            log_sink: None,
            persona: None,
        };
        crate::engine_scope::run_in_engine_scope(scope, || {
            let mut config = crate::config::load(None).unwrap();
            config.durable_facts = Some(crate::config::DEFAULT_DURABLE_FACTS);
            let persona_dir = config.personas_dir.join("main");
            std::fs::create_dir_all(&persona_dir).unwrap();
            std::fs::write(persona_dir.join("SOUL.md"), "soul text").unwrap();
            std::fs::write(
                persona_dir.join("security-policy.json"),
                r#"{"version":1,"enabled":false,"grants":[]}"#,
            )
            .unwrap();
            {
                // Enough old turns that extraction has an evicted window to work on.
                let memory = store::open(&config.memory_db_path).unwrap();
                for i in 0..crate::turn::orchestrator::DEFAULT_HISTORY_LIMIT + 4 {
                    for (role, text) in [
                        (crate::memory::api::Role::User, format!("old message {i}")),
                        (
                            crate::memory::api::Role::Assistant,
                            format!("old reply {i}"),
                        ),
                    ] {
                        memory
                            .append_turn(&crate::memory::api::AppendTurn {
                                persona: "main".into(),
                                conversation: "telegram:42".into(),
                                role,
                                text,
                                source: None,
                                origin: None,
                                embeddable: None,
                            })
                            .unwrap();
                    }
                }
            }
            let harness: Arc<dyn Harness> = Arc::new(BlockingExtraction {
                started: started_tx,
                release: release.clone(),
            });
            let runner = DaemonTurnRunner {
                fleet: None,
                config: Mutex::new(config),
                persona: "main".into(),
                harnesses: Mutex::new(vec![harness]),
                started_at: 0.0,
            };
            let outcome = runner
                .run(
                    DaemonTurn {
                        channel: ReplyChannel::Telegram,
                        conversation: "telegram:42",
                        text: "hello",
                        detail: None,
                        audience: ReplyAudience::Private,
                        trusted: true,
                        by_principal: false,
                        tool_narration: false,
                        prompt_suffix: String::new(),
                    },
                    &AbortSignal::new(),
                    &|_| {},
                )
                .unwrap();
            // The reply is complete and deliverable before extraction starts.
            assert_eq!(outcome.reply, ChannelReply::Completed("hello back".into()));
            let job = outcome
                .after_delivery
                .expect("durable-fact extraction must be scheduled");
            let handle = job.spawn();
            started_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("extraction should start promptly");
            // Still blocked in the model call, but the reply was delivered.
            {
                let released = release.0.lock().unwrap();
                assert!(!*released, "extraction is still blocked");
            }
            *release.0.lock().unwrap() = true;
            release.1.notify_all();
            handle.join().unwrap();
        });
    }

    #[test]
    fn a_voice_block_from_the_app_reaches_the_next_turn_config() {
        let dir = tempfile::tempdir().unwrap();
        let runner = DaemonTurnRunner::for_tests(crate::notify::tests::bare_config(), "kai");
        runner.apply_voice(serde_json::json!({"provider": "none", "tts": {"model": "m"}}));
        assert_eq!(
            runner.config().voice["tts"]["model"],
            serde_json::json!("m")
        );
        let _ = dir;
    }

    #[test]
    fn phantomchat_ledger_records_turns_and_reapplies_a_late_delete() {
        let dir = tempfile::tempdir().unwrap();
        let memory_db_path = dir.path().join("memory.sqlite");
        let scope = crate::engine_scope::EngineScope {
            config_home: dir.path().join("config").display().to_string(),
            data_home: dir.path().join("data").display().to_string(),
            state_home: dir.path().join("state").display().to_string(),
            log_sink: None,
            persona: None,
        };
        let mut config =
            crate::engine_scope::run_in_engine_scope(scope, || crate::config::load(None).unwrap());
        config.memory_db_path = memory_db_path.clone();
        let runner = DaemonTurnRunner {
            config: Mutex::new(config),
            persona: "kai".into(),
            harnesses: Mutex::new(Vec::new()),
            started_at: 0.0,
            fleet: None,
        };
        super::super::daemon_phantomchat::InboundLedger::record(
            &runner,
            "ALICE",
            &["app-1".to_string(), "rumor-1".to_string()],
            "phantomchat:group:room",
            "hello Kai",
            crate::memory::ledger::LedgerKind::Turn,
            None,
        );
        let db = store::open(&memory_db_path).unwrap().db;
        let rows: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM inbound_messages WHERE persona = 'kai' AND sender = 'alice'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 2);
        assert_eq!(
            super::super::daemon_phantomchat::InboundLedger::deleted(
                &runner,
                "alice",
                &["app-1".to_string(), "rumor-1".to_string()],
            ),
            None
        );
        // A delete lands while the turn is still running: the tombstone is
        // written now, the turn row is persisted afterwards, and reapply
        // redacts the block out of the stored turn.
        crate::channels::message_delete::purge_deleted_messages(
            &db,
            "kai",
            "alice",
            &["app-1".to_string()],
            &crate::channels::message_delete::DrainSeams::default(),
        );
        db.execute(
            "INSERT INTO turns (persona, conversation, role, text, created_at)
             VALUES ('kai', 'phantomchat:group:room', 'user', 'catch-up\nhello Kai', '2026-12-24T00:00:00.000Z')",
            [],
        )
        .unwrap();
        assert_eq!(
            super::super::daemon_phantomchat::InboundLedger::deleted(
                &runner,
                "alice",
                &["rumor-1".to_string(), "app-1".to_string()],
            ),
            Some("app-1".to_string())
        );
        super::super::daemon_phantomchat::InboundLedger::reapply_deletes(
            &runner,
            "alice",
            &["rumor-1".to_string(), "app-1".to_string()],
        );
        let text: String = db
            .query_row(
                "SELECT text FROM turns WHERE conversation = 'phantomchat:group:room'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            text,
            format!("catch-up\n{}", crate::memory::ledger::DELETED_PLACEHOLDER)
        );
        let rows: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM inbound_messages WHERE persona = 'kai'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0);
        // drain() with nothing owed is a no-op, not an error.
        super::super::daemon_phantomchat::InboundLedger::drain(&runner);
    }
}
