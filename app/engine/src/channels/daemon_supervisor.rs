//! Production supervisor for the native channel listeners.
//!
//! Builds one listener per configured persona/account from the shared startup
//! plan, owns the single-instance run lock for the whole lifetime, and drains
//! both channels and their in-flight turns before releasing it.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};

use futures_util::{future::LocalBoxFuture, stream::FuturesUnordered, FutureExt};
use nostr::nips::nip19::ToBech32;
use serde_json::Value;
use tokio::{
    sync::{mpsc, Mutex},
    time::Instant,
};

use super::{
    daemon_facts,
    daemon_lifecycle::DaemonLifecycle,
    daemon_phantomchat,
    daemon_phantomchat_intake::{BotProfiles, HoldNotices, Intake},
    daemon_plan::{prepare_daemon, DaemonPlan},
    daemon_startup, daemon_telegram,
    daemon_turn::DaemonTurnRunner,
    phantomchat::{
        channel_keys, channel_relays,
        crypto::V2Context,
        group_roster,
        relay_catchup::RelayCatchUp,
        relay_pool::{OutboundRelayPool, ReadbackTiming},
        transport::TransportStep,
    },
    phantomchat_profile::{
        allowed_principal_hexes, channel_profile_content, display_name, publish_profile,
        published_line,
    },
};
use crate::{
    config::Config, log, p2p, run_lock::LockConflict, run_startup, turn::harness::AbortSignal,
};

/// Direct wraps kept while the channel is busy with earlier ones.
const DIRECT_WRAPS: usize = 256;

/// Why the native daemon did not start (or stopped).
///
/// `AlreadyRunning` is typed so the `run` CLI can honour `--if-not-running`
/// (exit 0 silently) while every other failure exits non-zero.
#[derive(Debug)]
pub(crate) enum DaemonError {
    AlreadyRunning(LockConflict),
    /// Nothing runnable is configured (exit 2, as TypeScript).
    NotConfigured(String),
    Failed(String),
}

impl std::fmt::Display for DaemonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DaemonError::AlreadyRunning(conflict) => match conflict.pid {
                Some(pid) => write!(
                    f,
                    "phantombot is already running (pid {pid}; lock at {})",
                    conflict.path.display()
                ),
                None => write!(
                    f,
                    "phantombot is already running (pid unknown; lock at {})",
                    conflict.path.display()
                ),
            },
            DaemonError::NotConfigured(message) | DaemonError::Failed(message) => {
                f.write_str(message)
            }
        }
    }
}

impl std::error::Error for DaemonError {}

impl From<String> for DaemonError {
    fn from(message: String) -> Self {
        DaemonError::Failed(message)
    }
}

/// Start the native channel daemon: Telegram pollers and PhantomChat relay
/// listeners under one run lock until shutdown or a fatal listener failure.
pub(crate) async fn run(one_shot: bool) -> Result<(), DaemonError> {
    run_with(
        &crate::run_lock::default_lock_path(),
        one_shot,
        |warning| eprintln!("{warning}"),
        after_lock,
    )
    .await
}

/// [`crate::run_startup`] and then [`daemon_startup`], once the run lock is
/// held and before any listener starts. On its own thread: its Telegram and PhantomChat sends each start a
/// runtime, which panics on a thread that is already driving one.
fn after_lock(plan: &mut DaemonPlan) -> Result<(), String> {
    let mut config = plan
        .configs
        .get(&plan.default_persona)
        .cloned()
        .ok_or_else(|| format!("no host config for '{}'", plan.default_persona))?;
    let roster = roster(plan);
    let step = std::thread::scope(|s| {
        s.spawn(|| {
            let mut out = std::io::stdout();
            run_startup::after_lock(&mut config, &roster, &mut out);
            daemon_startup::prepare_channels(
                plan,
                &daemon_startup::Network {
                    fetch_relays: &super::relays_source::fetch_canonical_relays,
                    back_online: &daemon_startup::back_online,
                },
                &mut out,
                &mut std::io::stderr(),
            );
        })
        .join()
    });
    if step.is_err() {
        // No startup step may keep the daemon down; the panic is on stderr.
        crate::log::warn("run: a startup step panicked", &[]);
    }
    Ok(())
}

