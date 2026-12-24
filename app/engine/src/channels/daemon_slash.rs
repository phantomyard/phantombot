//! In-band slash commands for the native channel daemons
//! (`src/channels/core/engine.ts`, `src/channels/phantomchat/server.ts`).
//!
//! The shared dispatcher ([`handle_slash_command`]) sits BEFORE the model and
//! ahead of the per-conversation turn queue: a queued `/stop` would never run
//! until the very turn it is meant to kill had finished. The command table,
//! the privilege gate and the reply texts live in `commands.rs`; this module
//! only supplies the daemon's seams (persona config, harness chain, memory,
//! the running turn, the backlog flush) and answers `Ok(None)` for anything
//! that is not a command this surface owns, so the caller runs it as an
//! ordinary turn.

use std::sync::Arc;

use super::{
    commands::{
        handle_slash_command, run_after_send, ActiveTurnHandle, AfterSend, SlashCommandContext,
    },
    daemon_turn::DaemonTurnRunner,
};

/// One command-shaped message presented to the shared dispatcher. The caller
/// has already applied the channel's own addressing rules (a DM, or a group
/// command addressed to this bot).
pub(super) struct SlashRequest<'a> {
    /// Channel-neutral conversation key (`telegram:42`, `phantomchat:…`) —
    /// identical to the one the turn queue and `/reset` history use.
    pub conversation: &'a str,
    /// For logs only (Telegram's chat id as text).
    pub chat_id: &'a str,
    pub text: &'a str,
    /// The sender is an authenticated principal on this surface.
    pub principal: bool,
    /// This bot's own `@username`, when known (validates `/cmd@BotName`).
    pub bot_username: Option<&'a str>,
    /// This persona's PhantomChat npub, shown on `/status`.
    pub phantomchat_npub: Option<&'a str>,
    /// The conversation's running turn, if any (`/stop` aborts it).
    pub active_turn: Option<ActiveTurnHandle>,
    /// `/stop` drops this conversation's pending backlog and reports the count.
    pub flush_backlog: Option<&'a mut dyn FnMut() -> u64>,
    /// Hosted inside another app's embedded engine.
    pub embedded: bool,
}

/// A handled command: send [`text`](Self::text), then run
/// [`after_send`](Self::after_send) strictly after delivery.
pub(super) struct SlashReply {
    pub text: String,
    pub after_send: Option<AfterSend>,
}

/// Run the shared dispatcher for one command-shaped message.
///
/// `Ok(None)` means the line is not a command this surface owns (including a
/// non-principal's `/…`): the caller falls through to an ordinary turn. `Err`
/// is a command that failed — the caller logs it and drops the line.
pub(super) fn handle(
    runner: &DaemonTurnRunner,
    request: &mut SlashRequest<'_>,
) -> Result<Option<SlashReply>, String> {
    if !crate::js::trim(request.text).starts_with('/') {
        return Ok(None);
    }
    let mut config = runner.config_copy();
    let mut harnesses = runner.harnesses_snapshot();
    // The SQLite connection is opened and consumed on this worker thread.
    #[allow(clippy::arc_with_non_send_sync)]
    let memory = Arc::new(
        crate::memory::store::open(&config.memory_db_path).map_err(|error| error.to_string())?,
    );
    let mut active_turn = request.active_turn.take();
    let mut flush_backlog = request.flush_backlog.take();
    let flush: Option<&mut (dyn FnMut() -> u64 + '_)> = match flush_backlog.as_mut() {
        Some(flush) => Some(&mut **flush),
        None => None,
    };
    let mut update = crate::update::flow_host::SystemUpdateFlowDeps::new();
    let outcome = {
        let mut ctx = SlashCommandContext {
            chat_id: request.chat_id.to_string(),
            persona: runner.persona().to_string(),
            principal_authenticated: request.principal,
            conversation: request.conversation.to_string(),
            memory: memory.as_ref(),
            harnesses: &mut harnesses,
            started_at: runner.started_at(),
            active_turn: active_turn.as_mut(),
            config: Some(&mut config),
            running_personas: runner.fleet().map(|f| f.running.as_slice()),
            lifecycle_accounts: runner.fleet().map(|f| f.accounts.as_slice()),
            service_control: None,
            bot_username: request.bot_username,
            flush_backlog: flush,
            create_telegram_transport: None,
            pending_lifecycle_path: None,
            phantomchat_npub: request.phantomchat_npub,
            embedded: request.embedded,
            update_deps: Some(&mut update),
            status_probes: None,
            pi_models_runner: None,
            model_catalog: None,
            restart: None,
        };
        handle_slash_command(request.text, &mut ctx)
    };
    request.flush_backlog = flush_backlog;
    // `/harness` reorders the chain in place; keep it for the next turn.
    runner.replace_harnesses(harnesses);
    let Some(result) = outcome? else {
        return Ok(None);
    };
    Ok(Some(SlashReply {
        text: result.reply,
        after_send: result.after_send,
    }))
}

