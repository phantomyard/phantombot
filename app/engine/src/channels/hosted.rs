//! The PhantomChat listener an application runs for one of its personas
//! (`startHostedChannel` of `src/engine/phantomchat.ts`): the daemon's channel
//! on the calling thread, without the daemon's run lock, OS signals, greeting
//! and P2P node.

use std::{sync::Arc, time::Duration};

use serde_json::json;

use super::{
    daemon_lifecycle::DaemonLifecycle,
    daemon_startup::Fleet,
    daemon_supervisor::{phantomchat_tasks, ListenerTasks, PhantomchatStart},
    daemon_turn::DaemonTurnRunner,
    phantomchat::read_channel_config,
};
use crate::{
    engine::phantomchat::ChannelSpec,
    engine_scope::{current_engine_scope, enter_engine_scope},
    turn::harness::AbortSignal,
};

/// How soon a stop is noticed: the signal cannot wake the runtime by itself.
const STOP_POLL: Duration = Duration::from_millis(20);

/// The [`ChannelListener`](crate::engine::phantomchat::ChannelListener) of an
/// application. As in TypeScript it is running once it is set up: a relay that
/// cannot be reached is retried, it does not refuse the start.
pub fn listen(spec: ChannelSpec, signal: &AbortSignal, ready: &dyn Fn()) -> Result<(), String> {
    let mut runtime = tokio::runtime::Builder::new_current_thread();
    runtime.enable_all();
    // Turns run on the runtime's own blocking threads. Outside the scope they
    // would use the phantombot installed on this computer.
    if let Some(scope) = current_engine_scope() {
        runtime.on_thread_start(move || enter_engine_scope(scope.clone()));
    }
    let runtime = runtime.build().map_err(|error| error.to_string())?;

    let mut channel = read_channel_config(&spec.agent_dir)
        .map_err(|error| format!("phantomchat.json: {error:?}"))?
        .ok_or("the persona has no PhantomChat settings")?;
    channel["relays"] = json!(spec.relays);
    // Never trust-on-first-use: the application names the principals.
    channel["tofu"] = json!(false);
    // `/status` names this persona only, whatever the config would start.
    let fleet = Fleet {
        running: vec![spec.persona.clone()],
        accounts: Vec::new(),
    };
    let runner =
        DaemonTurnRunner::with_harnesses(spec.config.clone(), spec.persona.clone(), spec.harnesses)
            .with_fleet(Arc::new(fleet));
    let start = PhantomchatStart {
        persona: spec.persona,
        name: spec.display_name,
        dir: spec.agent_dir,
        channel,
        config: spec.config,
        runner: Arc::new(runner),
    };
    runtime.block_on(async {
        let daemon = DaemonLifecycle::hosted();
        let tasks = ListenerTasks::new();
        phantomchat_tasks(&daemon, start, &tasks)?;
        ready();
        let stopped = async {
            while !signal.is_aborted() {
                tokio::time::sleep(STOP_POLL).await;
            }
            Ok(())
        };
        daemon.drain(tasks, stopped).await
    })
}