fn roster(plan: &DaemonPlan) -> run_startup::Roster {
    let mut persona_configs: Vec<(String, Config)> = plan
        .configs
        .iter()
        .filter(|(name, _)| **name != plan.default_persona)
        .map(|(name, config)| (name.clone(), config.clone()))
        .collect();
    persona_configs.sort_by(|a, b| a.0.cmp(&b.0));
    run_startup::Roster {
        telegram: plan
            .telegram
            .iter()
            .map(|l| run_startup::TelegramListener {
                persona: l.persona.clone(),
                source: l.source.clone(),
                account: l.account.clone(),
            })
            .collect(),
        phantomchat: plan.phantomchat.iter().map(|(p, _, _)| p.clone()).collect(),
        persona_configs,
    }
}

async fn run_with(
    lock_path: &Path,
    one_shot: bool,
    mut warn: impl FnMut(String),
    after_lock: impl FnOnce(&mut DaemonPlan) -> Result<(), String>,
) -> Result<(), DaemonError> {
    // Plan and validate every listener before taking the lock: same order as
    // TS runRun, so a config error surfaces even while another instance runs.
    let mut plan = prepare_daemon(&mut warn)?;
    let daemon = DaemonLifecycle::acquire(lock_path).map_err(DaemonError::AlreadyRunning)?;
    if let Err(error) = after_lock(&mut plan) {
        return Err(DaemonError::Failed(error));
    }
    let tasks = listener_tasks(&daemon, plan, one_shot).map_err(DaemonError::Failed)?;
    daemon.supervise(tasks).await.map_err(DaemonError::Failed)
}

fn listener_tasks<'a>(
    daemon: &'a DaemonLifecycle,
    plan: DaemonPlan,
    one_shot: bool,
) -> Result<ListenerTasks<'a>, String> {
    let tasks = ListenerTasks::new();
    let fleet = Arc::new(daemon_startup::Fleet::of(&plan));
    for listener in plan.telegram {
        let config = plan
            .configs
            .get(&listener.persona)
            .cloned()
            .ok_or_else(|| format!("telegram: no config for '{}'", listener.persona))?;
        let runner = Arc::new(turn_runner(config, &listener.persona)?.with_fleet(fleet.clone()));
        let account = listener.account;
        tasks.push(
            async move { daemon_telegram::listen(daemon, runner, &account, one_shot).await }
                .boxed_local(),
        );
    }
    for (persona, dir, channel) in plan.phantomchat {
        let config = plan
            .configs
            .get(&persona)
            .cloned()
            .ok_or_else(|| format!("phantomchat: no config for '{persona}'"))?;
        // One persona with no usable harness is warned about and skipped,
        // as TS runRun's runnablePhantomchatPersonas does — it must never
        // stop the other listeners.
        let runner = match turn_runner(config.clone(), &persona) {
            Ok(runner) => Arc::new(runner.with_fleet(fleet.clone())),
            Err(_) => {
                eprintln!(
                    "warning: phantomchat persona '{persona}' has no usable harnesses — skipping"
                );
                continue;
            }
        };
        phantomchat_tasks(
            daemon,
            PhantomchatStart {
                name: display_name(&persona),
                persona,
                dir,
                channel,
                config,
                runner,
            },
            &tasks,
        )?;
    }
    let host = plan
        .configs
        .get(&plan.default_persona)
        .cloned()
        .ok_or_else(|| format!("no host config for '{}'", plan.default_persona))?;
    let default_persona = plan.default_persona.clone();
    let configs = Arc::new(plan.configs);
    let signal = daemon.shutdown_signal();
    tasks.push(
        async move {
            daemon_facts::drain_loop(daemon, default_persona, Arc::new(host), configs, signal)
                .await;
            Ok(())
        }
        .boxed_local(),
    );
    Ok(tasks)
}

/// One persona's PhantomChat channel to start.
pub(super) struct PhantomchatStart {
    pub persona: String,
    /// The name in the published profile.
    pub name: String,
    pub dir: PathBuf,
    /// `phantomchat.json`, as this start uses it.
    pub channel: Value,
    pub config: Config,
    pub runner: Arc<DaemonTurnRunner>,
}

pub(super) type ListenerTasks<'a> = FuturesUnordered<LocalBoxFuture<'a, Result<(), String>>>;

