//! Build interactive turns on the blocking worker that owns their memory handle.

use std::{io::Write, sync::Arc};

use crate::{
    config::{harness_availability, Config},
    memory::{api::TurnStore, store},
    sandbox::host::PersonaHost,
    turn::{
        chain::build_harness_chain,
        harness::{AbortSignal, Harness, HarnessChunk},
        orchestrator::{ReplyAudience, TurnInput},
        screen::{make_screener, ScreenerDeps},
    },
};

use super::{
    reactions::{run_reaction_turn, ChannelReaction, ReactionTurnInput},
    turn_reply::{run_channel_turn, ChannelReply, ReplyChannel},
};

pub(super) struct DaemonTurnRunner {
    config: Config,
    persona: String,
    harnesses: Vec<Arc<dyn Harness>>,
}

pub(super) struct DaemonTurn<'a> {
    pub channel: ReplyChannel,
    pub conversation: &'a str,
    pub text: &'a str,
    pub detail: Option<String>,
    pub audience: ReplyAudience,
    pub trusted: bool,
    pub tool_narration: bool,
    pub prompt_suffix: String,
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
        Ok(Self {
            config,
            persona,
            harnesses,
        })
    }

    pub fn run(
        &self,
        request: DaemonTurn<'_>,
        signal: &AbortSignal,
        on_chunk: &dyn Fn(&HarnessChunk),
    ) -> Result<ChannelReply, String> {
        if signal.is_aborted() {
            return Ok(ChannelReply::Silent);
        }
        let config = &self.config;
        let agent_dir = config.personas_dir.join(&self.persona);
        let working_dir = crate::paths::home();
        // The SQLite connection is created and consumed on this worker.
        #[allow(clippy::arc_with_non_send_sync)]
        let memory = Arc::new(store::open(&config.memory_db_path).map_err(|e| e.to_string())?);
        let mut turn = TurnInput::new(
            &self.persona,
            request.conversation,
            request.text,
            &agent_dir,
            &working_dir,
            &self.harnesses,
            memory.as_ref(),
            config.harness_idle_timeout_ms,
        );
        turn.channel_detail = request.detail;
        turn.reply_audience = request.audience;
        turn.trusted = request.trusted;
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
        turn.session_host = Some(Arc::new(PersonaHost::new(&agent_dir)));

        let screener = make_screener(
            config,
            &self.persona,
            request.conversation,
            self.harnesses.clone(),
            Some(memory.clone() as Arc<dyn TurnStore>),
            ScreenerDeps::default(),
        );
        turn.screen = Some(&*screener);
        run_channel_turn(request.channel, turn, signal, on_chunk)
            .map_err(|error| format!("{error:?}"))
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
        let config = &self.config;
        let agent_dir = config.personas_dir.join(&self.persona);
        // The SQLite connection is created and consumed on this worker.
        #[allow(clippy::arc_with_non_send_sync)]
        let memory = Arc::new(store::open(&config.memory_db_path).map_err(|e| e.to_string())?);
        let prompt_cache = config.prompt_cache_or_default();
        let send = |_: &str| Ok(());
        let input = ReactionTurnInput {
            reaction,
            target_text,
            persona: &self.persona,
            conversation,
            agent_dir: &agent_dir,
            harnesses: &self.harnesses,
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
            retrieve: None,
            pull_facts: None,
            signal: Some(signal.clone()),
        };
        Ok(run_reaction_turn(&input))
    }

    /// Produce the PhantomChat onboarding greeting in this persona's voice:
    /// one throwaway harness turn with no memory read or write. Any failure
    /// degrades to `Hello 👋` so onboarding never blocks on the model.
    pub fn resolve_greeting(&self, signal: &AbortSignal) -> String {
        let agent_dir = self.config.personas_dir.join(&self.persona);
        super::phantomchat_greet::resolve_greeting(
            &super::phantomchat_greet::GreetingHarness {
                harnesses: &self.harnesses,
                persona: &self.persona,
                agent_dir: &agent_dir,
                idle_timeout_ms: self.config.harness_idle_timeout_ms,
                hard_timeout_ms: Some(self.config.harness_hard_timeout_ms),
                tool_timeout_ms: self.config.harness_tool_timeout_ms,
                thinking_timeout_ms: self.config.harness_thinking_timeout_ms,
                startup_timeout_ms: Some(self.config.harness_startup_timeout_ms),
            },
            signal,
        )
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
            config,
            persona: "kai".into(),
            harnesses: Vec::new(),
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
                        tool_narration: false,
                        prompt_suffix: String::new(),
                    },
                    &effective,
                    &|_| panic!("cancelled turn emitted a chunk"),
                )
                .unwrap();
            assert_eq!(reply, ChannelReply::Silent);
        }
        assert!(!memory_db_path.exists());
    }
}