/// Run the post-reply action a handled command returned (`/restart`, `/model`,
/// `/update`), strictly after the reply was delivered.
pub(super) fn run_after(
    runner: &DaemonTurnRunner,
    request: &mut SlashRequest<'_>,
    after: AfterSend,
) {
    let mut config = runner.config_copy();
    let mut harnesses = runner.harnesses_snapshot();
    let memory = match crate::memory::store::open(&config.memory_db_path) {
        Ok(memory) => memory,
        Err(error) => {
            eprintln!("Channel slash after-send failed to open memory: {error:?}");
            return;
        }
    };
    let mut update = crate::update::flow_host::SystemUpdateFlowDeps::new();
    let mut ctx = SlashCommandContext {
        chat_id: request.chat_id.to_string(),
        persona: runner.persona().to_string(),
        principal_authenticated: request.principal,
        conversation: request.conversation.to_string(),
        memory: &memory,
        harnesses: &mut harnesses,
        started_at: runner.started_at(),
        active_turn: None,
        config: Some(&mut config),
        running_personas: runner.fleet().map(|f| f.running.as_slice()),
        lifecycle_accounts: runner.fleet().map(|f| f.accounts.as_slice()),
        service_control: None,
        bot_username: request.bot_username,
        flush_backlog: None,
        create_telegram_transport: None,
        pending_lifecycle_path: None,
        phantomchat_npub: request.phantomchat_npub,
        embedded: request.embedded,
        update_deps: Some(&mut update),
        status_probes: None,
        pi_models_runner: None,
        model_catalog: None,
        restart: None,
    };
    run_after_send(after, &mut ctx);
    runner.replace_harnesses(harnesses);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channels::commands::ActiveTurnHandle;
    use crate::turn::harness::AbortSignal;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn runner(dir: &std::path::Path, memory_db_path: &std::path::Path) -> DaemonTurnRunner {
        let scope = crate::engine_scope::EngineScope {
            config_home: dir.join("config").display().to_string(),
            data_home: dir.join("data").display().to_string(),
            state_home: dir.join("state").display().to_string(),
            log_sink: None,
            persona: None,
        };
        let mut config =
            crate::engine_scope::run_in_engine_scope(scope, || crate::config::load(None).unwrap());
        config.memory_db_path = memory_db_path.to_path_buf();
        DaemonTurnRunner::for_tests(config, "kai")
    }

    fn request<'a>(
        conversation: &'a str,
        text: &'a str,
        principal: bool,
        flush: &'a mut dyn FnMut() -> u64,
    ) -> SlashRequest<'a> {
        SlashRequest {
            conversation,
            chat_id: conversation.trim_start_matches("telegram:"),
            text,
            principal,
            bot_username: None,
            phantomchat_npub: None,
            active_turn: None,
            flush_backlog: Some(flush),
            embedded: false,
        }
    }

    #[test]
    fn non_principal_slash_is_plain_text() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.sqlite");
        let runner = runner(dir.path(), &db);
        let mut flush = || 0u64;
        let mut request = request("telegram:42", "/stop", false, &mut flush);
        assert!(handle(&runner, &mut request).unwrap().is_none());
    }

    #[test]
    fn unknown_command_falls_through_to_a_turn() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.sqlite");
        let runner = runner(dir.path(), &db);
        let mut flush = || 0u64;
        let mut request = request("telegram:42", "/remember buy milk", true, &mut flush);
        assert!(handle(&runner, &mut request).unwrap().is_none());
    }

    #[test]
    fn help_is_answered_without_running_a_turn() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.sqlite");
        let runner = runner(dir.path(), &db);
        let mut flush = || 0u64;
        let mut request = request("telegram:42", "/help", true, &mut flush);
        let reply = handle(&runner, &mut request).unwrap().expect("handled");
        assert!(reply.text.contains("/stop"), "help text: {}", reply.text);
        assert!(reply.after_send.is_none());
    }

    #[test]
    fn status_lists_the_personas_this_process_started() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.sqlite");
        let status = |runner: DaemonTurnRunner| {
            let mut flush = || 0u64;
            let mut request = request("telegram:42", "/status", true, &mut flush);
            handle(&runner, &mut request)
                .unwrap()
                .expect("handled")
                .text
        };
        let names = "personas: kai (you), lena";
        assert!(!status(runner(dir.path(), &db)).contains(names));
        let fleet = crate::channels::daemon_startup::Fleet {
            running: vec!["kai".into(), "lena".into()],
            accounts: Vec::new(),
        };
        let text = status(runner(dir.path(), &db).with_fleet(Arc::new(fleet)));
        assert!(text.contains(names), "{text}");
    }

    #[test]
    fn stop_flushes_the_backlog_and_aborts_the_running_turn() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.sqlite");
        let runner = runner(dir.path(), &db);
        let flushed = AtomicU64::new(0);
        let mut flush = || flushed.fetch_add(1, Ordering::Relaxed) + 2;
        let signal = AbortSignal::new();
        let mut request = request("telegram:42", "/stop", true, &mut flush);
        request.active_turn = Some(ActiveTurnHandle::new(signal.clone(), crate::js::now_ms()));
        let reply = handle(&runner, &mut request).unwrap().expect("handled");
        assert_eq!(flushed.load(Ordering::Relaxed), 1, "backlog not flushed");
        assert_eq!(signal.abort_reason().as_deref(), Some("stop"));
        assert!(reply.text.contains("stopped"), "reply: {}", reply.text);
        assert!(
            reply.text.contains("dropped 2 queued messages"),
            "reply: {}",
            reply.text
        );
    }
}