/// Add everything one persona's PhantomChat channel runs on. A channel inside
/// an application gets no greeting and no P2P node: the application already
/// knows its principal and talks over relays.
pub(super) fn phantomchat_tasks<'a>(
    daemon: &'a DaemonLifecycle,
    start: PhantomchatStart,
    tasks: &ListenerTasks<'a>,
) -> Result<(), String> {
    let PhantomchatStart {
        persona,
        name,
        dir,
        channel,
        config,
        runner,
    } = start;
    let hosted = daemon.is_hosted();
    let keys = channel_keys(&dir, &channel)
        .ok_or_else(|| format!("phantomchat: persona '{persona}' has no channel identity"))?;
    let roster = group_roster(&channel);
    let mut outbound = OutboundRelayPool::new(
        channel_relays(&channel),
        keys.clone(),
        ReadbackTiming::default(),
    )
    .map_err(|error| format!("phantomchat: relay pool for '{persona}': {error:?}"))?;
    // The direct way to each peer's app, next to the relays: without it the
    // chat still works.
    let (mut link, mut direct) = (None, None);
    let (enabled, stun_servers) = p2p::resolved_p2p(config.p2p.as_ref());
    if enabled && !hosted {
        let (wraps, arriving) = mpsc::channel(DIRECT_WRAPS);
        // Refusing a wrap sends no receipt, so its sender counts on the relays.
        let deliver = move |wrap| wraps.try_send((wrap, Instant::now())).is_ok();
        let relays = channel_relays(&channel);
        match p2p::node::start(&persona, keys.clone(), &relays, stun_servers, deliver) {
            Ok((to_node, node)) => {
                println!("  [p2p:{persona}] WebRTC node up (relay fallback active)");
                outbound.set_direct(to_node.clone());
                (link, direct) = (Some(to_node), Some(arriving));
                tasks.push(
                    async move {
                        tokio::select! {
                            _ = daemon.wait_for_shutdown() => {}
                            _ = node => {}
                        }
                        Ok(())
                    }
                    .boxed_local(),
                );
            }
            Err(error) => {
                log::warn(
                    &format!("p2p[{persona}]: node failed to start"),
                    &[("error", error.into())],
                );
                eprintln!("warning: p2p node failed to start — chat still works over relays");
            }
        }
    }
    let outbound = Arc::new(Mutex::new(outbound));
    let recent = Arc::new(Mutex::new(super::reactions::RecentOutbound::new()));
    // Post-restart confirmation for an `/update` that was issued FROM
    // PhantomChat (`notifyPhantomchatPostRestart`, `src/cli/run.ts`): DM the
    // "✅ Updated to vX" (or failure) line back to the conversation it was
    // typed in, through this persona's own outbound pool, and clear the
    // marker. Detached so a slow relay never delays the listener coming up;
    // the app channel (hosted) has no `/update` restart flow and skips it.
    if !hosted {
        let notice_persona = persona.clone();
        let notice_v2 = V2Context::new(keys.clone());
        let notice_outbound = outbound.clone();
        let notice_recent = recent.clone();
        let notice_signal = daemon.shutdown_signal();
        tasks.push(
            async move {
                let persona = notice_persona.clone();
                let pending = crate::update::pending_update_path();
                let transport = PoolNotifyTransport {
                    v2: &notice_v2,
                    outbound: notice_outbound.as_ref(),
                    recent: notice_recent.as_ref(),
                    signal: notice_signal,
                };
                let result =
                    phantomchat_post_restart_notice(&notice_persona, &transport, &pending).await;
                if matches!(
                    result.status,
                    crate::update::PhantomchatNotifyStatus::SuccessNotified
                        | crate::update::PhantomchatNotifyStatus::FailureNotified
                ) {
                    log::info(
                        "run: phantomchat post-restart notify",
                        &[
                            ("status", result.status.as_str().into()),
                            ("persona", persona.into()),
                            (
                                "targetTag",
                                result
                                    .marker
                                    .as_ref()
                                    .map(|marker| marker.target_tag.clone())
                                    .unwrap_or_default()
                                    .into(),
                            ),
                        ],
                    );
                }
                Ok(())
            }
            .boxed_local(),
        );
    }
    // Register/refresh this persona's public profile (NIP-01 kind 0) so the
    // PWA shows a real name and a bot badge, exactly like TS run: published
    // detached so a relay hiccup never delays the listener coming up.
    let bot_hex = keys.public_key().to_hex();
    let principals = allowed_principal_hexes(&channel);
    let update_channel = config
        .update_channel
        .clone()
        .unwrap_or_else(|| crate::update::notify::DEFAULT_UPDATE_CHANNEL.to_owned());
    let profile_content =
        channel_profile_content(&name, hosted, &bot_hex, &update_channel, &principals);
    let profile_relays = channel_relays(&channel);
    let profile_keys = keys.clone();
    let profile_persona = persona.clone();
    tasks.push(
        async move {
            match publish_profile(&profile_relays, profile_keys, &profile_content).await {
                Ok(()) if hosted => {}
                Ok(()) => println!("{}", published_line(&profile_persona)),
                Err(error) => {
                    eprintln!("phantomchat[{profile_persona}]: profile publish failed: {error}");
                }
            }
            Ok(())
        }
        .boxed_local(),
    );
    // Proactive onboarding: reach out to every allowed npub not yet
    // greeted, once, in the persona's voice. Runs as its own task so a
    // slow greeting turn never delays the relay listener coming up.
    let greet_allowed = super::phantomchat_greet::string_list(&channel, "allowed_npubs");
    let greet_done = super::phantomchat_greet::string_list(&channel, "greeted");
    if !hosted && !super::phantomchat_greet::pending_npubs(&greet_allowed, &greet_done).is_empty() {
        let greet_runner = runner.clone();
        let greet_keys = keys.clone();
        let greet_relays = channel_relays(&channel);
        let greet_dir = dir.clone();
        let greet_persona = persona.clone();
        let greet_shutdown = daemon.shutdown_signal();
        tasks.push(
            async move {
                let spawned = daemon
                    .workers
                    .lock()
                    .await
                    .spawn(AbortSignal::new(), move |signal| {
                        greet_runner.resolve_greeting(&signal)
                    });
                let Some((effective, greeting)) = spawned else {
                    return Ok(());
                };
                let Ok(greeting) = greeting.await else {
                    return Ok(());
                };
                if effective.is_aborted() || greet_shutdown.is_aborted() {
                    return Ok(());
                }
                let mut out = std::io::stdout();
                let mut err = std::io::stderr();
                let outcome = super::phantomchat_greet::greet_pending_npubs(
                    &greet_persona,
                    &greet_dir,
                    greet_keys,
                    &greet_relays,
                    link,
                    &greet_allowed,
                    &greet_done,
                    &greeting,
                    effective,
                    Some(&mut out),
                    Some(&mut err),
                )
                .await;
                if !outcome.failed.is_empty() {
                    eprintln!(
                        "phantomchat[{}]: {:?} greeting(s) left pending for the next start",
                        greet_persona,
                        outcome.failed.len()
                    );
                }
                Ok(())
            }
            .boxed_local(),
        );
    }
    let now_seconds = unix_seconds();
    let self_name = persona.clone();
    let own_hex = keys.public_key().to_hex();
    let v2 = V2Context::new(keys.clone());
    let own_npub = keys.public_key().to_bech32().ok();
    let profile_lookup = RelayCatchUp::new(channel_relays(&channel), keys.clone()).ok();
    // A first-use trust commit republishes the profile so the PWA learns
    // the principal that just locked the persona.
    let trust_relays = channel_relays(&channel);
    let trust_keys = keys.clone();
    let trust_persona = persona.clone();
    let trust_name = name;
    let trust_update_channel = update_channel.clone();
    let on_first_principal = move |principal_hex: String| {
        let relays = trust_relays.clone();
        let keys = trust_keys.clone();
        let persona = trust_persona.clone();
        let name = trust_name.clone();
        let update_channel = trust_update_channel.clone();
        async move {
            let bot_hex = keys.public_key().to_hex();
            let principals = [principal_hex];
            let content =
                channel_profile_content(&name, hosted, &bot_hex, &update_channel, &principals);
            let result = publish_profile(&relays, keys, &content).await;
            if result.is_ok() && !hosted {
                println!("{}", published_line(&persona));
            }
            result
        }
    };
    // Voice-model control from the app (`voiceModels`): authenticated,
    // encrypted, never an LLM turn. A `set` updates this runner's `voice`
    // block for the next turn without a restart.
    let voice_runner = runner.clone();
    let voice_persona = persona.clone();
    let voice_allowed = super::phantomchat_greet::string_list(&channel, "allowed_npubs");
    let voice_outbound = outbound.clone();
    let voice_shutdown = daemon.shutdown_signal();
    let (voice_handler, voice_worker) = super::voice_models::voice_models(
        voice_persona.clone(),
        &voice_allowed,
        keys.clone(),
        Arc::new(super::voice_models::LiveVoiceModelsHost {
            persona: voice_persona,
        }),
        move |voice: serde_json::Value| voice_runner.apply_voice(voice),
        move |event: nostr::Event| {
            let outbound = voice_outbound.clone();
            let signal = voice_shutdown.clone();
            async move {
                let mut pool = outbound.lock().await;
                pool.make_room().await;
                let _ = pool.publish_guarded(event, signal).await;
            }
        },
    );
    let voice = daemon_phantomchat::VoiceControl {
        handler: voice_handler,
        worker: Box::pin(voice_worker),
    };
    tasks.push(
        async move {
            let intake = Intake {
                daemon,
                runner: runner.clone(),
                persona_dir: &dir,
                v2: &v2,
                outbound: &outbound,
                recent: &recent,
                bots: Arc::new(BotProfiles::new(&own_hex, &roster.siblings, profile_lookup)),
                turns: Arc::default(),
                speech: Default::default(),
                own_handoffs: Default::default(),
                unmatched: Default::default(),
                self_name: &self_name,
                other_names: &roster.names,
                npub: own_npub,
                catchup: daemon_phantomchat::Catchup::default(),
                card_caps: Default::default(),
                activity_caps: Default::default(),
                hold: HoldNotices::new(dir.to_str()),
            };
            daemon_phantomchat::listen(
                daemon,
                &dir,
                &v2,
                &channel,
                now_seconds,
                &own_hex,
                direct,
                &roster.siblings,
                &self_name,
                &roster.names,
                Some(voice),
                Some(runner.clone() as Arc<dyn daemon_phantomchat::InboundLedger>),
                &intake,
                |message, signal| {
                    let intake = &intake;
                    async move {
                        daemon_phantomchat::run_live_message(intake, &message, signal).await
                    }
                },
                |reaction| {
                    let runner = runner.clone();
                    let v2 = &v2;
                    let outbound = &outbound;
                    let recent = &recent;
                    async move {
                        daemon_phantomchat::run_reaction(
                            daemon, runner, v2, outbound, recent, reaction,
                        )
                        .await
                    }
                },
                on_first_principal,
                {
                    let purge_runner = runner.clone();
                    move |sender: String, ids: Vec<String>| {
                        purge_runner.purge_deleted_messages(&sender, &ids);
                        std::future::ready(Ok::<(), String>(()))
                    }
                },
                async |step| {
                    if let TransportStep::Read {
                        relay,
                        result: Err(error),
                    } = step
                    {
                        eprintln!(
                            "phantomchat[{self_name}]: relay read failed: {relay}: {error:?}"
                        );
                    }
                },
            )
            .await
            .map_err(|error| format!("phantomchat[{self_name}]: {error:?}"))
        }
        .boxed_local(),
    );
    Ok(())
}

/// The post-restart notice's transport: the channel's own outbound pool via
/// [`daemon_phantomchat::publish_dm`], the path every DM takes
/// (`transport.sendMessage`, `src/channels/phantomchat/transport.ts`) — the
/// `recent` entry, the P2P link and the `Resend::dm` retry ladder on the live
/// pool, so a relay that refuses the wrap at startup is retried (8/20/45 s)
/// instead of losing the confirmation.
struct PoolNotifyTransport<'a> {
    v2: &'a V2Context,
    outbound: &'a Mutex<OutboundRelayPool>,
    recent: &'a Mutex<super::reactions::RecentOutbound>,
    signal: AbortSignal,
}

impl crate::update::PhantomchatNotifyTransport for PoolNotifyTransport<'_> {
    fn send_message<'a>(
        &'a self,
        conversation_id: &'a str,
        text: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + 'a>> {
        Box::pin(async move {
            daemon_phantomchat::publish_dm(
                self.v2,
                self.outbound,
                self.recent,
                conversation_id,
                text,
                self.signal.clone(),
            )
            .await
        })
    }
}

/// One persona's PhantomChat post-restart notice against `pending_path`.
async fn phantomchat_post_restart_notice(
    persona: &str,
    transport: &dyn crate::update::PhantomchatNotifyTransport,
    pending_path: &Path,
) -> crate::update::PhantomchatNotifyResult {
    crate::update::notify_phantomchat_post_restart(
        persona,
        transport,
        crate::version::VERSION,
        pending_path,
    )
    .await
}

fn turn_runner(config: Config, persona: &str) -> Result<DaemonTurnRunner, String> {
    let mut stderr = std::io::stderr();
    DaemonTurnRunner::new(config, persona.to_owned(), &mut stderr)
}

fn unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine_scope::{run_in_engine_scope, EngineScope};

    fn empty_scope(root: &Path) -> EngineScope {
        EngineScope {
            config_home: root.join("config").display().to_string(),
            data_home: root.join("data").display().to_string(),
            state_home: root.join("state").display().to_string(),
            log_sink: None,
            persona: None,
        }
    }

    /// A minimal PhantomChat-only install: one persona with keys, so planning
    /// yields a runnable listener and startup reaches the run lock.
    fn channel_scope(root: &Path) -> EngineScope {
        let config_home = root.join("config");
        let data_home = root.join("data");
        let host_dir = config_home.join("phantombot");
        let persona_dir = data_home.join("phantombot/personas/main");
        std::fs::create_dir_all(&host_dir).unwrap();
        std::fs::create_dir_all(&persona_dir).unwrap();
        std::fs::write(persona_dir.join("IDENTITY.md"), "").unwrap();
        let keys = nostr::Keys::generate();
        std::fs::write(
            persona_dir.join("phantomchat.json"),
            serde_json::json!({ "nsec": keys.secret_key().to_secret_hex() }).to_string(),
        )
        .unwrap();
        std::fs::write(
            host_dir.join("config.toml"),
            "default_persona = \"main\"\nautostart_personas = []\n",
        )
        .unwrap();
        empty_scope(root)
    }

    fn plan_config(root: &Path, chain: Vec<String>) -> Config {
        Config {
            default_persona: "good".into(),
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
            personas_dir: root.join("personas"),
            memory_db_path: root.join("memory.sqlite"),
            config_path: root.join("config.toml"),
            harnesses: crate::config::Harnesses {
                chain,
                personas: None,
                own_bins: None,
                instances: None,
                claude: crate::config::ClaudeHarness {
                    bin: "claude".into(),
                    model: "m".into(),
                    fallback_model: "fm".into(),
                },
                pi: crate::config::PiHarness::default(),
                codex: None,
            },
            channels: serde_json::json!({}),
            telegram_streaming: None,
            prompt_cache: None,
            tick: None,
            chattiness: None,
            update_channel: None,
            vault_agent_env: None,
            embeddings: serde_json::json!({}),
            retrieval: None,
            durable_facts: None,
            voice: serde_json::json!({}),
            jev: None,
            p2p: None,
        }
    }

    #[test]
    fn a_phantomchat_persona_without_a_usable_harness_is_skipped_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("run.lock");
        let keys = nostr::Keys::generate();
        let mut phantomchat = Vec::new();
        for persona in ["good", "empty"] {
            let persona_dir = dir.path().join("personas").join(persona);
            std::fs::create_dir_all(&persona_dir).unwrap();
            phantomchat.push((
                persona.to_string(),
                persona_dir,
                serde_json::json!({
                    "nsec": keys.secret_key().to_secret_hex(),
                    "relays": ["ws://127.0.0.1:1"],
                }),
            ));
        }
        let plan = || DaemonPlan {
            default_persona: "good".into(),
            telegram: Vec::new(),
            phantomchat: phantomchat.clone(),
            configs: std::collections::HashMap::from([
                (
                    "good".to_string(),
                    plan_config(dir.path(), vec!["claude".into()]),
                ),
                ("empty".to_string(), plan_config(dir.path(), Vec::new())),
            ]),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // The node connects as soon as it is made.
        let _runtime = runtime.enter();
        // The good persona's post-restart notice, profile publish + listener,
        // plus the facts drain, plus its P2P node unless that is switched off.
        for (enabled, expected) in [(false, 4), (true, 5)] {
            let mut plan = plan();
            for config in plan.configs.values_mut() {
                config.p2p = Some(serde_json::json!({ "enabled": enabled, "stunServers": [] }));
            }
            run_in_engine_scope(empty_scope(dir.path()), || {
                let daemon = DaemonLifecycle::acquire(&lock).unwrap();
                let tasks = listener_tasks(&daemon, plan, false).unwrap();
                assert_eq!(tasks.len(), expected);
            });
        }
    }

    /// A pending-update marker written by `/update` from PhantomChat, as
    /// `notifyPhantomchatPostRestart` reads it.
    fn phantomchat_marker(persona: &str, peer_hex: &str) -> crate::update::PendingUpdate {
        let version = crate::version::VERSION;
        crate::update::PendingUpdate {
            target_version: version.into(),
            target_tag: format!("v{version}"),
            chat_id: None,
            conversation: Some(format!("phantomchat:{peer_hex}")),
            persona: Some(persona.into()),
            previous_version: "1.0.42".into(),
            written_at: "2026-12-24T00:00:00.000Z".into(),
        }
    }

    /// What a post-restart notice send reads off the pool: a fast readback so
    /// the retry ladder (hurried by `hurry_retries`) is the only wait.
    fn notice_timing() -> ReadbackTiming {
        ReadbackTiming {
            settle: Duration::ZERO,
            timeout: Duration::from_millis(100),
        }
    }

    /// Send one persona's post-restart notice through `transport`.
    async fn notice(
        persona: &str,
        v2: &V2Context,
        outbound: &Mutex<OutboundRelayPool>,
        recent: &Mutex<super::super::reactions::RecentOutbound>,
        path: &Path,
    ) -> crate::update::PhantomchatNotifyResult {
        let transport = PoolNotifyTransport {
            v2,
            outbound,
            recent,
            signal: AbortSignal::new(),
        };
        phantomchat_post_restart_notice(persona, &transport, path).await
    }

    /// A marker naming this persona and a PhantomChat conversation is claimed,
    /// DM'd through the pool and cleared; another persona's marker is left for
    /// its owner.
    #[test]
    fn the_post_restart_notice_claims_only_this_personas_phantomchat_marker() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                use super::super::phantomchat::relay_pool::tests::recording_relay;
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join(".pending-update.json");
                let peer = nostr::Keys::generate();
                let peer_hex = peer.public_key().to_hex();
                crate::update::write_pending_update(
                    &phantomchat_marker("lena", &peer_hex),
                    &path,
                )
                .unwrap();
                let (url, sent) = recording_relay(|_, _| true).await;
                let keys = nostr::Keys::generate();
                let outbound = Mutex::new(
                    OutboundRelayPool::new(vec![url], keys.clone(), notice_timing()).unwrap(),
                );
                let recent = Mutex::new(super::super::reactions::RecentOutbound::new());
                let v2 = V2Context::new(keys.clone());
                let other = notice("kai", &v2, &outbound, &recent, &path).await;
                assert_eq!(
                    other.status,
                    crate::update::PhantomchatNotifyStatus::NotThisPersona
                );
                assert!(path.exists());
                assert!(sent.lock().unwrap().is_empty());
                let mine = notice("lena", &v2, &outbound, &recent, &path).await;
                assert_eq!(
                    mine.status,
                    crate::update::PhantomchatNotifyStatus::SuccessNotified
                );
                let expected_tag = format!("v{}", crate::version::VERSION);
                assert_eq!(
                    mine.marker
                        .as_ref()
                        .map(|marker| marker.target_tag.as_str()),
                    Some(expected_tag.as_str())
                );
                assert!(!path.exists());
                let mut pool = outbound.lock().await;
                pool.flush().await.unwrap();
                pool.finish_retries().await;
                let sent = sent.lock().unwrap().clone();
                assert_eq!(sent.len(), 1);
                let reader = V2Context::new(peer);
                reader.warm(&keys.public_key()).unwrap();
                let dm = reader.unwrap(&sent[0]).unwrap();
                assert_eq!(
                    dm.content,
                    format!(
                        "✅ Updated to v{} (was v1.0.42). Back online.",
                        crate::version::VERSION
                    )
                );
            });
    }

    /// A relay that refuses the first wrap does not lose the notice: it rides
    /// the pool's `Resend::dm` ladder, and the retry is the same rumor in a
    /// fresh wrap (TS `publishWrap` + `rewrap`, #542) while the marker is
    /// cleared after the first send, as TS clears it.
    #[test]
    fn the_post_restart_notice_is_resent_when_no_relay_keeps_it() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                use super::super::phantomchat::relay_pool::tests::recording_relay;
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join(".pending-update.json");
                let peer = nostr::Keys::generate();
                let peer_hex = peer.public_key().to_hex();
                crate::update::write_pending_update(
                    &phantomchat_marker("lena", &peer_hex),
                    &path,
                )
                .unwrap();
                // Refuses the first publish, keeps the retry.
                let (url, sent) = recording_relay(|nth, _| nth == 1).await;
                let keys = nostr::Keys::generate();
                let mut pool =
                    OutboundRelayPool::new(vec![url], keys.clone(), notice_timing()).unwrap();
                pool.hurry_retries(dir.path());
                let outbound = Mutex::new(pool);
                let recent = Mutex::new(super::super::reactions::RecentOutbound::new());
                let v2 = V2Context::new(keys.clone());
                let mine = notice("lena", &v2, &outbound, &recent, &path).await;
                assert_eq!(
                    mine.status,
                    crate::update::PhantomchatNotifyStatus::SuccessNotified
                );
                assert!(!path.exists());
                let mut pool = outbound.lock().await;
                pool.flush().await.unwrap();
                pool.finish_retries().await;
                let sent = sent.lock().unwrap().clone();
                assert_eq!(sent.len(), 2);
                assert_ne!(sent[0].id, sent[1].id);
                let reader = V2Context::new(peer);
                reader.warm(&keys.public_key()).unwrap();
                let first = reader.unwrap(&sent[0]).unwrap();
                let second = reader.unwrap(&sent[1]).unwrap();
                assert_eq!(first.id, second.id);
                assert_eq!(
                    second.content,
                    format!(
                        "✅ Updated to v{} (was v1.0.42). Back online.",
                        crate::version::VERSION
                    )
                );
            });
    }

    #[test]
    fn supervisor_refuses_a_second_daemon_with_a_typed_lock_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("run.lock");
        let held = crate::run_lock::acquire_run_lock(&lock).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let scope = channel_scope(dir.path());
        let result = run_in_engine_scope(scope, || {
            runtime.block_on(supervise_with_warnings(&lock, |_| {}))
        });
        match result.unwrap_err() {
            DaemonError::AlreadyRunning(conflict) => assert_eq!(conflict.path, lock),
            other => panic!("expected a typed lock conflict, got {other:?}"),
        }
        drop(held);
    }

    #[test]
    fn supervisor_releases_the_run_lock_when_no_channel_can_start() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("run.lock");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let error = run_in_engine_scope(empty_scope(dir.path()), || {
            runtime
                .block_on(supervise_with_warnings(&lock, |_| {}))
                .unwrap_err()
        });
        let message = error.to_string();
        assert!(matches!(error, DaemonError::NotConfigured(_)));
        assert!(message.starts_with("no channels configured."), "{message}");
        assert!(crate::run_lock::acquire_run_lock(&lock).is_ok());
    }

    #[test]
    fn after_lock_runs_while_the_lock_is_held_and_releases_it_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("run.lock");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let saw_conflict = std::cell::Cell::new(false);
        let scope = channel_scope(dir.path());
        let result = run_in_engine_scope(scope, || {
            runtime.block_on(run_with(
                &lock,
                false,
                |_| {},
                |_| {
                    saw_conflict.set(crate::run_lock::acquire_run_lock(&lock).is_err());
                    Err("after-lock failed".into())
                },
            ))
        });
        assert!(matches!(result, Err(DaemonError::Failed(ref m)) if m == "after-lock failed"));
        assert!(saw_conflict.get());
        assert!(crate::run_lock::acquire_run_lock(&lock).is_ok());
    }

    async fn supervise_with_warnings(
        lock: &Path,
        warn: impl FnMut(String),
    ) -> Result<(), DaemonError> {
        run_with(lock, false, warn, |_| Ok(())).await
    }
}
